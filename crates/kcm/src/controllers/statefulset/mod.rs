//! Runs each StatefulSet's pods by ordinal: `<name>-0` to `<name>-<replicas-1>` (from
//! `ordinals.start`), created one at a time and only after the previous is running, ready and
//! available (OrderedReady) or all at once (Parallel), scaled down from the highest ordinal, and
//! replaced revision by revision under `partition` and `maxUnavailable` (RollingUpdate) or when
//! deleted (OnDelete). Each pod gets a PVC per `volumeClaimTemplates`; the claims are owned by
//! the set or the pod as `persistentVolumeClaimRetentionPolicy` says. Template changes are
//! recorded as ControllerRevisions.
//!
//! Matches upstream's `statefulset` controller (release-1.37) with `MaxUnavailableStatefulSet`
//! on. The StatefulSet, ControllerRevision, Pod and PersistentVolumeClaim
//! caches are the shared ones. Revision hashes are this port's own (see
//! `deployment::logic::pod_template_hash`), not Go's.

pub(crate) mod logic;
pub mod types;

use super::{
    daemonset::types::ControllerRevision,
    deployment::logic::pod_template_hash,
    replicaset::{
        logic::{claim_by, next_availability_check, Claim, NANOS},
    },
    Ctx,
};
use crate::{
    selector::Selector,
    api::{
        self, api_error, classify_create, create_pod, delete_pod, get_json, patch_outcome,
        slow_start_batch, CreateOutcome, MERGE_PATCH, STRATEGIC_PATCH,
    },
    informer::{Config, Event, Informer},
    narrow::{OwnerRef, PackedLabels, Pod, Pvc},
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use logic::{Condemned, NewStatus, PodRef, PodView, RevisionAction};
use crate::client::ApiClient;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};
use types::{Retention, StatefulSet, StrategyType, REVISION_LABEL};

use crate::time::now_ns;
pub const NAME: &str = "statefulset-controller";
/// Upstream default of `--concurrent-statefulset-syncs`.
const WORKERS: usize = 5;
const NAMESPACE_TERMINATING: &str = "namespace is terminating";

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        sets: ctx
            .informers
            .informer::<StatefulSet>(Config::new("/apis/apps/v1/statefulsets")),
        revisions: ctx
            .informers
            .informer::<ControllerRevision>(Config::new("/apis/apps/v1/controllerrevisions")),
        pods: ctx.informers.informer::<Pod>(Config::new("/api/v1/pods")),
        claims: ctx
            .informers
            .informer::<Pvc>(Config::new("/api/v1/persistentvolumeclaims")),
        queue: workqueue::queue(),
    });
    c.subscribe();
    c.sets.wait_synced().await?;
    c.revisions.wait_synced().await?;
    c.pods.wait_synced().await?;
    c.claims.wait_synced().await?;
    let c1 = c.clone();
    workqueue::serve(NAME, c.queue.clone(), WORKERS, workqueue::RETRY, move |key| {
        let c = c1.clone();
        async move { c.sync(&key).await }
    })
    .await
}

fn set_path(set: &StatefulSet) -> String {
    format!(
        "/apis/apps/v1/namespaces/{}/statefulsets/{}",
        set.namespace, set.name
    )
}

fn revision_path(ns: &str, name: &str) -> String {
    format!("/apis/apps/v1/namespaces/{ns}/controllerrevisions/{name}")
}

fn claim_path(ns: &str, name: &str) -> String {
    format!("/api/v1/namespaces/{ns}/persistentvolumeclaims/{name}")
}

fn template_value(set: &StatefulSet) -> Result<Value, String> {
    let t: Value = serde_json::from_str(&set.template)
        .map_err(|e| format!("the pod template is unreadable: {e}"))?;
    if t.is_object() {
        Ok(t)
    } else {
        Err("the pod template is missing".into())
    }
}

struct Controller {
    client: Arc<ApiClient>,
    sets: Arc<Informer<StatefulSet>>,
    revisions: Arc<Informer<ControllerRevision>>,
    pods: Arc<Informer<Pod>>,
    claims: Arc<Informer<Pvc>>,
    queue: Queue,
}

/// What `claim` needs to know about an object it may adopt or release.
struct Claimable {
    matches: bool,
    controller_uid: Option<String>,
    deleting: bool,
    uid: String,
    path: String,
}

/// The revisions one sync works against.
struct Revs {
    current: String,
    update: String,
    collision: i32,
}

/// One ordinal of a set, or a condemned pod: the pod if it exists, and what is known of it.
struct Slot {
    ordinal: i32,
    name: String,
    pod: Option<Arc<Pod>>,
    view: PodView,
}

/// Everything one sync's workers share.
struct Run {
    set: Arc<StatefulSet>,
    template: Value,
    revs: Revs,
    monotonic: bool,
    first_unavailable: Option<i32>,
    /// Missing ordinals this sync left without a slot.
    absent: usize,
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.sets
            .subscribe(move |ev| c.queue.add(ev.object().key()));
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
        self.claims.subscribe(move |ev| {
            if let Event::Applied { new, .. } = ev {
                c.wake_claim_owner(new);
            }
        });
    }

    /// A claim seen after the sync that created it was cached too late to get its owner
    /// references, and a set deleted before they are set would leak it.
    fn wake_claim_owner(&self, claim: &Pvc) {
        self.sets.with(|s| {
            for d in s.in_namespace(claim.metadata.namespace.as_deref().unwrap_or("")) {
                if logic::is_claim_of(&claim.metadata.name, &d.name) {
                    self.queue.add(d.key());
                }
            }
        });
    }

    fn resolve_pod(&self, pod: &Pod) -> Option<Arc<StatefulSet>> {
        let r = pod.metadata.controller.as_ref()?;
        if r.kind() != "StatefulSet" {
            return None;
        }
        self.sets
            .get(pod.metadata.namespace.as_deref().unwrap_or(""), r.name())
            .filter(|s| s.uid == r.uid())
    }

    /// StatefulSets in `ns` whose selector picks `labels`, to offer an orphan for adoption.
    fn wake_selecting(&self, ns: &str, labels: &PackedLabels) {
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

    fn add_pod(&self, pod: &Pod) {
        if pod.metadata.deletion_timestamp.is_some() {
            return self.delete_pod(pod);
        }
        if pod.metadata.controller.is_some() {
            if let Some(s) = self.resolve_pod(pod) {
                self.queue.add(s.key());
            }
        } else {
            self.wake_selecting(
                pod.metadata.namespace.as_deref().unwrap_or(""),
                &pod.metadata.labels,
            );
        }
    }

    fn update_pod(&self, old: &Pod, cur: &Pod) {
        let ref_changed = old.metadata.controller != cur.metadata.controller;
        if ref_changed && old.metadata.controller.is_some() {
            if let Some(s) = self.resolve_pod(old) {
                self.queue.add(s.key());
            }
        }
        if cur.metadata.controller.is_some() {
            if let Some(s) = self.resolve_pod(cur) {
                self.queue.add(s.key());
                let ready = crate::controllers::replicaset::logic::is_ready;
                if !ready(old) && ready(cur) && s.min_ready_seconds > 0 {
                    // A second more than minReadySeconds avoids a sub-second skew.
                    self.queue
                        .add_after(s.key(), Duration::from_secs(s.min_ready_seconds as u64 + 1));
                }
            }
        } else if old.metadata.labels != cur.metadata.labels || ref_changed {
            self.wake_selecting(
                cur.metadata.namespace.as_deref().unwrap_or(""),
                &cur.metadata.labels,
            );
        }
    }

    fn delete_pod(&self, pod: &Pod) {
        if pod.metadata.controller.is_none() {
            return;
        }
        if let Some(s) = self.resolve_pod(pod) {
            self.queue.add(s.key());
        }
    }

    // ---- sync ---------------------------------------------------------------------------------

    async fn sync(self: &Arc<Self>, key: &str) -> Result<(), String> {
        match self.sync_key(key).await {
            Err(e) if e == NAMESPACE_TERMINATING => Ok(()),
            r => r,
        }
    }

    async fn sync_key(self: &Arc<Self>, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(set) = self.sets.get(ns, name) else {
            return Ok(());
        };
        let Some(selector) = set.selector.as_ref() else {
            // Not retryable: the selector stays as invalid as it is.
            tracing::error!("StatefulSet {key} has no valid pod selector");
            return Ok(());
        };
        self.adopt_orphan_revisions(&set, selector).await?;
        let pods = self.claim_pods(&set, selector).await?;
        self.sync_set(&set, selector, &pods).await
    }

    async fn sync_set(
        self: &Arc<Self>,
        set: &Arc<StatefulSet>,
        selector: &Selector,
        pods: &[Arc<Pod>],
    ) -> Result<(), String> {
        let now = now_ns();
        let template = template_value(set)?;
        let revisions = self.list_revisions(set, selector);
        let revs = self.get_revisions(set, &template, &revisions).await?;
        let (mut status, mut errors) = self
            .update_stateful_set(set, template, pods, revs, now)
            .await;
        if let Some(s) = status.as_mut() {
            s.complete(set.replicas);
            if s.differs_from(set) {
                if let Err(e) = self.put_status(set, s).await {
                    errors.push(format!(
                        "error storing status for StatefulSet {}: {e}",
                        set.key()
                    ));
                }
            }
        }
        let live: HashSet<&str> = pods
            .iter()
            .filter_map(|p| p.metadata.labels.get(REVISION_LABEL))
            .chain(status.iter().map(|s| s.current_revision.as_str()))
            .chain(status.iter().map(|s| s.update_revision.as_str()))
            .collect();
        if let Err(e) = self.truncate_history(set, &revisions, &live).await {
            errors.push(e);
        }
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        if let Some(s) = status {
            if set.min_ready_seconds > 0 && s.counts.ready != s.counts.available {
                // Last line of defence against queue preemption and clock skew.
                let fallback = i64::from(set.min_ready_seconds) * NANOS;
                let next = next_availability_check(pods, set.min_ready_seconds, now, now_ns())
                    .unwrap_or(fallback);
                self.queue
                    .add_after(set.key(), Duration::from_nanos(next.max(0) as u64));
            }
        }
        Ok(())
    }
    // ---- the update loop ----------------------------------------------------------------------

    /// Upstream `updateStatefulSet`: makes the pods match the set. Returns the status to record
    /// (None when nothing was decided) and every error met on the way; a blocked OrderedReady
    /// set is not an error.
    async fn update_stateful_set(
        self: &Arc<Self>,
        set: &Arc<StatefulSet>,
        template: Value,
        pods: &[Arc<Pod>],
        revs: Revs,
        now: i64,
    ) -> (Option<NewStatus>, Vec<String>) {
        if let StrategyType::Unknown(t) = &set.strategy {
            return (
                None,
                vec![format!(
                    "StatefulSet {} uses the unsupported update strategy {t}",
                    set.key()
                )],
            );
        }
        let view_of = |ordinal, pod: Option<&Pod>, revision: &str| {
            logic::view(ordinal, pod, revision, set.min_ready_seconds, now)
        };
        let pod_ordinals: Vec<i32> = pods
            .iter()
            .map(|p| logic::ordinal(&p.metadata.name))
            .collect();
        let (slot_ordinals, absent) = logic::replica_ordinals(set, &pod_ordinals);
        let mut replicas: Vec<Slot> = slot_ordinals
            .iter()
            .copied()
            .map(|ordinal| {
                let at = if logic::created_at_current(set, ordinal) {
                    &revs.current
                } else {
                    &revs.update
                };
                Slot {
                    ordinal,
                    name: logic::pod_name(set, ordinal),
                    pod: None,
                    view: view_of(ordinal, None, at),
                }
            })
            .collect();
        let mut condemned: Vec<Slot> = Vec::new();
        for p in pods {
            let ordinal = logic::ordinal(&p.metadata.name);
            let slot = Slot {
                ordinal,
                name: p.metadata.name.to_string(),
                pod: Some(p.clone()),
                view: view_of(ordinal, Some(p), ""),
            };
            if logic::in_range(set, ordinal) {
                if let Some(i) = logic::slot_index(&slot_ordinals, ordinal) {
                    replicas[i] = slot;
                }
            } else if ordinal >= 0 {
                condemned.push(slot);
            }
        }
        condemned.sort_by_key(|s| std::cmp::Reverse(s.ordinal));

        let counts = if set.deleting {
            let all: Vec<PodView> = pods
                .iter()
                .map(|p| view_of(logic::ordinal(&p.metadata.name), Some(p), ""))
                .collect();
            logic::counts(&all, &revs.current, &revs.update)
        } else {
            let all = replicas.iter().chain(&condemned).map(|s| &s.view);
            logic::counts(all, &revs.current, &revs.update)
        };
        let mut status = NewStatus {
            observed_generation: set.generation,
            counts,
            current_revision: revs.current.clone(),
            update_revision: revs.update.clone(),
            collision_count: revs.collision,
        };
        if set.deleting {
            return (Some(status), Vec::new());
        }
        let views =
            |slots: &[Slot]| -> Vec<PodView> { slots.iter().map(|s| s.view.clone()).collect() };
        let run = Arc::new(Run {
            set: set.clone(),
            template,
            first_unavailable: logic::first_unavailable(&views(&replicas), &views(&condemned)),
            monotonic: !set.parallel,
            absent,
            revs,
        });
        let errors = self
            .drive(&run, Arc::new(replicas), Arc::new(condemned), &mut status)
            .await;
        (Some(status), errors.into_iter().collect())
    }

    /// The steps of a sync, each of which may end it: replicas, condemned pods' claims,
    /// condemned pods, then the rolling update.
    async fn drive(
        self: &Arc<Self>,
        run: &Arc<Run>,
        replicas: Arc<Vec<Slot>>,
        condemned: Arc<Vec<Slot>>,
        status: &mut NewStatus,
    ) -> Option<String> {
        let (set, monotonic) = (&run.set, run.monotonic);
        macro_rules! step {
            ($slots:expr, $method:ident) => {{
                let (c, run, slots) = (self.clone(), run.clone(), $slots.clone());
                let r = run_for_all($slots.len(), monotonic, move |i| {
                    let (c, run, slots) = (c.clone(), run.clone(), slots.clone());
                    async move { c.$method(&run, &slots[i]).await }
                })
                .await;
                match r {
                    Err(e) => return Some(e),
                    Ok(true) => return None,
                    Ok(false) => {}
                }
            }};
        }
        step!(replicas, process_replica);
        step!(condemned, fix_condemned_claims);
        step!(condemned, process_condemned);

        if set.strategy == StrategyType::OnDelete {
            return None;
        }
        let max_unavailable = match logic::max_unavailable(set) {
            Ok(m) => m,
            Err(e) => return Some(e),
        };
        let views: Vec<PodView> = replicas.iter().map(|s| s.view.clone()).collect();
        let partition = logic::partition_index(set, &views);
        let deletes = logic::rolling_deletes(
            &views,
            partition,
            max_unavailable,
            set.parallel,
            &run.revs.update,
            run.absent,
        );
        for i in deletes {
            tracing::debug!("{}: deleting {} for update", set.key(), replicas[i].name);
            if let Err(e) = delete_pod(&self.client, &set.namespace, &replicas[i].name).await {
                return Some(e);
            }
            status.counts.current -= 1;
        }
        None
    }

    /// Upstream `processReplica`; `Ok(true)` stops OrderedReady from going on to the next ordinal.
    async fn process_replica(&self, run: &Run, slot: &Slot) -> Result<bool, String> {
        let (set, v) = (&run.set, &slot.view);
        if v.terminal {
            // The pod is replaced on the sync after it is gone.
            if slot
                .pod
                .as_ref()
                .is_some_and(|p| p.metadata.deletion_timestamp.is_none())
            {
                delete_pod(&self.client, &set.namespace, &slot.name).await?;
            }
            return Ok(true);
        }
        let mut created_now = false;
        if !v.created {
            if self.claim_is_stale(set, slot).await? {
                // The garbage collector has yet to remove the claim of the pod's last life.
                return Ok(true);
            }
            self.create_stateful_pod(run, slot).await?;
            if run.monotonic {
                return Ok(true);
            }
            created_now = true;
        }
        if let (true, Some(p)) = (v.pending, &slot.pod) {
            self.create_missing_claims(set, p).await?;
        }
        if logic::replica_blocks(v, run.monotonic) {
            tracing::debug!("{}: waiting for {} to be available", set.key(), slot.name);
            return Ok(true);
        }
        let Some(pod) = slot.pod.as_ref().filter(|_| !created_now) else {
            return Ok(false);
        };
        let pod_ref = pod_ref(pod);
        // An error is expected while the pod is being updated, so it counts as a match.
        let retention_match = self
            .claims_match_retention(set, &pod_ref)
            .await
            .unwrap_or(true);
        let identity_match = logic::identity_matches(set, pod);
        if identity_match && retention_match {
            return Ok(false);
        }
        if !identity_match {
            let path = format!("/api/v1/namespaces/{}/pods/{}", set.namespace, slot.name);
            self.patch(
                &path,
                &logic::identity_patch(set, slot.ordinal),
                MERGE_PATCH,
            )
            .await?;
        }
        if !retention_match {
            self.update_claims_retention(set, &pod_ref).await?;
        }
        Ok(false)
    }

    async fn fix_condemned_claims(&self, run: &Run, slot: &Slot) -> Result<bool, String> {
        if let Some(pod) = &slot.pod {
            let pod_ref = pod_ref(pod);
            if !self.claims_match_retention(&run.set, &pod_ref).await? {
                self.update_claims_retention(&run.set, &pod_ref).await?;
            }
        }
        Ok(false)
    }

    async fn process_condemned(&self, run: &Run, slot: &Slot) -> Result<bool, String> {
        let first = run.first_unavailable == Some(slot.ordinal);
        match logic::condemned_step(&slot.view, run.monotonic, first) {
            Condemned::Skip => Ok(false),
            Condemned::Wait => Ok(true),
            Condemned::Delete => {
                tracing::debug!("{}: deleting {} for scale down", run.set.key(), slot.name);
                delete_pod(&self.client, &run.set.namespace, &slot.name).await?;
                Ok(true)
            }
        }
    }

    // ---- pods and claims ----------------------------------------------------------------------

    /// Upstream `CreateStatefulPod`: the claims first, then the pod, then the claims' owners.
    async fn create_stateful_pod(&self, run: &Run, slot: &Slot) -> Result<(), String> {
        let set = &run.set;
        self.create_claims(set, slot.ordinal).await?;
        let (revision, template) = if logic::created_at_current(set, slot.ordinal) {
            (run.revs.current.as_str(), self.current_template(run).await?)
        } else {
            (run.revs.update.as_str(), run.template.clone())
        };
        let body = logic::pod_body(set, &template, slot.ordinal, revision)?;
        create_pod(
            &self.client,
            &format!("/api/v1/namespaces/{}/pods", set.namespace),
            body.to_string(),
        )
        .await?;
        let pod_ref = PodRef {
            name: &slot.name,
            uid: "",
            ordinal: slot.ordinal,
        };
        self.update_claims_retention(set, &pod_ref).await
    }

    /// The template of the current revision, as recorded.
    async fn current_template(&self, run: &Run) -> Result<Value, String> {
        if run.revs.current == run.revs.update {
            return Ok(run.template.clone());
        }
        let path = revision_path(&run.set.namespace, &run.revs.current);
        let mut rev = get_json(&self.client, &path)
            .await?
            .ok_or_else(|| format!("current revision {} is gone", run.revs.current))?;
        let mut t = rev["data"]["spec"]["template"].take();
        if let Some(m) = t.as_object_mut() {
            m.remove("$patch");
            return Ok(t);
        }
        Err(format!("revision {} has no pod template", run.revs.current))
    }

    fn get_claim(&self, ns: &str, name: &str) -> Option<Arc<Pvc>> {
        self.claims.get(ns, name)
    }

    /// Upstream `createPersistentVolumeClaims`: errors are collected, so every claim is tried.
    async fn create_claims(&self, set: &StatefulSet, ordinal: i32) -> Result<(), String> {
        let mut errors = Vec::new();
        for vct in &set.volume_claim_templates {
            let name = logic::claim_name(set, logic::template_name(vct), ordinal);
            match self.get_claim(&set.namespace, &name) {
                Some(c) => {
                    if c.metadata.deletion_timestamp.is_some() {
                        errors.push(format!("pvc {name} is being deleted"));
                    }
                }
                None => {
                    let path = format!(
                        "/api/v1/namespaces/{}/persistentvolumeclaims",
                        set.namespace
                    );
                    let body = logic::claim_body(set, vct, ordinal).to_string();
                    let (st, resp) = self
                        .client
                        .request(Method::POST, &path, Some(body))
                        .await
                        .map_err(|e| format!("POST {path}: {e:#}"))?;
                    if !st.is_success() {
                        errors.push(format!(
                            "failed to create PVC {name}: {}",
                            api_error(&format!("POST {path}"), st, &resp)
                        ));
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Upstream `createMissingPersistentVolumeClaims`: for a pod stuck pending on its claims.
    async fn create_missing_claims(&self, set: &StatefulSet, pod: &Pod) -> Result<(), String> {
        self.create_claims(set, logic::ordinal(&pod.metadata.name))
            .await?;
        self.update_claims_retention(set, &pod_ref(pod)).await
    }

    async fn claim_is_stale(&self, set: &StatefulSet, slot: &Slot) -> Result<bool, String> {
        if set.retention.when_scaled != Retention::Delete {
            return Ok(false);
        }
        for vct in &set.volume_claim_templates {
            let name = logic::claim_name(set, logic::template_name(vct), slot.ordinal);
            if let Some(c) = self.get_claim(&set.namespace, &name) {
                if logic::claim_is_stale(&owner_refs(&c), set, &slot.name) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn claims_match_retention(
        &self,
        set: &StatefulSet,
        pod: &PodRef<'_>,
    ) -> Result<bool, String> {
        for vct in &set.volume_claim_templates {
            let name = logic::claim_name(set, logic::template_name(vct), pod.ordinal);
            if let Some(c) = self.get_claim(&set.namespace, &name) {
                if !logic::claim_owner_up_to_date(&owner_refs(&c), set, pod) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Upstream `UpdatePodClaimForRetentionPolicy`; a claim not yet created is picked up on a
    /// later sync.
    async fn update_claims_retention(
        &self,
        set: &StatefulSet,
        pod: &PodRef<'_>,
    ) -> Result<(), String> {
        for vct in &set.volume_claim_templates {
            let name = logic::claim_name(set, logic::template_name(vct), pod.ordinal);
            let Some(c) = self.get_claim(&set.namespace, &name) else {
                continue;
            };
            let refs = owner_refs(&c);
            if logic::claim_owner_up_to_date(&refs, set, pod) {
                continue;
            }
            let path = claim_path(&set.namespace, &name);
            update_claim_refs(
                &self.client,
                &path,
                c.metadata.resource_version.as_deref(),
                logic::updated_claim_refs(&refs, set, pod),
            )
            .await
                .map_err(|e| {
                    format!("could not update claim {name} for delete policy ownerRefs: {e}")
                })?;
        }
        Ok(())
    }

    async fn patch(&self, path: &str, patch: &Value, content_type: &str) -> Result<(), String> {
        let (st, body) = self
            .client
            .request_with_content_type(Method::PATCH, path, Some(patch.to_string()), content_type)
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        if st.is_success() {
            Ok(())
        } else {
            Err(api_error(&format!("PATCH {path}"), st, &body))
        }
    }

    // ---- ownership ----------------------------------------------------------------------------

    /// Adopts matching orphans and releases owned objects that stopped matching; returns the
    /// ones the set controls and selects. An adoption first re-reads the set live, so one that
    /// is being deleted never takes in objects the garbage collector is about to orphan, and a
    /// failed adoption is an error, never a silently unowned object.
    async fn claim<T>(
        &self,
        set: &StatefulSet,
        items: Vec<Arc<T>>,
        view: impl Fn(&T) -> Claimable,
    ) -> Result<Vec<Arc<T>>, String> {
        let mut claimed = Vec::new();
        let mut errors = Vec::new();
        let mut can_adopt: Option<Result<(), String>> = None;
        for item in items {
            let v = view(&item);
            match claim_by(
                (&set.uid, set.deleting),
                v.matches,
                v.controller_uid.as_deref(),
                v.deleting,
            ) {
                Claim::Keep => claimed.push(item),
                Claim::Ignore => {}
                Claim::Adopt => {
                    if can_adopt.is_none() {
                        can_adopt = Some(self.recheck_set(set).await);
                    }
                    if let Some(Err(e)) = &can_adopt {
                        errors.push(format!("can't adopt {}: {e}", v.path));
                        continue;
                    }
                    match self.adopt(set, &v).await {
                        Ok(()) => claimed.push(item),
                        Err(e) => errors.push(e),
                    }
                }
                Claim::Release => {
                    let patch = json!({"metadata": {
                        "ownerReferences": [{"$patch": "delete", "uid": set.uid}],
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

    async fn adopt(&self, set: &StatefulSet, v: &Claimable) -> Result<(), String> {
        let patch = json!({"metadata": {
            "ownerReferences": [{
                "apiVersion": "apps/v1", "kind": "StatefulSet", "name": set.name,
                "uid": set.uid, "controller": true, "blockOwnerDeletion": true,
            }],
            "uid": v.uid,
        }});
        self.claim_patch(&v.path, &patch, false).await
    }

    async fn recheck_set(&self, set: &StatefulSet) -> Result<(), String> {
        let fresh = get_json(&self.client, &set_path(set))
            .await?
            .ok_or_else(|| format!("original StatefulSet {} is gone", set.key()))?;
        let uid = fresh["metadata"]["uid"].as_str().unwrap_or("");
        if uid != set.uid {
            return Err(format!(
                "original StatefulSet {} is gone: got uid {uid}, wanted {}",
                set.key(),
                set.uid
            ));
        }
        match fresh["metadata"]["deletionTimestamp"].as_str() {
            Some(t) => Err(format!("{} has just been deleted at {t}", set.key())),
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

    /// The pods the set controls: its own that still select, and orphans it adopts. Only a pod
    /// named `<set>-<ordinal>` is a member.
    async fn claim_pods(
        &self,
        set: &StatefulSet,
        selector: &Selector,
    ) -> Result<Vec<Arc<Pod>>, String> {
        let candidates: Vec<Arc<Pod>> = self.pods.with(|s| {
            s.in_namespace_arc(&set.namespace)
                .filter(|p| match &p.metadata.controller {
                    None => true,
                    Some(c) => c.kind() == "StatefulSet" && c.uid() == set.uid,
                })
                .cloned()
                .collect()
        });
        let ns = set.namespace.clone();
        self.claim(set, candidates, |p| Claimable {
            matches: selector.matches(&p.metadata.labels)
                && logic::is_member_of(set, &p.metadata.name),
            controller_uid: p.metadata.controller.as_ref().map(|c| c.uid().to_owned()),
            deleting: p.metadata.deletion_timestamp.is_some(),
            uid: p.metadata.uid.as_deref().unwrap_or("").to_owned(),
            path: format!("/api/v1/namespaces/{ns}/pods/{}", p.metadata.name),
        })
        .await
    }

    // ---- history ------------------------------------------------------------------------------

    /// The set's revisions, oldest first: those it controls and orphans its selector picks.
    fn list_revisions(
        &self,
        set: &StatefulSet,
        selector: &Selector,
    ) -> Vec<Arc<ControllerRevision>> {
        let mut revisions: Vec<Arc<ControllerRevision>> = self.revisions.with(|s| {
            s.in_namespace_arc(&set.namespace)
                .filter(|r| {
                    selector.matches(&r.labels)
                        && r.controller.as_ref().is_none_or(|c| c.uid == set.uid)
                })
                .cloned()
                .collect()
        });
        logic::sort_revisions(&mut revisions);
        revisions
    }

    async fn adopt_orphan_revisions(
        &self,
        set: &StatefulSet,
        selector: &Selector,
    ) -> Result<(), String> {
        let orphans: Vec<_> = self
            .list_revisions(set, selector)
            .into_iter()
            .filter(|r| r.controller.is_none())
            .collect();
        if orphans.is_empty() {
            return Ok(());
        }
        self.recheck_set(set)
            .await
            .map_err(|e| format!("can't adopt ControllerRevisions: {e}"))?;
        for r in orphans {
            let v = Claimable {
                matches: true,
                controller_uid: None,
                deleting: r.deleting,
                uid: r.uid.clone(),
                path: revision_path(&set.namespace, &r.name),
            };
            self.adopt(set, &v).await?;
        }
        Ok(())
    }

    /// Upstream `getStatefulSetRevisions`: finds or creates the revision of the current
    /// template (renumbering an older equal one on a rollback) and the current revision.
    async fn get_revisions(
        &self,
        set: &StatefulSet,
        template: &Value,
        sorted: &[Arc<ControllerRevision>],
    ) -> Result<Revs, String> {
        let canonical = logic::canonical_template(template);
        let mut collision = set.status.collision_count.unwrap_or(0);
        let next = logic::next_revision(sorted);
        let update = match logic::revision_action(sorted, &canonical) {
            RevisionAction::Keep(name) => name,
            RevisionAction::Renumber(name) => {
                self.patch(
                    &revision_path(&set.namespace, &name),
                    &json!({"revision": next}),
                    MERGE_PATCH,
                )
                .await?;
                name
            }
            RevisionAction::Create => {
                self.create_revision(set, template, &canonical, next, &mut collision)
                    .await?
            }
        };
        let current = sorted
            .iter()
            .find(|r| r.name == set.status.current_revision)
            .map_or_else(|| update.clone(), |r| r.name.clone());
        Ok(Revs {
            current,
            update,
            collision,
        })
    }

    /// Upstream `CreateControllerRevision`: a name taken by a revision of another template is a
    /// hash collision, answered by hashing again with a higher collision count.
    async fn create_revision(
        &self,
        set: &StatefulSet,
        template: &Value,
        canonical: &str,
        revision: i64,
        collision: &mut i32,
    ) -> Result<String, String> {
        let path = format!(
            "/apis/apps/v1/namespaces/{}/controllerrevisions",
            set.namespace
        );
        loop {
            let hash = pod_template_hash(template, Some(*collision));
            let body = logic::revision_body(set, template, &hash, revision)?;
            let name = logic::revision_name(set, &hash);
            let (st, resp) = self
                .client
                .request(Method::POST, &path, Some(body.to_string()))
                .await
                .map_err(|e| format!("POST {path}: {e:#}"))?;
            match classify_create(st.as_u16(), &resp) {
                CreateOutcome::Created => return Ok(name),
                CreateOutcome::NamespaceTerminating => return Err(NAMESPACE_TERMINATING.into()),
                CreateOutcome::Failed => return Err(api_error(&format!("POST {path}"), st, &resp)),
                CreateOutcome::AlreadyExists => {
                    let existing = get_json(&self.client, &revision_path(&set.namespace, &name))
                        .await?
                        .and_then(|v| serde_json::from_value::<ControllerRevision>(v).ok());
                    if existing.is_some_and(|e| e.template.as_deref() == Some(canonical)) {
                        return Ok(name);
                    }
                    *collision += 1;
                }
            }
        }
    }

    /// Deletes the oldest revisions beyond `revisionHistoryLimit` that neither the status nor
    /// a pod refers to.
    async fn truncate_history(
        &self,
        set: &StatefulSet,
        sorted: &[Arc<ControllerRevision>],
        live: &HashSet<&str>,
    ) -> Result<(), String> {
        for name in logic::truncate_victims(sorted, live, set.revision_history_limit) {
            let path = revision_path(&set.namespace, &name);
            let (st, body) = self
                .client
                .request(Method::DELETE, &path, None)
                .await
                .map_err(|e| format!("DELETE {path}: {e:#}"))?;
            if !st.is_success() && st != StatusCode::NOT_FOUND {
                return Err(api_error(&format!("DELETE {path}"), st, &body));
            }
        }
        Ok(())
    }

    // ---- status -------------------------------------------------------------------------------

    /// Upstream `UpdateStatefulSetStatus`: one PUT of the status, pinned to the resourceVersion
    /// of the cached set the counts were computed from. A concurrent writer makes it answer 409,
    /// which fails the sync so it requeues from the cache (upstream's `RetryOnConflict` re-reads
    /// the live set; here the cache catches up through its watch). A set that is gone (404)
    /// needs no status.
    async fn put_status(&self, set: &StatefulSet, status: &NewStatus) -> Result<(), String> {
        put_set_status(&self.client, set, status.json()).await
    }
}

async fn put_set_status(
    client: &ApiClient,
    set: &StatefulSet,
    status: Value,
) -> Result<(), String> {
    let url = format!("{}/status", set_path(set));
    let body = status_body(&url, set, status)?;
    let (st, resp) = client
        .request(Method::PUT, &url, Some(body.to_string()))
        .await
        .map_err(|e| format!("PUT {url}: {e:#}"))?;
    status_outcome(&url, st, &resp)
}

/// A conflict is an error: the counts were computed from a stale set, so the sync must requeue
/// rather than report them as stored.
fn status_outcome(url: &str, st: StatusCode, resp: &str) -> Result<(), String> {
    match st {
        s if s.is_success() => Ok(()),
        StatusCode::NOT_FOUND => Ok(()),
        _ => Err(api_error(&format!("PUT {url}"), st, resp)),
    }
}

/// The status-subresource body: the set's identity and the cached resourceVersion it is pinned to,
/// with the new status. Without a version the write could not be pinned, so none is made.
fn status_body(url: &str, set: &StatefulSet, status: Value) -> Result<Value, String> {
    let rv = api::require_rv(url, set.resource_version.as_deref())?;
    Ok(json!({
        "apiVersion": "apps/v1",
        "kind": "StatefulSet",
        "metadata": {
            "name": set.name,
            "namespace": set.namespace,
            "uid": set.uid,
            "resourceVersion": rv,
        },
        "status": status,
    }))
}

fn pod_ref(p: &Pod) -> PodRef<'_> {
    PodRef {
        name: &p.metadata.name,
        uid: p.metadata.uid.as_deref().unwrap_or(""),
        ordinal: logic::ordinal(&p.metadata.name),
    }
}

fn owner_refs(claim: &Pvc) -> Vec<Value> {
    claim
        .metadata
        .owner_references
        .iter()
        .flatten()
        .map(|r: &OwnerRef| json!(r))
        .collect()
}

/// Upstream `runForAll`: OrderedReady goes through `0..len` in order and stops at the first
/// `Ok(true)` or error; Parallel runs them in slow-start batches and ignores `Ok(true)`.
async fn run_for_all<F, Fut>(len: usize, monotonic: bool, f: F) -> Result<bool, String>
where
    F: Fn(usize) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<bool, String>> + Send + 'static,
{
    if monotonic {
        for i in 0..len {
            if f(i).await? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let next = Arc::new(AtomicUsize::new(0));
    let (_, err) = slow_start_batch(len, 1, || {
        let (f, next) = (f.clone(), next.clone());
        async move {
            f(next.fetch_add(1, SeqCst)).await.map(|_| ())
        }
    })
    .await;
    match err {
        Some(e) => Err(e),
        None => Ok(false),
    }
}

/// Upstream `UpdateClaim`: an Update of the claim. The cache keeps only the fields the
/// controller reads, so the live claim is read for the full object and pinned to the cached
/// resourceVersion; a concurrent writer makes the PUT answer 409 and the sync retries.
async fn update_claim_refs(
    client: &ApiClient,
    path: &str,
    rv: Option<&str>,
    refs: Vec<Value>,
) -> Result<(), String> {
    let pin = claim_refs_pin(path, rv, refs)?;
    api::update_live(client, path, path, pin)
        .await?
        .map(|_| ())
        .ok_or_else(|| format!("{path}: not found"))
}

/// The edit `update_claim_refs` applies to the live claim: the new ownerReferences, pinned to the
/// cached resourceVersion. A claim without one cannot be pinned, so no edit is produced.
fn claim_refs_pin(
    path: &str,
    rv: Option<&str>,
    refs: Vec<Value>,
) -> Result<impl FnOnce(&mut Value), String> {
    let rv = api::require_rv(path, rv)?.to_owned();
    Ok(move |live: &mut Value| {
        live["metadata"]["ownerReferences"] = json!(refs);
        live["metadata"]["resourceVersion"] = json!(rv);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(rv: Option<&str>) -> StatefulSet {
        serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "ns", "uid": "u", "resourceVersion": rv},
            "spec": {"replicas": 1, "serviceName": "s",
                "selector": {"matchLabels": {"a": "b"}},
                "template": {"metadata": {"labels": {"a": "b"}}, "spec": {"containers": []}}},
        }))
        .unwrap()
    }

    #[test]
    fn a_conflicting_status_put_fails_the_sync_and_a_vanished_set_does_not() {
        assert!(
            status_outcome("/s", StatusCode::CONFLICT, "{}").is_err(),
            "swallowing 409 would report counts from a stale set as stored and never requeue"
        );
        assert!(status_outcome("/s", StatusCode::NOT_FOUND, "{}").is_ok());
        assert!(status_outcome("/s", StatusCode::OK, "{}").is_ok());
    }

    #[test]
    fn the_status_put_carries_the_cached_resource_version_and_is_refused_without_one() {
        let body = status_body("/s", &set(Some("42")), json!({"replicas": 1})).unwrap();
        assert_eq!(
            body["metadata"]["resourceVersion"], "42",
            "an unpinned status PUT would overwrite a concurrent writer's change to the set"
        );
        assert_eq!(body["status"]["replicas"], 1);
        assert!(
            status_body("/s", &set(None), json!({})).is_err(),
            "a cached set without a version cannot be pinned, so no write may be sent"
        );
    }

    #[test]
    fn claim_owner_update_without_a_cached_version_is_refused_not_sent_unpinned() {
        assert!(
            claim_refs_pin("/c", None, vec![]).is_err(),
            "an unpinned PUT would overwrite a concurrent writer's change to the claim"
        );
        let pin = claim_refs_pin("/c", Some("7"), vec![json!({"kind": "StatefulSet"})]).unwrap();
        let mut live = json!({"metadata": {"resourceVersion": "12"}});
        pin(&mut live);
        assert_eq!(live["metadata"]["resourceVersion"], "7");
        assert_eq!(live["metadata"]["ownerReferences"][0]["kind"], "StatefulSet");
    }

    #[tokio::test]
    async fn the_status_put_on_the_wire_is_pinned_to_the_cached_resource_version() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("u7s-sts-wire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
        let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![pair.cert.der().clone()],
            rustls::pki_types::PrivateKeyDer::Pkcs8(pair.signing_key.serialize_der().into()),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut buf = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 4096];
                let n = tls.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if body.len() >= len {
                        break (head.lines().next().unwrap().to_string(), body.to_string());
                    }
                }
            };
            tls.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            tls.flush().await.unwrap();
            let _ = tx.send(body);
        });
        let d = dir.display();
        let kubeconfig = dir.join("kubeconfig");
        std::fs::write(
            &kubeconfig,
            format!(
                "server: https://127.0.0.1:{port}\ncertificate-authority: {d}/cert.pem\n\
                 client-certificate: {d}/cert.pem\nclient-key: {d}/key.pem\n"
            ),
        )
        .unwrap();
        let client =
            ApiClient::from(politeia::kubeconfig_client(kubeconfig.to_str().unwrap()).unwrap());
        put_set_status(&client, &set(Some("42")), json!({"replicas": 1}))
            .await
            .unwrap();
        let (line, body) = rx.await.unwrap();
        assert!(line.starts_with("PUT /apis/apps/v1/namespaces/ns/statefulsets/web/status"));
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body["metadata"]["resourceVersion"], "42",
            "the request that reaches the apiserver must carry the pin; without it a concurrent \
             writer's change to the set is overwritten"
        );
        assert_eq!(body["status"]["replicas"], 1);
    }

    #[tokio::test]
    async fn update_claim_refs_refuses_before_any_request_when_the_cached_claim_has_no_version() {
        let dir = std::env::temp_dir().join(format!("u7s-sts-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
        let d = dir.display();
        let kubeconfig = dir.join("kubeconfig");
        std::fs::write(
            &kubeconfig,
            format!(
                "server: https://127.0.0.1:1\ncertificate-authority: {d}/cert.pem\n\
                 client-certificate: {d}/cert.pem\nclient-key: {d}/key.pem\n"
            ),
        )
        .unwrap();
        let client = ApiClient::from(politeia::kubeconfig_client(kubeconfig.to_str().unwrap()).unwrap());
        let err = update_claim_refs(&client, "/c", None, vec![]).await.unwrap_err();
        assert!(
            err.contains("no resourceVersion"),
            "the write path must apply the pin (the server is unreachable, so any request \
             would fail differently); got: {err}"
        );    }
}
