//! What the apiserver serves, read from aggregated discovery: which resources the collector
//! monitors, and how an ownerReference's `apiVersion`/`kind` maps to a resource path.

use crate::informer::enc;
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

pub const ACCEPT_AGGREGATED: &str =
    "application/json;g=apidiscovery.k8s.io;v=v2;as=APIGroupDiscoveryList,application/json";

/// A served kind and where its objects live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    /// `/api/v1` or `/apis/<group>/<version>`.
    pub base: String,
    pub resource: String,
    pub api_version: String,
    pub kind: String,
    pub namespaced: bool,
    pub verbs: Vec<String>,
}

impl Resource {
    pub fn has(&self, verb: &str) -> bool {
        self.verbs.iter().any(|v| v == verb)
    }

    /// The collection, across all namespaces.
    pub fn path(&self) -> String {
        format!("{}/{}", self.base, self.resource)
    }

    pub fn group(&self) -> &str {
        super::graph::group_of(&self.api_version)
    }

    /// One object. `ns` is ignored for a cluster-scoped resource; names are escaped because
    /// they come from objects any tenant can write.
    pub fn object_path(&self, ns: &str, name: &str) -> String {
        let name = match name {
            "." | ".." => name.replace('.', "%2E"),
            _ => enc(name),
        };
        match self.namespaced {
            true => format!(
                "{}/namespaces/{}/{}/{name}",
                self.base,
                enc(ns),
                self.resource
            ),
            false => format!("{}/{}/{name}", self.base, self.resource),
        }
    }
}

#[derive(Debug, Default)]
pub struct Discovered {
    /// One version per group resource, as upstream's `ServerPreferredResources`: the group's
    /// preferred (first listed) version, or for a resource it lacks the next version that has
    /// it. Verbs are not consulted here, so a resource the preferred version cannot delete is
    /// not rescued by an older version that can.
    pub preferred: Vec<Resource>,
    /// What the collector monitors: `preferred` supporting `delete`, `list` and `watch`,
    /// without `events`.
    pub deletable: Vec<Resource>,
    /// Every served `(apiVersion, kind)`, for resolving ownerReferences.
    pub mapper: HashMap<(String, String), Arc<Resource>>,
    /// Versions the apiserver served `freshness: Stale` (an unavailable aggregated backend):
    /// their resources are unknown, not absent, so none are listed above, as client-go drops
    /// stale versions into `ErrGroupDiscoveryFailed`.
    pub failed: BTreeSet<String>,
}

impl Discovered {
    /// Carries over what `old` knew of the failed versions: an owner in an unavailable group
    /// must still resolve (and then fail its live read) rather than look unmappable or absent.
    pub fn keep_failed(&mut self, old: &HashMap<(String, String), Arc<Resource>>) {
        for (k, r) in old.iter().filter(|((gv, _), _)| self.failed.contains(gv)) {
            self.mapper.insert(k.clone(), r.clone());
        }
    }

    /// client-go's `ErrGroupDiscoveryFailed` text for `failed`.
    pub fn failure(&self) -> Option<String> {
        if self.failed.is_empty() {
            return None;
        }
        let each: Vec<String> = self
            .failed
            .iter()
            .map(|gv| format!("{gv}: stale GroupVersion discovery: {gv}"))
            .collect();
        Some(format!(
            "unable to retrieve the complete list of server APIs: {}",
            each.join(", ")
        ))
    }
}

/// Events change constantly and own nothing, so the collector never watches them.
fn ignored(group: &str, resource: &str) -> bool {
    resource == "events" && matches!(group, "" | "events.k8s.io")
}

/// Reads the core group list and the other groups' list, as served for
/// `APIGroupDiscoveryList`.
pub fn parse(core: &Value, apis: &Value) -> Discovered {
    let mut d = Discovered::default();
    let mut seen = std::collections::HashSet::new();
    for list in [core, apis] {
        for g in list["items"].as_array().into_iter().flatten() {
            let group = g["metadata"]["name"].as_str().unwrap_or("");
            for v in g["versions"].as_array().into_iter().flatten() {
                let Some(version) = v["version"].as_str() else {
                    continue;
                };
                let (base, api_version) = match group {
                    "" => (format!("/api/{version}"), version.to_owned()),
                    _ => (format!("/apis/{group}/{version}"), format!("{group}/{version}")),
                };
                if v["freshness"] == "Stale" {
                    d.failed.insert(api_version);
                    continue;
                }
                for r in v["resources"].as_array().into_iter().flatten() {
                    let (Some(resource), Some(kind)) =
                        (r["resource"].as_str(), r["responseKind"]["kind"].as_str())
                    else {
                        continue;
                    };
                    let res = Resource {
                        base: base.clone(),
                        resource: resource.to_owned(),
                        api_version: api_version.clone(),
                        kind: kind.to_owned(),
                        namespaced: r["scope"] == "Namespaced",
                        verbs: r["verbs"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect(),
                    };
                    if seen.insert((group.to_owned(), resource.to_owned())) {
                        d.preferred.push(res.clone());
                    }
                    d.mapper
                        .insert((api_version.clone(), kind.to_owned()), Arc::new(res));
                }
            }
        }
    }
    d.preferred.sort_by_key(Resource::path);
    d.deletable = d
        .preferred
        .iter()
        .filter(|r| {
            r.has("delete") && r.has("list") && r.has("watch") && !ignored(r.group(), &r.resource)
        })
        .cloned()
        .collect();
    d
}

/// Fetches both lists with `get`, which returns the status and body of a GET sent with
/// `ACCEPT_AGGREGATED`; an error means discovery is unusable this round.
pub async fn fetch_with<F, Fut>(get: F) -> Result<Discovered, String>
where
    F: Fn(&'static str) -> Fut,
    Fut: std::future::Future<Output = Result<(StatusCode, String), String>>,
{
    let mut lists = Vec::with_capacity(2);
    for path in ["/api", "/apis"] {
        let (st, body) = get(path).await?;
        if !st.is_success() {
            return Err(format!("GET {path}: HTTP {st}"));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| format!("GET {path}: {e}"))?;
        if v["kind"] != "APIGroupDiscoveryList" {
            return Err(format!("GET {path}: not aggregated discovery"));
        }
        lists.push(v);
    }
    Ok(parse(&lists[0], &lists[1]))
}

pub async fn fetch(client: &HyperApiClient) -> Result<Discovered, String> {
    fetch_with(|path| async move {
        client
            .request_accept(Method::GET, path, ACCEPT_AGGREGATED)
            .await
            .map_err(|e| format!("GET {path}: {e:#}"))
    })
    .await
}
