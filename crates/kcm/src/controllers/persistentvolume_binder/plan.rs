//! The binder's decisions as pure functions of the claim, the cached volumes and the classes.

use crate::{
    narrow::{Pv, StorageClass},
    selector::{IntoSelector, LabelSelector},
};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};
use u7s_quota::quantity::parse_quantity_milli;

pub const ANN_BIND_COMPLETED: &str = "pv.kubernetes.io/bind-completed";
pub const ANN_BOUND_BY_CONTROLLER: &str = "pv.kubernetes.io/bound-by-controller";
pub const ANN_SELECTED_NODE: &str = "volume.kubernetes.io/selected-node";
pub const ANN_DYNAMICALLY_PROVISIONED: &str = "pv.kubernetes.io/provisioned-by";
pub const ANN_MIGRATED_TO: &str = "pv.kubernetes.io/migrated-to";
pub const ANN_STORAGE_PROVISIONER: &str = "volume.kubernetes.io/storage-provisioner";
pub const ANN_BETA_STORAGE_PROVISIONER: &str = "volume.beta.kubernetes.io/storage-provisioner";
const ANN_BETA_STORAGE_CLASS: &str = "volume.beta.kubernetes.io/storage-class";
const ANN_DEFAULT_CLASS: &str = "storageclass.kubernetes.io/is-default-class";
const ANN_BETA_DEFAULT_CLASS: &str = "storageclass.beta.kubernetes.io/is-default-class";

#[derive(Debug, Deserialize)]
pub struct Claim {
    pub metadata: ClaimMeta,
    #[serde(default)]
    pub spec: ClaimSpec,
    #[serde(default)]
    pub status: ClaimStatus,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimMeta {
    pub name: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub uid: String,
    pub resource_version: Option<String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimSpec {
    #[serde(default)]
    pub access_modes: Vec<String>,
    #[serde(default)]
    pub resources: Resources,
    pub storage_class_name: Option<String>,
    #[serde(default)]
    pub volume_name: String,
    pub volume_mode: Option<String>,
    pub selector: Option<LabelSelector>,
    pub volume_attributes_class_name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Resources {
    #[serde(default)]
    pub requests: BTreeMap<String, String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimStatus {
    pub phase: Option<String>,
    #[serde(default)]
    pub access_modes: Vec<String>,
    #[serde(default)]
    pub capacity: BTreeMap<String, String>,
    pub current_volume_attributes_class_name: Option<String>,
}

impl Claim {
    pub fn key(&self) -> String {
        format!("{}/{}", self.metadata.namespace, self.metadata.name)
    }

    pub fn phase(&self) -> &str {
        self.status.phase.as_deref().unwrap_or("")
    }

    /// Spec first, then the beta annotation, as upstream's `GetPersistentVolumeClaimClass`.
    pub fn class(&self) -> &str {
        match &self.spec.storage_class_name {
            Some(c) => c,
            None => self
                .metadata
                .annotations
                .get(ANN_BETA_STORAGE_CLASS)
                .map_or("", String::as_str),
        }
    }

    /// Whether the claim names a class at all, `""` ("no class") included.
    pub fn has_class(&self) -> bool {
        self.spec.storage_class_name.is_some()
            || self
                .metadata
                .annotations
                .contains_key(ANN_BETA_STORAGE_CLASS)
    }

    fn requested(&self) -> i64 {
        storage_milli(&self.spec.resources.requests)
    }

    fn annotated(&self, k: &str) -> bool {
        self.metadata.annotations.contains_key(k)
    }
}

fn storage_milli(m: &BTreeMap<String, String>) -> i64 {
    m.get("storage")
        .and_then(|s| parse_quantity_milli(s))
        .unwrap_or(0)
}

fn volume_class(pv: &Pv) -> &str {
    match &pv.spec.storage_class_name {
        Some(c) => c,
        None => pv
            .metadata
            .annotations
            .get(ANN_BETA_STORAGE_CLASS)
            .map_or("", String::as_str),
    }
}

pub fn is_bound_to(pv: &Pv, claim: &Claim) -> bool {
    let Some(r) = &pv.spec.claim_ref else {
        return false;
    };
    r.name == claim.metadata.name
        && r.namespace == claim.metadata.namespace
        && (r.uid.is_empty() || r.uid == claim.metadata.uid)
}

fn mode_mismatch(claim: &Claim, pv: &Pv) -> bool {
    let m = |o: &Option<String>| o.clone().unwrap_or_else(|| "Filesystem".into());
    m(&claim.spec.volume_mode) != m(&pv.spec.volume_mode)
}

fn access_modes_ok(claim: &Claim, pv: &Pv) -> bool {
    claim
        .spec
        .access_modes
        .iter()
        .all(|m| pv.spec.access_modes.contains(m))
}

fn vac(o: &Option<String>) -> &str {
    o.as_deref().unwrap_or("")
}

/// Upstream's `checkVolumeSatisfyClaim`, for a claim that names its volume.
pub fn satisfies(pv: &Pv, claim: &Claim) -> Result<(), String> {
    if pv.metadata.deletion_timestamp.is_some() {
        return Err(format!(
            "the volume is marked for deletion {:?}",
            pv.metadata.name
        ));
    }
    if storage_milli(&pv.spec.capacity) < claim.requested() {
        return Err("requested PV is too small".into());
    }
    if volume_class(pv) != claim.class() {
        return Err("storageClassName does not match".into());
    }
    if vac(&claim.spec.volume_attributes_class_name) != vac(&pv.spec.volume_attributes_class_name) {
        return Err("volumeAttributesClassName does not match".into());
    }
    if mode_mismatch(claim, pv) {
        return Err("incompatible volumeMode".into());
    }
    if !access_modes_ok(claim, pv) {
        return Err("incompatible accessMode".into());
    }
    Ok(())
}

/// Upstream's `FindMatchingVolume` with no node: volumes are tried in groups of identical
/// access-mode sets, fewest modes first (the least capable volume that still serves the claim),
/// the smallest sufficient Available volume of a group winning. A volume already reserved for
/// the claim wins outright; with delayed binding nothing else matches, because the scheduler
/// picks the volume once the pod's node is known.
pub fn find_best_match<'a>(
    claim: &Claim,
    pvs: &'a [Arc<Pv>],
    delay_binding: bool,
) -> Result<Option<&'a Pv>, String> {
    let selector = match claim.spec.selector.clone() {
        Some(s) => Some(
            s.into_selector()
                .ok_or_else(|| format!("invalid label selector on claim {}", claim.key()))?,
        ),
        None => None,
    };
    let mut groups: BTreeMap<(usize, String), Vec<&Pv>> = BTreeMap::new();
    for pv in pvs {
        if access_modes_ok(claim, pv) {
            let mut modes = pv.spec.access_modes.clone();
            modes.sort();
            groups
                .entry((modes.len(), modes.join(",")))
                .or_default()
                .push(pv);
        }
    }
    let requested = claim.requested();
    for group in groups.values() {
        let mut smallest: Option<(&Pv, i64)> = None;
        for pv in group {
            if pv.spec.claim_ref.is_some() && !is_bound_to(pv, claim) {
                continue;
            }
            let cap = storage_milli(&pv.spec.capacity);
            if cap < requested
                || mode_mismatch(claim, pv)
                || vac(&claim.spec.volume_attributes_class_name)
                    != vac(&pv.spec.volume_attributes_class_name)
                || pv.metadata.deletion_timestamp.is_some()
            {
                continue;
            }
            if is_bound_to(pv, claim) {
                return Ok(Some(pv));
            }
            if delay_binding
                || pv.status.phase.as_deref() != Some("Available")
                || selector
                    .as_ref()
                    .is_some_and(|s| !s.matches(&pv.metadata.labels))
                || volume_class(pv) != claim.class()
            {
                continue;
            }
            if smallest.is_none_or(|(_, c)| c > cap) {
                smallest = Some((pv, cap));
            }
        }
        if let Some((pv, _)) = smallest {
            return Ok(Some(pv));
        }
    }
    Ok(None)
}

/// The newest default class, name breaking ties, as upstream's `GetDefaultClass`.
pub fn default_class(classes: &[Arc<StorageClass>]) -> Option<&StorageClass> {
    classes
        .iter()
        .filter(|c| {
            [ANN_DEFAULT_CLASS, ANN_BETA_DEFAULT_CLASS]
                .iter()
                .any(|k| c.metadata.annotations.get(*k).is_some_and(|v| v == "true"))
        })
        .max_by(|a, b| {
            (
                a.metadata.creation_timestamp,
                std::cmp::Reverse(&a.metadata.name),
            )
                .cmp(&(
                    b.metadata.creation_timestamp,
                    std::cmp::Reverse(&b.metadata.name),
                ))
        })
        .map(|c| &**c)
}

fn class_named<'a>(classes: &'a [Arc<StorageClass>], name: &str) -> Option<&'a StorageClass> {
    classes
        .iter()
        .find(|c| c.metadata.name == name)
        .map(|c| &**c)
}

#[derive(Debug, PartialEq)]
pub enum ClaimPlan {
    /// Reserve and bind this volume.
    Bind(String),
    /// Retroactively give a class-less claim the default class.
    AssignClass(String),
    /// Set the claim Pending, with an optional event `(warning, reason, message)`.
    Pending(Option<(bool, &'static str, String)>),
    /// Hand the claim to the class's external provisioner.
    Provision { provisioner: String },
    /// Mark the claim Lost with a warning event `(reason, message)`.
    Lost(&'static str, &'static str),
    /// A warning event, and no retry: repeating would only repeat the failure.
    Fail {
        reason: &'static str,
        message: String,
    },
}

pub fn plan_claim(
    claim: &Claim,
    pvs: &[Arc<Pv>],
    classes: &[Arc<StorageClass>],
) -> Result<ClaimPlan, String> {
    let named = |n: &str| pvs.iter().find(|p| p.metadata.name == n).map(|p| &**p);
    if claim.annotated(ANN_BIND_COMPLETED) {
        return Ok(plan_bound(claim, named(&claim.spec.volume_name)));
    }
    if claim.spec.volume_name.is_empty() {
        return plan_unbound(claim, pvs, classes);
    }
    let Some(pv) = named(&claim.spec.volume_name) else {
        return Ok(ClaimPlan::Pending(None));
    };
    Ok(match &pv.spec.claim_ref {
        None => match satisfies(pv, claim) {
            Ok(()) => ClaimPlan::Bind(pv.metadata.name.clone()),
            Err(e) => ClaimPlan::Pending(Some((
                true,
                "VolumeMismatch",
                format!("Cannot bind to requested volume {:?}: {e}", pv.metadata.name),
            ))),
        },
        Some(_) if is_bound_to(pv, claim) => ClaimPlan::Bind(pv.metadata.name.clone()),
        Some(r) => {
            let message = format!(
                "volume {:?} already bound to a different claim.",
                pv.metadata.name
            );
            if claim.annotated(ANN_BOUND_BY_CONTROLLER) {
                return Err(format!(
                    "invalid binding of claim {:?} to volume {:?}: volume already claimed by {}/{}",
                    claim.key(),
                    pv.metadata.name,
                    r.namespace,
                    r.name
                ));
            }
            ClaimPlan::Pending(Some((true, "FailedBinding", message)))
        }
    })
}

fn plan_bound(claim: &Claim, pv: Option<&Pv>) -> ClaimPlan {
    if claim.spec.volume_name.is_empty() {
        return ClaimPlan::Lost(
            "ClaimLost",
            "Bound claim has lost reference to PersistentVolume. Data on the volume is lost!",
        );
    }
    let Some(pv) = pv else {
        return ClaimPlan::Lost(
            "ClaimLost",
            "Bound claim has lost its PersistentVolume. Data on the volume is lost!",
        );
    };
    match &pv.spec.claim_ref {
        None => ClaimPlan::Bind(pv.metadata.name.clone()),
        Some(r) if r.uid == claim.metadata.uid => ClaimPlan::Bind(pv.metadata.name.clone()),
        Some(_) => ClaimPlan::Lost(
            "ClaimMisbound",
            "Two claims are bound to the same volume, this one is bound incorrectly",
        ),
    }
}

fn plan_unbound(
    claim: &Claim,
    pvs: &[Arc<Pv>],
    classes: &[Arc<StorageClass>],
) -> Result<ClaimPlan, String> {
    let class = claim.class();
    let class_obj = (!class.is_empty())
        .then(|| class_named(classes, class))
        .flatten();
    let delay_binding = class_obj
        .is_some_and(|c| c.volume_binding_mode.as_deref() == Some("WaitForFirstConsumer"));
    if let Some(pv) = find_best_match(claim, pvs, delay_binding)? {
        return Ok(ClaimPlan::Bind(pv.metadata.name.clone()));
    }
    if !claim.has_class() {
        if let Some(d) = default_class(classes) {
            return Ok(ClaimPlan::AssignClass(d.metadata.name.clone()));
        }
    }
    if delay_binding && !claim.annotated(ANN_SELECTED_NODE) {
        return Ok(ClaimPlan::Pending(Some((
            false,
            "WaitForFirstConsumer",
            "waiting for first consumer to be created before binding".into(),
        ))));
    }
    if class.is_empty() {
        return Ok(ClaimPlan::Pending(Some((
            false,
            "FailedBinding",
            "no persistent volumes available for this claim and no storage class is set".into(),
        ))));
    }
    let Some(c) = class_obj else {
        return Ok(ClaimPlan::Fail {
            reason: "ProvisioningFailed",
            message: format!("storageclass.storage.k8s.io {class:?} not found"),
        });
    };
    if c.provisioner.starts_with("kubernetes.io/") {
        return Ok(ClaimPlan::Fail {
            reason: "ProvisioningFailed",
            message: format!("no volume plugin matched name: {}", c.provisioner),
        });
    }
    Ok(ClaimPlan::Provision {
        provisioner: c.provisioner.clone(),
    })
}

#[derive(Debug, PartialEq)]
pub enum VolumePlan {
    SetPhase(&'static str),
    /// Move to Released, then apply the reclaim policy.
    Release,
    /// The claim has not bound yet: let the claim sync do it.
    KickClaim,
    /// Claim exists, volume cannot serve it; report on both.
    ModeMismatch,
    /// Reserved for a claim that is bound elsewhere: drop the reservation.
    Unbind,
}

/// `claim` is the live claim the volume's `claimRef` names, `None` if it is gone or has another
/// UID.
pub fn plan_volume(pv: &Pv, claim: Option<&Claim>) -> VolumePlan {
    let Some(r) = &pv.spec.claim_ref else {
        return VolumePlan::SetPhase("Available");
    };
    if r.uid.is_empty() {
        return VolumePlan::SetPhase("Available");
    }
    let Some(claim) = claim else {
        return VolumePlan::Release;
    };
    if claim.spec.volume_name.is_empty() {
        return if mode_mismatch(claim, pv) {
            VolumePlan::ModeMismatch
        } else {
            VolumePlan::KickClaim
        };
    }
    if claim.spec.volume_name == pv.metadata.name {
        return VolumePlan::SetPhase("Bound");
    }
    let dynamic = pv
        .metadata
        .annotations
        .contains_key(ANN_DYNAMICALLY_PROVISIONED);
    if dynamic && pv.spec.persistent_volume_reclaim_policy.as_deref() == Some("Delete") {
        VolumePlan::Release
    } else {
        VolumePlan::Unbind
    }
}

#[derive(Debug, PartialEq)]
pub enum Reclaim {
    /// Retain, or deletion that an external provisioner owns.
    Nothing,
    Fail {
        reason: &'static str,
        message: String,
    },
}

/// What the binder itself does with a Released volume. Deleting is the external provisioner's
/// job for CSI and externally provisioned volumes; u7s has no in-tree deleter or recycler, so
/// asking for one is reported as a failure instead of being ignored. An unset policy is
/// Retain: the apiserver defaults it, and failing every such volume would be worse.
pub fn reclaim(pv: &Pv) -> Reclaim {
    if pv.metadata.annotations.contains_key(ANN_MIGRATED_TO) {
        return Reclaim::Nothing;
    }
    match pv.spec.persistent_volume_reclaim_policy.as_deref() {
        None | Some("") | Some("Retain") => Reclaim::Nothing,
        Some("Delete") => {
            let external = pv
                .metadata
                .annotations
                .get(ANN_DYNAMICALLY_PROVISIONED)
                .is_some_and(|p| !p.is_empty() && !p.starts_with("kubernetes.io/"))
                || pv.spec.csi.is_some();
            if external {
                Reclaim::Nothing
            } else {
                Reclaim::Fail {
                    reason: "VolumeFailedDelete",
                    message: format!("no deleter volume plugin for volume {:?}", pv.metadata.name),
                }
            }
        }
        Some("Recycle") => Reclaim::Fail {
            reason: "VolumeFailedRecycle",
            message: "No recycler plugin found for the volume!".into(),
        },
        Some(_) => Reclaim::Fail {
            reason: "VolumeUnknownReclaimPolicy",
            message: "Volume has unrecognized PersistentVolumeReclaimPolicy".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn merge(a: &mut Value, b: Value) {
        match (a, b) {
            (Value::Object(a), Value::Object(b)) => {
                for (k, v) in b {
                    merge(a.entry(k).or_insert(Value::Null), v);
                }
            }
            (a, b) => *a = b,
        }
    }

    fn pv(name: &str, size: &str, modes: &[&str], extra: Value) -> Arc<Pv> {
        let mut v = json!({"metadata": {"name": name},
            "spec": {"capacity": {"storage": size}, "accessModes": modes},
            "status": {"phase": "Available"}});
        merge(&mut v, extra);
        Arc::new(serde_json::from_value(v).unwrap())
    }

    fn claim(extra: Value) -> Claim {
        let mut v = json!({"metadata": {"name": "c", "namespace": "n", "uid": "cu"},
            "spec": {"accessModes": ["ReadWriteOnce"],
                     "resources": {"requests": {"storage": "1Gi"}}, "storageClassName": ""},
            "status": {"phase": "Pending"}});
        merge(&mut v, extra);
        serde_json::from_value(v).unwrap()
    }

    fn class(name: &str, provisioner: &str, mode: &str, extra: Value) -> Arc<StorageClass> {
        let mut v = json!({"metadata": {"name": name}, "provisioner": provisioner,
            "volumeBindingMode": mode});
        merge(&mut v, extra);
        Arc::new(serde_json::from_value(v).unwrap())
    }

    fn bound_name(p: &ClaimPlan) -> Option<&str> {
        match p {
            ClaimPlan::Bind(n) => Some(n),
            _ => None,
        }
    }

    const RWO: &[&str] = &["ReadWriteOnce"];

    #[test]
    fn smallest_sufficient_volume_wins_so_big_volumes_stay_for_big_claims() {
        let pvs = [
            pv("big", "10Gi", RWO, json!({})),
            pv("fit", "2Gi", RWO, json!({})),
            pv("tiny", "500Mi", RWO, json!({})),
        ];
        let p = plan_claim(&claim(json!({})), &pvs, &[]).unwrap();
        assert_eq!(bound_name(&p), Some("fit"));
    }

    #[test]
    fn volume_with_fewer_access_modes_is_preferred_over_a_smaller_multi_mode_one() {
        let pvs = [
            pv("multi", "1Gi", &["ReadWriteOnce", "ReadOnlyMany"], json!({})),
            pv("single", "5Gi", RWO, json!({})),
        ];
        let p = plan_claim(&claim(json!({})), &pvs, &[]).unwrap();
        assert_eq!(
            bound_name(&p),
            Some("single"),
            "as upstream, keep the more capable volume free"
        );
    }

    #[test]
    fn class_selector_phase_and_reservation_exclude_a_volume() {
        let c = claim(json!({"spec": {"storageClassName": "gold",
            "selector": {"matchLabels": {"tier": "a"}}}}));
        let labels = json!({"metadata": {"labels": {"tier": "a"}}});
        let gold = json!({"spec": {"storageClassName": "gold"}});
        let mk = |n: &str, a: Value, b: Value| {
            let mut v = labels.clone();
            merge(&mut v, a);
            merge(&mut v, b);
            pv(n, "1Gi", RWO, v)
        };
        let wrong_class = pv("a", "1Gi", RWO, labels.clone());
        let wrong_label = pv("b", "1Gi", RWO, gold.clone());
        let taken = mk(
            "c",
            gold.clone(),
            json!({"spec": {"claimRef": {"namespace": "n", "name": "other", "uid": "x"}}}),
        );
        let released = mk("d", gold.clone(), json!({"status": {"phase": "Released"}}));
        let ok = mk("e", gold, json!({}));
        let all = [wrong_class, wrong_label, taken, released, ok];
        assert_eq!(
            find_best_match(&c, &all, false)
                .unwrap()
                .unwrap()
                .metadata
                .name,
            "e"
        );
    }

    #[test]
    fn volume_reserved_for_the_claim_by_the_provisioner_binds_even_if_not_available() {
        let reserved = pv(
            "pvc-x",
            "1Gi",
            RWO,
            json!({"spec": {"claimRef": {"namespace": "n", "name": "c", "uid": "cu"}},
                   "status": {"phase": "Pending"}}),
        );
        let p = plan_claim(&claim(json!({})), &[reserved], &[]).unwrap();
        assert_eq!(
            bound_name(&p),
            Some("pvc-x"),
            "dynamic provisioning relies on this"
        );
    }

    #[test]
    fn delayed_binding_claim_waits_for_the_scheduler_instead_of_taking_a_static_volume() {
        let classes = [class(
            "late",
            "ex.com/csi",
            "WaitForFirstConsumer",
            json!({}),
        )];
        let free = pv("free", "1Gi", RWO, json!({"spec": {"storageClassName": "late"}}));
        let c = claim(json!({"spec": {"storageClassName": "late"}}));
        let p = plan_claim(&c, &[free], &classes).unwrap();
        assert!(
            matches!(p, ClaimPlan::Pending(Some((false, "WaitForFirstConsumer", _)))),
            "{p:?}"
        );
    }

    #[test]
    fn unmatched_claim_of_an_external_class_is_handed_to_its_provisioner() {
        let classes = [class("fast", "hostpath.csi.k8s.io", "Immediate", json!({}))];
        let c = claim(json!({"spec": {"storageClassName": "fast"}}));
        assert_eq!(
            plan_claim(&c, &[], &classes).unwrap(),
            ClaimPlan::Provision {
                provisioner: "hostpath.csi.k8s.io".into()
            }
        );
    }

    #[test]
    fn unknown_or_in_tree_class_fails_loudly_instead_of_pending_forever() {
        let c = claim(json!({"spec": {"storageClassName": "nope"}}));
        assert!(matches!(
            plan_claim(&c, &[], &[]).unwrap(),
            ClaimPlan::Fail {
                reason: "ProvisioningFailed",
                ..
            }
        ));
        let classes = [class(
            "local",
            "kubernetes.io/no-provisioner",
            "Immediate",
            json!({}),
        )];
        let c = claim(json!({"spec": {"storageClassName": "local"}}));
        assert!(matches!(
            plan_claim(&c, &[], &classes).unwrap(),
            ClaimPlan::Fail { .. }
        ));
    }

    #[test]
    fn classless_claim_gets_the_newest_default_class() {
        let mark = json!({"metadata": {"annotations":
            {"storageclass.kubernetes.io/is-default-class": "true"}}});
        let mut old = mark.clone();
        merge(
            &mut old,
            json!({"metadata": {"creationTimestamp": "2026-01-01T00:00:00Z"}}),
        );
        let mut new = mark;
        merge(
            &mut new,
            json!({"metadata": {"creationTimestamp": "2026-02-01T00:00:00Z"}}),
        );
        let classes = [
            class("old", "p", "Immediate", old),
            class("new", "p", "Immediate", new),
        ];
        let mut c = claim(json!({}));
        c.spec.storage_class_name = None;
        assert_eq!(
            plan_claim(&c, &[], &classes).unwrap(),
            ClaimPlan::AssignClass("new".into())
        );
    }

    #[test]
    fn claim_naming_a_volume_reserved_for_another_claim_is_not_bound() {
        let taken = pv(
            "v",
            "1Gi",
            RWO,
            json!({"spec": {"claimRef": {"namespace": "n", "name": "o", "uid": "ou"}}}),
        );
        let c = claim(json!({"spec": {"volumeName": "v"}}));
        assert!(matches!(
            plan_claim(&c, std::slice::from_ref(&taken), &[]).unwrap(),
            ClaimPlan::Pending(Some((true, "FailedBinding", _)))
        ));
        let c = claim(json!({"spec": {"volumeName": "v"},
            "metadata": {"annotations": {ANN_BOUND_BY_CONTROLLER: "yes"}}}));
        assert!(plan_claim(&c, &[taken], &[]).is_err());
    }

    #[test]
    fn pre_bound_claim_checks_the_volume_satisfies_it() {
        let small = pv("v", "100Mi", RWO, json!({}));
        let c = claim(json!({"spec": {"volumeName": "v"}}));
        assert!(matches!(
            plan_claim(&c, &[small], &[]).unwrap(),
            ClaimPlan::Pending(Some((true, "VolumeMismatch", _)))
        ));
    }

    #[test]
    fn bound_claim_whose_volume_vanished_is_lost_not_rebound() {
        let c = claim(json!({"spec": {"volumeName": "gone"},
            "metadata": {"annotations": {ANN_BIND_COMPLETED: "yes"}},
            "status": {"phase": "Bound"}}));
        assert!(matches!(
            plan_claim(&c, &[], &[]).unwrap(),
            ClaimPlan::Lost("ClaimLost", _)
        ));
        let other = pv(
            "gone",
            "1Gi",
            RWO,
            json!({"spec": {"claimRef": {"namespace": "n", "name": "z", "uid": "zu"}}}),
        );
        assert!(matches!(
            plan_claim(&c, &[other], &[]).unwrap(),
            ClaimPlan::Lost("ClaimMisbound", _)
        ));
    }

    #[test]
    fn volume_lifecycle_phases() {
        let free = pv("v", "1Gi", RWO, json!({}));
        assert_eq!(plan_volume(&free, None), VolumePlan::SetPhase("Available"));
        let prebound = pv(
            "v",
            "1Gi",
            RWO,
            json!({"spec": {"claimRef": {"namespace": "n", "name": "c"}}}),
        );
        assert_eq!(
            plan_volume(&prebound, None),
            VolumePlan::SetPhase("Available")
        );
        let held = pv(
            "v",
            "1Gi",
            RWO,
            json!({"spec": {"claimRef": {"namespace": "n", "name": "c", "uid": "cu"}}}),
        );
        assert_eq!(
            plan_volume(&held, None),
            VolumePlan::Release,
            "deleted claim releases the volume"
        );
        let mut c = claim(json!({}));
        assert_eq!(plan_volume(&held, Some(&c)), VolumePlan::KickClaim);
        c.spec.volume_name = "v".into();
        assert_eq!(plan_volume(&held, Some(&c)), VolumePlan::SetPhase("Bound"));
        c.spec.volume_name = "other".into();
        assert_eq!(plan_volume(&held, Some(&c)), VolumePlan::Unbind);
    }

    #[test]
    fn reclaim_never_silently_ignores_a_policy_it_cannot_honour() {
        let with = |p: Value| pv("v", "1Gi", &[], json!({"spec": p}));
        let retain = with(json!({"persistentVolumeReclaimPolicy": "Retain"}));
        assert_eq!(reclaim(&retain), Reclaim::Nothing);
        let csi = with(json!({"persistentVolumeReclaimPolicy": "Delete", "csi": {"driver": "d"}}));
        assert_eq!(
            reclaim(&csi),
            Reclaim::Nothing,
            "the external provisioner deletes CSI volumes"
        );
        let hp = with(json!({"persistentVolumeReclaimPolicy": "Delete"}));
        assert!(matches!(
            reclaim(&hp),
            Reclaim::Fail {
                reason: "VolumeFailedDelete",
                ..
            }
        ));
        let recycle = with(json!({"persistentVolumeReclaimPolicy": "Recycle"}));
        assert!(matches!(
            reclaim(&recycle),
            Reclaim::Fail {
                reason: "VolumeFailedRecycle",
                ..
            }
        ));
    }
}
