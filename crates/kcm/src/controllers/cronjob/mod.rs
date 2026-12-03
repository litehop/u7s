//! Starts a Job for each CronJob schedule time: honours `concurrencyPolicy`, `suspend`,
//! `startingDeadlineSeconds` and `spec.timeZone`, keeps `successfulJobsHistoryLimit` and
//! `failedJobsHistoryLimit` finished Jobs, tracks `status.active`, `lastScheduleTime` and
//! `lastSuccessfulTime`, and wakes itself at the next schedule time.
//!
//! Matches upstream's v2 `cronjob` controller (release-1.37). A Job is named from its schedule
//! time, so two attempts for one time collide instead of running twice. Status is written as a
//! delta onto the live CronJob rather than as the cached object, so a decision from a lagging
//! cache cannot erase an entry a previous sync added.

mod logic;
mod schedule;
#[cfg(test)]
mod schedule_tests;
#[cfg(test)]
mod tests;
pub mod types;

use super::{
    deployment::logic::{classify_create, CreateOutcome},
    replicaset::{api_error, get_json},
    Ctx,
};
use crate::{
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer},
    narrow::Job,
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use jiff::tz::TimeZone;
use logic::{normal, warning, Decision, Delta, Idle, Work};
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use types::{ActiveRef, CronJob};

pub const NAME: &str = "cronjob-controller";
/// Upstream default of `--concurrent-cron-job-syncs`.
const WORKERS: usize = 5;
const NAMESPACE_TERMINATING: &str = "namespace is terminating";

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        cron_jobs: ctx
            .informers
            .informer::<CronJob>(Config::new("/apis/batch/v1/cronjobs")),
        jobs: ctx
            .informers
            .informer::<Job>(Config::new("/apis/batch/v1/jobs")),
        queue: workqueue::queue(),
        local: TimeZone::system(),
        recorder: Recorder::new(ctx.client.clone(), NAME),
    });
    c.subscribe();
    c.cron_jobs.wait_synced().await?;
    c.jobs.wait_synced().await?;
    tracing::info!("{NAME} started");

    let q = c.queue.clone();
    workqueue::run(q, WORKERS, workqueue::RETRY, |key| {
        let c = c.clone();
        async move { c.sync(&key).await }
    })
    .await;
    Err("work queue closed".into())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn cron_job_path(ns: &str, name: &str) -> String {
    format!("/apis/batch/v1/namespaces/{ns}/cronjobs/{name}")
}

fn job_path(ns: &str, name: &str) -> String {
    format!("/apis/batch/v1/namespaces/{ns}/jobs/{name}")
}

struct Controller {
    client: Arc<HyperApiClient>,
    cron_jobs: Arc<Informer<CronJob>>,
    jobs: Arc<Informer<Job>>,
    queue: Queue,
    local: TimeZone,
    recorder: Recorder,
}

impl Controller {
    fn emit(&self, cj: &CronJob, kind: Kind, reason: &str, message: String) {
        let subject = Subject {
            api_version: "batch/v1",
            kind: "CronJob",
            namespace: &cj.namespace,
            name: &cj.name,
            uid: &cj.uid,
        };
        self.recorder.emit(&subject, kind, reason, message);
    }

    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.cron_jobs.subscribe(move |ev| match ev {
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_cron_job(old, new),
            ev => c.queue.add(ev.object().key()),
        });
        let c = self.clone();
        self.jobs.subscribe(move |ev| match ev {
            Event::Applied { old: None, new } => c.add_job(new),
            Event::Applied {
                old: Some(old),
                new,
            } => c.update_job(old, new),
            Event::Deleted(j) => c.enqueue_owner(j),
        });
    }

    fn owner_of(&self, j: &Job) -> Option<Arc<CronJob>> {
        let o = j.owner.as_ref().filter(|o| o.kind == "CronJob")?;
        self.cron_jobs
            .get(&j.namespace, &o.name)
            .filter(|cj| cj.uid == o.uid)
    }

    fn enqueue_owner(&self, j: &Job) {
        if let Some(cj) = self.owner_of(j) {
            self.queue.add(cj.key());
        }
    }

    fn add_job(&self, j: &Job) {
        self.enqueue_owner(j);
    }

    fn update_job(&self, old: &Job, cur: &Job) {
        if old.resource_version == cur.resource_version {
            return;
        }
        if old.owner != cur.owner {
            self.enqueue_owner(old);
        }
        self.enqueue_owner(cur);
    }

    /// A changed schedule or zone moves the wake-up to the new next schedule time; any other
    /// change is looked at now.
    fn update_cron_job(&self, old: &CronJob, cur: &CronJob) {
        if old.schedule == cur.schedule && old.time_zone == cur.time_zone {
            return self.queue.add(cur.key());
        }
        match schedule::parse(&logic::format_schedule(cur), &self.local) {
            Err(e) => {
                tracing::warn!(
                    "unparseable schedule {:?} for {}: {e}",
                    cur.schedule,
                    cur.key()
                );
                self.emit(
                    cur,
                    Kind::Warning,
                    "UnParseableCronJobSchedule",
                    format!("unparseable schedule for cronjob: {}", cur.schedule),
                );
            }
            Ok(s) => self.requeue_in(cur.key(), logic::next_schedule_delay_ms(cur, now_ms(), &s)),
        }
    }

    fn requeue_in(&self, key: String, delay_ms: i64) {
        if delay_ms <= 0 {
            self.queue.add(key);
        } else {
            self.queue
                .add_after(key, Duration::from_millis(delay_ms as u64));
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
        let Some(cached) = self.cron_jobs.get(ns, name) else {
            return Ok(());
        };
        let jobs: Vec<Arc<Job>> = self.jobs.with(|s| {
            s.in_namespace_arc(ns)
                .filter(|j| j.owner.as_ref().is_some_and(|o| o.uid == cached.uid))
                .cloned()
                .collect()
        });
        let mut work = Work::new(&cached);

        self.cleanup_finished_jobs(&mut work, &jobs).await;
        let (requeue_ms, sync_err) = match self.sync_cron_job(&mut work, &jobs).await {
            Ok(r) => (r, None),
            Err(e) => (None, Some(e)),
        };
        for n in std::mem::take(&mut work.notes) {
            self.emit(&work.cj, n.kind, n.reason, n.message);
        }
        if !work.delta.is_empty() {
            self.write_status(&work.cj, &work.delta).await?;
        }
        if let Some(ms) = requeue_ms {
            self.requeue_in(key.to_owned(), ms);
            return Ok(());
        }
        sync_err.map_or(Ok(()), Err)
    }

    /// `cleanupFinishedJobs`: deletes finished Jobs beyond the history limits.
    async fn cleanup_finished_jobs(&self, work: &mut Work, jobs: &[Arc<Job>]) {
        let (ok, failed) = (
            work.cj.successful_jobs_history_limit,
            work.cj.failed_jobs_history_limit,
        );
        for j in logic::jobs_to_prune(jobs, ok, failed) {
            match self.delete_job(&work.cj, &j.namespace, &j.name).await {
                Ok(()) => work.remove_active(&j.uid),
                Err(e) => tracing::warn!(
                    "deleting Job {}/{} of {}: {e}",
                    j.namespace,
                    j.name,
                    work.cj.key()
                ),
            }
        }
    }

    /// `syncCronJob`; returns the milliseconds to wait before the next look, if any.
    async fn sync_cron_job(
        &self,
        work: &mut Work,
        jobs: &[Arc<Job>],
    ) -> Result<Option<i64>, String> {
        let now = now_ms();
        let unknown = logic::scan_jobs(work, jobs);
        if !unknown.is_empty() {
            self.adopt_listed_by_live(work, &unknown).await?;
        }
        for a in logic::active_without_job(work, jobs) {
            if get_json(&self.client, &job_path(&a.namespace, &a.name))
                .await?
                .is_none()
            {
                work.notes.push(normal(
                    "MissingJob",
                    format!("Active job went missing: {}", a.name),
                ));
                work.remove_active(&a.uid);
            }
        }
        if work.cj.deleting {
            return Ok(None);
        }

        let plan = logic::decide(&work.cj, now, &self.local);
        work.notes.extend(plan.notes);
        if plan.too_many_missed {
            tracing::warn!(
                "too many missed start times for {}: set or decrease startingDeadlineSeconds or check clock skew",
                work.cj.key()
            );
        }
        let (scheduled_ms, replace) = match plan.decision {
            Decision::Idle {
                why,
                requeue_after_ms,
            } => {
                log_idle(&work.cj, &why);
                return Ok(requeue_after_ms);
            }
            Decision::Start {
                scheduled_ms,
                replace,
            } => (scheduled_ms, replace),
        };
        if replace {
            self.delete_active(work).await?;
        }
        let Some((job_ref, rv)) = self.create_job(work, scheduled_ms).await? else {
            return Ok(None);
        };
        work.add_active(job_ref, &rv, scheduled_ms / 1000);
        let sched = schedule::parse(&logic::format_schedule(&work.cj), &self.local)?;
        Ok(Some(logic::next_schedule_delay_ms(&work.cj, now, &sched)))
    }

    /// Jobs the cache shows as running but the CronJob did not list: the live CronJob may list
    /// them already (a status update the cache has not seen), otherwise they are strays.
    async fn adopt_listed_by_live(
        &self,
        work: &mut Work,
        unknown: &[Arc<Job>],
    ) -> Result<(), String> {
        let path = cron_job_path(&work.cj.namespace, &work.cj.name);
        let live = get_json(&self.client, &path)
            .await?
            .ok_or_else(|| format!("GET {path}: not found"))?;
        let listed = live["status"]["active"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for j in unknown {
            if listed.iter().any(|a| a["uid"] == j.uid.as_str()) {
                work.adopt_active(ActiveRef {
                    name: j.name.clone(),
                    namespace: j.namespace.clone(),
                    uid: j.uid.clone(),
                });
            } else {
                tracing::warn!(
                    "saw a Job that {} did not create or forgot: {}",
                    work.cj.key(),
                    j.name
                );
                work.notes.push(warning(
                    "UnexpectedJob",
                    format!(
                        "Saw a job that the controller did not create or forgot: {}",
                        j.name
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Replace policy: delete every Job still running at the next schedule time.
    async fn delete_active(&self, work: &mut Work) -> Result<(), String> {
        for a in work.cj.status.active.clone() {
            let path = job_path(&a.namespace, &a.name);
            let got = get_json(&self.client, &path)
                .await
                .and_then(|j| j.ok_or_else(|| format!("GET {path}: not found")));
            if let Err(e) = got {
                self.emit(
                    &work.cj,
                    Kind::Warning,
                    "FailedGet",
                    format!("Get job: {e}"),
                );
                return Err(e);
            }
            self.delete_job(&work.cj, &a.namespace, &a.name)
                .await
                .map_err(|e| format!("could not replace job {}/{}: {e}", a.namespace, a.name))?;
            work.remove_active(&a.uid);
        }
        Ok(())
    }

    /// The Job for `scheduled_ms` as it is on the apiserver, or `None` when there is nothing more
    /// to record (it belongs to someone else, or is already listed).
    async fn create_job(
        &self,
        work: &Work,
        scheduled_ms: i64,
    ) -> Result<Option<(ActiveRef, String)>, String> {
        let cj = &work.cj;
        let body = logic::job_body(cj, scheduled_ms, &self.local)?;
        let path = format!("/apis/batch/v1/namespaces/{}/jobs", cj.namespace);
        let failed_create = |e: &str| {
            self.emit(
                cj,
                Kind::Warning,
                "FailedCreate",
                format!("Error creating job: {e}"),
            )
        };
        let (st, resp) = match self
            .client
            .request(Method::POST, &path, Some(body.to_string()))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let e = format!("POST {path}: {e:#}");
                failed_create(&e);
                return Err(e);
            }
        };
        let job: Value = match classify_create(st.as_u16(), &resp) {
            CreateOutcome::Created => {
                let job: Value =
                    serde_json::from_str(&resp).map_err(|e| format!("POST {path}: {e}"))?;
                self.emit(
                    cj,
                    Kind::Normal,
                    "SuccessfulCreate",
                    format!(
                        "Created job {}",
                        job["metadata"]["name"].as_str().unwrap_or_default()
                    ),
                );
                job
            }
            CreateOutcome::NamespaceTerminating => return Err(NAMESPACE_TERMINATING.into()),
            CreateOutcome::AlreadyExists => {
                let existing = get_json(
                    &self.client,
                    &job_path(&cj.namespace, &logic::job_name(&cj.name, scheduled_ms)),
                )
                .await?
                .ok_or("the Job that exists is gone again")?;
                if !is_controlled_by(&existing, &cj.uid)
                    || work.in_active(existing["metadata"]["uid"].as_str().unwrap_or(""))
                {
                    return Ok(None);
                }
                existing
            }
            CreateOutcome::Failed => {
                let e = api_error(&format!("POST {path}"), st, &resp);
                failed_create(&e);
                return Err(e);
            }
        };
        let m = &job["metadata"];
        Ok(Some((
            ActiveRef {
                name: m["name"].as_str().unwrap_or_default().to_owned(),
                namespace: cj.namespace.clone(),
                uid: m["uid"].as_str().unwrap_or_default().to_owned(),
            },
            m["resourceVersion"].as_str().unwrap_or_default().to_owned(),
        )))
    }

    async fn delete_job(&self, cj: &CronJob, ns: &str, name: &str) -> Result<(), String> {
        let path = job_path(ns, name);
        let opts =
            json!({"apiVersion": "v1", "kind": "DeleteOptions", "propagationPolicy": "Background"});
        let deleted = match self
            .client
            .request(Method::DELETE, &path, Some(opts.to_string()))
            .await
        {
            Err(e) => Err(format!("DELETE {path}: {e:#}")),
            Ok((st, _)) if st.is_success() => Ok(()),
            Ok((st, body)) => Err(api_error(&format!("DELETE {path}"), st, &body)),
        };
        match &deleted {
            Ok(()) => self.emit(
                cj,
                Kind::Normal,
                "SuccessfulDelete",
                format!("Deleted job {name}"),
            ),
            Err(e) => self.emit(
                cj,
                Kind::Warning,
                "FailedDelete",
                format!("Deleted job: {e}"),
            ),
        }
        deleted
    }

    /// Applies `delta` to the live CronJob's status; a conflict is retried once on a fresh read.
    async fn write_status(&self, cj: &CronJob, delta: &Delta) -> Result<(), String> {
        let path = cron_job_path(&cj.namespace, &cj.name);
        let url = format!("{path}/status");
        for attempt in 0..2 {
            let Some(mut live) = get_json(&self.client, &path).await? else {
                return Ok(());
            };
            if live["metadata"]["uid"].as_str().unwrap_or("") != cj.uid {
                return Ok(());
            }
            logic::apply_delta(&mut live, delta);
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
}

fn is_controlled_by(job: &Value, cron_job_uid: &str) -> bool {
    job["metadata"]["ownerReferences"]
        .as_array()
        .is_some_and(|refs| {
            refs.iter()
                .any(|r| r["controller"] == true && r["uid"] == cron_job_uid)
        })
}

fn log_idle(cj: &CronJob, why: &Idle) {
    match why {
        Idle::InvalidTimeZone => tracing::warn!("{}: not starting job, invalid timeZone", cj.key()),
        Idle::UnparseableSchedule(e) => {
            tracing::warn!("{}: unparseable schedule {:?}: {e}", cj.key(), cj.schedule)
        }
        Idle::InvalidSchedule(e) => {
            tracing::warn!("{}: invalid schedule {:?}: {e}", cj.key(), cj.schedule)
        }
        Idle::MissedStartingDeadline => {
            tracing::warn!("{}: missed scheduled time to start a job", cj.key())
        }
        _ => tracing::debug!("{}: nothing to start: {why:?}", cj.key()),
    }
}
