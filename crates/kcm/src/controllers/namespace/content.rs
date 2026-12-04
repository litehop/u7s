//! Removing what a namespace holds: discovery of the deletable resources, then, per resource,
//! a collection delete (or a list and one delete per object where the resource has no
//! collection delete) and a check of what is left.

use super::logic::{self, Cond, Failures, Gvr, GvrState, Resource, Totals};
use crate::{api::api_error, informer::enc};
use hyper::{Method, StatusCode};
use politeia::{HyperApiClient, ACCEPT_JSON, ACCEPT_METADATA_LIST};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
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

impl Backend for Arc<HyperApiClient> {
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
    /// Group versions whose resource list could not be read, with the reason.
    pub failed: BTreeMap<String, String>,
    pub parse_errors: Vec<String>,
    /// The group list itself could not be read.
    pub fatal: Option<String>,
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
        } else if !found.failed.is_empty() {
            let message = logic::discovery_failed_message(&found.failed);
            failures.discovery(message.clone());
            out.errors.push(message);
        }
        if !found.parse_errors.is_empty() {
            let message = found.parse_errors.join(", ");
            failures.group_version_parsing(message.clone());
            out.errors.push(message);
        }

        let mut totals = Totals::default();
        let pods = Gvr::pods();
        let (pod_resources, others): (Vec<_>, Vec<_>) =
            found.resources.iter().partition(|r| r.gvr == pods);
        for r in pod_resources {
            let (state, result) = self.delete_gvr(r, ns, deleted_at, now).await;
            if let Err(e) = result {
                out.errors
                    .push(format!("failed to delete pods for namespace: {ns}, err: {e}"));
                failures.content_error(e);
            }
            out.estimate = out.estimate.max(state.estimate);
            totals.add(&r.gvr, &state);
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
            totals.add(&r.gvr, &state);
        }
        failures.totals(&totals);
        out.conditions = failures.finish();
        out
    }

    /// Reads the deletable namespaced resources of every version of every group, one version
    /// per resource as upstream selects them, keeping what could be read when some group
    /// cannot be.
    pub async fn discover(&self) -> Discovery {
        let mut d = Discovery::default();
        let mut versions = vec![("v1".to_owned(), true)];
        let mut lists = Vec::new();
        match self.get_json("/apis").await {
            Ok(Some(groups)) => {
                for g in groups["groups"].as_array().into_iter().flatten() {
                    let preferred = g["preferredVersion"]["groupVersion"].as_str();
                    for v in g["versions"].as_array().into_iter().flatten() {
                        if let Some(gv) = v["groupVersion"].as_str() {
                            versions.push((gv.to_owned(), Some(gv) == preferred));
                        }
                    }
                }
            }
            Ok(None) => d.fatal = Some("GET /apis: not found".to_owned()),
            Err(e) => d.fatal = Some(e),
        }
        for (gv, is_preferred) in versions {
            let path = match gv.contains('/') {
                true => format!("/apis/{gv}"),
                false => format!("/api/{gv}"),
            };
            match self.get_json(&path).await {
                Ok(Some(list)) => match logic::deletable(&gv, &list) {
                    Ok(rs) => lists.push((is_preferred, rs)),
                    Err(e) => d.parse_errors.push(e),
                },
                Ok(None) => {
                    d.failed
                        .insert(gv, "the server could not find the requested resource".into());
                }
                Err(e) => {
                    d.failed.insert(gv, e);
                }
            }
        }
        d.resources = logic::preferred(lists);
        d
    }

    async fn get_json(&self, path: &str) -> Result<Option<Value>, String> {
        let (st, body) = self
            .0
            .call(Method::GET, path, None, ACCEPT_JSON)
            .await?;
        if st == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !st.is_success() {
            return Err(api_error(&format!("GET {path}"), st, &body));
        }
        serde_json::from_str(&body)
            .map(Some)
            .map_err(|e| format!("GET {path}: {e}"))
    }

    /// Removes everything of one resource in `ns` and reports what is left.
    pub async fn delete_gvr(
        &self,
        r: &Resource,
        ns: &str,
        deleted_at: i64,
        now: i64,
    ) -> (GvrState, Result<(), String>) {
        let estimate = match self.estimate(&r.gvr, ns, deleted_at, now).await {
            Ok(e) => e,
            Err(e) => return (GvrState::default(), Err(e)),
        };
        let kept = || GvrState {
            estimate,
            ..GvrState::default()
        };
        let path = r.gvr.namespaced_path(ns);
        let collected = match r.delete_collection {
            true => match self.delete_collection(&path).await {
                Ok(supported) => supported,
                Err(e) => return (kept(), Err(e)),
            },
            false => false,
        };
        if !r.list {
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
                logic::after_delete(estimate, ns, &r.gvr, left, finalizers)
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
