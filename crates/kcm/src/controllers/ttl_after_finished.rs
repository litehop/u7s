//! Deletes finished Jobs once `spec.ttlSecondsAfterFinished` has elapsed since
//! the Complete/Failed condition's lastTransitionTime. Without it finished
//! Jobs and their pods accumulate forever.
//!
//! Matches upstream's `ttlafterfinished`: requeue at expiry instead of
//! polling, re-read the live Job before deleting, foreground cascade, and
//! ignore Jobs without a TTL or already being deleted.

use super::Ctx;
use crate::{
    informer::{Config, Event, Object},
    narrow::namespaced_object,
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    future::Future,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const NAME: &str = "ttl-after-finished-controller";
/// Upstream default of `--concurrent-ttl-after-finished-syncs`.
const WORKERS: usize = 5;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
    pub resource_version: Option<String>,
    pub deletion_timestamp: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSpec {
    pub ttl_seconds_after_finished: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCond {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    pub last_transition_time: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct JobStatus {
    pub conditions: Option<Vec<JobCond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowJob {
    pub metadata: JobMeta,
    pub spec: Option<JobSpec>,
    pub status: Option<JobStatus>,
}

namespaced_object!(NarrowJob);

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// No TTL, not finished, or already being deleted.
    Ignore,
    /// Expires after this long.
    Wait(Duration),
    Expired,
}

/// Seconds since the epoch of an RFC 3339 UTC timestamp as the apiserver writes them
/// (`2026-01-02T03:04:05Z`).
pub fn parse_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || !s.ends_with('Z') || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + mi * 60 + sec)
}

/// The first true Complete/Failed condition's lastTransitionTime, as upstream; `None` if the Job
/// has not finished, `Some(None)` if it finished without a usable time.
fn finish_time(job: &NarrowJob) -> Option<Option<i64>> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| (c.type_ == "Complete" || c.type_ == "Failed") && c.status == "True")
        .map(|c| c.last_transition_time.as_deref().and_then(parse_time))
}

/// `now` is the time since the epoch.
pub fn verdict(job: &NarrowJob, now: Duration) -> Result<Verdict, String> {
    let ttl = job.spec.as_ref().and_then(|s| s.ttl_seconds_after_finished);
    let (Some(ttl), Some(finish)) = (ttl, finish_time(job)) else {
        return Ok(Verdict::Ignore);
    };
    if job.metadata.deletion_timestamp.is_some() {
        return Ok(Verdict::Ignore);
    }
    let finish = finish.ok_or_else(|| {
        format!(
            "unable to find the time when the Job {}/{} finished",
            job.metadata.namespace.as_deref().unwrap_or(""),
            job.metadata.name
        )
    })?;
    let remaining = (finish + ttl) as i128 * 1_000_000_000 - now.as_nanos() as i128;
    Ok(if remaining <= 0 {
        Verdict::Expired
    } else {
        Verdict::Wait(Duration::from_nanos(remaining.min(u64::MAX as i128) as u64))
    })
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Nothing,
    Wait(Duration),
    Delete { uid: String },
}

/// `fetch` reads the live Job (None if gone). The cache can lag behind a TTL edit, so an expiry
/// seen in the cache is confirmed against the live object before anything is deleted.
pub async fn process<F>(
    cached: Option<&NarrowJob>,
    now: Duration,
    fetch: impl FnOnce() -> F,
) -> Result<Outcome, String>
where
    F: Future<Output = Result<Option<NarrowJob>, String>>,
{
    let Some(cached) = cached else {
        return Ok(Outcome::Nothing);
    };
    match verdict(cached, now)? {
        Verdict::Ignore => return Ok(Outcome::Nothing),
        Verdict::Wait(d) => return Ok(Outcome::Wait(d)),
        Verdict::Expired => {}
    }
    let Some(fresh) = fetch().await? else {
        return Ok(Outcome::Nothing);
    };
    Ok(match verdict(&fresh, now)? {
        Verdict::Ignore => Outcome::Nothing,
        Verdict::Wait(d) => Outcome::Wait(d),
        Verdict::Expired => Outcome::Delete {
            uid: fresh.metadata.uid.unwrap_or_default(),
        },
    })
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let q_jobs = q.clone();
    let jobs = ctx
        .informers
        .informer::<NarrowJob>(Config::new("/apis/batch/v1/jobs"));
    jobs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_jobs.add(format!("{}/{}", new.namespace(), new.name()));
        }
    });
    jobs.wait_synced().await;
    tracing::info!("{NAME} started");

    let (client, jobs, q2) = (&ctx.client, &jobs, q.clone());
    workqueue::run(q, WORKERS, workqueue::RETRY, |key| {
        let q2: Queue = q2.clone();
        async move {
            let Some((ns, name)) = key.split_once('/') else {
                return Err(format!("bad key {key:?}"));
            };
            let cached = jobs.get(ns, name);
            let path = format!("/apis/batch/v1/namespaces/{ns}/jobs/{name}");
            match process(cached.as_deref(), now(), || fetch(client, &path)).await? {
                Outcome::Nothing => Ok(()),
                Outcome::Wait(d) => {
                    q2.add_after(key, d);
                    Ok(())
                }
                Outcome::Delete { uid } => delete(client, &path, &uid).await,
            }
        }
    })
    .await;
    Err("work queue closed".into())
}

async fn fetch(client: &HyperApiClient, path: &str) -> Result<Option<NarrowJob>, String> {
    let (st, body) = client
        .request(Method::GET, path, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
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

/// Foreground so the Job's pods are removed before the Job disappears. The UID precondition makes
/// the delete fail if the Job was replaced since it was read; edits are guarded by the live GET.
fn delete_options(uid: &str) -> Value {
    json!({
        "apiVersion": "v1", "kind": "DeleteOptions",
        "propagationPolicy": "Foreground",
        "preconditions": {"uid": uid},
    })
}

async fn delete(client: &HyperApiClient, path: &str, uid: &str) -> Result<(), String> {
    let opts = delete_options(uid);
    let (st, body) = client
        .request(Method::DELETE, path, Some(opts.to_string()))
        .await
        .map_err(|e| format!("{e:#}"))?;
    if st.is_success() || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(format!("DELETE {path}: HTTP {st}: {body}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const FINISHED: &str = "2026-01-02T03:04:05Z";
    const FINISHED_SECS: u64 = 1767323045;

    fn job(ttl: Option<i64>, cond: Option<(&str, &str, Option<&str>)>) -> NarrowJob {
        let conditions: Vec<Value> = cond
            .map(|(t, s, at)| json!({"type": t, "status": s, "lastTransitionTime": at}))
            .into_iter()
            .collect();
        serde_json::from_value(json!({
            "metadata": {"name": "j", "namespace": "n", "uid": "u1", "resourceVersion": "7"},
            "spec": {"ttlSecondsAfterFinished": ttl},
            "status": {"conditions": conditions},
        }))
        .unwrap()
    }

    fn at(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn timestamp_parses_to_epoch_seconds() {
        assert_eq!(parse_time(FINISHED), Some(FINISHED_SECS as i64));
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2024-02-29T23:59:59Z"), Some(1709251199));
        assert_eq!(parse_time("garbage"), None);
    }

    #[test]
    fn finished_job_with_ttl_zero_is_expired_so_finished_jobs_do_not_pile_up() {
        let j = job(Some(0), Some(("Complete", "True", Some(FINISHED))));
        assert_eq!(verdict(&j, at(FINISHED_SECS)), Ok(Verdict::Expired));
    }

    #[test]
    fn job_is_kept_until_ttl_elapses_then_expired_and_failed_counts_as_finished() {
        let j = job(Some(30), Some(("Failed", "True", Some(FINISHED))));
        assert_eq!(
            verdict(&j, at(FINISHED_SECS + 10)),
            Ok(Verdict::Wait(at(20))),
            "deleting early destroys results the user asked to keep for the TTL"
        );
        assert_eq!(verdict(&j, at(FINISHED_SECS + 30)), Ok(Verdict::Expired));
    }

    #[test]
    fn unfinished_job_and_job_without_ttl_are_ignored() {
        let now = at(FINISHED_SECS + 1_000_000);
        for j in [
            job(Some(0), None),
            job(Some(0), Some(("Complete", "False", Some(FINISHED)))),
            job(Some(0), Some(("Suspended", "True", Some(FINISHED)))),
            job(None, Some(("Complete", "True", Some(FINISHED)))),
        ] {
            assert_eq!(
                verdict(&j, now),
                Ok(Verdict::Ignore),
                "a running Job or one with no TTL must never be deleted: {j:?}"
            );
        }
    }

    #[test]
    fn job_already_being_deleted_is_ignored() {
        let mut j = job(Some(0), Some(("Complete", "True", Some(FINISHED))));
        j.metadata.deletion_timestamp = Some(FINISHED.into());
        assert_eq!(verdict(&j, at(FINISHED_SECS)), Ok(Verdict::Ignore));
    }

    #[test]
    fn finished_job_without_transition_time_is_an_error_not_a_delete() {
        let j = job(Some(0), Some(("Complete", "True", None)));
        assert!(verdict(&j, at(FINISHED_SECS)).is_err());
    }

    async fn run_process(cached: &NarrowJob, fresh: Option<NarrowJob>, now: Duration) -> Outcome {
        process(Some(cached), now, || async { Ok(fresh) })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn ttl_raised_after_the_cache_snapshot_is_honoured_before_deleting() {
        let stale = job(Some(0), Some(("Complete", "True", Some(FINISHED))));
        let live = job(Some(3600), Some(("Complete", "True", Some(FINISHED))));
        assert_eq!(
            run_process(&stale, Some(live), at(FINISHED_SECS)).await,
            Outcome::Wait(at(3600)),
            "deleting on a stale TTL destroys a Job whose owner just extended it"
        );
    }

    #[tokio::test]
    async fn job_gone_by_the_time_of_the_recheck_is_not_deleted() {
        let stale = job(Some(0), Some(("Complete", "True", Some(FINISHED))));
        assert_eq!(
            run_process(&stale, None, at(FINISHED_SECS)).await,
            Outcome::Nothing
        );
    }

    #[tokio::test]
    async fn confirmed_expiry_deletes_with_the_live_uid() {
        let stale = job(Some(0), Some(("Complete", "True", Some(FINISHED))));
        let mut live = stale.clone();
        live.metadata.uid = Some("u2".into());
        assert_eq!(
            run_process(&stale, Some(live), at(FINISHED_SECS)).await,
            Outcome::Delete { uid: "u2".into() },
            "the precondition must come from the live Job, not the cache snapshot"
        );
    }

    #[test]
    fn delete_options_are_foreground_with_a_uid_only_precondition() {
        assert_eq!(
            delete_options("u2"),
            json!({
                "apiVersion": "v1", "kind": "DeleteOptions",
                "propagationPolicy": "Foreground",
                "preconditions": {"uid": "u2"},
            }),
            "Foreground keeps pods until the Job goes; an RV precondition would 409 on every status update after the GET"
        );
    }

    #[tokio::test]
    async fn unexpired_cached_job_never_hits_the_apiserver() {
        let j = job(Some(30), Some(("Complete", "True", Some(FINISHED))));
        let out = process(Some(&j), at(FINISHED_SECS), || async {
            Err::<Option<NarrowJob>, _>("fetched before expiry".to_string())
        })
        .await;
        assert_eq!(out, Ok(Outcome::Wait(at(30))));
    }
}
