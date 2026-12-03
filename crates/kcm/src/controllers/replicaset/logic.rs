//! The decisions of the ReplicaSet/ReplicationController controller as pure functions of cached
//! objects: which pods an owner claims, which to delete first, and what its status reports.

use super::types::{Condition, Owner, Status};
use crate::{
    narrow::{Phase, Pod},
    selector::Selector,
};
use serde_json::{json, Value};
use std::{cmp::Ordering, collections::HashMap, sync::Arc};

pub const NANOS: i64 = 1_000_000_000;

pub fn is_terminal(p: &Pod) -> bool {
    matches!(
        p.status.as_ref().map(|s| s.phase),
        Some(Phase::Succeeded | Phase::Failed)
    )
}

/// Not finished and not being deleted.
pub fn is_active(p: &Pod) -> bool {
    !is_terminal(p) && p.metadata.deletion_timestamp.is_none()
}

pub fn is_terminating(p: &Pod) -> bool {
    !is_terminal(p) && p.metadata.deletion_timestamp.is_some()
}

pub fn is_ready(p: &Pod) -> bool {
    p.status
        .as_ref()
        .is_some_and(|s| s.conditions.is_true("Ready"))
}

pub fn ready_since(p: &Pod) -> Option<i64> {
    if is_ready(p) {
        p.status.as_ref()?.ready_since
    } else {
        None
    }
}

/// Ready for at least `min_ready_seconds` as of `now_ns`.
pub fn is_available(p: &Pod, min_ready_seconds: i32, now_ns: i64) -> bool {
    is_ready(p)
        && (min_ready_seconds == 0
            || ready_since(p)
                .is_some_and(|t| t * NANOS + i64::from(min_ready_seconds) * NANOS < now_ns))
}

pub fn node_name(p: &Pod) -> &str {
    p.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .unwrap_or("")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// Already ours and still selected.
    Keep,
    Adopt,
    Release,
    /// Someone else's, or not ours to take.
    Ignore,
}

/// Upstream `BaseControllerRefManager.ClaimObject`: keep what we own and select, release what we
/// own but no longer select (unless we are being deleted), adopt selected orphans (unless either
/// side is being deleted).
pub fn claim(owner: &Owner, selector: &Selector, pod: &Pod) -> Claim {
    if pod.metadata.controller.is_none()
        && pod.metadata.namespace.as_deref().unwrap_or("") != owner.namespace
    {
        return Claim::Ignore;
    }
    claim_by(
        (&owner.uid, owner.deleting),
        selector.matches(&pod.metadata.labels),
        pod.metadata.controller.as_ref().map(|c| c.uid()),
        pod.metadata.deletion_timestamp.is_some(),
    )
}

/// `claim` for any object kind, given the owner's `(uid, deleting)` and what was read off the
/// object.
pub fn claim_by(
    (owner_uid, owner_deleting): (&str, bool),
    matches: bool,
    controller_uid: Option<&str>,
    deleting: bool,
) -> Claim {
    match controller_uid {
        Some(uid) if uid != owner_uid => Claim::Ignore,
        Some(_) if matches => Claim::Keep,
        Some(_) if owner_deleting => Claim::Ignore,
        Some(_) => Claim::Release,
        None if owner_deleting || !matches || deleting => Claim::Ignore,
        None => Claim::Adopt,
    }
}

pub fn adopt_patch(owner: &Owner, api_version: &str, kind: &str, pod_uid: &str) -> Value {
    json!({"metadata": {
        "ownerReferences": [{
            "apiVersion": api_version, "kind": kind, "name": owner.name, "uid": owner.uid,
            "controller": true, "blockOwnerDeletion": true,
        }],
        "uid": pod_uid,
    }})
}

pub fn release_patch(owner: &Owner, pod_uid: &str) -> Value {
    json!({"metadata": {
        "ownerReferences": [{"$patch": "delete", "uid": owner.uid}],
        "uid": pod_uid,
    }})
}

/// The Pod to create from the owner's template: template labels, annotations and finalizers, a
/// controller reference, and `generateName` from the owner's name.
pub fn pod_from_template(owner: &Owner, api_version: &str, kind: &str) -> Result<Value, String> {
    let template: Value = serde_json::from_str(
        owner
            .template
            .as_deref()
            .ok_or("the pod template is missing")?,
    )
    .map_err(|e| format!("the pod template is unreadable: {e}"))?;
    if owner.template_labels.is_empty() {
        return Err("unable to create pods, no labels".into());
    }
    let meta = |k: &str| template.pointer(&format!("/metadata/{k}")).cloned();
    // Names are at most 253 characters; the dash is dropped when it would not fit.
    let prefix = if owner.name.len() + 1 > 253 {
        owner.name.clone()
    } else {
        format!("{}-", owner.name)
    };
    let mut metadata = json!({
        "generateName": prefix,
        "ownerReferences": [{
            "apiVersion": api_version, "kind": kind, "name": owner.name, "uid": owner.uid,
            "controller": true, "blockOwnerDeletion": true,
        }],
    });
    for k in ["labels", "annotations", "finalizers"] {
        if let Some(v) = meta(k) {
            metadata[k] = v;
        }
    }
    Ok(json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": metadata,
        "spec": template.get("spec").cloned().unwrap_or(Value::Null),
    }))
}

pub fn phase_ordinal(p: &Pod) -> u8 {
    match p.status.as_ref().map(|s| s.phase) {
        Some(Phase::Unknown) => 1,
        Some(Phase::Running) => 2,
        _ => 0,
    }
}

fn log_rank(now_ns: i64, t_secs: i64) -> i64 {
    let d = now_ns - t_secs * NANOS;
    if d > 0 {
        (d as f64).log2() as i64
    } else {
        -1
    }
}

/// Times compare on a log scale (so pods of similar age tie and fall to UID order). A missing
/// time sorts first (it is "after" every real time). Equal buckets always fall to UID, so the
/// key is (bucket, UID): an exact tie is no tie, or two equal times would straddle a third pod
/// of the same bucket and the order would not be transitive.
fn compare_times(a: Option<i64>, b: Option<i64>, now_ns: i64, uids: (&str, &str)) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(a), Some(b)) => log_rank(now_ns, a)
            .cmp(&log_rank(now_ns, b))
            .then_with(|| uids.0.cmp(uids.1)),
    }
}

/// Upstream `ActivePodsWithRanks.Less` as a total order: a pod that sorts `Less` is deleted
/// first. A pod on a node that runs more of the owner's pods ("rank") goes first, spreading what
/// remains. `sort_by` panics on a comparator that is not a total order.
fn deletion_order(i: &Pod, ri: usize, j: &Pod, rj: usize, now_ns: i64) -> Ordering {
    let (ni, nj) = (node_name(i), node_name(j));
    let uids = (
        i.metadata.uid.as_deref().unwrap_or(""),
        j.metadata.uid.as_deref().unwrap_or(""),
    );
    let restarts = |p: &Pod| p.status.as_ref().map_or(0, |s| s.max_restarts);
    ni.is_empty()
        .cmp(&nj.is_empty())
        .reverse()
        .then_with(|| phase_ordinal(i).cmp(&phase_ordinal(j)))
        .then_with(|| is_ready(i).cmp(&is_ready(j)))
        .then_with(|| {
            i.metadata
                .annotations
                .deletion_cost
                .cmp(&j.metadata.annotations.deletion_cost)
        })
        .then_with(|| rj.cmp(&ri))
        .then_with(|| {
            if is_ready(i) && is_ready(j) {
                compare_times(ready_since(i), ready_since(j), now_ns, uids)
            } else {
                Ordering::Equal
            }
        })
        .then_with(|| restarts(j).cmp(&restarts(i)))
        .then_with(|| {
            compare_times(
                i.metadata.creation_timestamp,
                j.metadata.creation_timestamp,
                now_ns,
                uids,
            )
        })
}

/// The `diff` pods to delete, preferring pods earlier in their startup and on busier nodes.
/// `related` is every pod of the owner's sibling ReplicaSets (empty when it has none).
pub fn pods_to_delete(
    mut active: Vec<Arc<Pod>>,
    related: &[Arc<Pod>],
    diff: usize,
    now_ns: i64,
) -> Vec<Arc<Pod>> {
    if diff < active.len() {
        let mut on_node: HashMap<&str, usize> = HashMap::new();
        for p in related.iter().filter(|p| is_active(p)) {
            *on_node.entry(node_name(p)).or_default() += 1;
        }
        let mut ranked: Vec<(usize, Arc<Pod>)> = active
            .drain(..)
            .map(|p| (on_node.get(node_name(&p)).copied().unwrap_or(0), p))
            .collect();
        ranked.sort_by(|(ri, i), (rj, j)| deletion_order(i, *ri, j, *rj, now_ns));
        active = ranked.into_iter().map(|(_, p)| p).collect();
    }
    active.truncate(diff);
    active
}

pub const REPLICA_FAILURE: &str = "ReplicaFailure";

/// Upstream `calculateStatus`. `terminating` is `Some` only for kinds that report it.
pub fn calculate_status(
    owner: &Owner,
    active: &[Arc<Pod>],
    terminating: Option<i32>,
    manage_error: Option<&str>,
    now_ns: i64,
    now_rfc3339: &str,
) -> Status {
    let mut status = owner.status.clone();

    let (mut labeled, mut ready, mut available) = (0, 0, 0);
    for p in active {
        if owner
            .template_labels
            .iter()
            .all(|(k, v)| p.metadata.labels.get(k) == Some(&**v))
        {
            labeled += 1;
        }
        if is_ready(p) {
            ready += 1;
            if is_available(p, owner.min_ready_seconds, now_ns) {
                available += 1;
            }
        }
    }

    let failure = status.conditions.iter().any(|c| c.type_ == REPLICA_FAILURE);
    match manage_error {
        Some(msg) if !failure => {
            let reason = match (active.len() as i64).cmp(&i64::from(owner.replicas)) {
                Ordering::Less => "FailedCreate",
                Ordering::Greater => "FailedDelete",
                Ordering::Equal => "",
            };
            status.conditions.push(Condition {
                type_: REPLICA_FAILURE.into(),
                status: "True".into(),
                last_transition_time: Some(now_rfc3339.into()),
                reason: Some(reason.into()),
                message: Some(msg.into()),
            });
        }
        None if failure => status.conditions.retain(|c| c.type_ != REPLICA_FAILURE),
        _ => {}
    }

    status.replicas = active.len() as i32;
    status.fully_labeled_replicas = labeled;
    status.ready_replicas = ready;
    status.available_replicas = available;
    status.terminating_replicas = terminating;
    status
}

/// Whether `new` differs from what is stored, so the update can be skipped in steady state.
pub fn status_needs_update(owner: &Owner, new: &Status) -> bool {
    let old = &owner.status;
    old.replicas != new.replicas
        || old.fully_labeled_replicas != new.fully_labeled_replicas
        || old.ready_replicas != new.ready_replicas
        || old.available_replicas != new.available_replicas
        || old.terminating_replicas != new.terminating_replicas
        || owner.generation != old.observed_generation
        || old.conditions != new.conditions
}

pub fn status_json(s: &Status, observed_generation: i64) -> Value {
    let mut v = json!({
        "replicas": s.replicas,
        "fullyLabeledReplicas": s.fully_labeled_replicas,
        "readyReplicas": s.ready_replicas,
        "availableReplicas": s.available_replicas,
        "observedGeneration": observed_generation,
    });
    if let Some(t) = s.terminating_replicas {
        v["terminatingReplicas"] = json!(t);
    }
    if !s.conditions.is_empty() {
        v["conditions"] = s
            .conditions
            .iter()
            .map(|c| {
                json!({
                    "type": c.type_, "status": c.status,
                    "lastTransitionTime": c.last_transition_time,
                    "reason": c.reason, "message": c.message,
                })
            })
            .collect();
    }
    v
}

/// How long until the earliest ready-but-not-yet-available pod becomes available. Measured at
/// `eval_ns` (the time the status was computed, so no pod is skipped), then refined at `now_ns`;
/// zero if that moment has already passed.
pub fn next_availability_check(
    active: &[Arc<Pod>],
    min_ready_seconds: i32,
    eval_ns: i64,
    now_ns: i64,
) -> Option<i64> {
    let due = |p: &Pod| ready_since(p).map(|t| (t + i64::from(min_ready_seconds)) * NANOS);
    let first = active
        .iter()
        .filter(|p| min_ready_seconds > 0 && due(p).is_some_and(|d| d > eval_ns))
        .min_by_key(|p| due(p))?;
    Some((due(first)? - now_ns).max(0))
}

#[cfg(test)]
mod tests;
