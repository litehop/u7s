//! Keeps each ReplicaSet's (and, through the same code, each ReplicationController's) pods at
//! `spec.replicas`: creates from the pod template, deletes the least useful pods first, adopts
//! matching orphans and releases pods that stopped matching, and reports status.
//!
//! Matches upstream's `replicaset` controller (release-1.37), which `replication` wraps
//! unchanged. The Pod cache is the shared one; there is no owner index, a sync reads the
//! owner's namespace.

pub(crate) mod logic;
pub mod types;

use super::Ctx;
use crate::{
    expectations::Expectations,
    informer::{Config, Event, Informer, Object},
    narrow::Pod,
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use logic::NANOS;
use politeia::HyperApiClient;
use serde_json::Value;
use std::{
    collections::HashSet,
    future::Future,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use types::{Owner, ReplicaSet, ReplicationController};

pub const NAME: &str = "replicaset-controller";
/// Upstream `statusUpdateRetries`: re-GET and re-PUT on a conflicting status write.
const STATUS_UPDATE_RETRIES: usize = 1;
/// Upstream defaults of `--concurrent-replicaset-syncs` and `--concurrent-rc-syncs`.
const WORKERS: usize = 5;
/// Most pods one sync creates or deletes; the rest follow once the watch events arrive.
const BURST_REPLICAS: usize = 500;
const SLOW_START_INITIAL_BATCH: usize = 1;

/// What differs between the two kinds the controller serves.
pub struct Kind {
    pub kind: &'static str,
    pub api_version: &'static str,
    group_path: &'static str,
    resource: &'static str,
    /// Only ReplicaSets have `status.terminatingReplicas`.
    reports_terminating: bool,
}

impl Kind {
    fn collection(&self) -> String {
        format!("{}/{}", self.group_path, self.resource)
    }

    fn path(&self, ns: &str, name: &str) -> String {
        format!(
            "{}/namespaces/{ns}/{}/{name}",
            self.group_path, self.resource
        )
    }
}

pub trait Workload: Object {
    const KIND: Kind;
    fn owner(&self) -> &Owner;
}

impl Workload for ReplicaSet {
    const KIND: Kind = Kind {
        kind: "ReplicaSet",
        api_version: "apps/v1",
        group_path: "/apis/apps/v1",
        resource: "replicasets",
        reports_terminating: true,
    };
    fn owner(&self) -> &Owner {
        &self.0
    }
}

impl Workload for ReplicationController {
    const KIND: Kind = Kind {
        kind: "ReplicationController",
        api_version: "v1",
        group_path: "/api/v1",
        resource: "replicationcontrollers",
        reports_terminating: false,
    };
    fn owner(&self) -> &Owner {
        &self.0
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    run_kind::<ReplicaSet>(ctx, NAME).await
}

pub async fn run_kind<T: Workload>(ctx: Ctx, name: &str) -> Result<(), String> {
    let owners = ctx
        .informers
        .informer::<T>(Config::new(T::KIND.collection()));
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        owners,
        pods,
        queue: workqueue::queue(),
        expect: Expectations::default(),
    });
    c.subscribe();
    c.owners.wait_synced().await?;
    c.pods.wait_synced().await?;
    tracing::info!("{name} started");

    let q = c.queue.clone();
    workqueue::run(q, WORKERS, workqueue::RETRY, |key| {
        let c = c.clone();
        async move { c.sync(&key).await }
    })
    .await;
    Err("work queue closed".into())
}

fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i64
}

fn pod_key(p: &Pod) -> String {
    format!(
        "{}/{}",
        p.metadata.namespace.as_deref().unwrap_or(""),
        p.metadata.name
    )
}

struct Controller<T: Workload, C = Arc<HyperApiClient>> {
    client: C,
    owners: Arc<Informer<T>>,
    pods: Arc<Informer<Pod>>,
    queue: Queue,
    expect: Expectations,
}

impl<T: Workload, C: Send + Sync + 'static> Controller<T, C> {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.owners.subscribe(move |ev| match ev {
            Event::Applied { old, new } => {
                let o = new.owner();
                if old.as_ref().is_some_and(|old| old.owner().uid != o.uid) {
                    // The informer reports a delete-and-recreate under one name as an update.
                    c.expect.delete(&o.key());
                }
                c.queue.add(o.key());
            }
            Event::Deleted(o) => {
                c.expect.delete(&o.owner().key());
                c.queue.add(o.owner().key());
            }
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
    }

    /// The owner a pod's controller reference points at, if it is one of ours.
    fn resolve(&self, ns: &str, pod: &Pod) -> Option<Arc<T>> {
        let r = pod.metadata.controller.as_ref()?;
        if r.kind() != T::KIND.kind {
            return None;
        }
        self.owners
            .get(ns, r.name())
            .filter(|o| o.owner().uid == r.uid())
    }

    /// Owners in the pod's namespace whose selector picks it, to offer an orphan for adoption.
    fn wake_selecting(&self, pod: &Pod) {
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        self.owners.with(|s| {
            for o in s.in_namespace(ns).map(Workload::owner) {
                let selects = o
                    .selector
                    .as_ref()
                    .is_some_and(|sel| !sel.is_empty() && sel.matches(&pod.metadata.labels));
                if selects {
                    self.queue.add(o.key());
                }
            }
        });
    }

    fn add_pod(&self, pod: &Pod) {
        if pod.metadata.deletion_timestamp.is_some() {
            // Restarting into a pod already being deleted must not count as a creation.
            return self.delete_pod(pod);
        }
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        if pod.metadata.controller.is_some() {
            if let Some(o) = self.resolve(ns, pod) {
                let key = o.owner().key();
                self.expect.creation_observed(&key);
                self.queue.add(key);
            }
        } else {
            self.wake_selecting(pod);
        }
    }

    fn update_pod(&self, old: &Pod, cur: &Pod) {
        let label_changed = old.metadata.labels != cur.metadata.labels;
        if cur.metadata.deletion_timestamp.is_some() {
            // A graceful delete is first an update that sets the timestamp; replace the pod now.
            self.delete_pod(cur);
            if label_changed {
                self.delete_pod(old);
            }
            return;
        }
        let ns = cur.metadata.namespace.as_deref().unwrap_or("");
        let ref_changed = old.metadata.controller != cur.metadata.controller;
        if ref_changed && old.metadata.controller.is_some() {
            if let Some(o) = self.resolve(ns, old) {
                self.queue.add(o.owner().key());
            }
        }
        if cur.metadata.controller.is_some() {
            if let Some(o) = self.resolve(ns, cur) {
                let o = o.owner();
                self.queue.add(o.key());
                if !logic::is_ready(old) && logic::is_ready(cur) && o.min_ready_seconds > 0 {
                    self.queue
                        .add_after(o.key(), Duration::from_secs(o.min_ready_seconds as u64));
                }
            }
        } else if label_changed || ref_changed {
            self.wake_selecting(cur);
        }
    }

    fn delete_pod(&self, pod: &Pod) {
        if pod.metadata.controller.is_none() {
            return;
        }
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        if let Some(o) = self.resolve(ns, pod) {
            let key = o.owner().key();
            self.expect.deletion_observed(&key, &pod_key(pod));
            self.queue.add(key);
        }
    }
}

impl<T: Workload> Controller<T> {
    async fn sync(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(cached) = self.owners.get(ns, name) else {
            self.expect.delete(key);
            return Ok(());
        };
        let owner = cached.owner();
        let needs_sync = self.expect.satisfied(key);
        let Some(selector) = &owner.selector else {
            tracing::warn!("{} {key} has no usable pod selector", T::KIND.kind);
            return Ok(());
        };

        let candidates: Vec<Arc<Pod>> = self.pods.with(|s| {
            s.in_namespace_arc(ns)
                .filter(|p| match &p.metadata.controller {
                    None => true,
                    Some(c) => {
                        c.kind() == T::KIND.kind && c.name() == owner.name && c.uid() == owner.uid
                    }
                })
                .cloned()
                .collect()
        });
        let active: Vec<_> = candidates
            .iter()
            .filter(|p| logic::is_active(p))
            .cloned()
            .collect();
        let claimed = self.claim_pods(owner, selector, active).await?;

        let terminating = T::KIND.reports_terminating.then(|| {
            candidates
                .iter()
                .filter(|p| {
                    logic::is_terminating(p)
                        && p.metadata
                            .controller
                            .as_ref()
                            .is_some_and(|c| c.uid() == owner.uid)
                        && selector.matches(&p.metadata.labels)
                })
                .count() as i32
        });

        let manage_error = if needs_sync && !owner.deleting {
            self.manage_replicas(key, owner, &claimed).await.err()
        } else {
            None
        };
        let eval_ns = now_ns();
        let status = logic::calculate_status(
            owner,
            &claimed,
            terminating,
            manage_error.as_deref(),
            eval_ns,
            &super::pod_gc::rfc3339_now(),
        );
        if logic::status_needs_update(owner, &status) {
            self.update_status(owner, &status).await?;
        }
        if let Some(e) = manage_error {
            return Err(e);
        }
        if owner.min_ready_seconds > 0 && status.ready_replicas != status.available_replicas {
            let wait = logic::next_availability_check(
                &claimed,
                owner.min_ready_seconds,
                eval_ns,
                now_ns(),
            )
            .unwrap_or(i64::from(owner.min_ready_seconds) * NANOS);
            self.queue
                .add_after(key.to_owned(), Duration::from_nanos(wait as u64));
        }
        Ok(())
    }

    /// Adopts matching orphans and releases pods that no longer match; returns the pods the
    /// owner controls and selects. An adoption first re-reads the owner live, so a ReplicaSet
    /// that is being deleted never takes in pods the garbage collector is about to orphan.
    async fn claim_pods(
        &self,
        owner: &Owner,
        selector: &types::Selector,
        pods: Vec<Arc<Pod>>,
    ) -> Result<Vec<Arc<Pod>>, String> {
        let mut claimed = Vec::new();
        let mut errors = Vec::new();
        let mut can_adopt: Option<Result<(), String>> = None;
        for pod in pods {
            let uid = pod.metadata.uid.as_deref().unwrap_or("");
            let path = format!(
                "/api/v1/namespaces/{}/pods/{}",
                owner.namespace, pod.metadata.name
            );
            match logic::claim(owner, selector, &pod) {
                logic::Claim::Keep => claimed.push(pod),
                logic::Claim::Ignore => {}
                logic::Claim::Adopt => {
                    let ok = match &can_adopt {
                        Some(r) => r.clone(),
                        None => {
                            let r = self.recheck_owner(owner).await;
                            can_adopt = Some(r.clone());
                            r
                        }
                    };
                    if let Err(e) = ok {
                        errors.push(format!(
                            "can't adopt Pod {}/{} ({uid}): {e}",
                            owner.namespace, pod.metadata.name
                        ));
                        continue;
                    }
                    let patch = logic::adopt_patch(owner, T::KIND.api_version, T::KIND.kind, uid);
                    match self.patch_pod(&path, &patch, false).await {
                        Ok(_) => claimed.push(pod),
                        Err(e) => errors.push(e),
                    }
                }
                logic::Claim::Release => {
                    if let Err(e) = self
                        .patch_pod(&path, &logic::release_patch(owner, uid), true)
                        .await
                    {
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

    async fn recheck_owner(&self, owner: &Owner) -> Result<(), String> {
        let path = T::KIND.path(&owner.namespace, &owner.name);
        let fresh = get_json(&self.client, &path)
            .await?
            .ok_or_else(|| format!("original {} {} is gone", T::KIND.kind, owner.key()))?;
        let uid = fresh["metadata"]["uid"].as_str().unwrap_or("");
        if uid != owner.uid {
            return Err(format!(
                "original {} {} is gone: got uid {uid}, wanted {}",
                T::KIND.kind,
                owner.key(),
                owner.uid
            ));
        }
        match fresh["metadata"]["deletionTimestamp"].as_str() {
            Some(t) => Err(format!("{} has just been deleted at {t}", owner.key())),
            None => Ok(()),
        }
    }

    /// A strategic merge patch. A release tolerates a pod that is gone or was replaced (404,
    /// 422); a failed adoption is an error, so the pod is never counted as owned.
    async fn patch_pod(&self, path: &str, patch: &Value, release: bool) -> Result<(), String> {
        let (st, body) = self
            .client
            .request_with_content_type(
                Method::PATCH,
                path,
                Some(patch.to_string()),
                "application/strategic-merge-patch+json",
            )
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        patch_outcome(path, st, &body, release)
    }

    async fn manage_replicas(
        &self,
        key: &str,
        owner: &Owner,
        active: &[Arc<Pod>],
    ) -> Result<(), String> {
        let diff = active.len() as i64 - i64::from(owner.replicas);
        if diff < 0 {
            let n = (-diff as usize).min(BURST_REPLICAS);
            self.expect.expect_creations(key, n);
            tracing::debug!("{key}: too few replicas, creating {n}");
            let create = pod_from_template(owner, &T::KIND);
            let path = format!("/api/v1/namespaces/{}/pods", owner.namespace);
            let client = self.client.clone();
            let (created, err) = slow_start_batch(n, SLOW_START_INITIAL_BATCH, || {
                let (client, path, body) = (client.clone(), path.clone(), create.clone());
                async move { create_pod(&client, &path, body?).await }
            })
            .await;
            settle_creates(&self.expect, key, n, created);
            return err.map_or(Ok(()), Err);
        }
        if diff > 0 {
            let n = (diff as usize).min(BURST_REPLICAS);
            tracing::debug!("{key}: too many replicas, deleting {n}");
            let related = self.related_pods(owner);
            let victims = logic::pods_to_delete(active.to_vec(), &related, n, now_ns());
            self.expect
                .expect_deletions(key, victims.iter().map(|p| pod_key(p)));
            let mut set = tokio::task::JoinSet::new();
            for p in &victims {
                let (client, ns, name) = (
                    self.client.clone(),
                    owner.namespace.clone(),
                    p.metadata.name.to_string(),
                );
                set.spawn(async move {
                    let r = delete_pod(&client, &ns, &name).await;
                    (format!("{ns}/{name}"), r)
                });
            }
            let mut first_error = None;
            while let Some(done) = set.join_next().await {
                let (pod, r) = done.map_err(|e| format!("delete task: {e}"))?;
                if let Some(e) = settle_delete(&self.expect, key, &pod, r) {
                    first_error.get_or_insert(e);
                }
            }
            return first_error.map_or(Ok(()), Err);
        }
        Ok(())
    }

    /// Pods selected by any sibling (same controller) owner: the basis of the node ranking, so
    /// scale-down also spreads pods of the sibling ReplicaSets of one Deployment.
    fn related_pods(&self, owner: &Owner) -> Vec<Arc<Pod>> {
        let Some(parent) = &owner.owner_uid else {
            return Vec::new();
        };
        let siblings: Vec<_> = self.owners.with(|s| {
            s.iter()
                .map(Workload::owner)
                .filter(|o| o.owner_uid.as_ref() == Some(parent))
                .map(|o| (o.namespace.clone(), o.selector.clone()))
                .collect()
        });
        let mut seen = HashSet::new();
        let mut related = Vec::new();
        for (ns, selector) in siblings {
            let Some(selector) = selector else { continue };
            self.pods.with(|s| {
                for p in s.in_namespace_arc(&ns) {
                    if selector.matches(&p.metadata.labels) && seen.insert(p.metadata.uid.clone()) {
                        related.push(p.clone());
                    }
                }
            });
        }
        related
    }

    /// Writes `status` onto the live object: a GET first, because the cache holds only the
    /// fields the controller reads.
    async fn update_status(&self, owner: &Owner, status: &types::Status) -> Result<(), String> {
        let path = T::KIND.path(&owner.namespace, &owner.name);
        let url = format!("{path}/status");
        let (client, url_ref) = (&self.client, &url);
        put_status(
            &url,
            owner,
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

/// GETs the live object and PUTs `status` onto it, repeating the pair once on a conflict.
async fn put_status<G, GF, P, PF>(
    url: &str,
    owner: &Owner,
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
        if live["metadata"]["uid"].as_str().unwrap_or("") != owner.uid {
            return Ok(());
        }
        live["status"] = logic::status_json(status, owner.generation);
        let (st, body) = put(live).await?;
        if st.is_success() || st == StatusCode::NOT_FOUND {
            return Ok(());
        }
        attempt += 1;
        if st != StatusCode::CONFLICT || attempt > STATUS_UPDATE_RETRIES {
            return Err(api_error(&format!("PUT {url}"), st, &body));
        }
    }
}

fn pod_from_template(owner: &Owner, kind: &Kind) -> Result<String, String> {
    logic::pod_from_template(owner, kind.api_version, kind.kind).map(|v| v.to_string())
}

/// Runs `f` `count` times in batches of 1, 2, 4, ... and stops after the first batch with a
/// failure, so a systematic error (quota, admission) costs one request instead of hundreds.
/// Returns how many calls succeeded and the first error.
pub(crate) async fn slow_start_batch<F, Fut>(
    count: usize,
    initial: usize,
    f: F,
) -> (usize, Option<String>)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    let (mut remaining, mut successes) = (count, 0);
    let mut batch = remaining.min(initial);
    while batch > 0 {
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..batch {
            set.spawn(f());
        }
        let mut first_error = None;
        while let Some(done) = set.join_next().await {
            match done {
                Ok(Ok(())) => successes += 1,
                Ok(Err(e)) => {
                    first_error.get_or_insert(e);
                }
                Err(e) => {
                    first_error.get_or_insert(format!("create task: {e}"));
                }
            }
        }
        if first_error.is_some() {
            return (successes, first_error);
        }
        remaining -= batch;
        batch = remaining.min(2 * batch);
    }
    (successes, None)
}

/// A namespace that is being deleted rejects every pod, so that is not a failure to report.
pub(crate) fn namespace_terminating(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v["details"]["causes"]
                .as_array()
                .map(|c| c.iter().any(|c| c["reason"] == "NamespaceTerminating"))
        })
        .unwrap_or(false)
}

/// The apiserver's own message where there is one, as upstream surfaces it in the owner's
/// `ReplicaFailure` condition.
pub(crate) fn api_error(what: &str, st: StatusCode, body: &str) -> String {
    match serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned))
    {
        Some(m) => m,
        None => format!("{what}: HTTP {st}: {body}"),
    }
}

pub(crate) fn patch_outcome(
    path: &str,
    st: StatusCode,
    body: &str,
    release: bool,
) -> Result<(), String> {
    let gone = st == StatusCode::NOT_FOUND || st == StatusCode::UNPROCESSABLE_ENTITY;
    if st.is_success() || (release && gone) {
        Ok(())
    } else {
        Err(api_error(&format!("PATCH {path}"), st, body))
    }
}

/// Creates never attempted will not show up on the watch, so nothing is waiting for them.
pub(crate) fn settle_creates(expect: &Expectations, key: &str, wanted: usize, created: usize) {
    for _ in created..wanted {
        expect.creation_observed(key);
    }
}

/// A delete that was already a 404 or failed will never be reported by the watch; returns the
/// failure, if any.
pub(crate) fn settle_delete(
    expect: &Expectations,
    key: &str,
    pod: &str,
    result: Result<bool, String>,
) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => {
            expect.deletion_observed(key, pod);
            None
        }
        Err(e) => {
            expect.deletion_observed(key, pod);
            Some(e)
        }
    }
}

pub(crate) async fn create_pod(
    client: &HyperApiClient,
    path: &str,
    body: String,
) -> Result<(), String> {
    let (st, resp) = client
        .request(Method::POST, path, Some(body))
        .await
        .map_err(|e| format!("POST {path}: {e:#}"))?;
    if st.is_success() || namespace_terminating(&resp) {
        Ok(())
    } else {
        Err(api_error(&format!("POST {path}"), st, &resp))
    }
}

/// Whether the pod was deleted; `false` if it was already gone.
pub(crate) async fn delete_pod(
    client: &HyperApiClient,
    ns: &str,
    name: &str,
) -> Result<bool, String> {
    let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
    let (st, body) = client
        .request(Method::DELETE, &path, None)
        .await
        .map_err(|e| format!("DELETE {path}: {e:#}"))?;
    if st.is_success() {
        Ok(true)
    } else if st == StatusCode::NOT_FOUND {
        Ok(false)
    } else {
        Err(format!(
            "unable to delete pods: {}",
            api_error(&format!("DELETE {path}"), st, &body)
        ))
    }
}

pub(crate) async fn get_json(client: &HyperApiClient, path: &str) -> Result<Option<Value>, String> {
    let (st, body) = client
        .request(Method::GET, path, None)
        .await
        .map_err(|e| format!("GET {path}: {e:#}"))?;
    if st == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !st.is_success() {
        return Err(format!("GET {path}: HTTP {st}: {body}"));
    }
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| format!("GET {path}: {e}"))
}

#[cfg(test)]
mod tests;
