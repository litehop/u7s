//! What the apiserver serves, read from aggregated discovery: which resources the collector
//! monitors, and how an ownerReference's `apiVersion`/`kind` maps to a resource path.

use crate::informer::enc;
use hyper::Method;
use politeia::HyperApiClient;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc};

const ACCEPT_AGGREGATED: &str =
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
}

impl Resource {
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
    /// Resources the collector monitors: at the preferred version of each group (a resource the
    /// preferred version lacks comes from the next version that has it), supporting `delete`,
    /// `list` and `watch`, without `events`.
    pub deletable: Vec<Resource>,
    /// Every served `(apiVersion, kind)`, for resolving ownerReferences.
    pub mapper: HashMap<(String, String), Arc<Resource>>,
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
                    };
                    let verbs = |want: &str| {
                        r["verbs"]
                            .as_array()
                            .is_some_and(|vs| vs.iter().any(|v| v == want))
                    };
                    if verbs("delete")
                        && verbs("list")
                        && verbs("watch")
                        && !ignored(group, resource)
                        && seen.insert((group.to_owned(), resource.to_owned()))
                    {
                        d.deletable.push(res.clone());
                    }
                    d.mapper
                        .insert((api_version.clone(), kind.to_owned()), Arc::new(res));
                }
            }
        }
    }
    d.deletable.sort_by(|a, b| a.path().cmp(&b.path()));
    d
}

/// Fetches both lists; an error means discovery is unusable this round.
pub async fn fetch(client: &HyperApiClient) -> Result<Discovered, String> {
    let mut lists = Vec::with_capacity(2);
    for path in ["/api", "/apis"] {
        let (st, body) = client
            .request_accept(Method::GET, path, ACCEPT_AGGREGATED)
            .await
            .map_err(|e| format!("GET {path}: {e:#}"))?;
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
