//! Narrow object shapes: only the fields controllers read, so each cached
//! object stays small. Unknown fields are dropped at decode time.

use crate::informer::Object;
use crate::time::parse_time;
use serde::{Deserialize, Deserializer};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRef {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
    pub controller: Option<bool>,
    pub block_owner_deletion: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
    pub resource_version: Option<String>,
    pub labels: Option<BTreeMap<String, String>>,
    pub owner_references: Option<Vec<OwnerRef>>,
}

/// `Object` for a type whose `metadata` has `name` and an optional `namespace`.
macro_rules! namespaced_object {
    ($($t:ty),+) => {$(
        impl Object for $t {
            fn namespace(&self) -> &str {
                self.metadata.namespace.as_deref().unwrap_or("")
            }
            fn name(&self) -> &str {
                &self.metadata.name
            }
        }
    )+};
}
pub(crate) use namespaced_object;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Cond {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NarrowPodStatus {
    pub phase: Option<String>,
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowPod {
    pub metadata: Meta,
    pub status: Option<NarrowPodStatus>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RsSpec {
    pub replicas: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowRs {
    pub metadata: Meta,
    pub spec: Option<RsSpec>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NsStatus {
    pub phase: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowNs {
    pub metadata: Meta,
    pub status: Option<NsStatus>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CmMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub annotations: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowCm {
    pub metadata: CmMeta,
    pub data: Option<BTreeMap<String, String>>,
}

thread_local! {
    static INTERNED: RefCell<Interner> = RefCell::new(Interner::default());
}

#[derive(Default)]
struct Interner {
    set: HashSet<Arc<str>>,
    prune_at: usize,
}

/// One shared allocation per distinct value: pods of a ReplicaSet repeat their namespace, node,
/// labels and owner. Entries nobody holds are dropped when the set doubles, so churned values
/// (every rollout's `pod-template-hash`) do not accumulate.
fn intern(s: &str) -> Arc<str> {
    INTERNED.with(|i| {
        let mut i = i.borrow_mut();
        if let Some(a) = i.set.get(s) {
            return a.clone();
        }
        if i.set.len() >= i.prune_at.max(64) {
            i.set.retain(|a| Arc::strong_count(a) > 1);
            i.prune_at = i.set.len() * 2;
        }
        let a: Arc<str> = s.into();
        i.set.insert(a.clone());
        a
    })
}

fn interned<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Arc<str>>, D::Error> {
    let s: Option<String> = Deserialize::deserialize(d)?;
    Ok(s.as_deref().map(intern))
}

fn creation_time<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let s: Option<String> = Deserialize::deserialize(d)?;
    Ok(s.as_deref().and_then(parse_time))
}

/// Presence is what matters; a timestamp that does not parse still counts as set.
fn deletion_time<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let s: Option<String> = Deserialize::deserialize(d)?;
    Ok(s.map(|s| parse_time(&s).unwrap_or(0)))
}

/// Labels in one shared allocation, `key\0value\0key\0value` in key order: a `BTreeMap` costs a
/// whole leaf node however few labels it holds. Label keys and values cannot contain NUL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedLabels(Arc<str>);

impl Default for PackedLabels {
    fn default() -> Self {
        PackedLabels(intern(""))
    }
}

impl PackedLabels {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        let mut parts = self.0.split('\0');
        std::iter::from_fn(move || Some((parts.next()?, parts.next()?)))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.iter().find(|(k, _)| *k == key).map(|(_, v)| v)
    }
}

impl<'de> Deserialize<'de> for PackedLabels {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let map: Option<BTreeMap<String, String>> = Deserialize::deserialize(d)?;
        let mut packed = String::new();
        for (k, v) in map.into_iter().flatten() {
            if !packed.is_empty() {
                packed.push('\0');
            }
            packed.push_str(&k);
            packed.push('\0');
            packed.push_str(&v);
        }
        Ok(PackedLabels(intern(&packed)))
    }
}

/// The owner reference with `controller: true`, packed as `apiVersion\0kind\0name\0uid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControllerRef(Arc<str>);

impl ControllerRef {
    fn part(&self, i: usize) -> &str {
        self.0.split('\0').nth(i).unwrap_or("")
    }
    pub fn api_version(&self) -> &str {
        self.part(0)
    }
    pub fn kind(&self) -> &str {
        self.part(1)
    }
    pub fn name(&self) -> &str {
        self.part(2)
    }
    pub fn uid(&self) -> &str {
        self.part(3)
    }
}

fn controller_ref<'de, D: Deserializer<'de>>(d: D) -> Result<Option<ControllerRef>, D::Error> {
    let refs: Option<Vec<OwnerRef>> = Deserialize::deserialize(d)?;
    Ok(refs
        .into_iter()
        .flatten()
        .find(|r| r.controller == Some(true))
        .map(|r| {
            ControllerRef(intern(&format!(
                "{}\0{}\0{}\0{}",
                r.api_version, r.kind, r.name, r.uid
            )))
        }))
}

/// Shared projection of `/api/v1/pods`: the union of what every controller reads. The registry
/// holds one shape per resource, so a controller that needs another field adds it here. Cached
/// per pod, so everything is packed, interned or derived at decode (see `bytes_per_pod`).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PodMeta {
    pub name: Box<str>,
    #[serde(default, deserialize_with = "interned")]
    pub namespace: Option<Arc<str>>,
    pub uid: Option<Box<str>>,
    pub generation: Option<i64>,
    /// Seconds since the epoch.
    #[serde(default, deserialize_with = "creation_time")]
    pub creation_timestamp: Option<i64>,
    #[serde(default, deserialize_with = "deletion_time")]
    pub deletion_timestamp: Option<i64>,
    #[serde(default)]
    pub labels: PackedLabels,
    #[serde(
        default,
        rename = "ownerReferences",
        deserialize_with = "controller_ref"
    )]
    pub controller: Option<ControllerRef>,
    /// `controller.kubernetes.io/pod-deletion-cost`, 0 when absent or not an int32.
    #[serde(default, rename = "annotations", deserialize_with = "deletion_cost")]
    pub deletion_cost: i32,
}

fn deletion_cost<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    let annotations: Option<BTreeMap<String, String>> = Deserialize::deserialize(d)?;
    Ok(annotations
        .and_then(|a| {
            a.get("controller.kubernetes.io/pod-deletion-cost")?
                .parse()
                .ok()
        })
        .unwrap_or(0))
}

/// A container port that has a name: the only ones a Service `targetPort` can refer to.
#[derive(Clone, Debug)]
pub struct NamedPort {
    pub name: Arc<str>,
    pub port: i32,
    pub protocol: Arc<str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPort {
    name: Option<String>,
    container_port: i32,
    protocol: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContainer {
    ports: Option<Vec<RawPort>>,
    restart_policy: Option<String>,
}

#[derive(Deserialize)]
struct RawFieldRequirement {
    key: String,
    operator: String,
    values: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNodeSelectorTerm {
    match_fields: Option<Vec<RawFieldRequirement>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNodeSelector {
    node_selector_terms: Option<Vec<RawNodeSelectorTerm>>,
}

#[derive(Deserialize)]
struct RawNodeAffinity {
    #[serde(rename = "requiredDuringSchedulingIgnoredDuringExecution")]
    required: Option<RawNodeSelector>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAffinity {
    node_affinity: Option<RawNodeAffinity>,
}

/// The node a DaemonSet pod is pinned to by its required node affinity: the single value of the
/// first `metadata.name In` field requirement. `None` if there is none or it is not a single
/// value, which makes the pod ineligible for a DaemonSet's node accounting.
fn affinity_node(a: Option<RawAffinity>) -> Option<Arc<str>> {
    let terms = a?.node_affinity?.required?.node_selector_terms?;
    let req = terms
        .into_iter()
        .flat_map(|t| t.match_fields.into_iter().flatten())
        .find(|r| r.key == "metadata.name" && r.operator == "In")?;
    match req.values.as_deref() {
        Some([one]) => Some(intern(one)),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPodSpec {
    node_name: Option<String>,
    hostname: Option<Box<str>>,
    subdomain: Option<Box<str>>,
    containers: Option<Vec<RawContainer>>,
    init_containers: Option<Vec<RawContainer>>,
    affinity: Option<RawAffinity>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "RawPodSpec")]
pub struct PodSpec {
    pub node_name: Option<Arc<str>>,
    /// The node a still-unscheduled DaemonSet pod is pinned to by node affinity.
    pub affinity_node: Option<Arc<str>>,
    pub hostname: Option<Box<str>>,
    pub subdomain: Option<Box<str>>,
    /// Containers' named ports, then sidecars' (init containers with restartPolicy Always), in
    /// spec order: the lookup order of a Service's named `targetPort`.
    pub named_ports: Box<[NamedPort]>,
}

impl From<RawPodSpec> for PodSpec {
    fn from(r: RawPodSpec) -> Self {
        let sidecars = r
            .init_containers
            .into_iter()
            .flatten()
            .filter(|c| c.restart_policy.as_deref() == Some("Always"));
        let named_ports = r
            .containers
            .into_iter()
            .flatten()
            .chain(sidecars)
            .flat_map(|c| c.ports.into_iter().flatten())
            .filter_map(|p| {
                Some(NamedPort {
                    name: intern(p.name.as_deref().filter(|n| !n.is_empty())?),
                    port: p.container_port,
                    protocol: intern(p.protocol.as_deref().unwrap_or("TCP")),
                })
            })
            .collect();
        PodSpec {
            node_name: r.node_name.as_deref().map(intern),
            affinity_node: affinity_node(r.affinity),
            hostname: r.hostname,
            subdomain: r.subdomain,
            named_ports,
        }
    }
}

#[derive(Deserialize)]
struct RawPodIp {
    ip: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    Pending,
    Running,
    Succeeded,
    Failed,
    Unknown,
    /// Absent or not a phase the API defines.
    #[default]
    Other,
}

impl Phase {
    /// The API string; empty for `Other`.
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Pending => "Pending",
            Phase::Running => "Running",
            Phase::Succeeded => "Succeeded",
            Phase::Failed => "Failed",
            Phase::Unknown => "Unknown",
            Phase::Other => "",
        }
    }
}

impl<'de> Deserialize<'de> for Phase {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s: Option<String> = Deserialize::deserialize(d)?;
        Ok(match s.as_deref() {
            Some("Pending") => Phase::Pending,
            Some("Running") => Phase::Running,
            Some("Succeeded") => Phase::Succeeded,
            Some("Failed") => Phase::Failed,
            Some("Unknown") => Phase::Unknown,
            _ => Phase::Other,
        })
    }
}

const KNOWN_CONDITIONS: [&str; 5] = [
    "PodScheduled",
    "Initialized",
    "ContainersReady",
    "Ready",
    "DisruptionTarget",
];

/// Pod conditions: two bits per well-known type (absent / True / False / Unknown), and the
/// remaining types verbatim. A Job's `podFailurePolicy` matches any type against an explicit
/// status, so False and Unknown must stay distinct from absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodConditions {
    known: u16,
    other: Box<[Cond]>,
}

const COND_TRUE: u16 = 1;
const COND_FALSE: u16 = 2;
const COND_UNKNOWN: u16 = 3;

impl PodConditions {
    pub fn is_true(&self, type_: &str) -> bool {
        self.has(type_, "True")
    }

    /// Whether the pod has a `type_` condition with exactly this `status`.
    pub fn has(&self, type_: &str, status: &str) -> bool {
        match KNOWN_CONDITIONS.iter().position(|k| *k == type_) {
            Some(i) => {
                let want = match status {
                    "True" => COND_TRUE,
                    "False" => COND_FALSE,
                    "Unknown" => COND_UNKNOWN,
                    _ => return false,
                };
                (self.known >> (2 * i)) & 3 == want
            }
            None => self
                .other
                .iter()
                .any(|c| c.type_ == type_ && c.status == status),
        }
    }
}

/// A container that has terminated, for `podFailurePolicy` exit-code rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerExit {
    pub name: Arc<str>,
    pub exit_code: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCond {
    #[serde(rename = "type")]
    type_: String,
    status: String,
    last_transition_time: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminated {
    exit_code: i32,
}

#[derive(Deserialize)]
struct RawState {
    terminated: Option<RawTerminated>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContainerStatus {
    name: String,
    restart_count: Option<i32>,
    state: Option<RawState>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPodStatus {
    #[serde(default)]
    phase: Phase,
    reason: Option<Box<str>>,
    conditions: Option<Vec<RawCond>>,
    #[serde(rename = "podIPs")]
    pod_ips: Option<Vec<RawPodIp>>,
    container_statuses: Option<Vec<RawContainerStatus>>,
    init_container_statuses: Option<Vec<RawContainerStatus>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "RawPodStatus")]
pub struct PodStatus {
    pub phase: Phase,
    pub reason: Option<Box<str>>,
    pub conditions: PodConditions,
    /// Seconds since the epoch of the Ready condition's last transition, while it is `True`.
    pub ready_since: Option<i64>,
    pub pod_ips: Box<[String]>,
    /// Terminated regular and init containers.
    pub terminated: Box<[ContainerExit]>,
    /// The highest restart count among the regular containers.
    pub max_restarts: i32,
}

impl From<RawPodStatus> for PodStatus {
    fn from(r: RawPodStatus) -> Self {
        let mut conditions = PodConditions::default();
        let mut other = Vec::new();
        let mut ready_since = None;
        for c in r.conditions.into_iter().flatten() {
            let is_true = c.status == "True";
            match KNOWN_CONDITIONS.iter().position(|k| *k == c.type_) {
                Some(i) => {
                    let code = match c.status.as_str() {
                        "True" => COND_TRUE,
                        "False" => COND_FALSE,
                        "Unknown" => COND_UNKNOWN,
                        _ => 0,
                    };
                    conditions.known |= code << (2 * i);
                    if is_true && c.type_ == "Ready" {
                        ready_since = c.last_transition_time.as_deref().and_then(parse_time);
                    }
                }
                None => other.push(Cond {
                    type_: c.type_,
                    status: c.status,
                }),
            }
        }
        conditions.other = other.into();
        let max_restarts = r
            .container_statuses
            .iter()
            .flatten()
            .filter_map(|c| c.restart_count)
            .max()
            .unwrap_or(0);
        let terminated = r
            .container_statuses
            .into_iter()
            .chain(r.init_container_statuses)
            .flatten()
            .filter_map(|c| {
                let t = c.state?.terminated?;
                Some(ContainerExit {
                    name: intern(&c.name),
                    exit_code: t.exit_code,
                })
            })
            .collect();
        PodStatus {
            phase: r.phase,
            reason: r.reason,
            conditions,
            ready_since,
            pod_ips: r.pod_ips.into_iter().flatten().map(|p| p.ip).collect(),
            terminated,
            max_restarts,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pod {
    pub metadata: PodMeta,
    pub spec: Option<PodSpec>,
    pub status: Option<PodStatus>,
}

impl Object for Pod {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

namespaced_object!(NarrowPod, NarrowRs, NarrowNs, NarrowCm);

/// Shared projection of `/api/v1/nodes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Taint {
    pub key: String,
    pub value: Option<String>,
    pub effect: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeSpec {
    pub taints: Option<Vec<Taint>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeStatus {
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NodeMeta {
    pub name: String,
    pub labels: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Node {
    pub metadata: NodeMeta,
    pub spec: Option<NodeSpec>,
    pub status: Option<NodeStatus>,
}

impl Object for Node {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    Complete,
    Failed,
}

/// The controller owner of a Job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobOwner {
    pub kind: String,
    pub name: String,
    pub uid: String,
}

/// Shared projection of `/apis/batch/v1/jobs`: the union of what ttl-after-finished and cronjob
/// read. The pod template, by far the largest part of a Job, is dropped.
#[derive(Clone, Debug)]
pub struct Job {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub resource_version: String,
    pub deleting: bool,
    /// The owner with `controller: true`.
    pub owner: Option<JobOwner>,
    pub ttl_seconds_after_finished: Option<i64>,
    /// The first Complete or Failed condition that is True.
    pub finished: Option<Finished>,
    /// That condition's lastTransitionTime; `None` if it has none.
    pub finished_at: Option<i64>,
    /// Any Complete condition that is True, even after a Failed one.
    pub succeeded: bool,
    pub start_time: Option<i64>,
    pub completion_time: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobOwnerRef {
    kind: Option<String>,
    name: Option<String>,
    uid: Option<String>,
    controller: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobMeta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    resource_version: Option<String>,
    deletion_timestamp: Option<String>,
    owner_references: Option<Vec<JobOwnerRef>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct JobSpec {
    ttl_seconds_after_finished: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JobCond {
    #[serde(rename = "type")]
    type_: String,
    status: String,
    last_transition_time: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct JobStatus {
    conditions: Option<Vec<JobCond>>,
    start_time: Option<String>,
    completion_time: Option<String>,
}

#[derive(Deserialize)]
struct RawJob {
    metadata: JobMeta,
    spec: Option<JobSpec>,
    status: Option<JobStatus>,
}

impl<'de> Deserialize<'de> for Job {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = RawJob::deserialize(d)?;
        let status = r.status.unwrap_or_default();
        let conditions = status.conditions.unwrap_or_default();
        let first = conditions
            .iter()
            .filter(|c| c.status == "True")
            .find_map(|c| match c.type_.as_str() {
                "Complete" => Some((Finished::Complete, c)),
                "Failed" => Some((Finished::Failed, c)),
                _ => None,
            });
        Ok(Job {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            resource_version: r.metadata.resource_version.unwrap_or_default(),
            deleting: r.metadata.deletion_timestamp.is_some(),
            owner: r
                .metadata
                .owner_references
                .into_iter()
                .flatten()
                .find(|o| o.controller == Some(true))
                .map(|o| JobOwner {
                    kind: o.kind.unwrap_or_default(),
                    name: o.name.unwrap_or_default(),
                    uid: o.uid.unwrap_or_default(),
                }),
            ttl_seconds_after_finished: r.spec.and_then(|s| s.ttl_seconds_after_finished),
            finished: first.map(|(f, _)| f),
            finished_at: first
                .and_then(|(_, c)| c.last_transition_time.as_deref())
                .and_then(parse_time),
            succeeded: conditions
                .iter()
                .any(|c| c.type_ == "Complete" && c.status == "True"),
            start_time: status.start_time.as_deref().and_then(parse_time),
            completion_time: status.completion_time.as_deref().and_then(parse_time),
        })
    }
}

impl Object for Job {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(v: serde_json::Value) -> Pod {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn only_the_controller_owner_is_the_controller_ref() {
        let p = pod(json!({"metadata": {"name": "p", "ownerReferences": [
            {"apiVersion": "v1", "kind": "Service", "name": "svc", "uid": "u0"},
            {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "rs", "uid": "u1",
             "controller": true}]}}));
        let c = p.metadata.controller.unwrap();
        assert_eq!(
            (c.api_version(), c.kind(), c.name(), c.uid()),
            ("apps/v1", "ReplicaSet", "rs", "u1"),
            "adoption must not mistake a non-controller owner for the controller"
        );
        let orphan = pod(json!({"metadata": {"name": "p", "ownerReferences": [
            {"apiVersion": "v1", "kind": "Service", "name": "svc", "uid": "u0"}]}}));
        assert!(orphan.metadata.controller.is_none());
    }

    #[test]
    fn labels_are_looked_up_exactly_including_empty_values() {
        let p = pod(json!({"metadata": {"name": "p",
            "labels": {"app": "web", "empty": "", "tier": "fe"}}}));
        let l = &p.metadata.labels;
        assert_eq!(l.get("app"), Some("web"));
        assert_eq!(l.get("empty"), Some(""));
        assert_eq!(l.get("tier"), Some("fe"));
        assert_eq!(l.get("ap"), None, "a key prefix must not match");
        assert_eq!(l.get("web"), None, "a value must not match as a key");
        let none = pod(json!({"metadata": {"name": "q"}}));
        assert_eq!(none.metadata.labels.get("app"), None);
    }

    #[test]
    fn equal_labels_and_owners_share_one_allocation() {
        let mk = |name: &str| {
            pod(json!({"metadata": {"name": name, "namespace": "ns",
                "labels": {"app": "web"},
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet",
                    "name": "rs", "uid": "u1", "controller": true}]},
                "spec": {"nodeName": "n1"}}))
        };
        let (a, b) = (mk("a"), mk("b"));
        assert!(Arc::ptr_eq(&a.metadata.labels.0, &b.metadata.labels.0));
        assert!(Arc::ptr_eq(
            &a.metadata.controller.unwrap().0,
            &b.metadata.controller.unwrap().0
        ));
        assert!(Arc::ptr_eq(
            a.metadata.namespace.as_ref().unwrap(),
            b.metadata.namespace.as_ref().unwrap()
        ));
        assert!(Arc::ptr_eq(
            a.spec.unwrap().node_name.as_ref().unwrap(),
            b.spec.unwrap().node_name.as_ref().unwrap()
        ));
    }

    #[test]
    fn the_interner_drops_values_nobody_holds() {
        for i in 0..1000 {
            drop(intern(&format!("churn-{i}")));
        }
        INTERNED.with(|i| {
            assert!(
                i.borrow().set.len() < 300,
                "rollout-churned label sets must not accumulate for the life of the process"
            )
        });
    }

    #[test]
    fn status_keeps_what_workload_controllers_read() {
        let p = pod(json!({"metadata": {"name": "p"}, "status": {
            "phase": "Failed",
            "conditions": [
                {"type": "Ready", "status": "True", "lastTransitionTime": "2026-01-02T03:04:05Z"},
                {"type": "PodScheduled", "status": "False"},
                {"type": "DisruptionTarget", "status": "True"},
                {"type": "example.com/custom", "status": "True"}],
            "containerStatuses": [
                {"name": "a", "restartCount": 2, "state": {"terminated": {"exitCode": 42}}},
                {"name": "b", "restartCount": 5, "state": {"running": {}}}],
            "initContainerStatuses": [
                {"name": "i", "restartCount": 9, "state": {"terminated": {"exitCode": 0}}}],
            "podIPs": [{"ip": "10.0.0.1"}, {"ip": "fd00::1"}]}}));
        let s = p.status.unwrap();
        assert_eq!(s.phase, Phase::Failed);
        assert!(s.conditions.is_true("Ready"));
        assert!(s.conditions.is_true("DisruptionTarget"));
        assert!(s.conditions.is_true("example.com/custom"));
        assert!(!s.conditions.is_true("PodScheduled"));
        assert!(!s.conditions.is_true("Initialized"));
        assert!(
            s.conditions.has("PodScheduled", "False"),
            "a Job podFailurePolicy rule `PodScheduled False` must be able to match"
        );
        assert!(
            !s.conditions.has("Initialized", "False"),
            "absent is not False"
        );
        assert!(!s.conditions.has("PodScheduled", "True"));
        assert!(!s.conditions.has("PodScheduled", "Unknown"));
        assert_eq!(s.ready_since, parse_time("2026-01-02T03:04:05Z"));
        assert_eq!(
            s.max_restarts, 5,
            "init containers do not count toward restarts"
        );
        let exits: Vec<_> = s
            .terminated
            .iter()
            .map(|c| (&*c.name, c.exit_code))
            .collect();
        assert_eq!(
            exits,
            [("a", 42), ("i", 0)],
            "podFailurePolicy exit-code rules need every terminated container"
        );
        assert_eq!(&*s.pod_ips, ["10.0.0.1", "fd00::1"]);
    }

    #[test]
    fn missing_or_unknown_phase_is_not_a_live_phase() {
        let phase = |s: serde_json::Value| {
            pod(json!({"metadata": {"name": "p"}, "status": s}))
                .status
                .unwrap()
                .phase
        };
        assert_eq!(phase(json!({})), Phase::Other);
        assert_eq!(phase(json!({"phase": "Bogus"})), Phase::Other);
        assert_eq!(phase(json!({"phase": "Running"})), Phase::Running);
    }

    #[test]
    fn deletion_timestamp_means_terminating_even_if_unparseable() {
        let p = pod(json!({"metadata": {"name": "p", "deletionTimestamp": "garbage"}}));
        assert!(p.metadata.deletion_timestamp.is_some());
        let live = pod(json!({"metadata": {"name": "p"}}));
        assert!(live.metadata.deletion_timestamp.is_none());
    }

    #[test]
    fn pod_deletion_cost_annotation_is_read_and_junk_counts_as_zero() {
        let cost = |a: serde_json::Value| {
            pod(json!({"metadata": {"name": "p", "annotations": a}}))
                .metadata
                .deletion_cost
        };
        let key = "controller.kubernetes.io/pod-deletion-cost";
        assert_eq!(cost(json!({ key: "-5" })), -5);
        assert_eq!(cost(json!({ key: "2147483648" })), 0, "not an int32");
        assert_eq!(cost(json!({ key: "high" })), 0);
        assert_eq!(cost(json!({"other": "7"})), 0);
        assert_eq!(
            pod(json!({"metadata": {"name": "p"}}))
                .metadata
                .deletion_cost,
            0
        );
    }
}
