//! Runs one pod of each DaemonSet on every node that should have one: nodes qualify by
//! nodeName, nodeSelector, required node affinity and taints (daemon pods tolerate the node
//! condition taints by default). A pod is created pinned to its node by affinity and bound by
//! the scheduler. Template changes are recorded as ControllerRevisions and rolled out under
//! `maxUnavailable`/`maxSurge`, or left to the user with OnDelete.
//!
//! Matches upstream's `daemon` controller (release-1.37). The DaemonSet, ControllerRevision, Pod
//! and Node caches are the shared ones. Revision hashes are this port's own (see
//! `deployment::logic::pod_template_hash`), not Go's.

mod eligibility;
pub(crate) mod logic;
pub mod types;

use super::{
    deployment::logic::{classify_create, pod_template_hash, CreateOutcome},
    replicaset::{
        api_error, create_pod, delete_pod, get_json,
        logic::{claim_by, Claim},
        patch_outcome, settle_creates, settle_delete, slow_start_batch,
        types::Selector,
    },
    Ctx,
};
use crate::{
    expectations::Expectations,
    informer::{Config, Event, Informer},
    narrow::{Node, Pod},
    workqueue::{self, Queue},
};
use eligibility::{scheduling_inputs_changed, Constraints};
use hyper::{Method, StatusCode};
use logic::{Clock, FailedBackoff, NodePods, BURST_REPLICAS};
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use types::{ControllerRevision, DaemonSet, StrategyType, HASH_LABEL};

pub const NAME: &str = "daemonset-controller";
/// Upstream default of `--concurrent-daemonset-syncs`.
const WORKERS: usize = 2;
const SLOW_START_INITIAL_BATCH: usize = 1;
/// Upstream `StatusUpdateRetries`: re-GET and re-PUT on a conflicting status write.
const STATUS_UPDATE_RETRIES: usize = 1;
const FAILED_POD_BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const FAILED_POD_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
const NAMESPACE_TERMINATING: &str = "namespace is terminating";
const STRATEGIC_PATCH: &str = "application/strategic-merge-patch+json";
const MERGE_PATCH: &str = "application/merge-patch+json";

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        sets: ctx
            .informers
            .informer::<DaemonSet>(Config::new("/apis/apps/v1/daemonsets")),
        revisions: ctx
            .informers
            .informer::<ControllerRevision>(Config::new("/apis/apps/v1/controllerrevisions")),
        pods: ctx.informers.informer::<Pod>(Config::new("/api/v1/pods")),
        nodes: ctx.informers.informer::<Node>(Config::new("/api/v1/nodes")),
        queue: workqueue::queue(),
        node_queue: workqueue::queue(),
        expect: Expectations::default(),
        failed: Mutex::new(FailedBackoff::new(
            FAILED_POD_BACKOFF_INITIAL,
            FAILED_POD_BACKOFF_MAX,
        )),
    });
    c.subscribe();
    c.sets.wait_synced().await?;
    c.revisions.wait_synced().await?;
    c.pods.wait_synced().await?;
    c.nodes.wait_synced().await?;
    tracing::info!("{NAME} started");

    let (q, nq) = (c.queue.clone(), c.node_queue.clone());
    let (c1, c2) = (c.clone(), c.clone());
    let sets = workqueue::run(q, WORKERS, workqueue::RETRY, move |key| {
        let c = c1.clone();
        async move { c.sync(&key).await }
    });
    let nodes = workqueue::run(nq, WORKERS, workqueue::RETRY, move |node| {
        let c = c2.clone();
        async move { c.sync_node_update(&node) }
    });
    tokio::select! {
        _ = sets => {}
        _ = nodes => {}
    }
    Err("work queue closed".into())
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

fn clock() -> Clock {
    Clock {
        now_ns: now_ns(),
        now: Instant::now(),
    }
}

fn pod_key(ns: &str, name: &str) -> String {
    format!("{ns}/{name}")
}

fn ds_path(ds: &DaemonSet) -> String {
    format!(
        "/apis/apps/v1/namespaces/{}/daemonsets/{}",
        ds.namespace, ds.name
    )
}

fn revision_path(ns: &str, name: &str) -> String {
    format!("/apis/apps/v1/namespaces/{ns}/controllerrevisions/{name}")
}

fn template_value(ds: &DaemonSet) -> Result<Value, String> {
    serde_json::from_str(&ds.template).map_err(|e| format!("the pod template is unreadable: {e}"))
}

struct Controller {
    client: Arc<HyperApiClient>,
    sets: Arc<Informer<DaemonSet>>,
    revisions: Arc<Informer<ControllerRevision>>,
    pods: Arc<Informer<Pod>>,
    nodes: Arc<Informer<Node>>,
    queue: Queue,
    node_queue: Queue,
    expect: Expectations,
    failed: Mutex<FailedBackoff>,
}

/// What `claim` needs to know about an object it may adopt or release.
struct Claimable {
    matches: bool,
    controller_uid: Option<String>,
    deleting: bool,
    uid: String,
    path: String,
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.sets.subscribe(move |ev| match ev {
            Event::Applied { old, new } => {
                if old.as_ref().is_some_and(|o| o.uid != new.uid) {
                    // The informer reports a delete-and-recreate under one name as an update.
                    c.expect.delete(&new.key());
                }
                c.queue.add(new.key());
            }
            Event::Deleted(ds) => {
                c.expect.delete(&ds.key());
                c.queue.add(ds.key());
            }
        });
        let c = self.clone();
        self.revisions.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.add_revision(new),
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_revision(old, new),
            Event::Deleted(h) => c.delete_revision(h),
        });
        let c = self.clone();
        self.pods.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.add_pod(new),
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_pod(old, new),
            Event::Deleted(p) => c.delete_pod(p),
        });
        let c = self.clone();
        self.nodes.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.node_queue.add(new.metadata.name.clone()),
            Event::Applied {
                old: Some(old),
                new,
            } => {
                if scheduling_inputs_changed(old, new) {
                    c.node_queue.add(new.metadata.name.clone());
                }
            }
            Event::Deleted(_) => {}
        });
    }

    fn resolve(&self, ns: &str, kind: &str, name: &str, uid: &str) -> Option<Arc<DaemonSet>> {
        if kind != "DaemonSet" {
            return None;
        }
        self.sets.get(ns, name).filter(|d| d.uid == uid)
    }

    fn resolve_pod(&self, pod: &Pod) -> Option<Arc<DaemonSet>> {
        let r = pod.metadata.controller.as_ref()?;
        self.resolve(
            pod.metadata.namespace.as_deref().unwrap_or(""),
            r.kind(),
            r.name(),
            r.uid(),
        )
    }

    /// DaemonSets in `ns` whose selector picks `labels`, to offer an orphan for adoption.
    fn wake_selecting(&self, ns: &str, labels: &crate::narrow::PackedLabels) {
        self.sets.with(|s| {
            for d in s.in_namespace(ns) {
                if d.selector
                    .as_ref()
                    .is_some_and(|sel| !sel.is_empty() && sel.matches(labels))
                {
                    self.queue.add(d.key());
                }
            }
        });
    }

    // ---- ControllerRevision events: only an orphan or an ownership change needs a sync --------

    fn add_revision(&self, h: &ControllerRevision) {
        if h.deleting {
            return self.delete_revision(h);
        }
        if h.controller.is_none() {
            self.wake_selecting(&h.namespace, &h.labels);
        }
    }

    fn update_revision(&self, old: &ControllerRevision, cur: &ControllerRevision) {
        let ref_changed = old.controller != cur.controller;
        if ref_changed {
            if let Some(o) = old.controller.as_ref() {
                if let Some(d) = self.resolve(&old.namespace, &o.kind, &o.name, &o.uid) {
                    self.queue.add(d.key());
                }
            }
        }
        if let Some(o) = cur.controller.as_ref() {
            if let Some(d) = self.resolve(&cur.namespace, &o.kind, &o.name, &o.uid) {
                self.queue.add(d.key());
            }
            return;
        }
        if old.labels != cur.labels || ref_changed {
            self.wake_selecting(&cur.namespace, &cur.labels);
        }
    }

    fn delete_revision(&self, h: &ControllerRevision) {
        if let Some(o) = h.controller.as_ref() {
            if let Some(d) = self.resolve(&h.namespace, &o.kind, &o.name, &o.uid) {
                self.queue.add(d.key());
            }
        }
    }

    // ---- Pod events ---------------------------------------------------------------------------

    fn add_pod(&self, pod: &Pod) {
        if pod.metadata.deletion_timestamp.is_some() {
            // Restarting into a pod already being deleted must not count as a creation.
            return self.delete_pod(pod);
        }
        if pod.metadata.controller.is_some() {
            if let Some(d) = self.resolve_pod(pod) {
                self.expect.creation_observed(&d.key());
                self.queue.add(d.key());
            }
        } else {
            self.wake_selecting(
                pod.metadata.namespace.as_deref().unwrap_or(""),
                &pod.metadata.labels,
            );
        }
    }

    fn update_pod(&self, old: &Pod, cur: &Pod) {
        let ns = cur.metadata.namespace.as_deref().unwrap_or("");
        if cur.metadata.deletion_timestamp.is_some() {
            // A graceful delete is first an update that sets the timestamp; replace the pod now.
            return self.delete_pod(cur);
        }
        let ref_changed = old.metadata.controller != cur.metadata.controller;
        if ref_changed && old.metadata.controller.is_some() {
            if let Some(d) = self.resolve_pod(old) {
                self.queue.add(d.key());
            }
        }
        if cur.metadata.controller.is_some() {
            if let Some(d) = self.resolve_pod(cur) {
                self.queue.add(d.key());
                let ready = crate::controllers::replicaset::logic::is_ready;
                if !ready(old) && ready(cur) && d.min_ready_seconds > 0 {
                    // A second more than minReadySeconds avoids a sub-second skew.
                    self.queue
                        .add_after(d.key(), Duration::from_secs(d.min_ready_seconds as u64 + 1));
                }
            }
        } else if old.metadata.labels != cur.metadata.labels || ref_changed {
            self.wake_selecting(ns, &cur.metadata.labels);
        }
    }

    fn delete_pod(&self, pod: &Pod) {
        if pod.metadata.controller.is_none() {
            return;
        }
        if let Some(d) = self.resolve_pod(pod) {
            self.expect
                .deletion_observed(&d.key(), &pod_key(&d.namespace, &pod.metadata.name));
            self.queue.add(d.key());
        }
    }

    /// A node whose labels or taints changed: wake the DaemonSets that now need to act on it.
    fn sync_node_update(&self, name: &str) -> Result<(), String> {
        let Some(node) = self.nodes.get("", name) else {
            return Ok(());
        };
        let mut on_node: HashMap<String, usize> = HashMap::new();
        self.pods.with(|s| {
            for p in s.iter() {
                let on = logic::target_node(p) == Some(name);
                if let (true, Some(c)) = (on, p.metadata.controller.as_ref()) {
                    if c.kind() == "DaemonSet" {
                        let ns = p.metadata.namespace.as_deref().unwrap_or("");
                        *on_node.entry(pod_key(ns, c.name())).or_default() += 1;
                    }
                }
            }
        });
        let sets: Vec<Arc<DaemonSet>> = self.sets.with(|s| s.iter_arc().cloned().collect());
        for ds in sets {
            let c = Constraints::from_template(&template_value(&ds).unwrap_or(Value::Null));
            let pods = on_node.get(&ds.key()).copied().unwrap_or(0);
            if logic::node_update_wakes(
                c.node_should_run(&node),
                pods,
                ds.status.number_misscheduled,
            ) {
                self.queue.add(ds.key());
            }
        }
        Ok(())
    }

    // ---- sync ---------------------------------------------------------------------------------

    async fn sync(&self, key: &str) -> Result<(), String> {
        match self.sync_key(key).await {
            Err(e) if e == NAMESPACE_TERMINATING => Ok(()),
            r => r,
        }
    }

    async fn sync_key(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(cached) = self.sets.get(ns, name) else {
            self.expect.delete(key);
            return Ok(());
        };
        let ds: &DaemonSet = &cached;
        let nodes: Vec<Arc<Node>> = self.nodes.with(|s| s.iter_arc().cloned().collect());
        if ds.selector.as_ref().is_some_and(Selector::is_empty) {
            tracing::warn!(
                "DaemonSet {key} is selecting all pods: a non-empty selector is required"
            );
            return Ok(());
        }
        // Whether its revisions and pods still exist is unknowable for a DaemonSet being
        // deleted, so its status is not recomputed.
        if ds.deleting {
            return Ok(());
        }
        let selector = ds
            .selector
            .as_ref()
            .ok_or_else(|| format!("DaemonSet {key} has no valid pod selector"))?;
        let template = template_value(ds)?;
        let constraints = Constraints::from_template(&template);

        let (hash, old) = self
            .construct_history(ds, selector, &template)
            .await
            .map_err(|e| format!("failed to construct revisions of DaemonSet: {e}"))?;

        if !self.expect.satisfied(key) {
            // Only report: this controller has not processed what it already wrote.
            return self
                .update_status(ds, selector, &nodes, &constraints, &hash, false)
                .await;
        }
        let result = async {
            self.manage(ds, selector, &nodes, &template, &constraints, &hash)
                .await?;
            if self.expect.satisfied(key)
                && matches!(ds.strategy.type_, StrategyType::RollingUpdate)
            {
                self.rolling_update(ds, selector, &nodes, &template, &constraints, &hash)
                    .await?;
            }
            self.cleanup_history(ds, selector, &old)
                .await
                .map_err(|e| format!("failed to clean up revisions of DaemonSet: {e}"))
        }
        .await;
        let status = self
            .update_status(ds, selector, &nodes, &constraints, &hash, true)
            .await;
        match (result, status) {
            (Err(e), Err(s)) => {
                tracing::error!("DaemonSet {key}: failed to update status: {s}");
                Err(e)
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
            _ => Ok(()),
        }
    }

    async fn manage(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        nodes: &[Arc<Node>],
        template: &Value,
        c: &Constraints,
        hash: &str,
    ) -> Result<(), String> {
        let node_pods = self.nodes_to_pods(ds, selector, false).await.map_err(|e| {
            format!(
                "couldn't get node to daemon pod mapping for daemon set {:?}: {e}",
                ds.name
            )
        })?;
        let plan = logic::manage(
            ds,
            hash,
            nodes,
            c,
            &node_pods,
            clock(),
            &mut self.failed.lock().unwrap(),
        );
        if let Some(after) = plan.requeue {
            self.queue.add_after(ds.key(), after);
        }
        self.sync_nodes(ds, template, c, hash, plan.delete, plan.create)
            .await
    }

    async fn rolling_update(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        nodes: &[Arc<Node>],
        template: &Value,
        c: &Constraints,
        hash: &str,
    ) -> Result<(), String> {
        let mut node_pods = self.nodes_to_pods(ds, selector, false).await.map_err(|e| {
            format!(
                "couldn't get node to daemon pod mapping for daemon set {:?}: {e}",
                ds.name
            )
        })?;
        let lim = logic::limits(ds, nodes, c, &mut node_pods)
            .map_err(|e| format!("couldn't get unavailable numbers: {e}"))?;
        let runs: HashMap<&str, bool> = nodes
            .iter()
            .map(|n| (n.metadata.name.as_str(), c.node_should_run(n).0))
            .collect();
        let plan = logic::rolling_update(ds, hash, &node_pods, &lim, now_ns(), |n| {
            runs.get(n).copied()
        })?;
        self.sync_nodes(ds, template, c, hash, plan.delete, plan.create)
            .await
    }

    /// Deletes `delete` (pod names) and creates a pod on each of `create` (node names), at most
    /// a burst of each, recording what is expected to show up on the watch before writing.
    async fn sync_nodes(
        &self,
        ds: &DaemonSet,
        template: &Value,
        c: &Constraints,
        hash: &str,
        mut delete: Vec<String>,
        mut create: Vec<String>,
    ) -> Result<(), String> {
        let key = ds.key();
        create.truncate(BURST_REPLICAS);
        delete.truncate(BURST_REPLICAS);
        let bodies: Vec<String> = create
            .iter()
            .map(|n| logic::pod_body(ds, template, c, hash, n).map(|v| v.to_string()))
            .collect::<Result<_, _>>()?;
        self.expect.expect(
            &key,
            create.len(),
            delete.iter().map(|n| pod_key(&ds.namespace, n)),
        );
        let mut errors = Vec::new();

        tracing::debug!("{key}: creating pods on {create:?}");
        let (client, path) = (
            self.client.clone(),
            format!("/api/v1/namespaces/{}/pods", ds.namespace),
        );
        let (bodies, next) = (Arc::new(bodies), Arc::new(AtomicUsize::new(0)));
        let (created, err) = slow_start_batch(create.len(), SLOW_START_INITIAL_BATCH, || {
            let (client, path, bodies, next) =
                (client.clone(), path.clone(), bodies.clone(), next.clone());
            async move {
                let body = bodies[next.fetch_add(1, SeqCst)].clone();
                create_pod(&client, &path, body).await
            }
        })
        .await;
        settle_creates(&self.expect, &key, create.len(), created);
        errors.extend(err);

        tracing::debug!("{key}: deleting pods {delete:?}");
        let mut set = tokio::task::JoinSet::new();
        for name in delete {
            let (client, ns) = (self.client.clone(), ds.namespace.clone());
            set.spawn(async move {
                let r = delete_pod(&client, &ns, &name).await;
                (pod_key(&ns, &name), r)
            });
        }
        while let Some(done) = set.join_next().await {
            let (pod, r) = done.map_err(|e| format!("delete task: {e}"))?;
            errors.extend(settle_delete(&self.expect, &key, &pod, r));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    // ---- ownership ----------------------------------------------------------------------------

    /// Adopts matching orphans and releases owned objects that stopped matching; returns the
    /// ones the DaemonSet controls and selects. An adoption first re-reads the DaemonSet live,
    /// so one that is being deleted never takes in objects the garbage collector is about to
    /// orphan, and a failed adoption is an error, never a silently unowned object.
    async fn claim<T>(
        &self,
        ds: &DaemonSet,
        items: Vec<Arc<T>>,
        view: impl Fn(&T) -> Claimable,
    ) -> Result<Vec<Arc<T>>, String> {
        let mut claimed = Vec::new();
        let mut errors = Vec::new();
        let mut can_adopt: Option<Result<(), String>> = None;
        for item in items {
            let v = view(&item);
            match claim_by(
                (&ds.uid, ds.deleting),
                v.matches,
                v.controller_uid.as_deref(),
                v.deleting,
            ) {
                Claim::Keep => claimed.push(item),
                Claim::Ignore => {}
                Claim::Adopt => {
                    if can_adopt.is_none() {
                        can_adopt = Some(self.recheck_daemon_set(ds).await);
                    }
                    if let Some(Err(e)) = &can_adopt {
                        errors.push(format!("can't adopt {}: {e}", v.path));
                        continue;
                    }
                    let patch = json!({"metadata": {
                        "ownerReferences": [{
                            "apiVersion": "apps/v1", "kind": "DaemonSet", "name": ds.name,
                            "uid": ds.uid, "controller": true, "blockOwnerDeletion": true,
                        }],
                        "uid": v.uid,
                    }});
                    match self.claim_patch(&v.path, &patch, false).await {
                        Ok(()) => claimed.push(item),
                        Err(e) => errors.push(e),
                    }
                }
                Claim::Release => {
                    let patch = json!({"metadata": {
                        "ownerReferences": [{"$patch": "delete", "uid": ds.uid}],
                        "uid": v.uid,
                    }});
                    if let Err(e) = self.claim_patch(&v.path, &patch, true).await {
                        errors.push(e);
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(claimed)
        } else {
            Err(errors.join("; "))
        }
    }

    async fn recheck_daemon_set(&self, ds: &DaemonSet) -> Result<(), String> {
        let fresh = get_json(&self.client, &ds_path(ds))
            .await?
            .ok_or_else(|| format!("original DaemonSet {} is gone", ds.key()))?;
        let uid = fresh["metadata"]["uid"].as_str().unwrap_or("");
        if uid != ds.uid {
            return Err(format!(
                "original DaemonSet {} is gone: got uid {uid}, wanted {}",
                ds.key(),
                ds.uid
            ));
        }
        match fresh["metadata"]["deletionTimestamp"].as_str() {
            Some(t) => Err(format!("{} has just been deleted at {t}", ds.key())),
            None => Ok(()),
        }
    }

    /// A release tolerates an object that is gone or was replaced (404, 422).
    async fn claim_patch(&self, path: &str, patch: &Value, release: bool) -> Result<(), String> {
        let (st, body) = self
            .client
            .request_with_content_type(
                Method::PATCH,
                path,
                Some(patch.to_string()),
                STRATEGIC_PATCH,
            )
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        patch_outcome(path, st, &body, release)
    }

    async fn claim_pods(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
    ) -> Result<Vec<Arc<Pod>>, String> {
        let candidates: Vec<Arc<Pod>> = self.pods.with(|s| {
            s.in_namespace_arc(&ds.namespace)
                .filter(|p| match &p.metadata.controller {
                    None => true,
                    Some(c) => c.kind() == "DaemonSet" && c.uid() == ds.uid,
                })
                .cloned()
                .collect()
        });
        let ns = ds.namespace.clone();
        self.claim(ds, candidates, |p| Claimable {
            matches: selector.matches(&p.metadata.labels),
            controller_uid: p.metadata.controller.as_ref().map(|c| c.uid().to_owned()),
            deleting: p.metadata.deletion_timestamp.is_some(),
            uid: p.metadata.uid.as_deref().unwrap_or("").to_owned(),
            path: format!("/api/v1/namespaces/{ns}/pods/{}", p.metadata.name),
        })
        .await
    }

    async fn nodes_to_pods(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        include_deleted_terminal: bool,
    ) -> Result<NodePods, String> {
        let claimed = self.claim_pods(ds, selector).await?;
        Ok(logic::group_by_node(&claimed, include_deleted_terminal))
    }

    // ---- history ------------------------------------------------------------------------------

    /// Upstream `constructHistory`: the ControllerRevisions the DaemonSet controls, labelled by
    /// hash and split into the one for its current template (created if missing, deduplicated,
    /// renumbered above every old one) and the old ones. Returns the current hash and the old
    /// revisions.
    async fn construct_history(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        template: &Value,
    ) -> Result<(String, Vec<Arc<ControllerRevision>>), String> {
        let candidates: Vec<Arc<ControllerRevision>> = self.revisions.with(|s| {
            s.in_namespace_arc(&ds.namespace)
                .filter(|h| h.controller.as_ref().is_none_or(|c| c.uid == ds.uid))
                .cloned()
                .collect()
        });
        let ns = ds.namespace.clone();
        let claimed = self
            .claim(ds, candidates, |h| Claimable {
                matches: selector.matches(&h.labels),
                controller_uid: h.controller.as_ref().map(|c| c.uid.clone()),
                deleting: h.deleting,
                uid: h.uid.clone(),
                path: revision_path(&ns, &h.name),
            })
            .await?;

        let mut labelled = Vec::with_capacity(claimed.len());
        for h in claimed {
            if h.hash.is_some() {
                labelled.push(h);
                continue;
            }
            // The name is the hash, so no hash has to be recomputed (or collide).
            let patch = json!({"metadata": {"labels": {HASH_LABEL: h.name}}});
            self.patch_merge(&revision_path(&ns, &h.name), &patch)
                .await?;
            let mut copy = (*h).clone();
            copy.hash = Some(h.name.as_str().into());
            labelled.push(Arc::new(copy));
        }

        let canonical = logic::canonical_template(template);
        let (cur, old) = logic::partition(labelled, &canonical);
        let revision = logic::max_revision(&old) + 1;
        let hash = match logic::keep_current(&cur) {
            None => self.snapshot(ds, template, &canonical, revision).await?,
            Some(_) => {
                let keep = self.dedup_current(ds, selector, &cur).await?;
                if keep.revision < revision {
                    self.patch_merge(
                        &revision_path(&ns, &keep.name),
                        &json!({"revision": revision}),
                    )
                    .await?;
                }
                keep.hash.as_deref().unwrap_or(&keep.name).to_owned()
            }
        };
        Ok((hash, old))
    }

    async fn patch_merge(&self, path: &str, patch: &Value) -> Result<(), String> {
        let (st, body) = self
            .client
            .request_with_content_type(Method::PATCH, path, Some(patch.to_string()), MERGE_PATCH)
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        if st.is_success() {
            Ok(())
        } else {
            Err(api_error(&format!("PATCH {path}"), st, &body))
        }
    }

    /// Keeps the current revision with the highest number: relabels pods that carry another
    /// duplicate's hash, then deletes the duplicates.
    async fn dedup_current(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        cur: &[Arc<ControllerRevision>],
    ) -> Result<Arc<ControllerRevision>, String> {
        let keep = logic::keep_current(cur)
            .expect("a current revision")
            .clone();
        if cur.len() == 1 {
            return Ok(keep);
        }
        let keep_hash = keep.hash.as_deref().unwrap_or(&keep.name).to_owned();
        for p in self.claim_pods(ds, selector).await? {
            if p.metadata.labels.get(HASH_LABEL) != Some(keep_hash.as_str()) {
                let path = format!(
                    "/api/v1/namespaces/{}/pods/{}",
                    ds.namespace, p.metadata.name
                );
                self.patch_merge(
                    &path,
                    &json!({"metadata": {"labels": {HASH_LABEL: keep_hash}}}),
                )
                .await?;
            }
        }
        for h in cur.iter().filter(|h| h.name != keep.name) {
            self.delete_revision_object(&ds.namespace, &h.name).await?;
        }
        Ok(keep)
    }

    async fn delete_revision_object(&self, ns: &str, name: &str) -> Result<(), String> {
        let path = revision_path(ns, name);
        let (st, body) = self
            .client
            .request(Method::DELETE, &path, None)
            .await
            .map_err(|e| format!("DELETE {path}: {e:#}"))?;
        if st.is_success() || st == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(api_error(&format!("DELETE {path}"), st, &body))
        }
    }

    /// Creates the revision for the current template. A name taken by a revision of a different
    /// template is a hash collision: `collisionCount` is bumped so the next sync hashes anew.
    async fn snapshot(
        &self,
        ds: &DaemonSet,
        template: &Value,
        canonical: &str,
        revision: i64,
    ) -> Result<String, String> {
        let hash = pod_template_hash(template, ds.status.collision_count);
        let body = logic::revision_body(ds, template, &hash, revision)?;
        let name = logic::revision_name(&ds.name, &hash);
        let path = format!(
            "/apis/apps/v1/namespaces/{}/controllerrevisions",
            ds.namespace
        );
        let (st, resp) = self
            .client
            .request(Method::POST, &path, Some(body.to_string()))
            .await
            .map_err(|e| format!("POST {path}: {e:#}"))?;
        match classify_create(st.as_u16(), &resp) {
            CreateOutcome::Created => Ok(hash),
            CreateOutcome::NamespaceTerminating => Err(NAMESPACE_TERMINATING.into()),
            CreateOutcome::Failed => Err(api_error(&format!("POST {path}"), st, &resp)),
            CreateOutcome::AlreadyExists => {
                let err = api_error(&format!("POST {path}"), st, &resp);
                let existing = get_json(&self.client, &revision_path(&ds.namespace, &name))
                    .await?
                    .and_then(|v| serde_json::from_value::<ControllerRevision>(v).ok());
                if let Some(e) = existing {
                    if e.template.as_deref() == Some(canonical) {
                        return Ok(e.hash.as_deref().unwrap_or(&hash).to_owned());
                    }
                }
                self.bump_collision_count(ds).await?;
                Err(err)
            }
        }
    }

    async fn bump_collision_count(&self, ds: &DaemonSet) -> Result<(), String> {
        let path = ds_path(ds);
        let mut live = get_json(&self.client, &path)
            .await?
            .ok_or_else(|| format!("DaemonSet {} is gone", ds.key()))?;
        let live_count = live["status"]["collisionCount"].as_i64().map(|c| c as i32);
        if live_count != ds.status.collision_count {
            return Err(format!(
                "found a stale collision count ({}, expected {}) of DaemonSet {:?} while processing; will retry until it is updated",
                ds.status.collision_count.unwrap_or(0),
                live_count.unwrap_or(0),
                ds.name
            ));
        }
        let next = live_count.unwrap_or(0) + 1;
        live["status"]["collisionCount"] = json!(next);
        let url = format!("{path}/status");
        let (st, body) = self
            .client
            .request(Method::PUT, &url, Some(live.to_string()))
            .await
            .map_err(|e| format!("PUT {url}: {e:#}"))?;
        if !st.is_success() {
            return Err(api_error(&format!("PUT {url}"), st, &body));
        }
        tracing::info!(
            "found a hash collision for DaemonSet {}, collisionCount is now {next}",
            ds.key()
        );
        Ok(())
    }

    /// Deletes the oldest old revisions beyond `revisionHistoryLimit` that no pod still uses.
    async fn cleanup_history(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        old: &[Arc<ControllerRevision>],
    ) -> Result<(), String> {
        let node_pods = self.nodes_to_pods(ds, selector, true).await.map_err(|e| {
            format!(
                "couldn't get node to daemon pod mapping for daemon set {:?}: {e}",
                ds.name
            )
        })?;
        let victims = logic::cleanup_victims(
            old,
            &logic::live_hashes(&node_pods),
            ds.revision_history_limit,
        );
        for name in victims {
            self.delete_revision_object(&ds.namespace, &name).await?;
        }
        Ok(())
    }

    // ---- status -------------------------------------------------------------------------------

    async fn update_status(
        &self,
        ds: &DaemonSet,
        selector: &Selector,
        nodes: &[Arc<Node>],
        c: &Constraints,
        hash: &str,
        observe_generation: bool,
    ) -> Result<(), String> {
        let node_pods = self.nodes_to_pods(ds, selector, false).await.map_err(|e| {
            format!(
                "couldn't get node to daemon pod mapping for daemon set {:?}: {e}",
                ds.name
            )
        })?;
        let mut status = logic::status_counts(ds, hash, nodes, c, &node_pods, now_ns());
        if observe_generation {
            status.observed_generation = ds.generation;
        }
        if logic::status_needs_write(ds, &status, observe_generation) {
            self.put_status(ds, &status)
                .await
                .map_err(|e| format!("error storing status for daemon set {}: {e}", ds.key()))?;
        }
        // Last line of defence against clock skew between the kubelet and this process.
        if ds.min_ready_seconds > 0 && status.number_ready != status.number_available {
            self.queue
                .add_after(ds.key(), Duration::from_secs(ds.min_ready_seconds as u64));
        }
        Ok(())
    }

    /// Writes the counts onto the live object: a GET first, because the cache holds only the
    /// fields the controller reads; a conflict is retried once on a fresh read.
    async fn put_status(&self, ds: &DaemonSet, status: &types::Status) -> Result<(), String> {
        let path = ds_path(ds);
        let url = format!("{path}/status");
        let (client, url_ref) = (&self.client, &url);
        put_status(
            ds,
            status,
            || get_json(client, &path),
            |live| async move {
                client
                    .request(Method::PUT, url_ref, Some(live.to_string()))
                    .await
                    .map_err(|e| format!("PUT {url_ref}: {e:#}"))
            },
        )
        .await
    }
}

/// GETs the live object and PUTs the counts onto it, repeating the pair once on a conflict. A
/// live object that is gone or was replaced needs no status.
async fn put_status<G, GF, P, PF>(
    ds: &DaemonSet,
    status: &types::Status,
    get: G,
    put: P,
) -> Result<(), String>
where
    G: Fn() -> GF,
    GF: Future<Output = Result<Option<Value>, String>>,
    P: Fn(Value) -> PF,
    PF: Future<Output = Result<(StatusCode, String), String>>,
{
    let mut attempt = 0;
    loop {
        let Some(mut live) = get().await? else {
            return Ok(());
        };
        if live["metadata"]["uid"].as_str().unwrap_or("") != ds.uid {
            return Ok(());
        }
        if !live["status"].is_object() {
            live["status"] = json!({});
        }
        for (k, v) in logic::status_json(status).as_object().into_iter().flatten() {
            live["status"][k] = v.clone();
        }
        let (st, body) = put(live).await?;
        if st.is_success() || st == StatusCode::NOT_FOUND {
            return Ok(());
        }
        attempt += 1;
        if st != StatusCode::CONFLICT || attempt > STATUS_UPDATE_RETRIES {
            return Err(api_error("PUT status", st, &body));
        }
    }
}

#[cfg(test)]
mod tests;
