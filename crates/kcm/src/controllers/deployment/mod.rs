//! Rolls Deployments out: keeps one ReplicaSet per pod template (named by a hash of it), scales
//! the new one up and the old ones down within `maxSurge`/`maxUnavailable` (or all at once for
//! Recreate), keeps `revisionHistoryLimit` old ReplicaSets for rollback, and reports status and
//! the Progressing and Available conditions.
//!
//! Matches upstream's `deployment` controller (release-1.37). The ReplicaSet and Pod caches are
//! the shared ones; the Pod cache is read only to tell whether a Recreate rollout still has old
//! pods running. A write to a ReplicaSet carries the cached resourceVersion, so a decision made
//! from a stale cache is rejected and redone rather than applied.

pub(crate) mod logic;
pub(crate) mod template;
pub mod types;

use super::{
    replicaset::{
        api_error, get_json,
        logic::{claim_by, Claim},
        patch_outcome,
        types::{ReplicaSet, Selector},
    },
    Ctx,
};
use crate::{
    informer::{Config, Event, Informer},
    narrow::Pod,
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use logic::{CreateOutcome, Rs, Step};
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use types::{Deployment, StrategyType};

pub const NAME: &str = "deployment-controller";
/// Upstream default of `--concurrent-deployment-syncs`.
const WORKERS: usize = 5;
const NAMESPACE_TERMINATING: &str = "namespace is terminating";
const MERGE_PATCH: &str = "application/merge-patch+json";
const STRATEGIC_PATCH: &str = "application/strategic-merge-patch+json";

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        deployments: ctx
            .informers
            .informer::<Deployment>(Config::new("/apis/apps/v1/deployments")),
        replica_sets: ctx
            .informers
            .informer::<ReplicaSet>(Config::new("/apis/apps/v1/replicasets")),
        pods: ctx.informers.informer::<Pod>(Config::new("/api/v1/pods")),
        queue: workqueue::queue(),
    });
    c.subscribe();
    c.deployments.wait_synced().await?;
    c.replica_sets.wait_synced().await?;
    c.pods.wait_synced().await?;
    tracing::info!("{NAME} started");

    let q = c.queue.clone();
    workqueue::run(q, WORKERS, workqueue::RETRY, |key| {
        let c = c.clone();
        async move { c.sync(&key).await }
    })
    .await;
    Err("work queue closed".into())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn rs_path(ns: &str, name: &str) -> String {
    format!("/apis/apps/v1/namespaces/{ns}/replicasets/{name}")
}

fn deployment_path(d: &Deployment) -> String {
    format!(
        "/apis/apps/v1/namespaces/{}/deployments/{}",
        d.namespace, d.name
    )
}

struct Controller {
    client: Arc<HyperApiClient>,
    deployments: Arc<Informer<Deployment>>,
    replica_sets: Arc<Informer<ReplicaSet>>,
    pods: Arc<Informer<Pod>>,
    queue: Queue,
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.deployments
            .subscribe(move |ev| c.queue.add(ev.object().key()));
        let c = self.clone();
        self.replica_sets.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.add_replica_set(new),
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_replica_set(old, new),
            Event::Deleted(rs) => c.delete_replica_set(rs),
        });
        let c = self.clone();
        self.pods.subscribe(move |ev| {
            if let Event::Deleted(p) = ev {
                c.delete_pod(p);
            }
        });
    }

    /// The Deployment a controller reference points at, if it is one of ours.
    fn resolve(
        &self,
        ns: &str,
        kind: Option<&str>,
        name: Option<&str>,
        uid: &str,
    ) -> Option<Arc<Deployment>> {
        if kind != Some("Deployment") {
            return None;
        }
        self.deployments.get(ns, name?).filter(|d| d.uid == uid)
    }

    fn owner_of(&self, rs: &ReplicaSet) -> Option<Arc<Deployment>> {
        let o = &rs.0;
        self.resolve(
            &o.namespace,
            o.owner_kind.as_deref(),
            o.owner_name.as_deref(),
            o.owner_uid.as_deref()?,
        )
    }

    /// Deployments in the ReplicaSet's namespace whose selector picks it, to offer an orphan
    /// for adoption.
    fn wake_selecting(&self, rs: &ReplicaSet) {
        if rs.0.labels.iter().next().is_none() {
            return;
        }
        self.deployments.with(|s| {
            for d in s.in_namespace(&rs.0.namespace) {
                let selects = d
                    .selector
                    .as_ref()
                    .is_some_and(|sel| !sel.is_empty() && sel.matches(&rs.0.labels));
                if selects {
                    self.queue.add(d.key());
                }
            }
        });
    }

    fn add_replica_set(&self, rs: &ReplicaSet) {
        if rs.0.deleting {
            return self.delete_replica_set(rs);
        }
        if rs.0.owner_uid.is_some() {
            if let Some(d) = self.owner_of(rs) {
                self.queue.add(d.key());
            }
        } else {
            self.wake_selecting(rs);
        }
    }

    fn update_replica_set(&self, old: &ReplicaSet, cur: &ReplicaSet) {
        if old.0.resource_version == cur.0.resource_version {
            return;
        }
        let owner = |o: &ReplicaSet| {
            (
                o.0.owner_uid.clone(),
                o.0.owner_kind.clone(),
                o.0.owner_name.clone(),
            )
        };
        let ref_changed = owner(old) != owner(cur);
        if ref_changed && old.0.owner_uid.is_some() {
            if let Some(d) = self.owner_of(old) {
                self.queue.add(d.key());
            }
        }
        if cur.0.owner_uid.is_some() {
            if let Some(d) = self.owner_of(cur) {
                self.queue.add(d.key());
            }
            return;
        }
        if ref_changed || old.0.labels != cur.0.labels {
            self.wake_selecting(cur);
        }
    }

    fn delete_replica_set(&self, rs: &ReplicaSet) {
        if let Some(d) = self.owner_of(rs) {
            self.queue.add(d.key());
        }
    }

    /// A pod that stopped counts toward a Recreate rollout's wait for the old pods to be gone.
    fn delete_pod(&self, pod: &Pod) {
        let Some(c) = pod.metadata.controller.as_ref() else {
            return;
        };
        if c.kind() != "ReplicaSet" {
            return;
        }
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        let Some(rs) = self
            .replica_sets
            .get(ns, c.name())
            .filter(|r| r.0.uid == c.uid())
        else {
            return;
        };
        if let Some(d) = self.owner_of(&rs) {
            if d.strategy.type_ == StrategyType::Recreate {
                self.queue.add(d.key());
            }
        }
    }

    async fn sync(&self, key: &str) -> Result<(), String> {
        match self.sync_key(key).await {
            Err(e) if e == NAMESPACE_TERMINATING => Ok(()),
            r => r,
        }
    }

    async fn sync_key(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(cached) = self.deployments.get(ns, name) else {
            return Ok(());
        };
        let mut d: Deployment = (*cached).clone();
        let Some(selector) = d.selector.clone() else {
            tracing::warn!("Deployment {key} has no usable selector");
            return Ok(());
        };
        if selector.is_empty() {
            tracing::warn!(
                "Deployment {key} is selecting all pods: a non-empty selector is required"
            );
            if d.status.observed_generation < d.generation {
                d.status.observed_generation = d.generation;
                self.update_status(&d).await?;
            }
            return Ok(());
        }

        let mut rss = self.claim_replica_sets(&d, &selector).await?;
        logic::sort_by_creation(&mut rss);

        if d.deleting {
            let (new, old) = self.get_all(&mut d, &rss, false).await?;
            return self.sync_status(&mut d, &old, new.as_ref()).await;
        }
        self.check_paused(&mut d).await?;
        if d.paused {
            return self.sync_scale(&mut d, &rss).await;
        }
        if logic::rollback_to(&d).is_some() {
            return self.rollback(&mut d, &rss).await;
        }
        if self.is_scaling_event(&mut d, &rss).await? {
            return self.sync_scale(&mut d, &rss).await;
        }
        match d.strategy.type_.clone() {
            StrategyType::Recreate => self.rollout_recreate(&mut d, &rss).await,
            StrategyType::RollingUpdate => self.rollout_rolling(&mut d, &rss).await,
            StrategyType::Unknown(t) => Err(format!("unexpected deployment strategy type: {t}")),
        }
    }

    // ---- ownership ----------------------------------------------------------------------

    /// Adopts matching orphan ReplicaSets and releases owned ones that stopped matching; returns
    /// the ReplicaSets the Deployment controls and selects. An adoption first re-reads the
    /// Deployment live, so one that is being deleted never takes in ReplicaSets the garbage
    /// collector is about to orphan.
    async fn claim_replica_sets(
        &self,
        d: &Deployment,
        selector: &Selector,
    ) -> Result<Vec<Rs>, String> {
        let candidates: Vec<Rs> = self.replica_sets.with(|s| {
            s.in_namespace_arc(&d.namespace)
                .filter(|r| r.0.owner_uid.as_deref().is_none_or(|u| u == d.uid))
                .cloned()
                .collect()
        });
        let mut claimed = Vec::new();
        let mut errors = Vec::new();
        let mut can_adopt: Option<Result<(), String>> = None;
        for rs in candidates {
            let o = &rs.0;
            match claim_by(
                (&d.uid, d.deleting),
                selector.matches(&o.labels),
                o.owner_uid.as_deref(),
                o.deleting,
            ) {
                Claim::Keep => claimed.push(rs),
                Claim::Ignore => {}
                Claim::Adopt => {
                    let ok = match &can_adopt {
                        Some(r) => r.clone(),
                        None => {
                            let r = self.recheck_deployment(d).await;
                            can_adopt = Some(r.clone());
                            r
                        }
                    };
                    if let Err(e) = ok {
                        errors.push(format!(
                            "can't adopt ReplicaSet {}/{}: {e}",
                            d.namespace, o.name
                        ));
                        continue;
                    }
                    let patch = json!({"metadata": {
                        "ownerReferences": [{
                            "apiVersion": "apps/v1", "kind": "Deployment", "name": d.name,
                            "uid": d.uid, "controller": true, "blockOwnerDeletion": true,
                        }],
                        "uid": o.uid,
                    }});
                    match self.claim_patch(&rs, &patch, true).await {
                        Ok(_) => claimed.push(rs),
                        Err(e) => errors.push(e),
                    }
                }
                Claim::Release => {
                    let patch = json!({"metadata": {
                        "ownerReferences": [{"$patch": "delete", "uid": d.uid}],
                        "uid": o.uid,
                    }});
                    if let Err(e) = self.claim_patch(&rs, &patch, false).await {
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

    async fn recheck_deployment(&self, d: &Deployment) -> Result<(), String> {
        let fresh = get_json(&self.client, &deployment_path(d))
            .await?
            .ok_or_else(|| format!("original Deployment {} is gone", d.key()))?;
        let uid = fresh["metadata"]["uid"].as_str().unwrap_or("");
        if uid != d.uid {
            return Err(format!(
                "original Deployment {} is gone: got uid {uid}, wanted {}",
                d.key(),
                d.uid
            ));
        }
        match fresh["metadata"]["deletionTimestamp"].as_str() {
            Some(t) => Err(format!("{} has just been deleted at {t}", d.key())),
            None => Ok(()),
        }
    }

    async fn claim_patch(&self, rs: &Rs, patch: &Value, adopting: bool) -> Result<(), String> {
        let path = rs_path(&rs.0.namespace, &rs.0.name);
        let (st, body) = self
            .client
            .request_with_content_type(
                Method::PATCH,
                &path,
                Some(patch.to_string()),
                STRATEGIC_PATCH,
            )
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        patch_outcome(&path, st, &body, !adopting)
    }

    // ---- ReplicaSets of a Deployment ------------------------------------------------------

    /// `getAllReplicaSetsAndSyncRevision`: the new ReplicaSet (created when `create`) with its
    /// revision brought up to date, and every old one.
    async fn get_all(
        &self,
        d: &mut Deployment,
        rss: &[Rs],
        create: bool,
    ) -> Result<(Option<Rs>, Vec<Rs>), String> {
        let existing = logic::find_new(d, rss);
        let old = logic::find_old(rss, existing.as_ref());
        let new = self.get_new_replica_set(d, &old, existing, create).await?;
        Ok((new, old))
    }

    async fn get_new_replica_set(
        &self,
        d: &mut Deployment,
        old: &[Rs],
        existing: Option<Rs>,
        create: bool,
    ) -> Result<Option<Rs>, String> {
        let now = now_secs();
        let new_revision = logic::max_revision(old) + 1;

        if let Some(rs) = existing {
            let mut annotations = logic::annotations_of(&rs.0);
            let annotations_changed =
                logic::set_new_rs_annotations(d, &mut annotations, new_revision, true);
            if annotations_changed || rs.0.min_ready_seconds != d.min_ready_seconds {
                let before = logic::annotations_of(&rs.0);
                let delta: BTreeMap<_, _> = annotations
                    .iter()
                    .filter(|(k, v)| before.get(*k) != Some(*v))
                    .collect();
                let patch = json!({
                    "metadata": {"annotations": delta},
                    "spec": {"minReadySeconds": d.min_ready_seconds},
                });
                return self.patch_rs(&rs, patch).await.map(Some);
            }
            let revision = rs.0.annotation(logic::REVISION).unwrap_or("");
            let mut needs_update = set_revision(d, revision);
            if logic::has_progress_deadline(d)
                && logic::get_condition(&d.status, logic::PROGRESSING).is_none()
            {
                let msg = format!("Found new replica set {:?}", rs.0.name);
                logic::set_condition(
                    &mut d.status,
                    logic::new_condition(
                        logic::PROGRESSING,
                        "True",
                        logic::FOUND_NEW_RS,
                        &msg,
                        now,
                    ),
                );
                needs_update = true;
            }
            if needs_update {
                self.update_status(d).await?;
            }
            return Ok(Some(rs));
        }
        if !create {
            return Ok(None);
        }

        let template: Value = serde_json::from_str(&d.template)
            .map_err(|e| format!("deployment template is unreadable: {e}"))?;
        let hash = logic::pod_template_hash(&template, d.status.collision_count);
        let replicas = logic::new_rs_new_replicas(d, logic::spec_replicas(old), 0)?;
        let mut annotations = BTreeMap::new();
        logic::set_new_rs_annotations(d, &mut annotations, new_revision, false);
        let body = logic::new_replica_set(d, &hash, replicas, &annotations)?;
        let name = logic::replica_set_name(&d.name, &hash);
        let path = format!("/apis/apps/v1/namespaces/{}/replicasets", d.namespace);
        let (st, resp) = self
            .client
            .request(Method::POST, &path, Some(body.to_string()))
            .await
            .map_err(|e| format!("POST {path}: {e:#}"))?;

        let (created, already_exists) = match logic::classify_create(st.as_u16(), &resp) {
            CreateOutcome::Created => (
                serde_json::from_str::<ReplicaSet>(&resp)
                    .map(Arc::new)
                    .map_err(|e| format!("POST {path}: unreadable response: {e}"))?,
                false,
            ),
            CreateOutcome::AlreadyExists => {
                let rs = self.replica_sets.get(&d.namespace, &name).ok_or_else(|| {
                    format!(
                        "ReplicaSet {}/{name} exists but is not cached yet",
                        d.namespace
                    )
                })?;
                if rs.0.owner_uid.as_deref() == Some(&d.uid)
                    && rs
                        .0
                        .template
                        .as_deref()
                        .is_some_and(|t| logic::equal_ignore_hash(&d.template, t))
                {
                    (rs, true)
                } else {
                    let count = d.status.collision_count.unwrap_or(0) + 1;
                    d.status.collision_count = Some(count);
                    let err = api_error(&format!("POST {path}"), st, &resp);
                    if self.update_status(d).await.is_ok() {
                        tracing::info!(
                            "{}: hash collision for ReplicaSet {name}, collisionCount is now {count}",
                            d.key()
                        );
                    }
                    return Err(err);
                }
            }
            CreateOutcome::NamespaceTerminating => return Err(NAMESPACE_TERMINATING.into()),
            CreateOutcome::Failed => {
                let err = api_error(&format!("POST {path}"), st, &resp);
                if logic::has_progress_deadline(d) {
                    let msg = format!("Failed to create new replica set {name:?}: {err}");
                    logic::set_condition(
                        &mut d.status,
                        logic::new_condition(
                            logic::PROGRESSING,
                            "False",
                            logic::FAILED_RS_CREATE,
                            &msg,
                            now,
                        ),
                    );
                    let _ = self.update_status(d).await;
                }
                return Err(err);
            }
        };

        let mut needs_update = set_revision(d, &new_revision.to_string());
        if !already_exists && logic::has_progress_deadline(d) {
            let msg = format!("Created new replica set {:?}", created.0.name);
            logic::set_condition(
                &mut d.status,
                logic::new_condition(
                    logic::PROGRESSING,
                    "True",
                    logic::NEW_REPLICA_SET,
                    &msg,
                    now,
                ),
            );
            needs_update = true;
        }
        if needs_update {
            self.update_status(d).await?;
        }
        Ok(Some(created))
    }

    /// A merge patch conditional on the cached resourceVersion, returning the updated object.
    async fn patch_rs(&self, rs: &Rs, mut patch: Value) -> Result<Rs, String> {
        patch["metadata"]["resourceVersion"] = json!(rs.0.resource_version);
        let path = rs_path(&rs.0.namespace, &rs.0.name);
        let (st, body) = self
            .client
            .request_with_content_type(Method::PATCH, &path, Some(patch.to_string()), MERGE_PATCH)
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        if !st.is_success() {
            return Err(api_error(&format!("PATCH {path}"), st, &body));
        }
        serde_json::from_str::<ReplicaSet>(&body)
            .map(Arc::new)
            .map_err(|e| format!("PATCH {path}: unreadable response: {e}"))
    }

    /// `scaleReplicaSet`: lazy unless `force`, which also refreshes the replicas annotations.
    async fn scale_replica_set(
        &self,
        d: &Deployment,
        rs: &Rs,
        to: i32,
        force: bool,
    ) -> Result<(bool, Rs), String> {
        if !force && rs.0.replicas == to {
            return Ok((false, rs.clone()));
        }
        let size_changes = rs.0.replicas != to;
        let max = d.replicas + logic::max_surge(d);
        if !size_changes && !logic::replicas_annotations_need_update(&rs.0, d.replicas, max) {
            return Ok((false, rs.clone()));
        }
        let patch = json!({
            "metadata": {"annotations": {
                logic::DESIRED_REPLICAS: d.replicas.to_string(),
                logic::MAX_REPLICAS: max.to_string(),
            }},
            "spec": {"replicas": to},
        });
        let updated = self.patch_rs(rs, patch).await?;
        Ok((size_changes, updated))
    }

    async fn run_steps(&self, d: &Deployment, steps: Vec<Step>) -> Result<bool, String> {
        let mut scaled = false;
        for s in steps {
            scaled |= self.scale_replica_set(d, &s.rs, s.to, s.force).await?.0;
        }
        Ok(scaled)
    }

    /// Deletes the old ReplicaSets beyond `revisionHistoryLimit` that run no pods.
    async fn cleanup(&self, d: &Deployment, old: &[Rs]) -> Result<(), String> {
        for rs in logic::cleanup_victims(d, old) {
            let path = rs_path(&rs.0.namespace, &rs.0.name);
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

    // ---- writes to the Deployment ---------------------------------------------------------

    /// Applies `mutate` to the live Deployment and PUTs it to `subresource` (empty for the
    /// object itself). The cache holds only the fields the controller reads, so the object is
    /// read first; a conflict is retried once on a fresh read.
    async fn write_live(
        &self,
        d: &Deployment,
        subresource: &str,
        mutate: impl Fn(&mut Value),
    ) -> Result<(), String> {
        let path = deployment_path(d);
        let url = format!("{path}{subresource}");
        for attempt in 0..2 {
            let Some(mut live) = get_json(&self.client, &path).await? else {
                return Ok(());
            };
            if live["metadata"]["uid"].as_str().unwrap_or("") != d.uid {
                return Ok(());
            }
            mutate(&mut live);
            let (st, body) = self
                .client
                .request(Method::PUT, &url, Some(live.to_string()))
                .await
                .map_err(|e| format!("PUT {url}: {e:#}"))?;
            if st.is_success() || st == StatusCode::NOT_FOUND {
                return Ok(());
            }
            if st != StatusCode::CONFLICT || attempt == 1 {
                return Err(api_error(&format!("PUT {url}"), st, &body));
            }
        }
        Ok(())
    }

    /// Writes `d.status` and the revision annotation.
    async fn update_status(&self, d: &Deployment) -> Result<(), String> {
        let status = logic::status_json(&d.status);
        let revision = d.annotations.get(logic::REVISION).cloned();
        self.write_live(d, "/status", |live| {
            live["status"] = status.clone();
            if let Some(r) = &revision {
                live["metadata"]["annotations"][logic::REVISION] = json!(r);
            }
        })
        .await
    }

    async fn sync_status(
        &self,
        d: &mut Deployment,
        old: &[Rs],
        new: Option<&Rs>,
    ) -> Result<(), String> {
        let status = logic::calculate_status(d, old, new, now_secs());
        if d.status == status {
            return Ok(());
        }
        d.status = status;
        self.update_status(d).await
    }

    /// `syncRolloutStatus`.
    async fn sync_rollout_status(
        &self,
        d: &mut Deployment,
        old: &[Rs],
        new: Option<&Rs>,
    ) -> Result<(), String> {
        let now = now_secs();
        let status = logic::rollout_status(d, old, new, now);
        if d.status == status {
            if let Some(after) = logic::requeue_stuck(d, &status, now) {
                self.queue
                    .add_after(d.key(), after.max(Duration::from_secs(1)));
            }
            return Ok(());
        }
        d.status = status;
        self.update_status(d).await
    }

    async fn check_paused(&self, d: &mut Deployment) -> Result<(), String> {
        let Some(c) = logic::paused_condition(d, now_secs()) else {
            return Ok(());
        };
        logic::set_condition(&mut d.status, c);
        self.update_status(d).await
    }

    // ---- strategies -----------------------------------------------------------------------

    async fn is_scaling_event(&self, d: &mut Deployment, rss: &[Rs]) -> Result<bool, String> {
        let (new, old) = self.get_all(d, rss, false).await?;
        Ok(old
            .iter()
            .chain(&new)
            .filter(|r| r.0.replicas > 0)
            .any(|r| {
                r.0.annotation(logic::DESIRED_REPLICAS)
                    .and_then(|v| v.parse::<u32>().ok())
                    .filter(|v| *v <= i32::MAX as u32)
                    .is_some_and(|desired| desired as i32 != d.replicas)
            }))
    }

    /// A paused Deployment, or a change of its size: spread the change, no rollout.
    async fn sync_scale(&self, d: &mut Deployment, rss: &[Rs]) -> Result<(), String> {
        let (new, old) = self.get_all(d, rss, false).await?;
        self.run_steps(d, logic::plan_scale(d, new.as_ref(), &old))
            .await?;
        if d.paused && logic::rollback_to(d).is_none() {
            self.cleanup(d, &old).await?;
        }
        self.sync_status(d, &old, new.as_ref()).await
    }

    async fn rollout_rolling(&self, d: &mut Deployment, rss: &[Rs]) -> Result<(), String> {
        let (new, old) = self.get_all(d, rss, true).await?;
        let new = new.ok_or("no new ReplicaSet after creating it")?;
        let all: Vec<Rs> = old.iter().cloned().chain([new.clone()]).collect();

        if let Some(to) = logic::plan_new_rs(d, &all, &new)? {
            if self.scale_replica_set(d, &new, to, false).await?.0 {
                return self.sync_rollout_status(d, &old, Some(&new)).await;
            }
        }
        let old_active: Vec<Rs> = old.iter().filter(|r| r.0.replicas > 0).cloned().collect();
        let steps = logic::plan_old_rs(d, &all, &new, &old_active)?;
        if self.run_steps(d, steps).await? {
            return self.sync_rollout_status(d, &old, Some(&new)).await;
        }
        if logic::is_complete(d, &d.status) {
            self.cleanup(d, &old).await?;
        }
        self.sync_rollout_status(d, &old, Some(&new)).await
    }

    async fn rollout_recreate(&self, d: &mut Deployment, rss: &[Rs]) -> Result<(), String> {
        let (mut new, mut old) = self.get_all(d, rss, false).await?;
        let old_active: Vec<Rs> = old.iter().filter(|r| r.0.replicas > 0).cloned().collect();
        if self
            .run_steps(d, logic::plan_old_rs_recreate(&old_active))
            .await?
        {
            return self.sync_rollout_status(d, &old, new.as_ref()).await;
        }
        if logic::old_pods_running(new.as_ref(), &old, &self.pods_of(&d.namespace, rss)) {
            return self.sync_rollout_status(d, &old, new.as_ref()).await;
        }
        if new.is_none() {
            (new, old) = self.get_all(d, rss, true).await?;
        }
        let new = new.ok_or("no new ReplicaSet after creating it")?;
        self.scale_replica_set(d, &new, d.replicas, false).await?;
        if logic::is_complete(d, &d.status) {
            self.cleanup(d, &old).await?;
        }
        self.sync_rollout_status(d, &old, Some(&new)).await
    }

    /// The pods that are not being deleted, each with the ReplicaSet of `rss` that controls it.
    fn pods_of(&self, ns: &str, rss: &[Rs]) -> Vec<(Rs, Arc<Pod>)> {
        self.pods.with(|s| {
            s.in_namespace_arc(ns)
                .filter(|p| p.metadata.deletion_timestamp.is_none())
                .filter_map(|p| {
                    let c = p.metadata.controller.as_ref()?;
                    let rs = rss
                        .iter()
                        .find(|r| c.kind() == "ReplicaSet" && r.0.uid == c.uid())?;
                    Some((rs.clone(), p.clone()))
                })
                .collect()
        })
    }

    // ---- rollback -------------------------------------------------------------------------

    async fn rollback(&self, d: &mut Deployment, rss: &[Rs]) -> Result<(), String> {
        let (new, old) = self.get_all(d, rss, true).await?;
        let all: Vec<Rs> = old.into_iter().chain(new).collect();
        let mut revision = logic::rollback_to(d).unwrap_or(0);
        if revision == 0 {
            revision = logic::last_revision(&all);
            if revision == 0 {
                return self.rewrite(d, None, d.annotations.clone()).await;
            }
        }
        let Some(target) = all.iter().find(|r| logic::revision(&r.0) == Ok(revision)) else {
            return self.rewrite(d, None, d.annotations.clone()).await;
        };
        let same = target
            .0
            .template
            .as_deref()
            .is_some_and(|t| logic::equal_ignore_hash(&d.template, t));
        if same {
            return self.rewrite(d, None, d.annotations.clone()).await;
        }
        let template = logic::template_from_rs(&target.0)
            .ok_or_else(|| format!("ReplicaSet {} has no readable template", target.0.name))?;
        let annotations =
            logic::annotations_after_rollback(&d.annotations, &logic::annotations_of(&target.0));
        self.rewrite(d, Some(template), annotations).await
    }

    /// Clears the rollback request, optionally replacing the pod template and moving the
    /// annotations to `annotations` (only the keys that differ from the cached ones are touched).
    async fn rewrite(
        &self,
        d: &Deployment,
        template: Option<Value>,
        annotations: BTreeMap<String, String>,
    ) -> Result<(), String> {
        self.write_live(d, "", |live| {
            if let Some(t) = &template {
                live["spec"]["template"] = t.clone();
            }
            let a = &mut live["metadata"]["annotations"];
            if !a.is_object() {
                *a = json!({});
            }
            for k in d
                .annotations
                .keys()
                .filter(|k| !annotations.contains_key(*k))
            {
                a.as_object_mut().unwrap().remove(k);
            }
            for (k, v) in annotations
                .iter()
                .filter(|(k, v)| d.annotations.get(*k) != Some(v))
            {
                a[k] = json!(v);
            }
            a.as_object_mut().unwrap().remove(logic::ROLLBACK_TO);
        })
        .await
    }
}

/// `SetDeploymentRevision`: true if the annotation changed.
fn set_revision(d: &mut Deployment, revision: &str) -> bool {
    if d.annotations
        .get(logic::REVISION)
        .map_or("", String::as_str)
        == revision
    {
        return false;
    }
    d.annotations
        .insert(logic::REVISION.to_owned(), revision.to_owned());
    true
}
