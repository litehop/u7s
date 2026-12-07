//! Empties a deleted namespace and then releases it: every deletable namespaced resource is
//! removed, and only when nothing is left does the `kubernetes` finalizer come off through
//! `/finalize`, which lets the apiserver delete the namespace. A namespace that is not fully
//! drained must never be released, since whatever it still holds would be orphaned.
//!
//! Matches upstream's `namespace` controller and `NamespacedResourcesDeleter` (release-1.37):
//! per-pass discovery, pods first, `deletecollection` with a list-and-delete fallback, the
//! graceful-termination estimate, the five status conditions and the retry pacing. Lists that
//! only count what remains or collect names ask for `PartialObjectMetadata`, as upstream's
//! metadata client does.

mod content;
pub(crate) mod logic;

use super::Ctx;
use crate::{
    api::{self, get_json, STATUS_ATTEMPTS_RETRY_ON_CONFLICT},
    informer::{Event, Informer},
    narrow::NarrowNs,
    time::{now_secs, parse_time},
    workqueue::{self, Queue, Retry},
};
use content::Content;
use logic::Next;
use hyper::Method;
use jiff::Timestamp;
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

pub const NAME: &str = "namespace-controller";
/// Upstream default of `--concurrent-namespace-syncs`.
const WORKERS: usize = 10;
/// Upstream's `namespaceDeletionGracePeriod`: a deleted namespace is first looked at this long
/// after the event, so an apiserver that has not seen the deletion yet cannot admit new objects
/// behind the sweep.
const DELETION_GRACE: Duration = Duration::from_secs(5);
/// The finalizer this controller owns.
const FINALIZER: &str = "kubernetes";
/// Upstream's `nsControllerRateLimiter`: a failing namespace is retried at least every minute.
const RETRY: Retry = Retry {
    base: Duration::from_millis(5),
    max: Duration::from_secs(60),
    qps: 10.0,
    burst: 100.0,
};

/// Upstream's `--namespace-sync-period`: how often every cached namespace is looked at again, so
/// a Terminating one whose passes stopped being queued (a restart, an exhausted retry) is picked
/// up without waiting for an event.
pub struct Flags {
    pub sync_period: Duration,
}

impl Default for Flags {
    fn default() -> Self {
        Flags { sync_period: Duration::from_secs(300) }
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        content: Content(ctx.client.clone()),
        namespaces: ctx.informers.namespaces(),
        queue: workqueue::queue(),
    });
    let q = c.queue.clone();
    c.namespaces.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            if new.metadata.deletion_timestamp.is_some() {
                q.add_after(new.metadata.name.clone(), DELETION_GRACE);
            }
        }
    });
    c.namespaces.wait_synced().await?;
    let worker = c.clone();
    tokio::select! {
        r = workqueue::serve(NAME, c.queue.clone(), WORKERS, RETRY, move |key| {
            let c = worker.clone();
            async move { c.sync(&key).await }
        }) => r,
        r = resync_terminating(&c.namespaces, &c.queue, ctx.namespace.sync_period) => r,
    }
}

async fn resync_terminating(
    namespaces: &Informer<NarrowNs>,
    queue: &Queue,
    period: Duration,
) -> Result<(), String> {
    let requeue = |ns: &NarrowNs| {
        if ns.metadata.deletion_timestamp.is_some() {
            queue.add(ns.metadata.name.clone());
        }
    };
    match namespaces.resync_every(period, requeue).await {}
}

struct Controller {
    client: Arc<HyperApiClient>,
    content: Content<Arc<HyperApiClient>>,
    namespaces: Arc<Informer<NarrowNs>>,
    queue: Queue,
}

/// How a pass over a deleted namespace ended.
enum Pass {
    /// Released, or nothing to do.
    Done,
    /// Content is still going away; look again after this many seconds' estimate.
    Remaining(i64),
}

impl Controller {
    async fn sync(&self, key: &str) -> Result<(), String> {
        if self.namespaces.get("", key).is_none() {
            return Ok(());
        }
        match self.drain(key).await? {
            Pass::Done => Ok(()),
            Pass::Remaining(estimate) => {
                let wait = Duration::from_secs((estimate / 2 + 1) as u64);
                tracing::debug!("content remaining in namespace {key}, looking again in {wait:?}");
                self.queue.add_after(key.to_owned(), wait);
                Ok(())
            }
        }
    }

    async fn drain(&self, name: &str) -> Result<Pass, String> {
        let path = format!("/api/v1/namespaces/{name}");
        let Some(mut ns) = get_json(&self.client, &path).await? else {
            return Ok(Pass::Done);
        };
        if ns["metadata"]["deletionTimestamp"].is_null() {
            return Ok(Pass::Done);
        }
        let uid = ns["metadata"]["uid"].as_str().unwrap_or("").to_owned();
        if ns["status"]["phase"] != "Terminating" {
            self.put(&format!("{path}/status"), &path, &uid, |live| {
                live["status"]["phase"] = "Terminating".into();
            })
            .await?;
            ns["status"]["phase"] = "Terminating".into();
        }
        if ns["spec"]["finalizers"]
            .as_array()
            .is_none_or(|f| f.is_empty())
        {
            return Ok(Pass::Done);
        }

        let deleted_at = ns["metadata"]["deletionTimestamp"]
            .as_str()
            .and_then(parse_time)
            .unwrap_or(0);
        let drained = self.content.drain(name, deleted_at, now_secs()).await;
        self.write_conditions(name, &uid, &ns, &drained.conditions)
            .await;
        match logic::next(&drained.errors, drained.estimate) {
            Next::Retry(e) => return Err(e),
            Next::Wait(estimate) => return Ok(Pass::Remaining(estimate)),
            Next::Release => {}
        }
        self.put(&format!("{path}/finalize"), &path, &uid, |live| {
            live["spec"]["finalizers"] = json!(logic::without_finalizer(
                &live["spec"]["finalizers"],
                FINALIZER
            ));
        })
        .await?;
        Ok(Pass::Done)
    }

    /// PUTs `url` with `set` applied to the live namespace, retrying a conflict against the
    /// newest version. A namespace that was recreated under the same name is left alone.
    async fn put(
        &self,
        url: &str,
        path: &str,
        uid: &str,
        set: impl Fn(&mut Value),
    ) -> Result<(), String> {
        let client = &self.client;
        api::put_status(
            url,
            uid,
            STATUS_ATTEMPTS_RETRY_ON_CONFLICT,
            || get_json(client, path),
            |live| async move {
                client
                    .request(Method::PUT, url, Some(live.to_string()))
                    .await
                    .map_err(|e| format!("PUT {url}: {e:#}"))
            },
            set,
        )
        .await
    }

    /// A failure to record the conditions is only logged: the next pass writes them again, and
    /// the drain must go on whether or not anyone can see how it is doing.
    async fn write_conditions(&self, name: &str, uid: &str, ns: &Value, found: &[logic::Cond]) {
        let now = Timestamp::from_second(now_secs())
            .map(|t| t.to_string())
            .unwrap_or_default();
        let mut conditions = ns["status"]["conditions"].clone();
        if !logic::update_conditions(&mut conditions, found, &now) {
            return;
        }
        let path = format!("/api/v1/namespaces/{name}");
        let result = self
            .put(&format!("{path}/status"), &path, uid, |live| {
                let mut c = live["status"]["conditions"].take();
                logic::update_conditions(&mut c, found, &now);
                live["status"]["conditions"] = c;
            })
            .await;
        if let Err(e) = result {
            tracing::warn!("couldn't update status condition for namespace {name}: {e}");
        }
    }
}

#[cfg(test)]
mod tests;
