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
    narrow::Job,
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    future::Future,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const NAME: &str = "ttl-after-finished-controller";
/// Upstream default of `--concurrent-ttl-after-finished-syncs`.
const WORKERS: usize = 5;

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// No TTL, not finished, or already being deleted.
    Ignore,
    /// Expires after this long.
    Wait(Duration),
    Expired,
}

/// The first true Complete/Failed condition's lastTransitionTime, as upstream; `None` if the Job
/// has not finished, `Some(None)` if it finished without a usable time.
fn finish_time(job: &Job) -> Option<Option<i64>> {
    job.finished.map(|_| job.finished_at)
}

/// `now` is the time since the epoch.
pub fn verdict(job: &Job, now: Duration) -> Result<Verdict, String> {
    let (Some(ttl), Some(finish)) = (job.ttl_seconds_after_finished, finish_time(job)) else {
        return Ok(Verdict::Ignore);
    };
    if job.deleting {
        return Ok(Verdict::Ignore);
    }
    let finish = finish.ok_or_else(|| {
        format!(
            "unable to find the time when the Job {}/{} finished",
            job.namespace, job.name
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
    cached: Option<&Job>,
    now: Duration,
    fetch: impl FnOnce() -> F,
) -> Result<Outcome, String>
where
    F: Future<Output = Result<Option<Job>, String>>,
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
        Verdict::Expired => Outcome::Delete { uid: fresh.uid },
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
        .informer::<Job>(Config::new("/apis/batch/v1/jobs"));
    jobs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_jobs.add(format!("{}/{}", new.namespace(), new.name()));
        }
    });
    jobs.wait_synced().await?;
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

async fn fetch(client: &HyperApiClient, path: &str) -> Result<Option<Job>, String> {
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
    use crate::time::parse_time;
    use serde_json::{json, Value};

    const FINISHED: &str = "2026-01-02T03:04:05Z";
    const FINISHED_SECS: u64 = 1767323045;

    fn job(ttl: Option<i64>, cond: Option<(&str, &str, Option<&str>)>) -> Job {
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
    fn finish_timestamp_parses_to_epoch_seconds() {
        assert_eq!(parse_time(FINISHED), Some(FINISHED_SECS as i64));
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
        j.deleting = true;
        assert_eq!(verdict(&j, at(FINISHED_SECS)), Ok(Verdict::Ignore));
    }

    #[test]
    fn finished_job_without_transition_time_is_an_error_not_a_delete() {
        let j = job(Some(0), Some(("Complete", "True", None)));
        assert!(verdict(&j, at(FINISHED_SECS)).is_err());
    }

    async fn run_process(cached: &Job, fresh: Option<Job>, now: Duration) -> Outcome {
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
        live.uid = "u2".into();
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
            Err::<Option<Job>, _>("fetched before expiry".to_string())
        })
        .await;
        assert_eq!(out, Ok(Outcome::Wait(at(30))));
    }
}
