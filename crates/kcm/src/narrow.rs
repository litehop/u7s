//! Narrow object shapes: only the fields controllers read, so each cached
//! object stays small. Unknown fields are dropped at decode time.

use crate::informer::Object;
use crate::selector::{IntoSelector, LabelSelector, Selector};
use crate::time::parse_time;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRef {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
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

/// What the apiserver returns for `Accept: ...;as=PartialObjectMetadata`: `metadata` only.
#[derive(Clone, Debug, Deserialize)]
pub struct PartialObjectMetadata {
    pub metadata: Meta,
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

/// A condition with the fields controllers compare or age. Node-lifecycle ages the heartbeat and
/// transition times; the namespace controller diffs the whole set against what it would write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjCondition {
    #[serde(rename = "type", deserialize_with = "interned_str")]
    pub type_: Arc<str>,
    #[serde(deserialize_with = "interned_str")]
    pub status: Arc<str>,
    #[serde(default, deserialize_with = "interned")]
    pub reason: Option<Arc<str>>,
    pub message: Option<Box<str>>,
    #[serde(default, deserialize_with = "creation_time")]
    pub last_heartbeat_time: Option<i64>,
    #[serde(default, deserialize_with = "creation_time")]
    pub last_transition_time: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NsStatus {
    pub phase: Option<String>,
    pub conditions: Option<Vec<ObjCondition>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NsSpec {
    #[serde(default, deserialize_with = "interned_list")]
    pub finalizers: Box<[Arc<str>]>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NsMeta {
    pub name: String,
    pub uid: Option<Box<str>>,
    pub resource_version: Option<Box<str>>,
    #[serde(default, deserialize_with = "deletion_time")]
    pub deletion_timestamp: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowNs {
    pub metadata: NsMeta,
    #[serde(default)]
    pub spec: NsSpec,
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
pub(crate) fn intern(s: &str) -> Arc<str> {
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

fn interned_str<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
    let s: String = Deserialize::deserialize(d)?;
    Ok(intern(&s))
}

fn interned_list<'de, D: Deserializer<'de>>(d: D) -> Result<Box<[Arc<str>]>, D::Error> {
    let v: Option<Vec<String>> = Deserialize::deserialize(d)?;
    Ok(v.unwrap_or_default().iter().map(|s| intern(s)).collect())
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
            if k.contains('\0') || v.contains('\0') {
                continue;
            }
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

/// The owner reference with `controller: true`, packed as `apiVersion\0kind\0name\0uid`. A
/// reference with NUL in any field would shift the split, so decode drops it (no controller).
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
        .filter(|r| {
            ![&r.api_version, &r.kind, &r.name, &r.uid]
                .iter()
                .any(|f| f.contains('\0'))
        })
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
    /// Kept only while the pod's `DisruptionTarget` condition is `True`, the one write that is
    /// made against the cached version.
    #[serde(default, rename = "resourceVersion")]
    pub resource_version: Option<Box<str>>,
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
    #[serde(default)]
    pub annotations: PodAnnotations,
    /// `deletionGracePeriodSeconds`, 0 when absent.
    #[serde(
        default,
        rename = "deletionGracePeriodSeconds",
        deserialize_with = "grace_period"
    )]
    pub deletion_grace: i32,
    /// Whether `finalizers` holds `batch.kubernetes.io/job-tracking`.
    #[serde(default, rename = "finalizers", deserialize_with = "job_tracking")]
    pub job_finalizer: bool,
}

const JOB_TRACKING_FINALIZER: &str = "batch.kubernetes.io/job-tracking";
const COMPLETION_INDEX: &str = "batch.kubernetes.io/job-completion-index";
const INDEX_FAILURE_COUNT: &str = "batch.kubernetes.io/job-index-failure-count";
const INDEX_IGNORED_FAILURE_COUNT: &str = "batch.kubernetes.io/job-index-ignored-failure-count";

fn grace_period<'de, D: Deserializer<'de>>(d: D) -> Result<i32, D::Error> {
    let s: Option<i64> = Deserialize::deserialize(d)?;
    Ok(s.unwrap_or(0).clamp(0, i32::MAX.into()) as i32)
}

fn job_tracking<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let f: Option<Vec<String>> = Deserialize::deserialize(d)?;
    Ok(f.into_iter().flatten().any(|f| f == JOB_TRACKING_FINALIZER))
}

/// The annotations controllers read, parsed at decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PodAnnotations {
    /// `controller.kubernetes.io/pod-deletion-cost`, 0 when absent or not an int32.
    pub deletion_cost: i32,
    /// A Job pod's completion index; -1 when absent, not a number or negative.
    pub completion_index: i32,
    /// The Job index failure counts; 0 when absent, not a number or outside 0..=int32 max.
    pub index_failures: i32,
    pub index_ignored_failures: i32,
}

impl Default for PodAnnotations {
    fn default() -> Self {
        PodAnnotations {
            deletion_cost: 0,
            completion_index: -1,
            index_failures: 0,
            index_ignored_failures: 0,
        }
    }
}

impl<'de> Deserialize<'de> for PodAnnotations {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let a: Option<BTreeMap<String, String>> = Deserialize::deserialize(d)?;
        let a = a.unwrap_or_default();
        let int = |k: &str| a.get(k).and_then(|v| v.parse::<i32>().ok());
        Ok(PodAnnotations {
            deletion_cost: int("controller.kubernetes.io/pod-deletion-cost").unwrap_or(0),
            completion_index: int(COMPLETION_INDEX).filter(|i| *i >= 0).unwrap_or(-1),
            index_failures: int(INDEX_FAILURE_COUNT).filter(|i| *i >= 0).unwrap_or(0),
            index_ignored_failures: int(INDEX_IGNORED_FAILURE_COUNT)
                .filter(|i| *i >= 0)
                .unwrap_or(0),
        })
    }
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
    #[serde(default)]
    name: String,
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

/// A pod toleration. Strings are interned; the whole list is interned too (`Tolerations`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Toleration {
    #[serde(default, deserialize_with = "interned")]
    pub key: Option<Arc<str>>,
    #[serde(default, deserialize_with = "interned")]
    pub operator: Option<Arc<str>>,
    #[serde(default, deserialize_with = "interned")]
    pub value: Option<Arc<str>>,
    #[serde(default, deserialize_with = "interned")]
    pub effect: Option<Arc<str>>,
    pub toleration_seconds: Option<i64>,
}

/// A pod's tolerations in spec order. Admission gives nearly every pod the same list (not-ready
/// and unreachable for 300 s), so one allocation serves them all.
pub type Tolerations = Arc<[Toleration]>;

thread_local! {
    static INTERNED_TOLERATIONS: RefCell<(HashSet<Tolerations>, usize)> =
        RefCell::new((HashSet::new(), 0));
}

fn intern_tolerations(list: Vec<Toleration>) -> Tolerations {
    INTERNED_TOLERATIONS.with(|i| {
        let (set, prune_at) = &mut *i.borrow_mut();
        if let Some(a) = set.get(list.as_slice()) {
            return a.clone();
        }
        if set.len() >= (*prune_at).max(64) {
            set.retain(|a| Arc::strong_count(a) > 1);
            *prune_at = set.len() * 2;
        }
        let a: Tolerations = list.into();
        set.insert(a.clone());
        a
    })
}

#[derive(Deserialize)]
struct RawVolume {
    name: Option<Box<str>>,
    ephemeral: Option<serde::de::IgnoredAny>,
    #[serde(rename = "persistentVolumeClaim")]
    persistent_volume_claim: Option<RawClaimVolume>,
}

#[derive(Deserialize)]
struct RawClaimVolume {
    #[serde(rename = "claimName")]
    claim_name: Option<Box<str>>,
}

/// A volume of a pod that is backed by a PersistentVolumeClaim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimVolume {
    /// A `persistentVolumeClaim` volume: the claim's name.
    Claim(Box<str>),
    /// A generic ephemeral volume: the volume's name; its claim is `<pod>-<volume>`.
    Ephemeral(Box<str>),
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
    tolerations: Option<Vec<Toleration>>,
    volumes: Option<Vec<RawVolume>>,
    resource_claims: Option<Vec<RawPodClaim>>,
    scheduling_group: Option<RawSchedulingGroup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPodClaim {
    name: Box<str>,
    resource_claim_name: Option<Box<str>>,
    resource_claim_template_name: Option<Box<str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSchedulingGroup {
    pod_group_name: Option<Box<str>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawExtendedStatus {
    #[serde(default)]
    resource_claim_name: Box<str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClaimStatus {
    name: Box<str>,
    resource_claim_name: Option<Box<str>>,
}

/// One `spec.resourceClaims` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodClaim {
    pub name: Box<str>,
    /// `resourceClaimName`: a claim the user created.
    pub claim_name: Option<Box<str>>,
    pub template_name: Option<Box<str>>,
}

/// One `status.resourceClaimStatuses` entry: the generated claim of a pod claim, `None` when the
/// claim was deliberately not generated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodClaimStatus {
    pub name: Box<str>,
    pub claim: Option<Box<str>>,
}

/// What the ResourceClaim controller reads of a pod; present only on pods that use DRA.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodClaims {
    pub claims: Box<[PodClaim]>,
    pub statuses: Box<[PodClaimStatus]>,
    /// `status.extendedResourceClaimStatus.resourceClaimName`; `Some` once the status is set,
    /// empty if it names no claim.
    pub extended: Option<Box<str>>,
    /// `spec.schedulingGroup.podGroupName`.
    pub in_pod_group: Option<Box<str>>,
}

impl PodClaims {
    fn from_raw(spec: Option<&RawPodSpec>, status: Option<&RawPodStatus>) -> Option<Box<Self>> {
        let claims: Box<[PodClaim]> = spec
            .and_then(|s| s.resource_claims.as_deref())
            .into_iter()
            .flatten()
            .map(|c| PodClaim {
                name: c.name.clone(),
                claim_name: c.resource_claim_name.clone(),
                template_name: c.resource_claim_template_name.clone(),
            })
            .collect();
        let extended = status
            .and_then(|s| s.extended_resource_claim_status.as_ref())
            .map(|e| e.resource_claim_name.clone());
        if claims.is_empty() && extended.is_none() {
            return None;
        }
        Some(Box::new(PodClaims {
            claims,
            statuses: status
                .and_then(|s| s.resource_claim_statuses.as_deref())
                .into_iter()
                .flatten()
                .map(|s| PodClaimStatus {
                    name: s.name.clone(),
                    claim: s.resource_claim_name.clone(),
                })
                .collect(),
            extended,
            in_pod_group: spec
                .and_then(|s| s.scheduling_group.as_ref())
                .and_then(|g| g.pod_group_name.clone()),
        }))
    }

    /// The generated claim for pod claim `name` in `status.resourceClaimStatuses`.
    pub fn status(&self, name: &str) -> Option<&PodClaimStatus> {
        self.statuses.iter().find(|s| &*s.name == name)
    }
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
    pub tolerations: Tolerations,
    /// Whether any volume is a generic ephemeral volume; the templates are read live.
    pub has_ephemeral_volume: bool,
    /// Whether any volume is a `persistentVolumeClaim` volume.
    pub has_claim_volume: bool,
    /// The claim-backed volumes in spec order.
    pub claim_volumes: Box<[ClaimVolume]>,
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
            tolerations: intern_tolerations(r.tolerations.unwrap_or_default()),
            has_ephemeral_volume: r.volumes.iter().flatten().any(|v| v.ephemeral.is_some()),
            has_claim_volume: r
                .volumes
                .iter()
                .flatten()
                .any(|v| v.persistent_volume_claim.is_some()),
            claim_volumes: r
                .volumes
                .into_iter()
                .flatten()
                .filter_map(|v| match (v.persistent_volume_claim, v.ephemeral) {
                    (Some(c), _) => Some(ClaimVolume::Claim(c.claim_name.unwrap_or_default())),
                    (None, Some(_)) => Some(ClaimVolume::Ephemeral(v.name.unwrap_or_default())),
                    _ => None,
                })
                .collect(),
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
    reason: Option<String>,
    observed_generation: Option<i64>,
}

/// What the disruption controller needs of a pod's `DisruptionTarget=True` condition to decide
/// whether it is stale and to clear it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisruptionTarget {
    /// Seconds since the epoch of the condition's last transition; 0 if unset.
    pub since: i64,
    /// The kubelet set it, so the pod is terminating however long that takes.
    pub by_kubelet: bool,
    /// The condition tracks the pod's generation.
    pub has_observed_generation: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminated {
    exit_code: i32,
    finished_at: Option<String>,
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
    resource_claim_statuses: Option<Vec<RawClaimStatus>>,
    extended_resource_claim_status: Option<RawExtendedStatus>,
}

#[derive(Clone, Debug, Default)]
pub struct PodStatus {
    pub phase: Phase,
    pub reason: Option<Box<str>>,
    pub conditions: PodConditions,
    /// Set only while the `DisruptionTarget` condition is `True`.
    pub disruption_target: Option<Box<DisruptionTarget>>,
    /// Seconds since the epoch of the Ready condition's last transition, while it is `True`.
    pub ready_since: Option<i64>,
    pub pod_ips: Box<[String]>,
    /// Terminated regular and init containers.
    pub terminated: Box<[ContainerExit]>,
    /// The highest restart count among the regular containers.
    pub max_restarts: i32,
    /// The sum of restart counts over regular and init containers.
    pub total_restarts: i32,
    /// When the last container finished, 0 unless every regular container and every sidecar has.
    containers_finished: i64,
    /// Seconds since the epoch of the Ready condition's last transition, while it is `False`; 0
    /// if there is none.
    ready_false_at: i64,
}

/// The latest `finishedAt` of `statuses`, `None` as soon as one has not finished. `prev` is kept
/// only if `statuses` is empty or all finished.
fn latest_finish<'a>(
    prev: Option<i64>,
    statuses: impl Iterator<Item = &'a RawContainerStatus>,
) -> Option<i64> {
    let mut latest = prev;
    for c in statuses {
        let t = c
            .state
            .as_ref()?
            .terminated
            .as_ref()?
            .finished_at
            .as_deref()
            .and_then(parse_time)?;
        latest = Some(latest.map_or(t, |p| p.max(t)));
    }
    latest
}

impl PodStatus {
    /// `sidecars` names the init containers with `restartPolicy: Always`, which outlive the
    /// regular containers and so also decide when the pod finished.
    fn from_raw(r: RawPodStatus, sidecars: &HashSet<String>) -> Self {
        let mut conditions = PodConditions::default();
        let mut other = Vec::new();
        let mut ready_since = None;
        let mut ready_false_at = 0;
        let mut disruption_target = None;
        for c in r.conditions.into_iter().flatten() {
            let is_true = c.status == "True";
            if is_true && c.type_ == "DisruptionTarget" {
                disruption_target = Some(Box::new(DisruptionTarget {
                    since: c
                        .last_transition_time
                        .as_deref()
                        .and_then(parse_time)
                        .unwrap_or(0),
                    by_kubelet: c.reason.as_deref() == Some("TerminationByKubelet"),
                    has_observed_generation: c.observed_generation.unwrap_or(0) != 0,
                }));
            }
            match KNOWN_CONDITIONS.iter().position(|k| *k == c.type_) {
                Some(i) => {
                    let code = match c.status.as_str() {
                        "True" => COND_TRUE,
                        "False" => COND_FALSE,
                        "Unknown" => COND_UNKNOWN,
                        _ => 0,
                    };
                    conditions.known |= code << (2 * i);
                    if c.type_ == "Ready" {
                        let at = c.last_transition_time.as_deref().and_then(parse_time);
                        if is_true {
                            ready_since = at;
                        } else if c.status == "False" {
                            ready_false_at = at.unwrap_or(0);
                        }
                    }
                }
                None => other.push(Cond {
                    type_: c.type_,
                    status: c.status,
                }),
            }
        }
        conditions.other = other.into();
        let restarts = |cs: &Option<Vec<RawContainerStatus>>| {
            cs.iter()
                .flatten()
                .filter_map(|c| c.restart_count)
                .collect::<Vec<_>>()
        };
        let max_restarts = restarts(&r.container_statuses)
            .into_iter()
            .max()
            .unwrap_or(0);
        let total_restarts = restarts(&r.container_statuses)
            .into_iter()
            .chain(restarts(&r.init_container_statuses))
            .fold(0i32, |a, n| a.saturating_add(n));
        let containers_finished = latest_finish(None, r.container_statuses.iter().flatten())
            .and_then(|t| {
                latest_finish(
                    Some(t),
                    r.init_container_statuses
                        .iter()
                        .flatten()
                        .filter(|c| sidecars.contains(&c.name)),
                )
            })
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
            disruption_target,
            ready_since,
            pod_ips: r.pod_ips.into_iter().flatten().map(|p| p.ip).collect(),
            terminated,
            max_restarts,
            total_restarts,
            containers_finished,
            ready_false_at,
        }
    }
}

#[derive(Deserialize)]
struct RawPod {
    metadata: PodMeta,
    spec: Option<RawPodSpec>,
    status: Option<RawPodStatus>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(from = "RawPod")]
pub struct Pod {
    pub metadata: PodMeta,
    pub spec: Option<PodSpec>,
    pub status: Option<PodStatus>,
    pub dra: Option<Box<PodClaims>>,
}

impl From<RawPod> for Pod {
    fn from(r: RawPod) -> Self {
        let dra = PodClaims::from_raw(r.spec.as_ref(), r.status.as_ref());
        let sidecars: HashSet<String> = r
            .spec
            .iter()
            .flat_map(|s| s.init_containers.iter().flatten())
            .filter(|c| c.restart_policy.as_deref() == Some("Always"))
            .map(|c| c.name.clone())
            .collect();
        let status = r.status.map(|s| PodStatus::from_raw(s, &sidecars));
        let mut metadata = r.metadata;
        if status
            .as_ref()
            .is_none_or(|s| s.disruption_target.is_none())
        {
            metadata.resource_version = None;
        }
        Pod {
            metadata,
            spec: r.spec.map(PodSpec::from),
            status,
            dra,
        }
    }
}

impl Pod {
    /// Seconds since the epoch at which the pod finished, as the Job controller orders failures:
    /// the last container finishing, else the Ready=False transition, else the deletion time less
    /// its grace period, else the creation time.
    pub fn finished_at(&self) -> i64 {
        let s = self.status.as_ref();
        if let Some(t) = s.map(|s| s.containers_finished).filter(|t| *t != 0) {
            return t;
        }
        if let Some(t) = s.map(|s| s.ready_false_at).filter(|t| *t != 0) {
            return t;
        }
        match self.metadata.deletion_timestamp {
            Some(t) => t - i64::from(self.metadata.deletion_grace),
            None => self.metadata.creation_timestamp.unwrap_or(0),
        }
    }
}

impl Object for Pod {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

namespaced_object!(NarrowPod, NarrowRs, NarrowCm, PartialObjectMetadata);

impl Object for NarrowNs {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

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
    #[serde(rename = "podCIDR")]
    pub pod_cidr: Option<Box<str>>,
    #[serde(default, rename = "podCIDRs")]
    pub pod_cidrs: Box<[Box<str>]>,
    #[serde(default)]
    pub unschedulable: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeStatus {
    pub conditions: Option<Vec<ObjCondition>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeMeta {
    pub name: String,
    pub uid: Option<Box<str>>,
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "creation_time")]
    pub creation_timestamp: Option<i64>,
    #[serde(default, deserialize_with = "deletion_time")]
    pub deletion_timestamp: Option<i64>,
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

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseMeta {
    pub name: Box<str>,
    pub namespace: Option<Box<str>>,
    pub resource_version: Option<Box<str>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseSpec {
    /// Microseconds since the epoch.
    #[serde(default, deserialize_with = "micro_time")]
    pub renew_time: Option<i64>,
}

/// Shared projection of a Lease: a node's heartbeat is its `renewTime`.
#[derive(Clone, Debug, Deserialize)]
pub struct Lease {
    pub metadata: LeaseMeta,
    pub spec: Option<LeaseSpec>,
}

fn micro_time<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let s: Option<String> = Deserialize::deserialize(d)?;
    Ok(s.as_deref().and_then(crate::time::parse_time_micros))
}

impl Object for Lease {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// Shared projection of `/api/v1/persistentvolumeclaims`: what the StatefulSet controller reads
/// of a claim (is it going away, who owns it, which version to patch against).
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PvcMeta {
    pub name: Box<str>,
    #[serde(default, deserialize_with = "interned")]
    pub namespace: Option<Arc<str>>,
    pub resource_version: Option<Box<str>>,
    #[serde(default, deserialize_with = "deletion_time")]
    pub deletion_timestamp: Option<i64>,
    pub owner_references: Option<Vec<OwnerRef>>,
    /// Whether `finalizers` holds `kubernetes.io/pvc-protection`; the list itself is read live
    /// before a write.
    #[serde(default, rename = "finalizers", deserialize_with = "pvc_protected")]
    pub protected: bool,
}

fn pvc_protected<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let f: Option<Vec<String>> = Deserialize::deserialize(d)?;
    Ok(f.into_iter()
        .flatten()
        .any(|f| f == "kubernetes.io/pvc-protection"))
}

fn phase_bound<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let p: Option<String> = Deserialize::deserialize(d)?;
    Ok(p.as_deref() == Some("Bound"))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PvcSpec {
    pub volume_attributes_class_name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PvcStatus {
    #[serde(default, rename = "phase", deserialize_with = "phase_bound")]
    pub bound: bool,
    pub current_volume_attributes_class_name: Option<String>,
    pub modify_volume_status: Option<ModifyVolumeStatus>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModifyVolumeStatus {
    #[serde(default)]
    pub target_volume_attributes_class_name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pvc {
    pub metadata: PvcMeta,
    #[serde(default)]
    pub spec: PvcSpec,
    #[serde(default)]
    pub status: PvcStatus,
}

impl Pvc {
    /// Every VolumeAttributesClass this claim still depends on: desired, applied, and in flight.
    pub fn vac_names(&self) -> impl Iterator<Item = &str> {
        [
            self.spec.volume_attributes_class_name.as_deref(),
            self.status.current_volume_attributes_class_name.as_deref(),
            self.status
                .modify_volume_status
                .as_ref()
                .map(|m| m.target_volume_attributes_class_name.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|n| !n.is_empty())
    }
}

impl Object for Pvc {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterMeta {
    pub name: String,
    pub uid: Option<String>,
    pub resource_version: Option<String>,
    #[serde(default, deserialize_with = "creation_time")]
    pub creation_timestamp: Option<i64>,
    #[serde(default, deserialize_with = "deletion_time")]
    pub deletion_timestamp: Option<i64>,
    #[serde(default)]
    pub finalizers: Vec<String>,
    #[serde(default)]
    pub labels: PackedLabels,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

/// The claim a volume is reserved for; `uid` is empty until the claim is bound.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ClaimRef {
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub uid: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PvSpec {
    #[serde(default)]
    pub capacity: BTreeMap<String, String>,
    #[serde(default)]
    pub access_modes: Vec<String>,
    pub claim_ref: Option<ClaimRef>,
    pub storage_class_name: Option<String>,
    pub persistent_volume_reclaim_policy: Option<String>,
    pub volume_mode: Option<String>,
    pub volume_attributes_class_name: Option<String>,
    pub csi: Option<CsiSource>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CsiSource {
    #[serde(default)]
    pub driver: String,
    #[serde(default)]
    pub volume_handle: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PvStatus {
    pub phase: Option<String>,
}

/// Shared projection of `/api/v1/persistentvolumes`.
#[derive(Clone, Debug, Deserialize)]
pub struct Pv {
    pub metadata: ClusterMeta,
    #[serde(default)]
    pub spec: PvSpec,
    #[serde(default)]
    pub status: PvStatus,
}

impl Object for Pv {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// Shared projection of `/apis/storage.k8s.io/v1/storageclasses`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageClass {
    pub metadata: ClusterMeta,
    #[serde(default)]
    pub provisioner: String,
    pub volume_binding_mode: Option<String>,
}

impl Object for StorageClass {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaSpec {
    #[serde(default)]
    pub attacher: String,
    #[serde(default)]
    pub node_name: String,
    #[serde(default)]
    pub source: VaSource,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaSource {
    pub persistent_volume_name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct VaStatus {
    #[serde(default)]
    pub attached: bool,
}

/// Shared projection of `/apis/storage.k8s.io/v1/volumeattachments`.
#[derive(Clone, Debug, Deserialize)]
pub struct Va {
    pub metadata: ClusterMeta,
    #[serde(default)]
    pub spec: VaSpec,
    #[serde(default)]
    pub status: VaStatus,
}

impl Object for Va {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CsiDriverSpec {
    pub attach_required: Option<bool>,
}

/// Shared projection of `/apis/storage.k8s.io/v1/csidrivers`.
#[derive(Clone, Debug, Deserialize)]
pub struct CsiDriver {
    pub metadata: ClusterMeta,
    #[serde(default)]
    pub spec: CsiDriverSpec,
}

impl Object for CsiDriver {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// Shared projection of `/apis/storage.k8s.io/v1/volumeattributesclasses`.
#[derive(Clone, Debug, Deserialize)]
pub struct Vac {
    pub metadata: ClusterMeta,
}

impl Object for Vac {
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
/// read, and what routes a pod to its Job. The pod template, by far the largest part of a Job, is
/// dropped: the Job controller reads the live object when it syncs.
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
    pub generation: i64,
    /// `None` if absent or not a valid selector.
    pub selector: Option<Selector>,
    pub active_deadline_seconds: Option<i64>,
    /// `spec.managedBy` names a controller other than the built-in one.
    pub externally_managed: bool,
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
    generation: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct JobSpec {
    ttl_seconds_after_finished: Option<i64>,
    active_deadline_seconds: Option<i64>,
    selector: Option<LabelSelector>,
    managed_by: Option<String>,
}

/// The `spec.managedBy` value that names this controller.
pub const JOB_CONTROLLER_NAME: &str = "kubernetes.io/job-controller";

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
        let spec = r.spec.unwrap_or_default();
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
            generation: r.metadata.generation.unwrap_or(0),
            ttl_seconds_after_finished: spec.ttl_seconds_after_finished,
            active_deadline_seconds: spec.active_deadline_seconds,
            externally_managed: spec
                .managed_by
                .as_deref()
                .is_some_and(|m| m != JOB_CONTROLLER_NAME),
            selector: spec.selector.and_then(IntoSelector::into_selector),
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
    fn nul_bearing_labels_are_dropped_so_a_value_cannot_forge_extra_labels() {
        let p: PodMeta = serde_json::from_value(json!({
            "name": "p",
            "labels": {"a": "x\u{0}app\u{0}web", "b\u{0}c": "v", "ok": "1"},
        }))
        .unwrap();
        assert_eq!(p.labels.get("app"), None, "forged label must not appear");
        assert_eq!(p.labels.iter().collect::<Vec<_>>(), vec![("ok", "1")]);
    }

    #[test]
    fn a_cached_claim_round_trips_its_owner_references_into_a_patch_unchanged() {
        let refs = json!([
            {"apiVersion": "x/v1", "kind": "Other", "name": "o", "uid": "u0"},
            {"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "db", "uid": "u1",
             "controller": true, "blockOwnerDeletion": true}]);
        let c: Pvc = serde_json::from_value(json!({"metadata": {
            "name": "data-db-0", "namespace": "ns", "resourceVersion": "7",
            "deletionTimestamp": "2026-11-26T00:00:00Z", "ownerReferences": refs,
            "labels": {"a": "b"}}, "spec": {"volumeName": "pv"}}))
        .unwrap();
        assert_eq!(
            serde_json::to_value(c.metadata.owner_references).unwrap(),
            refs,
            "a merge patch replaces ownerReferences wholesale, so a foreign reference must survive the cache"
        );
        assert!(c.metadata.deletion_timestamp.is_some());
        assert_eq!(c.metadata.resource_version.as_deref(), Some("7"));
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
    fn nul_in_owner_ref_cannot_forge_a_controller_uid() {
        for field in ["apiVersion", "kind", "name", "uid"] {
            let mut r = json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "rs",
                "uid": "u1", "controller": true});
            r[field] = json!("a\u{0}VICTIM");
            let p = pod(json!({"metadata": {"name": "p", "ownerReferences": [r]}}));
            assert!(
                p.metadata.controller.is_none(),
                "a tenant must not be able to make a controller believe it owns a pod it \
                 doesn't: NUL in {field} shifts the packed split"
            );
        }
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
                .annotations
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
                .annotations
                .deletion_cost,
            0
        );
    }

    #[test]
    fn job_annotations_and_finalizer_are_read_and_junk_counts_as_absent() {
        let ann = |a: serde_json::Value| {
            pod(json!({"metadata": {"name": "p", "annotations": a}}))
                .metadata
                .annotations
        };
        let idx = "batch.kubernetes.io/job-completion-index";
        assert_eq!(ann(json!({ idx: "7" })).completion_index, 7);
        assert_eq!(
            ann(json!({ idx: "-1" })).completion_index,
            -1,
            "a negative index would otherwise be a valid slot below zero"
        );
        assert_eq!(ann(json!({ idx: "x" })).completion_index, -1);
        assert_eq!(ann(json!({})).completion_index, -1);
        let a = ann(json!({
            "batch.kubernetes.io/job-index-failure-count": "3",
            "batch.kubernetes.io/job-index-ignored-failure-count": "-2"}));
        assert_eq!((a.index_failures, a.index_ignored_failures), (3, 0));
        let with = |f: serde_json::Value| {
            pod(json!({"metadata": {"name": "p", "finalizers": f}}))
                .metadata
                .job_finalizer
        };
        assert!(with(json!(["x", "batch.kubernetes.io/job-tracking"])));
        assert!(!with(json!(["batch.kubernetes.io/job-tracking-not"])));
        assert!(!with(json!(null)));
    }

    #[test]
    fn finish_time_prefers_containers_then_ready_false_then_deletion_then_creation() {
        let at = |s: &str| parse_time(s).unwrap();
        let p = |meta: serde_json::Value, status: serde_json::Value, spec: serde_json::Value| {
            let mut m = json!({"name": "p", "creationTimestamp": "2026-01-01T00:00:00Z"});
            m.as_object_mut()
                .unwrap()
                .extend(meta.as_object().unwrap().clone());
            pod(json!({"metadata": m, "spec": spec, "status": status}))
        };
        let t = |s: &str| json!({"terminated": {"exitCode": 1, "finishedAt": s}});
        let ready_false = json!({"type": "Ready", "status": "False",
            "lastTransitionTime": "2026-01-01T00:00:20Z"});
        let none = json!({});
        let done = p(
            none.clone(),
            json!({"containerStatuses": [
                {"name": "a", "state": t("2026-01-01T00:00:10Z")},
                {"name": "b", "state": t("2026-01-01T00:00:12Z")}],
                "conditions": [ready_false.clone()]}),
            none.clone(),
        );
        assert_eq!(done.finished_at(), at("2026-01-01T00:00:12Z"));
        let running = json!({"containerStatuses": [
            {"name": "a", "state": t("2026-01-01T00:00:10Z")},
            {"name": "b", "state": {"running": {}}}], "conditions": [ready_false.clone()]});
        assert_eq!(
            p(none.clone(), running, none.clone()).finished_at(),
            at("2026-01-01T00:00:20Z"),
            "a container still running means the containers have not finished"
        );
        let sidecar_spec = json!({"initContainers": [{"name": "s", "restartPolicy": "Always"}]});
        let sidecar_running = json!({
            "containerStatuses": [{"name": "a", "state": t("2026-01-01T00:00:10Z")}],
            "initContainerStatuses": [{"name": "s", "state": {"running": {}}}],
            "conditions": [ready_false]});
        assert_eq!(
            p(none.clone(), sidecar_running, sidecar_spec.clone()).finished_at(),
            at("2026-01-01T00:00:20Z"),
            "a sidecar that is still up outlives the regular containers"
        );
        let sidecar_done = json!({
            "containerStatuses": [{"name": "a", "state": t("2026-01-01T00:00:10Z")}],
            "initContainerStatuses": [
                {"name": "s", "state": t("2026-01-01T00:00:15Z")},
                {"name": "plain-init", "state": {"running": {}}}]});
        assert_eq!(
            p(none.clone(), sidecar_done, sidecar_spec).finished_at(),
            at("2026-01-01T00:00:15Z")
        );
        let deleted = json!({"deletionTimestamp": "2026-01-01T00:01:00Z",
            "deletionGracePeriodSeconds": 30});
        assert_eq!(
            p(deleted, none.clone(), none.clone()).finished_at(),
            at("2026-01-01T00:00:30Z")
        );
        assert_eq!(
            p(none.clone(), none.clone(), none).finished_at(),
            at("2026-01-01T00:00:00Z")
        );
    }

    #[test]
    fn restarts_sum_over_regular_and_init_containers() {
        let p = pod(json!({"metadata": {"name": "p"}, "status": {
            "containerStatuses": [{"name": "a", "restartCount": 2}, {"name": "b", "restartCount": 3}],
            "initContainerStatuses": [{"name": "i", "restartCount": 4}]}}));
        let s = p.status.unwrap();
        assert_eq!((s.total_restarts, s.max_restarts), (9, 3));
    }

    #[test]
    fn node_keeps_what_ipam_and_lifecycle_read_and_drops_the_rest() {
        let n: Node = serde_json::from_value(json!({
            "metadata": {"name": "n1", "uid": "u-1", "deletionTimestamp": "2026-01-01T00:00:00Z",
                "labels": {"topology.kubernetes.io/zone": "z"}, "annotations": {"a": "b"}},
            "spec": {"podCIDR": "10.244.1.0/24", "podCIDRs": ["10.244.1.0/24", "fd00::/64"],
                "unschedulable": true, "providerID": "x"},
            "status": {"conditions": [{"type": "Ready", "status": "Unknown",
                "reason": "NodeStatusUnknown", "message": "Kubelet stopped posting node status.",
                "lastHeartbeatTime": "2026-01-02T03:04:05Z",
                "lastTransitionTime": "2026-01-02T03:05:05Z"}], "images": [{"names": ["x"]}]}}))
        .unwrap();
        let spec = n.spec.unwrap();
        assert_eq!(spec.pod_cidr.as_deref(), Some("10.244.1.0/24"));
        assert_eq!(
            spec.pod_cidrs.len(),
            2,
            "dual-stack nodes carry both families"
        );
        assert!(spec.unschedulable);
        assert!(n.metadata.deletion_timestamp.is_some());
        let c = &n.status.unwrap().conditions.unwrap()[0];
        assert_eq!(
            (&*c.type_, &*c.status, c.reason.as_deref()),
            ("Ready", "Unknown", Some("NodeStatusUnknown"))
        );
        assert_eq!(
            c.last_transition_time.unwrap() - c.last_heartbeat_time.unwrap(),
            60,
            "node-lifecycle ages a node by these two times; they must survive decode"
        );
    }

    #[test]
    fn node_without_cidrs_reads_as_unallocated_not_as_an_error() {
        let n: Node =
            serde_json::from_value(json!({"metadata": {"name": "n1"}, "spec": {}})).unwrap();
        let spec = n.spec.unwrap();
        assert!(spec.pod_cidr.is_none() && spec.pod_cidrs.is_empty() && !spec.unschedulable);
        assert!(n.metadata.deletion_timestamp.is_none());
    }

    #[test]
    fn namespace_keeps_finalizers_conditions_and_the_deletion_mark() {
        let ns = |v| serde_json::from_value::<NarrowNs>(v).unwrap();
        let a = ns(
            json!({"metadata": {"name": "a", "uid": "u", "deletionTimestamp": "garbage"},
            "spec": {"finalizers": ["kubernetes", "example.com/hold"]},
            "status": {"phase": "Terminating", "conditions": [
                {"type": "NamespaceContentRemaining", "status": "True", "reason": "SomeResourcesRemain",
                 "message": "pods", "lastTransitionTime": "2026-01-02T03:04:05Z"}]}}),
        );
        assert!(
            a.metadata.deletion_timestamp.is_some(),
            "an unparseable stamp still means terminating"
        );
        assert_eq!(a.spec.finalizers.len(), 2);
        let c = &a.status.as_ref().unwrap().conditions.as_ref().unwrap()[0];
        assert_eq!(c.message.as_deref(), Some("pods"));
        let b = ns(json!({"metadata": {"name": "b"}, "status": {"conditions": [
            {"type": "NamespaceContentRemaining", "status": "True"}]}}));
        assert!(b.spec.finalizers.is_empty() && b.metadata.deletion_timestamp.is_none());
        let bc = &b.status.unwrap().conditions.unwrap()[0];
        assert!(
            Arc::ptr_eq(&c.type_, &bc.type_),
            "condition types repeat across hundreds of namespaces and must share one allocation"
        );
    }
}
