//! Runs each Job to completion: keeps `parallelism` pods running until `completions` have
//! succeeded, retries failures up to `backoffLimit` (or per index), applies the pod failure and
//! success policies, enforces `activeDeadlineSeconds` and `suspend`, and accounts every finished
//! pod exactly once through the `batch.kubernetes.io/job-tracking` finalizer and
//! `status.uncountedTerminatedPods`.
//!
//! Matches upstream's `job` controller (release-1.37). The Job cache holds only what routes a
//! pod to its Job; a sync reads the live Job, so the counters it extends are never a stale
//! copy, and the pods come from the shared Pod cache.

pub(crate) mod logic;
pub mod types;

use super::{
    replicaset::{
        api_error, create_pod, delete_pod, get_json,
        logic::{claim_by, is_ready, Claim},
        patch_outcome, settle_creates, settle_delete, slow_start_batch,
    },
    Ctx,
};
use crate::{
    controllers::replicaset::types::Selector,
    expectations::Expectations,
    informer::{Config, Event, Informer},
    narrow::{Job, Pod},
    workqueue::{self, Queue, Retry},
};
use hyper::{Method, StatusCode};
use logic::{pod_key, uid_of, Backoff, Eval, Manage};
use politeia::HyperApiClient;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use types::{Condition, Live, SUCCESS_CRITERIA_MET, SUSPENDED};

pub const NAME: &str = "job-controller";
/// Upstream default of `--concurrent-job-syncs`.
const WORKERS: usize = 5;
/// Pod events and status updates wake a Job after this, so a burst of them is one sync.
const BATCH_PERIOD: Duration = Duration::from_secs(1);
/// Upstream: per-item exponential from 1 s to 1 min.
const RETRY: Retry = Retry {
    base: Duration::from_secs(1),
    max: Duration::from_secs(60),
    qps: 1e9,
    burst: 1e9,
};
const SLOW_START_INITIAL_BATCH: usize = 1;
const STRATEGIC_MERGE: &str = "application/strategic-merge-patch+json";

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let jobs = ctx
        .informers
        .informer::<Job>(Config::new("/apis/batch/v1/jobs"));
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        jobs,
        pods,
        queue: workqueue::queue(),
        orphans: workqueue::queue(),
        sweeps: Mutex::default(),
        expect: Expectations::default(),
        finalizers: FinalizerExpectations::default(),
        backoffs: Mutex::default(),
    });
    c.subscribe();
    c.jobs.wait_synced().await?;
    c.pods.wait_synced().await?;
    tracing::info!("{NAME} started");

    let (a, b) = (c.clone(), c.clone());
    let syncs = workqueue::run(c.queue.clone(), WORKERS, RETRY, move |key| {
        let c = a.clone();
        async move { c.sync(&key).await }
    });
    let orphans = workqueue::run(c.orphans.clone(), WORKERS, RETRY, move |key| {
        let c = b.clone();
        async move { c.sync_orphan(&key).await }
    });
    tokio::select! {
        never = syncs => match never {},
        never = orphans => match never {},
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn job_key(j: &Job) -> String {
    format!("{}/{}", j.namespace, j.name)
}

/// The pods whose tracking finalizer removal a Job has asked for and not yet seen, so the
/// next sync does not count them again or ask again.
#[derive(Default)]
struct FinalizerExpectations(Mutex<HashMap<String, HashSet<String>>>);

impl FinalizerExpectations {
    fn expect_removed(&self, key: &str, uids: impl IntoIterator<Item = String>) {
        self.0
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .extend(uids);
    }

    fn removal_observed(&self, key: &str, uid: &str) {
        let mut all = self.0.lock().unwrap();
        if let Some(set) = all.get_mut(key) {
            set.remove(uid);
            if set.is_empty() {
                all.remove(key);
            }
        }
    }

    fn expected(&self, key: &str) -> HashSet<String> {
        self.0.lock().unwrap().get(key).cloned().unwrap_or_default()
    }

    fn delete(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }
}

struct Controller {
    client: Arc<HyperApiClient>,
    jobs: Arc<Informer<Job>>,
    pods: Arc<Informer<Pod>>,
    queue: Queue,
    /// Pods that may still carry a finalizer of a Job that no longer counts them: `pod\0ns/name`,
    /// or `sel\0<job uid>` for every pod a finished or deleted Job selected.
    orphans: Queue,
    sweeps: Mutex<HashMap<String, (String, Selector)>>,
    expect: Expectations,
    finalizers: FinalizerExpectations,
    backoffs: Mutex<HashMap<String, Backoff>>,
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.jobs.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.queue.add(job_key(new)),
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_job(old, new),
            Event::Deleted(j) => c.delete_job(j),
        });
        let c = self.clone();
        self.pods.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.add_pod(new),
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_pod(old, new),
            Event::Deleted(p) => c.delete_pod(p, true),
        });
    }

    fn batched(&self, key: String) {
        self.queue.add_after(key, BATCH_PERIOD);
    }

    fn forget(&self, key: &str) {
        self.expect.delete(key);
        self.finalizers.delete(key);
        self.backoffs.lock().unwrap().remove(key);
    }

    fn update_job(&self, old: &Job, new: &Job) {
        let key = job_key(new);
        if old.uid != new.uid {
            self.forget(&key);
        }
        if new.finished.is_some() {
            self.sweep(new);
            return;
        }
        if new.generation == old.generation {
            self.batched(key.clone());
        } else {
            self.queue.add(key.clone());
        }
        if let (Some(start), Some(ads)) = (new.start_time, new.active_deadline_seconds) {
            if old.active_deadline_seconds != Some(ads) {
                let left = ads * 1000 - (now_ms() - start * 1000);
                self.queue
                    .add_after(key, Duration::from_millis(left.max(0) as u64));
            }
        }
    }

    fn delete_job(&self, job: &Job) {
        let key = job_key(job);
        self.queue.add(key.clone());
        self.forget(&key);
        self.sweep(job);
    }

    /// Asks for every pod the Job selected to be checked for a finalizer nobody will count.
    fn sweep(&self, job: &Job) {
        let Some(selector) = &job.selector else {
            return;
        };
        self.sweeps
            .lock()
            .unwrap()
            .insert(job.uid.clone(), (job.namespace.clone(), selector.clone()));
        self.orphans.add(format!("sel\0{}", job.uid));
    }

    fn orphan_pod(&self, pod: &Pod) {
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        self.orphans.add(format!("pod\0{ns}/{}", pod.metadata.name));
    }

    /// The Job a pod's controller reference points at, if it is a live one.
    fn resolve(&self, pod: &Pod) -> Option<Arc<Job>> {
        let r = pod.metadata.controller.as_ref()?;
        if r.kind() != "Job" {
            return None;
        }
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        self.jobs.get(ns, r.name()).filter(|j| j.uid == r.uid())
    }

    /// Jobs whose selector picks the pod, to offer an orphan for adoption.
    fn selecting(&self, pod: &Pod) -> Vec<String> {
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        self.jobs.with(|s| {
            s.in_namespace(ns)
                .filter(|j| {
                    j.selector
                        .as_ref()
                        .is_some_and(|sel| !sel.is_empty() && sel.matches(&pod.metadata.labels))
                })
                .map(job_key)
                .collect()
        })
    }

    fn add_pod(&self, pod: &Pod) {
        if pod.metadata.deletion_timestamp.is_some() {
            // Restarting into a pod already being deleted must not count as a creation.
            return self.delete_pod(pod, false);
        }
        if pod.metadata.controller.is_some() {
            if let Some(job) = self.resolve(pod) {
                let key = job_key(&job);
                self.expect.creation_observed(&key);
                self.batched(key);
            }
            return;
        }
        if pod.metadata.job_finalizer {
            self.orphan_pod(pod);
        }
        for key in self.selecting(pod) {
            self.batched(key);
        }
    }

    fn update_pod(&self, old: &Pod, cur: &Pod) {
        if cur.metadata.deletion_timestamp.is_some() {
            // A graceful delete is first an update that sets the timestamp; replace the pod now.
            return self.delete_pod(cur, false);
        }
        // The finalizer may have been added and removed again for a new owner between two
        // events, so it is judged on the current pod alone.
        let finalizer_removed = !cur.metadata.job_finalizer;
        let ref_changed = old.metadata.controller != cur.metadata.controller;
        if ref_changed && old.metadata.controller.is_some() {
            if let Some(job) = self.resolve(old) {
                let key = job_key(&job);
                if finalizer_removed {
                    self.finalizers.removal_observed(&key, uid_of(cur));
                }
                self.batched(key);
            }
        }
        if cur.metadata.controller.is_some() {
            if let Some(job) = self.resolve(cur) {
                let key = job_key(&job);
                if finalizer_removed {
                    self.finalizers.removal_observed(&key, uid_of(cur));
                }
                self.batched(key);
            }
            return;
        }
        if cur.metadata.job_finalizer {
            self.orphan_pod(cur);
        }
        if old.metadata.labels != cur.metadata.labels || ref_changed {
            for key in self.selecting(cur) {
                self.batched(key);
            }
        }
    }

    /// `final_` is false for the update that only sets the deletion timestamp.
    fn delete_pod(&self, pod: &Pod, final_: bool) {
        let has_finalizer = pod.metadata.job_finalizer;
        if pod.metadata.controller.is_none() {
            if has_finalizer {
                self.orphan_pod(pod);
            }
            return;
        }
        let Some(job) = self.resolve(pod).filter(|j| j.finished.is_none()) else {
            // No sync will remove this finalizer.
            if has_finalizer {
                self.orphan_pod(pod);
            }
            return;
        };
        let key = job_key(&job);
        self.expect.deletion_observed(&key, &pod_key(pod));
        if final_ || !has_finalizer {
            self.finalizers.removal_observed(&key, uid_of(pod));
        }
        self.batched(key);
    }

    async fn sync_orphan(&self, key: &str) -> Result<(), String> {
        if let Some(pod) = key.strip_prefix("pod\0") {
            let (ns, name) = pod.split_once('/').ok_or(format!("bad key {key:?}"))?;
            return self.release_orphan(ns, name).await;
        }
        let uid = key
            .strip_prefix("sel\0")
            .ok_or(format!("bad key {key:?}"))?;
        let Some((ns, selector)) = self.sweeps.lock().unwrap().get(uid).cloned() else {
            return Ok(());
        };
        let names: Vec<String> = self.pods.with(|s| {
            s.in_namespace(&ns)
                .filter(|p| selector.matches(&p.metadata.labels))
                .map(|p| p.metadata.name.to_string())
                .collect()
        });
        let mut errors = Vec::new();
        for name in names {
            if let Err(e) = self.release_orphan(&ns, &name).await {
                errors.push(e);
            }
        }
        if errors.is_empty() {
            self.sweeps.lock().unwrap().remove(uid);
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// Removes the tracking finalizer from a pod no running Job counts any more.
    async fn release_orphan(&self, ns: &str, name: &str) -> Result<(), String> {
        let Some(pod) = self.pods.get(ns, name) else {
            return Ok(());
        };
        let controller = pod
            .metadata
            .controller
            .as_ref()
            .map(|c| (c.api_version(), c.kind()));
        let job = pod.metadata.controller.as_ref().and_then(|c| {
            let j = self.jobs.get(ns, c.name()).filter(|j| j.uid == c.uid())?;
            Some((j.finished.is_some(), j.externally_managed))
        });
        if pod.metadata.job_finalizer && logic::orphan_finalizer_should_go(controller, job) {
            patch_finalizer(&self.client, ns, name).await?;
        }
        Ok(())
    }

    async fn sync(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(cached) = self.jobs.get(ns, name) else {
            self.forget(key);
            return Ok(());
        };
        if cached.externally_managed {
            return Ok(());
        }
        let path = job_path(ns, name);
        let Some(raw) = get_json(&self.client, &path).await? else {
            self.forget(key);
            return Ok(());
        };
        let job = Live::parse(raw)?;
        if job.spec.externally_managed() {
            return Ok(());
        }
        if job.status.finished() {
            self.backoffs.lock().unwrap().remove(key);
            return Ok(());
        }
        if job.spec.unknown_completion_mode() {
            tracing::warn!("Job {key}: unknown completion mode, skipped");
            return Ok(());
        }
        let Some(selector) = job.selector.clone() else {
            tracing::warn!("Job {key} has no usable pod selector");
            return Ok(());
        };

        // Read before listing pods: a creation that lands in between must not be missed.
        let satisfied = self.expect.satisfied(key);
        let pods = self.pods_for_job(&job, &selector).await?;
        let old_backoff = self
            .backoffs
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or_default();
        let mut e = Eval::new(
            job,
            pods,
            &old_backoff,
            self.finalizers.expected(key),
            now_ms(),
        );
        if let Some(ms) = e.deadline_in_ms {
            self.queue
                .add_after(key.to_owned(), Duration::from_millis(ms.max(0) as u64));
        }

        let mut active = e.active_pods.len() as i32;
        let mut manage_err = None;
        let mut suspend_changed = false;
        if e.finished.is_some() {
            let (deleted_ready, deleted, err) =
                self.delete_active_pods(&e.job, &e.active_pods).await;
            if deleted != active || !satisfied {
                // Pods are still being deleted or not yet in the cache: not finished yet.
                e.finished = None;
            }
            active -= deleted;
            e.terminating += deleted;
            e.ready -= deleted_ready;
            manage_err = err;
        } else {
            let mut managed = false;
            if satisfied && !e.job.deleting {
                (active, manage_err) = self.manage_job(key, &mut e).await;
                managed = true;
            }
            let complete = match e.job.spec.completions {
                None => e.succeeded > 0 && active == 0,
                Some(c) => e.succeeded >= c && active == 0,
            };
            if complete {
                e.finished = Some(Condition::new(
                    SUCCESS_CRITERIA_MET,
                    "True",
                    "CompletionsReached",
                    "Reached expected number of succeeded pods",
                    e.now(),
                ));
            } else if managed {
                suspend_changed = self.sync_suspended_condition(&mut e);
            }
        }

        let needs_flush = suspend_changed
            || active != e.job.status.active
            || e.job.status.ready != Some(e.ready)
            || e.job.status.terminating != Some(e.terminating);
        e.job.status.active = active;
        e.job.status.ready = Some(e.ready.max(0));
        e.job.status.terminating = Some(e.terminating);
        self.track(key, &mut e, needs_flush)
            .await
            .map_err(|err| format!("tracking status: {err}"))?;
        manage_err.map_or(Ok(()), Err)
    }

    /// Records suspension in the `Suspended` condition and restarts the active-deadline clock on
    /// every change, since a suspended Job is not running.
    fn sync_suspended_condition(&self, e: &mut Eval) -> bool {
        let now = e.now();
        let (status, reason, message) = if e.job.spec.suspended() {
            ("True", "JobSuspended", "Job suspended")
        } else {
            ("False", "JobResumed", "Job resumed")
        };
        let changed = logic::ensure_condition(
            &mut e.job.status.conditions,
            SUSPENDED,
            status,
            reason,
            message,
            now,
        );
        if changed {
            e.job.status.start_time = (!e.job.spec.suspended()).then_some(now);
        }
        changed
    }

    /// Adopts matching orphans, releases pods that stopped matching, and returns the pods the
    /// Job controls. An adoption first re-reads the Job, so a Job that is being deleted never
    /// takes in pods the garbage collector is about to orphan.
    async fn pods_for_job(&self, job: &Live, selector: &Selector) -> Result<Vec<Arc<Pod>>, String> {
        let candidates: Vec<Arc<Pod>> = self.pods.with(|s| {
            s.in_namespace_arc(&job.namespace)
                .filter(|p| match &p.metadata.controller {
                    None => true,
                    Some(c) => c.kind() == "Job" && c.uid() == job.uid,
                })
                .cloned()
                .collect()
        });
        let mut claimed = Vec::new();
        let mut errors = Vec::new();
        let mut can_adopt: Option<Result<(), String>> = None;
        for pod in candidates {
            let uid = uid_of(&pod).to_owned();
            let path = format!(
                "/api/v1/namespaces/{}/pods/{}",
                job.namespace, pod.metadata.name
            );
            let claim = claim_by(
                (&job.uid, job.deleting),
                selector.matches(&pod.metadata.labels),
                pod.metadata.controller.as_ref().map(|c| c.uid()),
                pod.metadata.deletion_timestamp.is_some(),
            );
            match claim {
                Claim::Keep => claimed.push(pod),
                Claim::Ignore => {}
                Claim::Adopt => {
                    let ok = match &can_adopt {
                        Some(r) => r.clone(),
                        None => {
                            let r = self.recheck_job(job).await;
                            can_adopt = Some(r.clone());
                            r
                        }
                    };
                    if let Err(e) = ok {
                        errors.push(format!(
                            "can't adopt Pod {}/{} ({uid}): {e}",
                            job.namespace, pod.metadata.name
                        ));
                        continue;
                    }
                    match self
                        .patch_pod(&path, &logic::adopt_patch(job, &uid), false)
                        .await
                    {
                        Ok(()) => {
                            let mut p = (*pod).clone();
                            p.metadata.job_finalizer = true;
                            claimed.push(Arc::new(p));
                        }
                        Err(e) => errors.push(e),
                    }
                }
                Claim::Release => {
                    if let Err(e) = self
                        .patch_pod(&path, &logic::release_patch(job, &uid), true)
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

    async fn recheck_job(&self, job: &Live) -> Result<(), String> {
        let fresh = get_json(&self.client, &job_path(&job.namespace, &job.name))
            .await?
            .ok_or_else(|| format!("original Job {} is gone", job.key()))?;
        let uid = fresh["metadata"]["uid"].as_str().unwrap_or("");
        if uid != job.uid {
            return Err(format!(
                "original Job {} is gone: got uid {uid}, wanted {}",
                job.key(),
                job.uid
            ));
        }
        match fresh["metadata"]["deletionTimestamp"].as_str() {
            Some(t) => Err(format!("{} has just been deleted at {t}", job.key())),
            None => Ok(()),
        }
    }

    /// A release tolerates a pod that is gone or was replaced (404, 422); a failed adoption is
    /// an error, so the pod is never counted as owned.
    async fn patch_pod(&self, path: &str, patch: &Value, release: bool) -> Result<(), String> {
        let (st, body) = self
            .client
            .request_with_content_type(
                Method::PATCH,
                path,
                Some(patch.to_string()),
                STRATEGIC_MERGE,
            )
            .await
            .map_err(|e| format!("PATCH {path}: {e:#}"))?;
        patch_outcome(path, st, &body, release)
    }

    /// Upstream `manageJob`: creates or deletes pods toward the wanted number. Returns the
    /// active count afterwards and the first failure.
    async fn manage_job(&self, key: &str, e: &mut Eval) -> (i32, Option<String>) {
        let mut active = e.active_pods.len() as i32;
        match e.plan_manage() {
            Manage::Nothing => (active, None),
            Manage::Wait(ms) => {
                let wait = Duration::from_millis(ms as u64).max(BATCH_PERIOD);
                self.queue.add_after(key.to_owned(), wait);
                (active, None)
            }
            Manage::Delete(pods) if pods.is_empty() => (active, None),
            Manage::Delete(pods) => {
                self.expect
                    .expect_deletions(key, pods.iter().map(|p| pod_key(p)));
                let (ready, removed, err) = self.delete_job_pods(key, &e.job, &pods).await;
                active -= removed;
                e.terminating += removed;
                e.ready -= ready;
                (active, err)
            }
            Manage::Create(slots) => {
                let bodies: Result<VecDeque<String>, String> = slots
                    .iter()
                    .map(|ix| {
                        let replacing = ix.and_then(|i| e.delayed_deletion.get(&i).cloned());
                        logic::pod_from_template(&e.job, *ix, replacing.as_deref())
                            .map(|v| v.to_string())
                    })
                    .collect();
                let bodies = match bodies {
                    Ok(b) => b,
                    Err(err) => return (active, Some(err)),
                };
                let n = bodies.len();
                self.expect.expect_creations(key, n);
                let bodies = Arc::new(Mutex::new(bodies));
                let path = format!("/api/v1/namespaces/{}/pods", e.job.namespace);
                let client = self.client.clone();
                let (created, err) = slow_start_batch(n, SLOW_START_INITIAL_BATCH, || {
                    let (client, path, bodies) = (client.clone(), path.clone(), bodies.clone());
                    async move {
                        let body = bodies
                            .lock()
                            .unwrap()
                            .pop_front()
                            .ok_or("no pod body left")?;
                        create_pod(&client, &path, body).await
                    }
                })
                .await;
                settle_creates(&self.expect, key, n, created);
                (active + created as i32, err)
            }
        }
    }

    /// Deletes pods that are surplus. Each loses its finalizer first, so nothing counts them.
    /// Returns how many ready pods and how many pods were removed, and the first failure.
    async fn delete_job_pods(
        &self,
        key: &str,
        job: &Live,
        pods: &[Arc<Pod>],
    ) -> (i32, i32, Option<String>) {
        let mut set = tokio::task::JoinSet::new();
        for pod in pods {
            let (client, ns, pod) = (self.client.clone(), job.namespace.clone(), pod.clone());
            set.spawn(async move {
                let name = pod.metadata.name.to_string();
                let result = async {
                    if pod.metadata.job_finalizer
                        && !patch_finalizer(&client, &ns, &name)
                            .await
                            .map_err(|e| format!("removing completion finalizer: {e}"))?
                    {
                        return Ok(false);
                    }
                    delete_pod(&client, &ns, &name).await
                }
                .await;
                (pod_key(&pod), is_ready(&pod), result)
            });
        }
        let (mut ready, mut removed, mut first_error) = (0, 0, None);
        while let Some(done) = set.join_next().await {
            let (pod, was_ready, result) = match done {
                Ok(d) => d,
                Err(e) => {
                    first_error.get_or_insert(format!("delete task: {e}"));
                    continue;
                }
            };
            let ok = result.is_ok();
            if let Some(e) = settle_delete(&self.expect, key, &pod, result) {
                first_error.get_or_insert(e);
            }
            if ok {
                removed += 1;
                ready += i32::from(was_ready);
            }
        }
        (ready, removed, first_error)
    }

    /// Deletes the active pods of a Job that is finished, keeping their finalizers so the
    /// failures are still counted.
    async fn delete_active_pods(
        &self,
        job: &Live,
        pods: &[Arc<Pod>],
    ) -> (i32, i32, Option<String>) {
        let mut set = tokio::task::JoinSet::new();
        for pod in pods {
            let (client, ns, pod) = (self.client.clone(), job.namespace.clone(), pod.clone());
            set.spawn(async move {
                let r = delete_pod(&client, &ns, &pod.metadata.name).await;
                (is_ready(&pod), r)
            });
        }
        let (mut ready, mut deleted, mut first_error) = (0, 0, None);
        while let Some(done) = set.join_next().await {
            match done {
                Ok((was_ready, Ok(_))) => {
                    deleted += 1;
                    ready += i32::from(was_ready);
                }
                Ok((_, Err(e))) => {
                    first_error.get_or_insert(e);
                }
                Err(e) => {
                    first_error.get_or_insert(format!("delete task: {e}"));
                }
            }
        }
        (ready, deleted, first_error)
    }

    /// Upstream `trackJobStatusAndRemoveFinalizers`, in the order that keeps every pod counted
    /// exactly once: the pod's UID is written to `uncountedTerminatedPods` before its finalizer
    /// is removed, and moved into the counters only once the finalizer is gone.
    async fn track(&self, key: &str, e: &mut Eval, needs_flush: bool) -> Result<(), String> {
        let plan = e.plan_tracking(needs_flush);
        let (mut needs_flush, mut with_finalizer) = (plan.needs_flush, plan.uids_with_finalizer);
        if needs_flush {
            self.update_status(&mut e.job).await?;
            self.backoffs
                .lock()
                .unwrap()
                .insert(key.to_owned(), e.backoff.clone());
            needs_flush = false;
        }
        let mut remove_error = None;
        if !plan.to_remove.is_empty() {
            let (removed, err) = self.remove_finalizers(key, &e.job, &plan.to_remove).await;
            for (pod, ok) in plan.to_remove.iter().zip(removed) {
                if ok {
                    with_finalizer.remove(uid_of(pod));
                }
            }
            remove_error = err;
        }
        // Counts the pods whose finalizer is now gone; on a partial failure still flush that.
        needs_flush |= logic::clean_uncounted(&mut e.job.status, &with_finalizer);
        if let Some(err) = remove_error {
            if needs_flush {
                self.update_status(&mut e.job).await?;
            }
            return Err(err);
        }
        if !plan.reached_max && e.enact_finished() {
            needs_flush = true;
        }
        if needs_flush {
            self.update_status(&mut e.job).await?;
        }
        Ok(())
    }

    /// Removes the tracking finalizer from each pod; `true` for each pod whose finalizer is gone
    /// (a pod that was already deleted counts).
    async fn remove_finalizers(
        &self,
        key: &str,
        job: &Live,
        pods: &[Arc<Pod>],
    ) -> (Vec<bool>, Option<String>) {
        self.finalizers
            .expect_removed(key, pods.iter().map(|p| uid_of(p).to_owned()));
        let mut set = tokio::task::JoinSet::new();
        for (i, pod) in pods.iter().enumerate() {
            let (client, ns, pod) = (self.client.clone(), job.namespace.clone(), pod.clone());
            set.spawn(async move {
                let r = patch_finalizer(&client, &ns, &pod.metadata.name).await;
                (i, r)
            });
        }
        let mut ok = vec![false; pods.len()];
        let mut first_error = None;
        while let Some(done) = set.join_next().await {
            match done {
                Ok((i, r)) => {
                    // No update will come for a failed or already-gone pod.
                    if !matches!(r, Ok(true)) {
                        self.finalizers.removal_observed(key, uid_of(&pods[i]));
                    }
                    match r {
                        Ok(_) => ok[i] = true,
                        Err(e) => {
                            first_error.get_or_insert(format!("removing tracking finalizer: {e}"));
                        }
                    }
                }
                Err(e) => {
                    first_error.get_or_insert(format!("finalizer task: {e}"));
                }
            }
        }
        (ok, first_error)
    }

    /// PUTs the status onto the object as read; a conflict is left to the requeue.
    async fn update_status(&self, job: &mut Live) -> Result<(), String> {
        let url = format!("{}/status", job_path(&job.namespace, &job.name));
        let mut body = job.raw.clone();
        body["status"] = serde_json::to_value(&job.status).map_err(|e| e.to_string())?;
        let (st, resp) = self
            .client
            .request(Method::PUT, &url, Some(body.to_string()))
            .await
            .map_err(|e| format!("PUT {url}: {e:#}"))?;
        if !st.is_success() {
            return Err(api_error(&format!("PUT {url}"), st, &resp));
        }
        job.raw = serde_json::from_str(&resp).map_err(|e| format!("PUT {url}: {e}"))?;
        Ok(())
    }
}

fn job_path(ns: &str, name: &str) -> String {
    format!("/apis/batch/v1/namespaces/{ns}/jobs/{name}")
}

/// Removes the tracking finalizer. `false` if the pod was already gone.
async fn patch_finalizer(client: &HyperApiClient, ns: &str, name: &str) -> Result<bool, String> {
    let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
    let (st, body) = client
        .request_with_content_type(
            Method::PATCH,
            &path,
            Some(logic::remove_finalizer_patch().to_string()),
            STRATEGIC_MERGE,
        )
        .await
        .map_err(|e| format!("PATCH {path}: {e:#}"))?;
    match st {
        s if s.is_success() => Ok(true),
        StatusCode::NOT_FOUND => Ok(false),
        s => Err(api_error(&format!("PATCH {path}"), s, &body)),
    }
}
