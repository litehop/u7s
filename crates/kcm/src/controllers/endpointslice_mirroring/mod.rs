//! Mirrors the Endpoints of selectorless Services into EndpointSlices, so consumers that read
//! only slices (kube-proxy, DNS) see hand-written Endpoints too.
//!
//! Matches upstream's `endpointslicemirroring` controller (release-1.37): the skip-mirror label,
//! the leader-election exemption, the per-subset address limit, label and annotation
//! propagation, the EndpointSliceTracker, and its five concurrent workers.

mod reconcile;
pub(super) mod types;

use super::{
    endpointslice::{tracker::Tracker, types::Service, types::Slice},
    Ctx,
};
use crate::{
    informer::{Config, Event, Informer},
    workqueue::{self, Retry},
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use reconcile::{plan, CONTROLLER_NAME};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use types::Endpoints;

pub const NAME: &str = "endpointslice-mirroring-controller";
/// Upstream default of `--mirroring-concurrent-service-endpoint-syncs`.
const WORKERS: usize = 5;
/// Upstream default of `--mirroring-max-endpoints-per-subset`.
const MAX_ENDPOINTS_PER_SUBSET: usize = 1000;
/// Upstream's queue limiter: per-item exponential 1 s to 100 s, and the shared 10 qps / 100 burst
/// bucket.
const RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    max: Duration::from_secs(100),
    qps: 10.0,
    burst: 100.0,
};
const SLICES: &str = "/apis/discovery.k8s.io/v1/namespaces";

fn managed(s: &Slice) -> bool {
    s.managed_by() == Some(CONTROLLER_NAME)
}

fn slice_key(s: &Slice) -> Option<String> {
    s.service_name()
        .map(|svc| format!("{}/{svc}", s.metadata.namespace.as_deref().unwrap_or("")))
}

/// The Endpoints a service-event concerns: only selectorless Services have mirrored slices, and a
/// Service gaining or losing its selector changes whether they should exist.
fn service_event_key(ev: &Event<Service>) -> Option<String> {
    let relevant = match ev {
        Event::Applied { old: None, new } => new.spec.selector.is_none(),
        Event::Applied {
            old: Some(old),
            new,
        } => old.spec.selector.is_none() != new.spec.selector.is_none(),
        Event::Deleted(s) => s.spec.selector.is_none(),
    };
    let s = ev.object();
    relevant.then(|| {
        format!(
            "{}/{}",
            crate::informer::Object::namespace(s),
            s.metadata.name
        )
    })
}

/// An Endpoints change matters unless neither the old nor the new version is mirrorable; a
/// change into skip-mirror still matters because its slices must go.
fn endpoints_event_wants_sync(ev: &Event<Endpoints>) -> bool {
    match ev {
        Event::Applied { old, new } => {
            new.should_mirror() || old.as_ref().is_some_and(|o| o.should_mirror())
        }
        Event::Deleted(e) => e.should_mirror(),
    }
}

/// Endpoints keys to sync after a slice event, unless it is the cache echoing a write this
/// controller made.
fn slice_event_keys(tracker: &Mutex<Tracker>, ev: &Event<Slice>) -> Vec<String> {
    let mut t = tracker.lock().unwrap();
    let keys = match ev {
        Event::Applied { old: None, new } => {
            if managed(new) && t.should_sync(new) {
                vec![new]
            } else {
                vec![]
            }
        }
        Event::Applied {
            old: Some(old),
            new,
        } => {
            if old.service_name() != new.service_name() {
                vec![new, old]
            } else if managed(old) != managed(new) || (managed(new) && t.should_sync(new)) {
                vec![new]
            } else {
                vec![]
            }
        }
        Event::Deleted(s) => {
            if managed(s) && t.has(s) && !t.handle_deletion(s) {
                vec![s]
            } else {
                vec![]
            }
        }
    };
    keys.into_iter().filter_map(|s| slice_key(s)).collect()
}

#[derive(Debug, PartialEq)]
enum Disposition {
    Mirror,
    /// No mirrored slice should exist.
    Cleanup,
}

fn disposition(ep: Option<&Endpoints>, svc: Option<&Service>) -> Disposition {
    match (ep, svc) {
        (Some(ep), Some(svc)) if ep.should_mirror() && svc.spec.selector.is_none() => {
            Disposition::Mirror
        }
        _ => Disposition::Cleanup,
    }
}

struct State {
    services: Arc<Informer<Service>>,
    endpoints: Arc<Informer<Endpoints>>,
    slices: Arc<Informer<Slice>>,
    tracker: Arc<Mutex<Tracker>>,
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let reg = &ctx.informers;
    let state = State {
        services: reg.informer(Config::new("/api/v1/services")),
        endpoints: reg.informer(Config::new("/api/v1/endpoints")),
        slices: reg.informer(Config::new("/apis/discovery.k8s.io/v1/endpointslices")),
        tracker: Arc::default(),
    };

    let q = workqueue::queue();
    let q_svc = q.clone();
    state.services.subscribe(move |ev| {
        if let Some(k) = service_event_key(ev) {
            q_svc.add(k);
        }
    });
    let q_ep = q.clone();
    state.endpoints.subscribe(move |ev| {
        if endpoints_event_wants_sync(ev) {
            let e = ev.object();
            q_ep.add(format!(
                "{}/{}",
                crate::informer::Object::namespace(e),
                e.metadata.name
            ));
        }
    });
    let (q_slice, tracker) = (q.clone(), state.tracker.clone());
    state.slices.subscribe(move |ev| {
        for k in slice_event_keys(&tracker, ev) {
            q_slice.add(k);
        }
    });

    state.services.wait_synced().await?;
    state.endpoints.wait_synced().await?;
    state.slices.wait_synced().await?;
    tracing::info!("{NAME} started");

    let (client, state) = (&ctx.client, &state);
    workqueue::run(q, WORKERS, RETRY, |key| async move {
        sync_endpoints(client, state, &key).await
    })
    .await;
    Err("work queue closed".into())
}

/// The service's mirrored slices in a stable order, whose first is the one kept per key.
fn mirrored<'a>(slices: &'a crate::store::Store<Slice>, ns: &str, name: &str) -> Vec<&'a Slice> {
    let mut v: Vec<&Slice> = slices
        .in_namespace(ns)
        .filter(|s| s.service_name() == Some(name) && managed(s))
        .collect();
    v.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
    v
}

struct Writes {
    creates: Vec<Slice>,
    updates: Vec<Slice>,
    deletes: Vec<Slice>,
}

async fn sync_endpoints(client: &HyperApiClient, st: &State, key: &str) -> Result<(), String> {
    let (ns, name) = key
        .split_once('/')
        .ok_or_else(|| format!("bad key {key:?}"))?;
    let (ep, svc) = (st.endpoints.get(ns, name), st.services.get(ns, name));
    if disposition(ep.as_deref(), svc.as_deref()) == Disposition::Cleanup {
        return cleanup(client, st, ns, name).await;
    }
    let ep = ep.expect("mirrored endpoints exist");
    let writes = st.slices.with(|slices| {
        let existing = mirrored(slices, ns, name);
        let mut tracker = st.tracker.lock().unwrap();
        if tracker.stale_slices(ns, name, &existing) {
            return Err("EndpointSlice informer cache is out of date".to_owned());
        }
        let p = plan(&ep, &existing, MAX_ENDPOINTS_PER_SUBSET);
        if p.invalid_addresses > 0 {
            tracing::warn!(
                "{key}: skipped {} addresses that are not valid IPs",
                p.invalid_addresses
            );
        }
        if p.over_limit_addresses > 0 {
            tracing::warn!(
                "{key}: {} addresses exceed the {MAX_ENDPOINTS_PER_SUBSET} mirrored per subset",
                p.over_limit_addresses
            );
        }
        for s in &p.unchanged {
            if !tracker.has(s) {
                tracker.update(s);
            }
        }
        Ok(Writes {
            creates: p.creates,
            updates: p.updates,
            deletes: p.deletes.into_iter().cloned().collect(),
        })
    })?;
    apply(
        client,
        &st.tracker,
        ns,
        writes,
        ep.metadata.deletion_timestamp.is_some(),
    )
    .await
}

/// Deletes every slice mirrored for `ns/name`.
async fn cleanup(client: &HyperApiClient, st: &State, ns: &str, name: &str) -> Result<(), String> {
    st.tracker.lock().unwrap().delete_service(ns, name);
    let names: Vec<String> = st.slices.with(|slices| {
        mirrored(slices, ns, name)
            .iter()
            .map(|s| s.metadata.name.clone())
            .collect()
    });
    let mut errors = vec![];
    for n in &names {
        if let Err(e) = delete(client, &format!("{SLICES}/{ns}/endpointslices/{n}")).await {
            errors.push(e);
        }
    }
    match errors.first() {
        None => Ok(()),
        Some(first) => Err(format!(
            "error(s) deleting {}/{} EndpointSlices for {ns}/{name} Endpoints, including: {first}",
            errors.len(),
            names.len()
        )),
    }
}

async fn delete(client: &HyperApiClient, path: &str) -> Result<(), String> {
    let (st, body) = client
        .request(Method::DELETE, path, None)
        .await
        .map_err(|e| format!("delete {path}: {e:#}"))?;
    if st.is_success() || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(format!("delete {path}: HTTP {st}: {body}"))
    }
}

fn track(tracker: &Mutex<Tracker>, body: &str) -> Result<(), String> {
    let written: Slice =
        serde_json::from_str(body).map_err(|e| format!("decoding written slice: {e}"))?;
    tracker.lock().unwrap().update(&written);
    Ok(())
}

/// The live slice with the fields this controller owns replaced: endpoints, ports, address type,
/// labels, annotations and owner. Finalizers other writers put on it survive. The resourceVersion
/// stays the planned slice's, so a write based on a stale cache conflicts and retries.
fn update_body(planned: &Slice, live: &str) -> Result<String, String> {
    let mut live: Value =
        serde_json::from_str(live).map_err(|e| format!("decoding live slice: {e}"))?;
    let planned: Value = serde_json::from_str(&planned.body()).expect("body is JSON");
    for k in ["endpoints", "ports", "addressType"] {
        live[k] = planned[k].clone();
    }
    for k in [
        "labels",
        "annotations",
        "ownerReferences",
        "resourceVersion",
    ] {
        match planned["metadata"].get(k) {
            Some(v) => live["metadata"][k] = v.clone(),
            None => {
                live["metadata"].as_object_mut().map(|m| m.remove(k));
            }
        }
    }
    Ok(live.to_string())
}

/// Create, then update, then delete, stopping at the first failure so a failed create never
/// leads to deleting the slices it was meant to replace. A namespace that is going away ends the
/// sync quietly: every further create would be refused too.
async fn apply(
    client: &HyperApiClient,
    tracker: &Mutex<Tracker>,
    ns: &str,
    w: Writes,
    endpoints_deleting: bool,
) -> Result<(), String> {
    let base = format!("{SLICES}/{ns}/endpointslices");
    if !endpoints_deleting {
        for s in &w.creates {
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
    }
    for s in &w.updates {
        let path = format!("{base}/{}", s.metadata.name);
        let (st, live) = client
            .request(Method::GET, &path, None)
            .await
            .map_err(|e| format!("get {path}: {e:#}"))?;
        if !st.is_success() {
            return Err(format!("get {path}: HTTP {st}: {live}"));
        }
        let (st, body) = client
            .request(Method::PUT, &path, Some(update_body(s, &live)?))
            .await
            .map_err(|e| format!("update {path}: {e:#}"))?;
        if !st.is_success() {
            return Err(format!("update {path}: HTTP {st}: {body}"));
        }
        track(tracker, &body)?;
    }
    for s in &w.deletes {
        let path = format!("{base}/{}", s.metadata.name);
        delete(client, &path).await?;
        tracker.lock().unwrap().expect_deletion(s);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::endpointslice::types::{LABEL_MANAGED_BY, LABEL_SERVICE_NAME};
    use serde_json::json;

    fn ep(meta: Value) -> Endpoints {
        let mut m = json!({"name": "svc", "namespace": "d"});
        m.as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        serde_json::from_value(json!({"metadata": m})).unwrap()
    }

    fn svc(selector: Option<Value>) -> Service {
        serde_json::from_value(json!({
            "metadata": {"name": "svc", "namespace": "d"},
            "spec": {"selector": selector},
        }))
        .unwrap()
    }

    fn slice(managed_by: &str, rv: &str) -> Slice {
        serde_json::from_value(json!({
            "metadata": {"name": "svc-x", "namespace": "d", "uid": "su", "generation": rv.parse::<i64>().unwrap(),
                "labels": {LABEL_SERVICE_NAME: "svc", LABEL_MANAGED_BY: managed_by}},
            "addressType": "IPv4",
        }))
        .unwrap()
    }

    fn applied<T>(old: Option<T>, new: T) -> Event<T> {
        Event::Applied {
            old: old.map(Arc::new),
            new: Arc::new(new),
        }
    }

    #[test]
    fn the_apiserver_kubernetes_endpoints_is_never_mirrored() {
        let skip = ep(json!({"labels": {"endpointslice.kubernetes.io/skip-mirror": "true"}}));
        assert_eq!(
            disposition(Some(&skip), Some(&svc(None))),
            Disposition::Cleanup,
            "the apiserver seeds its own slice for default/kubernetes; a mirrored second one doubles the backend"
        );
        let not_true = ep(json!({"labels": {"endpointslice.kubernetes.io/skip-mirror": "false"}}));
        assert_eq!(
            disposition(Some(&not_true), Some(&svc(None))),
            Disposition::Mirror,
            "only the literal value true opts out"
        );
    }

    #[test]
    fn leader_election_locks_are_not_mirrored() {
        let lock = ep(json!({"annotations": {"control-plane.alpha.kubernetes.io/leader": "{}"}}));
        assert_eq!(
            disposition(Some(&lock), Some(&svc(None))),
            Disposition::Cleanup,
            "lock Endpoints are rewritten every few seconds and would flood slice writes"
        );
    }

    #[test]
    fn slices_are_cleaned_up_when_the_endpoints_or_service_goes_or_the_service_gains_a_selector() {
        let e = ep(json!({}));
        assert_eq!(disposition(None, Some(&svc(None))), Disposition::Cleanup);
        assert_eq!(disposition(Some(&e), None), Disposition::Cleanup);
        assert_eq!(
            disposition(Some(&e), Some(&svc(Some(json!({"app": "a"}))))),
            Disposition::Cleanup,
            "the endpoint controller owns selector Services; leaving the mirror makes duplicates"
        );
        assert_eq!(
            disposition(Some(&e), Some(&svc(Some(json!({}))))),
            Disposition::Cleanup,
            "an empty selector map is still a selector"
        );
        assert_eq!(disposition(Some(&e), Some(&svc(None))), Disposition::Mirror);
    }

    #[test]
    fn a_service_gaining_a_selector_wakes_its_endpoints_but_selector_services_alone_do_not() {
        let sel = || svc(Some(json!({"a": "b"})));
        assert_eq!(
            service_event_key(&applied(Some(svc(None)), sel())).as_deref(),
            Some("d/svc"),
            "slices mirrored before the selector appeared must be deleted"
        );
        assert_eq!(
            service_event_key(&applied(Some(sel()), svc(None))).as_deref(),
            Some("d/svc")
        );
        assert_eq!(
            service_event_key(&applied(None, svc(None))).as_deref(),
            Some("d/svc")
        );
        assert_eq!(
            service_event_key(&Event::Deleted(Arc::new(svc(None)))).as_deref(),
            Some("d/svc")
        );
        assert_eq!(service_event_key(&applied(None, sel())), None);
        assert_eq!(service_event_key(&applied(Some(sel()), sel())), None);
        assert_eq!(service_event_key(&Event::Deleted(Arc::new(sel()))), None);
    }

    #[test]
    fn an_endpoints_turning_skip_mirror_still_syncs_so_its_slices_go() {
        let plain = || ep(json!({}));
        let skipped = || ep(json!({"labels": {"endpointslice.kubernetes.io/skip-mirror": "true"}}));
        assert!(endpoints_event_wants_sync(&applied(None, plain())));
        assert!(endpoints_event_wants_sync(&applied(
            Some(plain()),
            skipped()
        )));
        assert!(endpoints_event_wants_sync(&applied(
            Some(skipped()),
            plain()
        )));
        assert!(endpoints_event_wants_sync(&Event::Deleted(Arc::new(
            plain()
        ))));
        assert!(
            !endpoints_event_wants_sync(&applied(Some(skipped()), skipped())),
            "kubernetes and leader locks must not cost a sync per update"
        );
        assert!(!endpoints_event_wants_sync(&Event::Deleted(Arc::new(
            skipped()
        ))));
    }

    #[test]
    fn slices_managed_by_the_endpointslice_controller_never_trigger_a_mirroring_sync() {
        let tracker = Mutex::new(Tracker::default());
        let theirs = slice("endpointslice-controller.k8s.io", "1");
        assert!(
            slice_event_keys(&tracker, &applied(None, theirs.clone())).is_empty(),
            "reacting to the other controller's slices would fight it over the same Service"
        );
        assert!(slice_event_keys(&tracker, &Event::Deleted(Arc::new(theirs))).is_empty());
        let ours = slice(CONTROLLER_NAME, "1");
        assert_eq!(
            slice_event_keys(&tracker, &applied(None, ours.clone())),
            ["d/svc"]
        );
        tracker.lock().unwrap().update(&ours);
        assert!(
            slice_event_keys(&tracker, &applied(None, ours)).is_empty(),
            "the cache echoing our own write is not a change"
        );
    }

    #[test]
    fn handing_a_slice_to_or_from_this_controller_resyncs_the_endpoints() {
        let tracker = Mutex::new(Tracker::default());
        let (ours, theirs) = (slice(CONTROLLER_NAME, "1"), slice("someone-else", "1"));
        tracker.lock().unwrap().update(&ours);
        assert_eq!(
            slice_event_keys(&tracker, &applied(Some(ours.clone()), theirs.clone())),
            ["d/svc"],
            "a slice taken over by another manager must be recreated"
        );
        assert_eq!(
            slice_event_keys(&tracker, &applied(Some(theirs), ours)),
            ["d/svc"]
        );
    }

    #[test]
    fn an_unexpected_slice_deletion_resyncs_but_our_own_does_not() {
        let tracker = Mutex::new(Tracker::default());
        let s = slice(CONTROLLER_NAME, "1");
        tracker.lock().unwrap().update(&s);
        assert_eq!(
            slice_event_keys(&tracker, &Event::Deleted(Arc::new(s.clone()))),
            ["d/svc"],
            "a slice deleted by a user must be restored"
        );
        tracker.lock().unwrap().expect_deletion(&s);
        assert!(slice_event_keys(&tracker, &Event::Deleted(Arc::new(s))).is_empty());
    }

    #[test]
    fn an_update_replaces_stale_annotations_and_keeps_finalizers() {
        let mut planned = slice(CONTROLLER_NAME, "1");
        planned.metadata.resource_version = Some("5".into());
        let live = json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": "svc-x", "namespace": "d", "resourceVersion": "9",
                "annotations": {"removed-from-endpoints": "1"},
                "finalizers": ["foreign.io/hold"]},
            "addressType": "IPv4", "endpoints": [{"addresses": ["10.9.9.9"]}],
        });
        let out: Value =
            serde_json::from_str(&update_body(&planned, &live.to_string()).unwrap()).unwrap();
        assert!(
            out["metadata"].get("annotations").is_none(),
            "an annotation removed from the Endpoints must disappear from the slice"
        );
        assert_eq!(out["metadata"]["finalizers"], json!(["foreign.io/hold"]));
        assert_eq!(out["metadata"]["resourceVersion"], "5");
        assert_eq!(out["metadata"]["labels"][LABEL_MANAGED_BY], CONTROLLER_NAME);
    }
}
