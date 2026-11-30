//! Maintains the EndpointSlices of every selector Service: one set per address type and port
//! set, at most 100 endpoints each. kube-proxy and DNS read these to route to pods.
//!
//! Matches upstream's `endpointslice` controller (release-1.37): the pod to endpoint mapping,
//! slice packing, the EndpointSliceTracker, trafficDistribution hints, and the retry and
//! batching delays, and its five concurrent workers.

pub(super) mod reconcile;
pub(super) mod tracker;
pub(super) mod types;

use super::Ctx;
use crate::{
    informer::{Config, Event, Object},
    narrow::{Node, Pod},
    store::Store,
    workqueue::{self, Queue, Retry},
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use reconcile::{plan, pod_key, selects, services_to_update, Plan, CONTROLLER_NAME};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use tracker::Tracker;
use types::{Service, Slice};

pub const NAME: &str = "endpointslice-controller";
/// Upstream default of `--concurrent-service-endpoint-syncs`.
const WORKERS: usize = 5;
const MAX_ENDPOINTS_PER_SLICE: usize = 100;
/// A slice change re-syncs its Service no sooner than this, so the burst of events one sync
/// causes collapses into one more sync.
const SLICE_CHANGE_DELAY: Duration = Duration::from_secs(1);
/// Upstream's service queue limiter: per-item exponential 1 s to 1000 s, and the shared 10 qps /
/// 100 burst bucket.
const RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    max: Duration::from_secs(1000),
    qps: 10.0,
    burst: 100.0,
};
const SLICES: &str = "/apis/discovery.k8s.io/v1/namespaces";

fn queue_for_slice(q: &Queue, s: &Slice) {
    if let Some(svc) = s.service_name() {
        q.add_after(format!("{}/{svc}", s.namespace()), SLICE_CHANGE_DELAY);
    }
}

fn managed(s: &Slice) -> bool {
    s.managed_by() == Some(CONTROLLER_NAME)
}

/// A slice event matters unless it is the cache echoing a write this controller made.
fn on_slice_event(q: &Queue, tracker: &Mutex<Tracker>, ev: &Event<Slice>) {
    let mut t = tracker.lock().unwrap();
    match ev {
        Event::Applied { old: None, new } => {
            if managed(new) && t.should_sync(new) {
                queue_for_slice(q, new);
            }
        }
        Event::Applied {
            old: Some(old),
            new,
        } => {
            if old.service_name() != new.service_name() {
                queue_for_slice(q, new);
                queue_for_slice(q, old);
            } else if managed(old) != managed(new) || (managed(new) && t.should_sync(new)) {
                queue_for_slice(q, new);
            }
        }
        Event::Deleted(s) => {
            if managed(s) && t.has(s) && !t.handle_deletion(s) {
                queue_for_slice(q, s);
            }
        }
    }
}

/// What one sync of `ns/name` should write, or why it must wait for the cache.
fn plan_service(
    svc: &Service,
    pods: &Store<Pod>,
    nodes: &Store<Node>,
    slices: &Store<Slice>,
    tracker: &Mutex<Tracker>,
) -> Result<Plan, String> {
    let (ns, name) = (svc.namespace(), svc.name());
    let Some(selector) = &svc.spec.selector else {
        return Ok(Plan::default());
    };
    let pods: Vec<&Pod> = pods
        .in_namespace(ns)
        .filter(|p| selects(selector, p.metadata.labels.as_ref()))
        .collect();
    let mut existing: Vec<&Slice> = slices
        .in_namespace(ns)
        .filter(|s| {
            s.service_name() == Some(name) && managed(s) && s.metadata.deletion_timestamp.is_none()
        })
        .collect();
    existing.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
    if tracker.lock().unwrap().stale_slices(ns, name, &existing) {
        return Err("EndpointSlice informer cache is out of date".into());
    }
    Ok(plan(svc, &pods, &existing, nodes, MAX_ENDPOINTS_PER_SLICE))
}

struct State {
    services: Arc<crate::informer::Informer<Service>>,
    pods: Arc<crate::informer::Informer<Pod>>,
    nodes: Arc<crate::informer::Informer<Node>>,
    slices: Arc<crate::informer::Informer<Slice>>,
    tracker: Arc<Mutex<Tracker>>,
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let reg = &ctx.informers;
    let state = State {
        services: reg.informer(Config::new("/api/v1/services")),
        pods: reg.informer(Config::new("/api/v1/pods")),
        nodes: reg.informer(Config::new("/api/v1/nodes")),
        slices: reg.informer(Config::new("/apis/discovery.k8s.io/v1/endpointslices")),
        tracker: Arc::default(),
    };

    let q = workqueue::queue();
    let q_svc = q.clone();
    state.services.subscribe(move |ev| {
        let s = ev.object();
        q_svc.add(format!("{}/{}", s.namespace(), s.name()));
    });
    let (pod_tx, mut pod_rx) = mpsc::unbounded_channel();
    state.pods.subscribe(move |ev| {
        if let Some(k) = pod_key(ev) {
            let _ = pod_tx.send(k);
        }
    });
    let (q_slice, tracker) = (q.clone(), state.tracker.clone());
    state
        .slices
        .subscribe(move |ev| on_slice_event(&q_slice, &tracker, ev));

    state.services.wait_synced().await;
    state.pods.wait_synced().await;
    state.nodes.wait_synced().await;
    state.slices.wait_synced().await;
    tracing::info!("{NAME} started");

    let (q_pods, services) = (q.clone(), state.services.clone());
    let pod_worker = async move {
        while let Some(k) = pod_rx.recv().await {
            for key in services.with(|s| services_to_update(s, &k)) {
                q_pods.add(key);
            }
        }
    };
    let (client, state) = (&ctx.client, &state);
    let sync = workqueue::run(q, WORKERS, RETRY, |key| async move {
        sync_service(client, state, &key).await
    });
    tokio::select! {
        () = pod_worker => Err("pod queue closed".into()),
        () = sync => Err("work queue closed".into()),
    }
}

async fn sync_service(client: &HyperApiClient, st: &State, key: &str) -> Result<(), String> {
    let (ns, name) = key
        .split_once('/')
        .ok_or_else(|| format!("bad key {key:?}"))?;
    let Some(svc) = st.services.get(ns, name) else {
        st.tracker.lock().unwrap().delete_service(ns, name);
        return Ok(());
    };
    if svc.spec.type_.as_deref() == Some("ExternalName") {
        return Ok(());
    }
    let plan = st.pods.with(|pods| {
        st.nodes.with(|nodes| {
            st.slices
                .with(|slices| plan_service(&svc, pods, nodes, slices, &st.tracker))
        })
    })?;
    let mut errors = plan.errors;
    for g in plan.groups {
        if let Err(e) = apply_group(client, &st.tracker, ns, g).await {
            errors.push(e);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn track(tracker: &Mutex<Tracker>, body: &str) -> Result<(), String> {
    let written: Slice =
        serde_json::from_str(body).map_err(|e| format!("decoding written slice: {e}"))?;
    tracker.lock().unwrap().update(&written);
    Ok(())
}

/// Create, then update, then delete, stopping at the first failure so a failed create never
/// leads to deleting the slices it was meant to replace. A namespace that is going away ends the
/// group quietly: every further create would be refused too.
async fn apply_group(
    client: &HyperApiClient,
    tracker: &Mutex<Tracker>,
    ns: &str,
    g: reconcile::Group,
) -> Result<(), String> {
    let base = format!("{SLICES}/{ns}/endpointslices");
    for s in &g.creates {
        let (st, body) = client
            .request(Method::POST, &base, Some(s.body()))
            .await
            .map_err(|e| format!("create {base}: {e:#}"))?;
        if st == StatusCode::FORBIDDEN && body.contains("NamespaceTerminating") {
            return Ok(());
        }
        if !st.is_success() {
            return Err(format!("create {base}: HTTP {st}: {body}"));
        }
        track(tracker, &body)?;
    }
    for s in &g.updates {
        let path = format!("{base}/{}", s.metadata.name);
        let (st, live) = client
            .request(Method::GET, &path, None)
            .await
            .map_err(|e| format!("get {path}: {e:#}"))?;
        if !st.is_success() {
            return Err(format!("get {path}: HTTP {st}: {live}"));
        }
        let (st, body) = client
            .request(Method::PUT, &path, Some(s.update_body(&live)?))
            .await
            .map_err(|e| format!("update {path}: {e:#}"))?;
        if !st.is_success() {
            return Err(format!("update {path}: HTTP {st}: {body}"));
        }
        track(tracker, &body)?;
    }
    for s in &g.deletes {
        let path = format!("{base}/{}", s.metadata.name);
        let (st, body) = client
            .request(Method::DELETE, &path, None)
            .await
            .map_err(|e| format!("delete {path}: {e:#}"))?;
        if st == StatusCode::NOT_FOUND {
            continue;
        }
        if !st.is_success() {
            return Err(format!("delete {path}: HTTP {st}: {body}"));
        }
        tracker.lock().unwrap().expect_deletion(s);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn svc() -> Service {
        serde_json::from_value(json!({
            "metadata": {"name": "svc", "namespace": "d", "uid": "svc-uid"},
            "spec": {"selector": {"app": "a"}, "clusterIP": "10.0.0.1", "ipFamilies": ["IPv4"],
                     "ports": [{"name": "p", "protocol": "TCP", "port": 80, "targetPort": 80}]},
        }))
        .unwrap()
    }

    fn pods() -> Store<Pod> {
        [serde_json::from_value(json!({
            "metadata": {"name": "p1", "namespace": "d", "uid": "pu", "labels": {"app": "a"}},
            "spec": {"nodeName": "n1"},
            "status": {"phase": "Running", "podIPs": [{"ip": "10.1.0.2"}],
                       "conditions": [{"type": "Ready", "status": "True"}]},
        }))
        .unwrap()]
        .into_iter()
        .collect()
    }

    fn nodes() -> Store<Node> {
        [serde_json::from_value(json!({"metadata": {"name": "n1"}})).unwrap()]
            .into_iter()
            .collect()
    }

    /// What the apiserver would answer to a create: the slice with its identity filled in.
    fn stored(mut s: Slice) -> Slice {
        s.metadata.name = "svc-abcde".into();
        s.metadata.uid = Some("slice-uid".into());
        s.metadata.generation = Some(1);
        s
    }

    #[test]
    fn a_cache_that_has_not_seen_our_create_must_not_trigger_a_second_create() {
        let (svc, pods, nodes) = (svc(), pods(), nodes());
        let tracker = Mutex::new(Tracker::default());
        let mut slices: Store<Slice> = Store::new();

        let first = plan_service(&svc, &pods, &nodes, &slices, &tracker).unwrap();
        assert_eq!(first.groups[0].creates.len(), 1);
        let created = stored(first.groups[0].creates[0].clone());
        tracker.lock().unwrap().update(&created);

        let stale = plan_service(&svc, &pods, &nodes, &slices, &tracker);
        assert!(
            stale.is_err(),
            "with generateName, planning against a lagging cache would create a duplicate slice"
        );

        slices.insert(Arc::new(created));
        let caught_up = plan_service(&svc, &pods, &nodes, &slices, &tracker).unwrap();
        let g = &caught_up.groups[0];
        assert!(g.creates.is_empty() && g.updates.is_empty() && g.deletes.is_empty());
    }

    #[test]
    fn slices_of_other_services_and_other_controllers_are_left_alone() {
        let (svc, pods, nodes) = (svc(), pods(), nodes());
        let tracker = Mutex::new(Tracker::default());
        let first = plan_service(&svc, &pods, &nodes, &Store::new(), &tracker).unwrap();
        let mine = stored(first.groups[0].creates[0].clone());
        let mut foreign = mine.clone();
        foreign.metadata.name = "other".into();
        foreign.metadata.uid = Some("other-uid".into());
        foreign.metadata.labels.insert(
            types::LABEL_MANAGED_BY.into(),
            "endpointslicemirroring-controller.k8s.io".into(),
        );
        let slices: Store<Slice> = [mine, foreign].into_iter().collect();
        let p = plan_service(&svc, &pods, &nodes, &slices, &tracker).unwrap();
        let g = &p.groups[0];
        assert!(
            g.deletes.is_empty() && g.updates.is_empty() && g.creates.is_empty(),
            "slices another controller manages are not ours to rewrite or delete"
        );
    }

    /// 1000 pods and 100 Services in ONE namespace, the worst case for the unindexed namespace
    /// scan in `plan_service`. Run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_plan_service_1000_pods_100_services() {
        use std::time::Instant;
        const NS: &str = "d";
        let services: Vec<Service> = (0..100)
            .map(|i| {
                serde_json::from_value(json!({
                    "metadata": {"name": format!("s{i}"), "namespace": NS, "uid": format!("su{i}")},
                    "spec": {"selector": {"app": format!("a{i}")}, "clusterIP": "10.0.0.1",
                             "ipFamilies": ["IPv4"],
                             "ports": [{"name": "p", "protocol": "TCP", "port": 80, "targetPort": 80}]},
                }))
                .unwrap()
            })
            .collect();
        let pods: Store<Pod> = (0..1000)
            .map(|i| {
                serde_json::from_value(json!({
                    "metadata": {"name": format!("p{i}"), "namespace": NS, "uid": format!("pu{i}"),
                                 "labels": {"app": format!("a{}", i % 100), "pod-template-hash": "x"}},
                    "spec": {"nodeName": "n1"},
                    "status": {"phase": "Running",
                               "podIPs": [{"ip": format!("10.1.{}.{}", i / 250, i % 250 + 1)}],
                               "conditions": [{"type": "Ready", "status": "True"}]},
                }))
                .unwrap()
            })
            .collect();
        let (nodes, tracker) = (nodes(), Mutex::new(Tracker::default()));
        let mut slices: Store<Slice> = Store::new();

        let t = Instant::now();
        let mut creates = vec![];
        for s in &services {
            let p = plan_service(s, &pods, &nodes, &slices, &tracker).unwrap();
            assert_eq!(p.groups[0].creates.len(), 1);
            let mut c = p.groups[0].creates[0].clone();
            c.metadata.name = format!("{}-abcde", s.name());
            c.metadata.uid = Some(format!("slice-{}", s.name()));
            c.metadata.generation = Some(1);
            creates.push(c);
        }
        let cold = t.elapsed();
        for c in creates {
            tracker.lock().unwrap().update(&c);
            slices.insert(Arc::new(c));
        }

        let rounds = 10;
        let t = Instant::now();
        for _ in 0..rounds {
            for s in &services {
                let p = plan_service(s, &pods, &nodes, &slices, &tracker).unwrap();
                assert!(p.groups[0].creates.is_empty() && p.groups[0].updates.is_empty());
            }
        }
        let steady = t.elapsed() / rounds;

        let t = Instant::now();
        for _ in 0..rounds {
            for s in &services {
                let sel = s.spec.selector.as_ref().unwrap();
                let n = pods
                    .in_namespace(NS)
                    .filter(|p| selects(sel, p.metadata.labels.as_ref()))
                    .count();
                assert_eq!(n, 10);
            }
        }
        let scan = t.elapsed() / rounds;
        println!(
            "100 Services x 1000 pods, one namespace: first sync of all {cold:?} ({:?}/svc), \
             steady-state resync of all {steady:?} ({:?}/svc), of which pod selector scan alone {scan:?}",
            cold / 100,
            steady / 100
        );
    }

    #[test]
    fn a_service_without_a_selector_is_never_planned() {
        let mut s = svc();
        s.spec.selector = None;
        let p = plan_service(&s, &pods(), &nodes(), &Store::new(), &Mutex::default()).unwrap();
        assert!(
            p.groups.is_empty(),
            "selector-less Services are managed by the user or the mirroring controller"
        );
    }
}
