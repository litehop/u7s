//! The RESTMapper and scale-kind resolver of client-go's scale client, and the custom-metrics
//! version getter of `k8s.io/metrics`, all read from one aggregated-discovery snapshot. Like
//! the deferred discovery mapper, a lookup that misses refetches once; a periodic [`reset`]
//! (upstream's 30 s `mapper.Reset()`) is the caller's.
//!
//! [`reset`]: Discovery::reset

use super::Http;
use crate::controllers::garbage_collector::discovery::ACCEPT_AGGREGATED;
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub const CUSTOM_METRICS_GROUP: &str = "custom.metrics.k8s.io";
/// The versions the custom metrics client speaks (`MetricVersions`).
const CUSTOM_METRICS_VERSIONS: [&str; 2] = ["v1beta2", "v1beta1"];

/// A kind served at `group/version` as `resource`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub group: String,
    pub version: String,
    pub resource: String,
    pub kind: String,
    pub namespaced: bool,
}

impl Mapping {
    /// `/api/v1` or `/apis/<group>/<version>`.
    pub fn base(&self) -> String {
        match self.group.as_str() {
            "" => format!("/api/{}", self.version),
            g => format!("/apis/{g}/{}", self.version),
        }
    }
}

/// The kind a resource's `scale` subresource speaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScaleKind {
    pub group: String,
    pub version: String,
    pub kind: String,
}

impl ScaleKind {
    pub fn api_version(&self) -> String {
        match self.group.as_str() {
            "" => self.version.clone(),
            g => format!("{g}/{}", self.version),
        }
    }
}

#[derive(Debug)]
struct Resource {
    mapping: Mapping,
    scale: Option<ScaleKind>,
}

#[derive(Debug)]
struct Group {
    name: String,
    /// Preferred version first, as the apiserver lists them.
    versions: Vec<(String, Vec<Resource>)>,
}

#[derive(Debug, Default)]
pub struct Snapshot {
    groups: Vec<Group>,
}

impl Snapshot {
    /// Reads the core group list and the other groups' list as served for
    /// `APIGroupDiscoveryList`. A version served `freshness: Stale` (an unavailable aggregated
    /// backend) is skipped: its resources are unknown.
    pub fn parse(core: &Value, apis: &Value) -> Snapshot {
        let mut groups = Vec::new();
        for list in [core, apis] {
            for g in list["items"].as_array().into_iter().flatten() {
                let name = g["metadata"]["name"].as_str().unwrap_or("").to_owned();
                let mut versions = Vec::new();
                for v in g["versions"].as_array().into_iter().flatten() {
                    let Some(version) = v["version"].as_str() else {
                        continue;
                    };
                    if v["freshness"] == "Stale" {
                        continue;
                    }
                    let resources = v["resources"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|r| parse_resource(&name, version, r))
                        .collect();
                    versions.push((version.to_owned(), resources));
                }
                groups.push(Group { name, versions });
            }
        }
        Snapshot { groups }
    }

    fn group(&self, name: &str) -> Option<&Group> {
        self.groups.iter().find(|g| g.name == name)
    }

    fn rest_mappings(&self, group: &str, kind: &str) -> Vec<Mapping> {
        let Some(g) = self.group(group) else {
            return Vec::new();
        };
        g.versions
            .iter()
            .flat_map(|(_, rs)| rs)
            .filter(|r| r.mapping.kind == kind)
            .map(|r| r.mapping.clone())
            .collect()
    }

    fn resource_for(&self, group: &str, resource: &str) -> Option<Mapping> {
        self.group(group)?
            .versions
            .iter()
            .flat_map(|(_, rs)| rs)
            .find(|r| r.mapping.resource == resource)
            .map(|r| r.mapping.clone())
    }

    fn scale_kind(&self, m: &Mapping) -> Option<ScaleKind> {
        self.group(&m.group)?
            .versions
            .iter()
            .filter(|(v, _)| *v == m.version)
            .flat_map(|(_, rs)| rs)
            .find(|r| r.mapping.resource == m.resource)?
            .scale
            .clone()
    }

    /// `AvailableAPIsGetter.PreferredVersion`: the group's preferred version if the client knows
    /// it, else the first listed version it knows.
    fn custom_metrics_version(&self) -> Result<String, String> {
        let g = self
            .group(CUSTOM_METRICS_GROUP)
            .ok_or_else(|| format!("no custom metrics API ({CUSTOM_METRICS_GROUP}) registered"))?;
        g.versions
            .iter()
            .map(|(v, _)| v)
            .find(|v| CUSTOM_METRICS_VERSIONS.contains(&v.as_str()))
            .cloned()
            .ok_or_else(|| "no known available metric versions found".to_owned())
    }
}

fn parse_resource(group: &str, version: &str, r: &Value) -> Option<Resource> {
    let kind = r["responseKind"]["kind"].as_str()?;
    let scale = r["subresources"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["subresource"] == "scale")
        .and_then(|s| {
            let k = &s["responseKind"];
            let or = |field: &str, default: &str| {
                k[field]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default)
                    .to_owned()
            };
            Some(ScaleKind {
                group: or("group", group),
                version: or("version", version),
                kind: k["kind"].as_str()?.to_owned(),
            })
        });
    Some(Resource {
        mapping: Mapping {
            group: group.to_owned(),
            version: version.to_owned(),
            resource: r["resource"].as_str()?.to_owned(),
            kind: kind.to_owned(),
            namespaced: r["scope"] == "Namespaced",
        },
        scale,
    })
}

pub struct Discovery<H> {
    http: Arc<H>,
    cache: Mutex<Option<Arc<Snapshot>>>,
}

impl<H: Http> Discovery<H> {
    pub fn new(http: Arc<H>) -> Self {
        Discovery {
            http,
            cache: Mutex::new(None),
        }
    }

    /// Forgets what was discovered; the next lookup refetches.
    pub fn reset(&self) {
        *self.cache.lock().unwrap() = None;
    }

    /// The cached snapshot, or a freshly fetched one (flagged `true`).
    async fn snapshot(&self) -> Result<(Arc<Snapshot>, bool), String> {
        if let Some(s) = self.cache.lock().unwrap().clone() {
            return Ok((s, false));
        }
        let mut lists = Vec::with_capacity(2);
        for path in ["/api", "/apis"] {
            let (st, body) = self.http.get(path, ACCEPT_AGGREGATED).await?;
            if !st.is_success() {
                return Err(super::failure("GET", path, st, &body));
            }
            let v: Value = serde_json::from_str(&body).map_err(|e| format!("GET {path}: {e}"))?;
            if v["kind"] != "APIGroupDiscoveryList" {
                return Err(format!("GET {path}: not aggregated discovery"));
            }
            lists.push(v);
        }
        let snap = Arc::new(Snapshot::parse(&lists[0], &lists[1]));
        *self.cache.lock().unwrap() = Some(snap.clone());
        Ok((snap, true))
    }

    /// Applies `f` to the snapshot, and once more to a fresh one when the cached one misses.
    async fn find<R>(&self, f: impl Fn(&Snapshot) -> Option<R>) -> Result<Option<R>, String> {
        let (snap, fetched) = self.snapshot().await?;
        if let Some(r) = f(&snap) {
            return Ok(Some(r));
        }
        if fetched {
            return Ok(None);
        }
        self.reset();
        Ok(f(&self.snapshot().await?.0))
    }

    /// `RESTMappings(GroupKind)`: every served version of the kind, preferred first.
    pub async fn rest_mappings(&self, group: &str, kind: &str) -> Result<Vec<Mapping>, String> {
        self.find(|s| Some(s.rest_mappings(group, kind)).filter(|m| !m.is_empty()))
            .await?
            .ok_or_else(|| no_match_kind(group, kind))
    }

    /// `RESTMapping(GroupKind)`: the preferred version of the kind.
    pub async fn rest_mapping(&self, group: &str, kind: &str) -> Result<Mapping, String> {
        let mut all = self.rest_mappings(group, kind).await?;
        Ok(all.swap_remove(0))
    }

    /// `ResourceFor` with no version: the group's preferred version that serves `resource`.
    pub async fn resource_for(&self, group: &str, resource: &str) -> Result<Mapping, String> {
        self.find(|s| s.resource_for(group, resource))
            .await?
            .ok_or_else(|| {
                let gr = if group.is_empty() {
                    resource.to_owned()
                } else {
                    format!("{resource}.{group}")
                };
                format!("no matches for {gr}")
            })
    }

    pub async fn scale_kind(&self, m: &Mapping) -> Result<ScaleKind, String> {
        self.find(|s| s.scale_kind(m)).await?.ok_or_else(|| {
            format!(
                "could not find scale subresource for {}/{} {} in discovery information",
                m.group, m.version, m.resource
            )
        })
    }

    /// The version of `custom.metrics.k8s.io` to query.
    pub async fn custom_metrics_version(&self) -> Result<String, String> {
        let (snap, fetched) = self.snapshot().await?;
        match snap.custom_metrics_version() {
            Ok(v) => Ok(v),
            Err(_) if !fetched => {
                self.reset();
                self.snapshot().await?.0.custom_metrics_version()
            }
            Err(e) => Err(e),
        }
    }
}

fn no_match_kind(group: &str, kind: &str) -> String {
    format!("no matches for kind {kind:?} in group {group:?}")
}
