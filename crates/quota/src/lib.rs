//! ResourceQuota usage math, shared by the apiserver's admission and the controller manager's
//! quota controller so both measure usage identically.
//!
//! Everything here is pure: callers list objects (from a store or the API) and feed them in.
//! Matches upstream's `pkg/quota/v1/evaluator/core` (release-1.37) for pods, services and
//! PersistentVolumeClaims, plus plain object counts for any other `count/<resource>` entry.

pub mod pod;
pub mod quantity;
pub mod scope;

use pod::{pod_usage_milli, quota_to_pod_resource};
use quantity::{
    format_milli_bytes, format_milli_cpu, format_milli_integer, parse_quantity_milli,
    quantity_format_type,
};
use scope::{pod_matches_quota_scope, pvc_matches_quota_scope, quota_has_pod_scopes};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const STORAGE_CLASS_SUFFIX: &str = ".storageclass.storage.k8s.io/";

/// Which objects a quota entry is measured over.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    Pods,
    Services,
    Pvcs,
    /// Counts every object of a resource; the object bodies are never read.
    Objects {
        group: String,
        plural: String,
    },
}

impl Source {
    /// `(group, plural)` of the listed resource.
    pub fn list_target(&self) -> (&str, &str) {
        match self {
            Source::Pods => ("", "pods"),
            Source::Services => ("", "services"),
            Source::Pvcs => ("", "persistentvolumeclaims"),
            Source::Objects { group, plural } => (group, plural),
        }
    }

    /// Whether `Usage::add` reads the object; a counted resource needs only the number of objects.
    pub fn reads_body(&self) -> bool {
        !matches!(self, Source::Objects { .. })
    }
}

/// Parse a hard limit that is a plain object count.
pub fn parse_count(s: &str) -> Option<u64> {
    s.parse::<u64>().ok()
}

/// Whether `resource` is one of the PVC quota entries: the claim count, the requested storage,
/// or either of those restricted to a storage class.
pub fn is_pvc_resource(resource: &str) -> bool {
    matches!(
        resource,
        "persistentvolumeclaims" | "count/persistentvolumeclaims" | "requests.storage"
    ) || storage_class_entry(resource).is_some()
}

/// `(class, "persistentvolumeclaims" | "requests.storage")` of
/// `<class>.storageclass.storage.k8s.io/<resource>`.
fn storage_class_entry(resource: &str) -> Option<(&str, &str)> {
    let (class, what) = resource.split_once(STORAGE_CLASS_SUFFIX)?;
    matches!(what, "persistentvolumeclaims" | "requests.storage").then_some((class, what))
}

/// Whether `resource` is a service-type count quota (services.nodeports, services.loadbalancers).
pub fn is_service_type_quota(resource: &str) -> bool {
    matches!(
        resource,
        "services.nodeports"
            | "count/services.nodeports"
            | "services.loadbalancers"
            | "count/services.loadbalancers"
    )
}

/// The objects a quota entry `resource` is measured over, or None for an entry nothing can
/// measure (the controller leaves such a key in `status.used` alone).
pub fn source_of(resource: &str) -> Option<Source> {
    let objects = |group: &str, plural: &str| Source::Objects {
        group: group.to_owned(),
        plural: plural.to_owned(),
    };
    if is_service_type_quota(resource) {
        return Some(Source::Services);
    }
    if is_pvc_resource(resource) {
        return Some(Source::Pvcs);
    }
    match resource {
        "pods" | "count/pods" => return Some(Source::Pods),
        "services" | "count/services" => return Some(Source::Services),
        "secrets" | "count/secrets" => return Some(objects("", "secrets")),
        "configmaps" | "count/configmaps" => return Some(objects("", "configmaps")),
        "replicationcontrollers" | "count/replicationcontrollers" => {
            return Some(objects("", "replicationcontrollers"))
        }
        "resourcequotas" | "count/resourcequotas" => return Some(objects("", "resourcequotas")),
        "deployments.apps" | "count/deployments.apps" => {
            return Some(objects("apps", "deployments"))
        }
        "statefulsets.apps" | "count/statefulsets.apps" => {
            return Some(objects("apps", "statefulsets"))
        }
        "daemonsets.apps" | "count/daemonsets.apps" => return Some(objects("apps", "daemonsets")),
        "replicasets.apps" | "count/replicasets.apps" => {
            return Some(objects("apps", "replicasets"))
        }
        "jobs.batch" | "count/jobs.batch" => return Some(objects("batch", "jobs")),
        "cronjobs.batch" | "count/cronjobs.batch" => return Some(objects("batch", "cronjobs")),
        _ => {}
    }
    // `count/<plural>.<group>` for any other resource. Splits on the FIRST dot: CRD groups are
    // domain-like and carry dots of their own, a plural resource name never does.
    if let Some(suffix) = resource.strip_prefix("count/") {
        if let Some((plural, group)) = suffix.split_once('.') {
            return Some(objects(group, plural));
        }
        return Some(objects("", suffix));
    }
    quota_to_pod_resource(resource).map(|_| Source::Pods)
}

/// A service's contribution to a services.* quota entry, in whole units.
pub fn service_quota_units(service: &Value, resource: &str) -> u64 {
    let svc_type = service["spec"]["type"].as_str().unwrap_or("ClusterIP");
    let ports = service["spec"]["ports"].as_array();
    let num_ports = ports.map_or(0, |a| a.len()) as u64;
    match resource {
        "services" | "count/services" => 1,
        "services.nodeports" | "count/services.nodeports" => match svc_type {
            "NodePort" => num_ports,
            "LoadBalancer" => {
                if service["spec"]["allocateLoadBalancerNodePorts"].as_bool() == Some(false) {
                    ports.map_or(0, |a| {
                        a.iter()
                            .filter(|p| p["nodePort"].as_i64().unwrap_or(0) != 0)
                            .count()
                    }) as u64
                } else {
                    num_ports
                }
            }
            _ => 0,
        },
        "services.loadbalancers" | "count/services.loadbalancers" => {
            u64::from(svc_type == "LoadBalancer")
        }
        _ => 0,
    }
}

fn pvc_class(pvc: &Value) -> &str {
    pvc["metadata"]["annotations"]["volume.beta.kubernetes.io/storage-class"]
        .as_str()
        .or_else(|| pvc["spec"]["storageClassName"].as_str())
        .unwrap_or("")
}

/// The storage a claim is charged, in whole bytes as milli-units: the request, rounded up to a
/// byte, or what the controller has allocated for an in-progress expansion if that is larger.
fn pvc_storage_milli(pvc: &Value) -> Option<i64> {
    let whole = |v: &Value| {
        v.as_str()
            .and_then(parse_quantity_milli)
            .map(|m| (m + 999).div_euclid(1000) * 1000)
    };
    let requested = whole(&pvc["spec"]["resources"]["requests"]["storage"])?;
    Some(
        whole(&pvc["status"]["allocatedResources"]["storage"])
            .map_or(requested, |a| a.max(requested)),
    )
}

/// What one claim is charged to the PVC quota entry `resource`, in milli-units.
pub fn pvc_usage_milli(resource: &str, pvc: &Value) -> i64 {
    let class = pvc_class(pvc);
    match resource {
        "persistentvolumeclaims" | "count/persistentvolumeclaims" => 1000,
        "requests.storage" => pvc_storage_milli(pvc).unwrap_or(0),
        _ => match storage_class_entry(resource) {
            Some((c, _)) if c != class || class.is_empty() => 0,
            Some((_, "persistentvolumeclaims")) => 1000,
            Some(_) => pvc_storage_milli(pvc).unwrap_or(0),
            None => 0,
        },
    }
}

/// Format a milli-quantity the way a quota entry's `status.used` is written.
pub fn format_quantity(resource: &str, milli: i64) -> String {
    match quantity_format_type(resource) {
        "cpu" => format_milli_cpu(milli),
        "bytes" => format_milli_bytes(milli),
        _ => format_milli_integer(milli),
    }
}

/// Whether the quota entry `quota_resource` covers the resource `(group, resource)`.
pub fn quota_resource_covers(quota_resource: &str, group: &str, resource: &str) -> bool {
    if quota_resource == resource && group.is_empty() {
        return true;
    }
    if let Some(suffix) = quota_resource.strip_prefix("count/") {
        if suffix == resource && group.is_empty() {
            return true;
        }
        if resource_group_matches(suffix, resource, group) {
            return true;
        }
    }
    resource_group_matches(quota_resource, resource, group)
}

/// Splits a `"<resource>.<group>"`-shaped quota resource name on the KNOWN `resource`
/// prefix (not the last dot) and compares the remainder to `group`.
///
/// CRD groups are conventionally domain-like (e.g. `example.com`) and DRA's built-in
/// group is `resource.k8s.io` — both contain dots themselves. Splitting on the LAST dot
/// instead mis-parses `"widgets.example.com"` as resource=`"widgets.example"`,
/// group=`"com"`, so it never matches the real `(resource="widgets", group="example.com")`
/// pair and the hard limit would never be enforced.
fn resource_group_matches(quota_suffix: &str, resource: &str, group: &str) -> bool {
    quota_suffix
        .strip_prefix(resource)
        .and_then(|rest| rest.strip_prefix('.'))
        == Some(group)
}

/// Usage of one quota's `spec.hard` entries, accumulated object by object.
pub struct Usage {
    entries: Vec<(String, Source)>,
    scopes: Value,
    scoped: bool,
    milli: BTreeMap<String, i64>,
    now_secs: i64,
}

impl Usage {
    /// Every `spec.hard` entry that has a source starts at zero, as upstream: a resource nothing
    /// is using still reports `0`. `now_secs` is when "stuck terminating" is judged.
    pub fn new(quota: &Value, now_secs: i64) -> Self {
        let entries: Vec<_> = quota["spec"]["hard"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, _)| Some((k.clone(), source_of(k)?)))
            .collect();
        let milli = entries.iter().map(|(k, _)| (k.clone(), 0)).collect();
        Usage {
            entries,
            scopes: serde_json::json!({"spec": {
                "scopes": quota["spec"]["scopes"],
                "scopeSelector": quota["spec"]["scopeSelector"],
            }}),
            scoped: quota_has_pod_scopes(quota),
            milli,
            now_secs,
        }
    }

    /// The distinct objects to list.
    pub fn sources(&self) -> BTreeSet<Source> {
        self.entries.iter().map(|(_, s)| s.clone()).collect()
    }

    /// Adds one object of `source`. A scoped quota measures pods and claims that match its
    /// scopes and nothing else, as no scope exists for any other kind.
    pub fn add(&mut self, source: &Source, item: &Value) {
        let in_scope = !self.scoped
            || match source {
                Source::Pods => pod_matches_quota_scope(&self.scopes, item),
                Source::Pvcs => pvc_matches_quota_scope(&self.scopes, item),
                _ => false,
            };
        if !in_scope {
            return;
        }
        for (resource, s) in &self.entries {
            if s != source {
                continue;
            }
            let delta = match source {
                Source::Pods => pod_usage_milli(resource, item, self.now_secs),
                Source::Services => service_quota_units(item, resource) as i64 * 1000,
                Source::Pvcs => pvc_usage_milli(resource, item),
                Source::Objects { .. } => 1000,
            };
            *self.milli.entry(resource.clone()).or_default() += delta;
        }
    }

    /// Adds `count` objects of a source that does not read bodies.
    pub fn add_count(&mut self, source: &Source, count: u64) {
        if self.scoped {
            return;
        }
        for (resource, s) in &self.entries {
            if s == source {
                *self.milli.entry(resource.clone()).or_default() += count as i64 * 1000;
            }
        }
    }

    /// Milli-units measured so far for `resource`.
    pub fn milli(&self, resource: &str) -> i64 {
        self.milli.get(resource).copied().unwrap_or(0)
    }

    /// `status.used` values for every measurable `spec.hard` entry.
    pub fn finish(self) -> BTreeMap<String, String> {
        self.milli
            .into_iter()
            .map(|(k, m)| {
                let v = format_quantity(&k, m);
                (k, v)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod usage_tests;
