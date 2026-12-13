//! The decisions of the ResourceClaim controller, free of I/O: which claim a pod claim resolves to,
//! whether a pod needs work, which reservations are stale, and the bodies written to the
//! apiserver.

use crate::informer::Object;
use crate::narrow::{intern, Phase, Pod, PodClaim, PodClaimStatus, PodClaims};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::Arc};

pub const POD_CLAIM_ANNOTATION: &str = "resource.kubernetes.io/pod-claim-name";
pub const FINALIZER: &str = "resource.kubernetes.io/delete-protection";

#[derive(Deserialize)]
struct RawOwner {
    #[serde(rename = "apiVersion")]
    api_version: Box<str>,
    kind: Box<str>,
    name: Box<str>,
    uid: Box<str>,
    controller: Option<bool>,
}

/// The controlling owner of a claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub api_version: Box<str>,
    pub kind: Box<str>,
    pub name: Box<str>,
    pub uid: Box<str>,
}

fn controller<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Owner>, D::Error> {
    let refs: Option<Vec<RawOwner>> = Deserialize::deserialize(d)?;
    Ok(refs
        .into_iter()
        .flatten()
        .find(|o| o.controller == Some(true))
        .map(|o| Owner {
            api_version: o.api_version,
            kind: o.kind,
            name: o.name,
            uid: o.uid,
        }))
}

fn pod_claim_annotation<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Box<str>>, D::Error> {
    let a: Option<BTreeMap<String, String>> = Deserialize::deserialize(d)?;
    Ok(a.and_then(|mut a| a.remove(POD_CLAIM_ANNOTATION))
        .map(String::into_boxed_str))
}

fn builtin_finalizer<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let f: Option<Vec<String>> = Deserialize::deserialize(d)?;
    Ok(f.into_iter().flatten().any(|f| f == FINALIZER))
}

fn interned<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
    let s: String = Deserialize::deserialize(d)?;
    Ok(intern(&s))
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimMeta {
    pub name: Box<str>,
    #[serde(default = "no_namespace", deserialize_with = "interned")]
    pub namespace: Arc<str>,
    pub deletion_timestamp: Option<Box<str>>,
    #[serde(default, rename = "annotations", deserialize_with = "pod_claim_annotation")]
    pub pod_claim: Option<Box<str>>,
    #[serde(default, rename = "finalizers", deserialize_with = "builtin_finalizer")]
    pub has_finalizer: bool,
    #[serde(default, rename = "ownerReferences", deserialize_with = "controller")]
    pub controller: Option<Owner>,
}

fn no_namespace() -> Arc<str> {
    intern("")
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Consumer {
    #[serde(default, rename = "apiGroup")]
    pub api_group: Box<str>,
    pub resource: Box<str>,
    pub name: Box<str>,
    pub uid: Box<str>,
}

impl Consumer {
    pub fn is_pod(&self) -> bool {
        self.api_group.is_empty() && &*self.resource == "pods"
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimStatus {
    pub allocation: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    pub reserved_for: Vec<Consumer>,
}

/// The fields of a ResourceClaim the controller decides on; writes re-read the object live.
#[derive(Clone, Debug, Deserialize)]
pub struct Claim {
    pub metadata: ClaimMeta,
    #[serde(default)]
    pub status: ClaimStatus,
}

impl Object for Claim {
    fn namespace(&self) -> &str {
        &self.metadata.namespace
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

impl Claim {
    /// `metav1.IsControlledBy` for the owner with this UID.
    pub fn controlled_by(&self, uid: &str) -> bool {
        self.metadata.controller.as_ref().is_some_and(|c| &*c.uid == uid)
    }

    /// The pod that generated this claim: `(name, uid)` of a controlling `v1` `Pod` owner.
    pub fn owning_pod(&self) -> Option<(&str, &str)> {
        self.metadata
            .controller
            .as_ref()
            .filter(|c| &*c.api_version == "v1" && &*c.kind == "Pod")
            .map(|c| (&*c.name, &*c.uid))
    }

    fn reserved_for_pod(&self, uid: &str) -> bool {
        self.status.reserved_for.iter().any(|r| &*r.uid == uid)
    }
}

/// What a pod claim refers to, as `resourceclaim.Name`.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved<'a> {
    /// The claim to use; `check_owner` is set for generated claims, which must be controlled by
    /// the pod.
    Claim { name: &'a str, check_owner: bool },
    /// The claim was deliberately not generated.
    NotNeeded,
    /// A template claim whose claim is not recorded in `status.resourceClaimStatuses` yet.
    NotCreated,
    /// Neither `resourceClaimName` nor `resourceClaimTemplateName` is set.
    Unsupported,
}

pub fn resolve<'a>(claims: &'a PodClaims, pc: &'a PodClaim) -> Resolved<'a> {
    if let Some(name) = &pc.claim_name {
        return Resolved::Claim {
            name,
            check_owner: false,
        };
    }
    if pc.template_name.is_none() {
        return Resolved::Unsupported;
    }
    match claims.status(&pc.name) {
        Some(PodClaimStatus { claim: Some(name), .. }) => Resolved::Claim {
            name,
            check_owner: true,
        },
        Some(PodClaimStatus { claim: None, .. }) => Resolved::NotNeeded,
        None => Resolved::NotCreated,
    }
}

fn phase_terminal(pod: &Pod) -> bool {
    pod.status
        .as_ref()
        .is_some_and(|s| matches!(s.phase, Phase::Succeeded | Phase::Failed))
}

pub fn node_name(pod: &Pod) -> &str {
    pod.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .unwrap_or("")
}

pub fn uid(pod: &Pod) -> &str {
    pod.metadata.uid.as_deref().unwrap_or("")
}

/// Deleted before it was scheduled: it will never run.
fn deleted_unscheduled(pod: &Pod) -> bool {
    pod.metadata.deletion_timestamp.is_some() && node_name(pod).is_empty()
}

/// Whether it is certain that no container of the pod is running or ever will.
pub fn is_pod_done(pod: &Pod) -> bool {
    phase_terminal(pod) || deleted_unscheduled(pod)
}

/// Whether the pod may still use its claims; if not, the claims are re-checked so reservations
/// get released.
pub fn pod_may_run(pod: &Pod, deleted: bool) -> bool {
    !deleted && !is_pod_done(pod)
}

/// `resourceclaim.PodClaims`: the claims the pod references or was given.
pub fn pod_claims(pod: &Pod) -> Vec<&str> {
    let Some(dra) = pod.dra.as_deref() else {
        return vec![];
    };
    let mut out: Vec<_> = dra
        .claims
        .iter()
        .filter_map(|pc| match resolve(dra, pc) {
            Resolved::Claim { name, .. } => Some(name),
            _ => None,
        })
        .collect();
    if let Some(name) = dra.extended.as_deref().filter(|n| !n.is_empty()) {
        out.push(name);
    }
    out
}

/// Whether one of the pod's `spec.resourceClaims` currently resolves to `claim`.
pub fn references_claim(pod: &Pod, claim: &str) -> bool {
    let Some(dra) = pod.dra.as_deref() else {
        return false;
    };
    dra.claims
        .iter()
        .any(|pc| matches!(resolve(dra, pc), Resolved::Claim { name, .. } if name == claim))
}

/// Whether a new or changed pod needs a worker. `claim` looks a claim up in the cache by name.
pub fn pod_needs_work(pod: &Pod, claim: impl Fn(&str) -> Option<Arc<Claim>>) -> bool {
    if pod.metadata.deletion_timestamp.is_some() {
        return false;
    }
    let Some(dra) = pod.dra.as_deref() else {
        return false;
    };
    for pc in dra.claims.iter() {
        let (name, check_owner) = match resolve(dra, pc) {
            Resolved::Unsupported | Resolved::NotCreated => return true,
            Resolved::NotNeeded => continue,
            Resolved::Claim { name, check_owner } => (name, check_owner),
        };
        let Some(c) = claim(name) else {
            if pc.template_name.is_some() {
                return true;
            }
            continue;
        };
        if check_owner && !c.controlled_by(uid(pod)) {
            continue;
        }
        if node_name(pod).is_empty() {
            continue;
        }
        if c.status.allocation.is_some() && !c.reserved_for_pod(uid(pod)) {
            return true;
        }
    }
    false
}

/// Whether `claim` is allocated and the pod, already scheduled, is not yet among its consumers.
pub fn needs_reservation(pod: &Pod, claim: &Claim) -> bool {
    claim.status.allocation.is_some() && !claim.reserved_for_pod(uid(pod))
}

/// The base of a generated claim name, `<pod>-<pod claim>-`, cut to leave room for the
/// apiserver's hyphen and 5 random characters. Both parts are shortened in proportion so a long
/// pod name does not push out the pod claim name.
pub fn generate_name(pod: &str, pod_claim: &str) -> String {
    const MAX_BASE_LEN: usize = 57;
    let full = format!("{pod}-{pod_claim}-");
    if full.len() <= MAX_BASE_LEN {
        return full;
    }
    format!(
        "{}-{}",
        &pod[..pod.len() * MAX_BASE_LEN / full.len()],
        &pod_claim[..pod_claim.len() * MAX_BASE_LEN / full.len()]
    )
}

/// The ResourceClaim generated from the `spec` of a ResourceClaimTemplate for the pod claim: the pod controls it, and the
/// annotation ties it to the pod claim.
pub fn claim_body(pod: &Pod, pod_claim: &str, template: &Value) -> Value {
    let tmeta = &template["metadata"];
    let mut annotations: Map<String, Value> =
        tmeta["annotations"].as_object().cloned().unwrap_or_default();
    annotations.insert(POD_CLAIM_ANNOTATION.into(), json!(pod_claim));
    let mut meta = json!({
        "generateName": generate_name(&pod.metadata.name, pod_claim),
        "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": pod.metadata.name,
            "uid": uid(pod), "controller": true}],
        "annotations": annotations,
    });
    if let Some(l) = tmeta.get("labels").filter(|l| !l.is_null()) {
        meta["labels"] = l.clone();
    }
    json!({"apiVersion": "resource.k8s.io/v1", "kind": "ResourceClaim", "metadata": meta,
        "spec": template["spec"]})
}

/// The server-side-apply body recording `new` in `status.resourceClaimStatuses`: the recorded
/// claims (those deliberately not generated drop out) with `new` laid over them, sorted by pod
/// claim name.
pub fn status_apply_body(pod: &Pod, new: &[(Box<str>, Box<str>)]) -> Value {
    let mut merged: BTreeMap<&str, &str> = BTreeMap::new();
    if let Some(dra) = pod.dra.as_deref() {
        for s in dra.statuses.iter() {
            if let Some(claim) = &s.claim {
                merged.insert(&s.name, claim);
            }
        }
    }
    for (name, claim) in new {
        merged.insert(name, claim);
    }
    let statuses: Vec<_> = merged
        .into_iter()
        .map(|(n, c)| json!({"name": n, "resourceClaimName": c}))
        .collect();
    json!({"apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": pod.metadata.name,
            "namespace": pod.metadata.namespace.as_deref().unwrap_or("")},
        "status": {"resourceClaimStatuses": statuses}})
}

/// A reservation of a pod, as the scheduler writes it.
pub fn pod_consumer(pod: &Pod) -> Value {
    json!({"resource": "pods", "name": pod.metadata.name, "uid": uid(pod)})
}
