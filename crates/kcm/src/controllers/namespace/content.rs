//! Removing what a namespace holds: discovery of the deletable resources, then, per resource,
//! a collection delete (or a list and one delete per object where the resource has no
//! collection delete) and a check of what is left.

use super::logic::{self, Cond, Failures, Gvr, GvrState, Totals};
use crate::{
    api::api_error,
    controllers::garbage_collector::discovery::{self, Resource, ACCEPT_AGGREGATED},
    informer::enc,
};
use hyper::{Method, StatusCode};
use crate::client::ApiClient;
use politeia::{ACCEPT_JSON, ACCEPT_METADATA_LIST};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

const PAGE_LIMIT: usize = 500;

/// One HTTP exchange with the apiserver; a seam so the drain can be exercised without one.
pub trait Backend {
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        accept: &str,
    ) -> Result<(StatusCode, String), String>;
}

impl Backend for Arc<ApiClient> {
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        accept: &str,
    ) -> Result<(StatusCode, String), String> {
        let sent = match body {
            Some(_) => self.request(method.clone(), path, body).await,
            None => self.request_accept(method.clone(), path, accept).await,
        };
        sent.map_err(|e| format!("{method} {path}: {e:#}"))
    }
}

/// What one pass over a namespace's content found.
#[derive(Debug, Default)]
pub struct Drained {
    /// The longest wait any resource asked for; above zero, content is still going away.
    pub estimate: i64,
    pub errors: Vec<String>,
    /// The failing status conditions of this pass.
    pub conditions: Vec<Cond>,
}

#[derive(Debug, Default)]
pub struct Discovery {
    pub resources: Vec<Resource>,
    /// Discovery could not be read, or not for every group; `resources` is then what was
    /// readable, and the namespace must not be released.
    pub fatal: Option<String>,
}

fn gvr_of(r: &Resource) -> Gvr {
    Gvr {
        group: r.group().to_owned(),
        version: r.api_version.rsplit('/').next().unwrap_or_default().to_owned(),
        resource: r.resource.clone(),
    }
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

#[derive(Deserialize)]
struct Item {
    metadata: ItemMeta,
}

#[derive(Deserialize)]
struct ItemMeta {
    name: String,
    finalizers: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct GracePod {
    spec: Option<GraceSpec>,
    status: Option<GraceStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraceSpec {
    termination_grace_period_seconds: Option<i64>,
}

#[derive(Deserialize)]
struct GraceStatus {
    phase: Option<String>,
}

pub struct Content<B>(pub B);

impl<B: Backend> Content<B> {
    /// Deletes what `ns` holds, pods first: other content is left alone until no pod remains, so
    /// that nothing a pod still depends on goes out from under it.
    pub async fn drain(&self, ns: &str, deleted_at: i64, now: i64) -> Drained {
        let mut out = Drained::default();
        let mut failures = Failures::default();
        let found = self.discover().await;
        if let Some(e) = found.fatal {
            failures.discovery(e.clone());
            out.errors.push(e);
        }

        let mut totals = Totals::default();
        let pods = Gvr::pods();
        let (pod_resources, others): (Vec<_>, Vec<_>) =
            found.resources.iter().partition(|r| gvr_of(r) == pods);
        for r in pod_resources {
            let (state, result) = self.delete_gvr(r, ns, deleted_at, now).await;
            if let Err(e) = result {
                out.errors
                    .push(format!("failed to delete pods for namespace: {ns}, err: {e}"));
                failures.content_error(e);
            }
            out.estimate = out.estimate.max(state.estimate);
            totals.add(&gvr_of(r), &state);
            if state.remaining > 0 {
                out.conditions = failures.finish();
                return out;
            }
        }
        for r in others {
            let (state, result) = self.delete_gvr(r, ns, deleted_at, now).await;
            if let Err(e) = result {
                out.errors.push(e.clone());
                failures.content_error(e);
            }
            out.estimate = out.estimate.max(state.estimate);
            totals.add(&gvr_of(r), &state);
        }
        failures.totals(&totals);
        out.conditions = failures.finish();
        out
    }

    /// The namespaced resources that can be deleted, at the version upstream selects for each
    /// (chosen before the verbs and scope are looked at).
    pub async fn discover(&self) -> Discovery {
        match discovery::fetch_with(|path| self.0.call(Method::GET, path, None, ACCEPT_AGGREGATED))
            .await
        {
            Ok(d) => Discovery {
                fatal: d.failure().map(|e| {
                    format!(
                        "Discovery failed for some groups, {} failing: {e}",
                        d.failed.len()
                    )
                }),
                resources: d
                    .preferred
                    .into_iter()
                    .filter(|r| r.namespaced && r.has("delete"))
                    .collect(),
            },
            Err(e) => Discovery {
                resources: Vec::new(),
                fatal: Some(e),
            },
        }
    }

    /// Removes everything of one resource in `ns` and reports what is left.
    pub async fn delete_gvr(
        &self,
        r: &Resource,
        ns: &str,
        deleted_at: i64,
        now: i64,
    ) -> (GvrState, Result<(), String>) {
        let gvr = gvr_of(r);
        let estimate = match self.estimate(&gvr, ns, deleted_at, now).await {
            Ok(e) => e,
            Err(e) => return (GvrState::default(), Err(e)),
        };
        let kept = || GvrState {
            estimate,
            ..GvrState::default()
        };
        let path = gvr.namespaced_path(ns);
        let collected = match r.has("deletecollection") {
            true => match self.delete_collection(&path).await {
                Ok(supported) => supported,
                Err(e) => return (kept(), Err(e)),
            },
            false => false,
        };
        if !r.has("list") {
            return (kept(), Ok(()));
        }
        if !collected {
            if let Err(e) = self.delete_each_item(&path).await {
                return (kept(), Err(e));
            }
        }
        match self.remaining(&path).await {
            Err(e) => (kept(), Err(e)),
            Ok(None) => (kept(), Ok(())),
            Ok(Some((left, finalizers))) => {
                logic::after_delete(estimate, ns, &gvr, left, finalizers)
            }
        }
    }

    /// Seconds the namespace's pods may still need to stop; only pods terminate gracefully.
    async fn estimate(&self, gvr: &Gvr, ns: &str, deleted_at: i64, now: i64) -> Result<i64, String> {
        if *gvr != Gvr::pods() {
            return Ok(0);
        }
        let mut pods = Vec::new();
        self.pages::<GracePod>(&gvr.namespaced_path(ns), ACCEPT_JSON, |items| {
            pods.extend(items.into_iter().map(|p| {
                (
                    p.status.and_then(|s| s.phase),
                    p.spec.and_then(|s| s.termination_grace_period_seconds),
                )
            }));
        })
        .await?;
        Ok(logic::graceful_estimate(pods, deleted_at, now))
    }

    /// DELETEs the collection; false if the resource does not support it.
    async fn delete_collection(&self, path: &str) -> Result<bool, String> {
        Ok(!matches!(
            self.delete(path).await?,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ))
    }

    /// Lists the names, then deletes each one.
    async fn delete_each_item(&self, path: &str) -> Result<(), String> {
        let mut names = Vec::new();
        self.pages::<Item>(path, ACCEPT_METADATA_LIST, |items| {
            names.extend(items.into_iter().map(|i| i.metadata.name));
        })
        .await?;
        for name in names {
            self.delete(&format!("{path}/{}", enc(&name))).await?;
        }
        Ok(())
    }

    /// DELETE with background propagation, so the garbage collector does not add an orphan
    /// finalizer to what the namespace is removing. A missing object or an unsupported method
    /// is not a failure; the status is returned for the caller to tell them apart.
    async fn delete(&self, path: &str) -> Result<StatusCode, String> {
        let body = json!({"apiVersion": "v1", "kind": "DeleteOptions",
            "propagationPolicy": "Background"});
        let (st, resp) = self
            .0
            .call(Method::DELETE, path, Some(body.to_string()), ACCEPT_JSON)
            .await?;
        match st {
            s if s.is_success() => Ok(s),
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Ok(st),
            _ => Err(api_error(&format!("DELETE {path}"), st, &resp)),
        }
    }

    /// How many objects are left and the finalizers they wait on; None if the resource cannot
    /// be listed.
    async fn remaining(
        &self,
        path: &str,
    ) -> Result<Option<(usize, BTreeMap<String, usize>)>, String> {
        let (mut left, mut finalizers) = (0, BTreeMap::new());
        let served = self
            .pages::<Item>(path, ACCEPT_METADATA_LIST, |items| {
                left += items.len();
                for f in items
                    .iter()
                    .filter_map(|i| i.metadata.finalizers.as_ref())
                    .flatten()
                {
                    *finalizers.entry(f.clone()).or_default() += 1;
                }
            })
            .await?;
        Ok(served.then_some((left, finalizers)))
    }

    /// Reads a list `PAGE_LIMIT` objects at a time, handing each page to `each`; false if the
    /// resource has no list.
    async fn pages<T: DeserializeOwned>(
        &self,
        path: &str,
        accept: &str,
        mut each: impl FnMut(Vec<T>),
    ) -> Result<bool, String> {
        let mut cont = String::new();
        loop {
            let url = match cont.is_empty() {
                true => format!("{path}?limit={PAGE_LIMIT}"),
                false => format!("{path}?limit={PAGE_LIMIT}&continue={}", enc(&cont)),
            };
            let (st, body) = self.0.call(Method::GET, &url, None, accept).await?;
            if matches!(st, StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED) {
                return Ok(false);
            }
            if !st.is_success() {
                return Err(api_error(&format!("GET {url}"), st, &body));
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
}
