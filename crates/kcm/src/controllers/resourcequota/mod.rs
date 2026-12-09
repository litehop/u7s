//! Keeps every ResourceQuota's `status` current: `status.hard` mirrors `spec.hard` and
//! `status.used` is the measured usage of each limited resource.
//!
//! Matches upstream's `resourcequota` controller (release-1.37), with a different source of
//! usage: upstream runs one informer per quotable kind, which does not fit the memory budget.
//! Here only the ResourceQuotas and the shared Pod cache are cached. The Pod cache says when to
//! recalculate (a pod stops holding quota, or is deleted); the recalculation itself lists the
//! quota's namespace live, a page at a time, so reads grow with the namespaces that have a quota,
//! not with the cluster. Kinds with no cache (services, claims, any `count/<resource>`) are
//! recounted by the apiserver itself on every create and delete of such an object, and by the
//! periodic full recalculation as a backstop. The arithmetic is `u7s_quota`, the same as the
//! apiserver's admission uses.
//!
//! Like upstream, only a change of `spec.hard` triggers a recalculation: `spec.scopes` is
//! immutable upstream, and a failed status write is returned so the queue retries it with
//! backoff rather than retrying in place.

pub(crate) mod logic;
pub mod types;

use super::Ctx;
use crate::{
    api::{self, get_json},
    informer::{enc, Config, Event, Informer},
    narrow::Pod,
    time::now_secs,
    workqueue::{self, Queue},
};
use hyper::Method;
use crate::client::ApiClient;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};
use types::Quota;
use u7s_quota::{source_of, Source, Usage};

pub const NAME: &str = "resourcequota-controller";
/// Upstream default of `--concurrent-resource-quota-syncs`.
const WORKERS: usize = 5;
/// Upstream's `--resource-quota-sync-period`: how often every quota is recalculated in full.
/// Upstream has informers on every kind to catch changes in between; here the apiserver's own
/// recount covers kinds without a cache, and this period only bounds drift from anything else.
pub struct Flags {
    pub sync_period: Duration,
}

impl Default for Flags {
    fn default() -> Self {
        Flags { sync_period: Duration::from_secs(300) }
    }
}
const PAGE_LIMIT: usize = 500;

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let reg = &ctx.informers;
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        quotas: reg.informer(Config::new("/api/v1/resourcequotas")),
        pods: reg.informer(Config::new("/api/v1/pods")),
        queue: workqueue::queue(),
        priority: workqueue::queue(),
        paths: Mutex::default(),
    });
    c.subscribe();
    c.quotas.wait_synced().await?;
    c.pods.wait_synced().await?;
    let (c1, c2, c3) = (c.clone(), c.clone(), c.clone());
    tokio::select! {
        r = workqueue::serve(NAME, c.queue.clone(), WORKERS, workqueue::RETRY, move |key| {
            let c = c1.clone();
            async move { c.sync(&key).await }
        }) => r,
        r = workqueue::serve("resourcequota missing-usage", c.priority.clone(), WORKERS, workqueue::RETRY, move |key| {
            let c = c2.clone();
            async move { c.sync(&key).await }
        }) => r,
        r = c3.resync_forever(ctx.resource_quota.sync_period) => r,
    }
}

struct Controller {
    client: Arc<ApiClient>,
    quotas: Arc<Informer<Quota>>,
    pods: Arc<Informer<Pod>>,
    queue: Queue,
    /// Quotas whose status a user is waiting on; synced ahead of `queue`'s backlog.
    priority: Queue,
    /// `(group, plural)` to the namespaced list path, for resources found by discovery. Only
    /// hits are remembered: a CRD may appear later.
    paths: Mutex<HashMap<(String, String), String>>,
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default)]
    metadata: PageMeta,
    items: Option<Vec<T>>,
}

#[derive(Deserialize, Default)]
struct PageMeta {
    #[serde(rename = "continue")]
    continue_: Option<String>,
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.quotas.subscribe(move |ev| match ev {
            Event::Applied { old, new } => {
                // Status writes are this controller's own; only a change of limits is news.
                if old.as_ref().is_some_and(|o| {
                    logic::quantities_equal(&o.doc["spec"]["hard"], &new.doc["spec"]["hard"])
                }) {
                    return;
                }
                c.add_quota(new);
            }
            Event::Deleted(q) => c.queue.add(q.key()),
        });
        let c = self.clone();
        self.pods.subscribe(move |ev| match ev {
            Event::Applied {
                old: Some(old),
                new,
            } if logic::pod_released(old, new, now_secs()) => c.replenish(&new.metadata.namespace),
            Event::Applied { .. } => {}
            Event::Deleted(p) => c.replenish(&p.metadata.namespace),
        });
    }

    fn add_quota(&self, q: &Quota) {
        if logic::needs_priority(&q.doc) {
            self.priority.add(q.key());
        } else {
            self.queue.add(q.key());
        }
    }

    /// Queues the quotas of `namespace` that limit something pods consume.
    fn replenish(&self, namespace: &Option<Arc<str>>) {
        let ns = namespace.as_deref().unwrap_or("");
        self.quotas.with(|s| {
            for q in s.in_namespace(ns).filter(|q| logic::tracks_pods(&q.doc)) {
                self.queue.add(q.key());
            }
        });
    }

    async fn resync_forever(&self, period: Duration) -> Result<(), String> {
        match self.quotas.resync_every(period, |q| self.queue.add(q.key())).await {}
    }

    async fn sync(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(quota) = self.quotas.get(ns, name) else {
            return Ok(());
        };
        let (measured, errors) = self.measure(&quota).await;
        if logic::is_dirty(&quota.doc, &measured) {
            self.write_status(&quota, &measured).await?;
        }
        match errors.is_empty() {
            true => Ok(()),
            false => Err(errors.join("; ")),
        }
    }

    /// Live usage of everything `quota` limits. A resource that cannot be read is left out, so
    /// its previous value stays, and is reported as an error to retry.
    async fn measure(&self, quota: &Quota) -> (BTreeMap<String, String>, Vec<String>) {
        let mut usage = Usage::new(&quota.doc, now_secs());
        let (mut unmeasured, mut errors) = (BTreeSet::new(), Vec::new());
        for source in usage.sources() {
            match self.feed(&quota.namespace, &source, &mut usage).await {
                Ok(true) => {}
                // Not served (a CRD that does not exist yet): nothing to count, as upstream,
                // whose evaluators exist only for discovered resources.
                Ok(false) => {
                    unmeasured.insert(source);
                }
                Err(e) => {
                    errors.push(format!("{}: {e}", source.list_target().1));
                    unmeasured.insert(source);
                }
            }
        }
        let mut used = usage.finish();
        used.retain(|k, _| source_of(k).is_some_and(|s| !unmeasured.contains(&s)));
        (used, errors)
    }

    /// Adds every object of `source` in `ns` to `usage`; false if the resource is not served.
    async fn feed(&self, ns: &str, source: &Source, usage: &mut Usage) -> Result<bool, String> {
        let (group, plural) = source.list_target();
        let Some(base) = self.list_path(group, plural).await? else {
            return Ok(false);
        };
        let path = format!("{base}/namespaces/{ns}/{plural}");
        if source.reads_body() {
            self.pages::<Value>(&path, |items| {
                items.iter().for_each(|o| usage.add(source, o));
            })
            .await
        } else {
            let mut count = 0u64;
            let served = self
                .pages::<serde::de::IgnoredAny>(&path, |items| count += items.len() as u64)
                .await?;
            usage.add_count(source, count);
            Ok(served)
        }
    }

    /// Reads a namespaced list `PAGE_LIMIT` objects at a time, handing each page to `each`
    /// before the next is fetched, so no more than one page is held.
    async fn pages<T: DeserializeOwned>(
        &self,
        path: &str,
        mut each: impl FnMut(Vec<T>),
    ) -> Result<bool, String> {
        let mut cont = String::new();
        loop {
            let url = match cont.is_empty() {
                true => format!("{path}?limit={PAGE_LIMIT}"),
                false => format!("{path}?limit={PAGE_LIMIT}&continue={}", enc(&cont)),
            };
            let (st, body) = self
                .client
                .request(Method::GET, &url, None)
                .await
                .map_err(|e| format!("GET {url}: {e:#}"))?;
            if st == hyper::StatusCode::NOT_FOUND {
                return Ok(false);
            }
            if !st.is_success() {
                return Err(format!("GET {url}: HTTP {st}"));
            }
            let page: Page<T> =
                serde_json::from_str(&body).map_err(|e| format!("GET {url}: {e}"))?;
            drop(body);
            each(page.items.unwrap_or_default());
            cont = page.metadata.continue_.unwrap_or_default();
            if cont.is_empty() {
                return Ok(true);
            }
        }
    }

    /// The API path prefix a resource is listed under, found by discovery for anything outside
    /// the core group; None if no group serves it.
    async fn list_path(&self, group: &str, plural: &str) -> Result<Option<String>, String> {
        if group.is_empty() {
            return Ok(Some("/api/v1".to_owned()));
        }
        let key = (group.to_owned(), plural.to_owned());
        if let Some(p) = self.paths.lock().unwrap().get(&key) {
            return Ok(Some(p.clone()));
        }
        let Some(g) = get_json(&self.client, &format!("/apis/{group}")).await? else {
            return Ok(None);
        };
        let Some(version) = g["preferredVersion"]["version"].as_str() else {
            return Ok(None);
        };
        let base = format!("/apis/{group}/{version}");
        let Some(list) = get_json(&self.client, &base).await? else {
            return Ok(None);
        };
        let served = list["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| r["name"] == plural && r["namespaced"] == true);
        if !served {
            return Ok(None);
        }
        self.paths.lock().unwrap().insert(key, base.clone());
        Ok(Some(base))
    }

    /// Writes the status built from the cached quota, as upstream does from its lister. The
    /// write is made against the version the usage was measured at, so a status the apiserver
    /// changed meanwhile (it counts every pod it admits) is a conflict and the queue measures
    /// again, rather than being overwritten with stale usage.
    async fn write_status(
        &self,
        quota: &Quota,
        measured: &BTreeMap<String, String>,
    ) -> Result<(), String> {
        let mut body = quota.doc.clone();
        body["status"] = logic::status_of(&quota.doc, measured);
        let url = format!(
            "/api/v1/namespaces/{}/resourcequotas/{}/status",
            quota.namespace, quota.name
        );
        let (st, resp) = self
            .client
            .request(Method::PUT, &url, Some(body.to_string()))
            .await
            .map_err(|e| format!("PUT {url}: {e:#}"))?;
        match st.is_success() || st == hyper::StatusCode::NOT_FOUND {
            true => Ok(()),
            false => Err(api::api_error(&format!("PUT {url}"), st, &resp)),
        }
    }
}

#[cfg(test)]
mod tests;
