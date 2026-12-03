//! The decisions of the StatefulSet controller as pure functions: which pod is which ordinal,
//! what each replica's state allows, which pods a rolling update deletes, who owns a PVC under
//! the retention policy, which ControllerRevision is current and what the status reports.

use super::types::{
    ClaimTemplate, Retention, RetentionPolicy, StatefulSet, StrategyType, POD_INDEX_LABEL,
    POD_NAME_LABEL, REVISION_HASH_LABEL, REVISION_LABEL,
};
use crate::{
    controllers::{
        daemonset::types::{canonical, ControllerRevision},
        deployment::{
            logic::{replica_set_name, scaled},
            template::add_value_structs,
            types::IntOrStr,
        },
        replicaset::logic::{is_available, is_ready, is_terminal},
    },
    narrow::{Phase, Pod},
};
use serde_json::{json, Value};
use std::{collections::HashSet, sync::Arc};

// ---- identity ---------------------------------------------------------------------------------

/// The parent name and ordinal in a pod name `<parent>-<ordinal>`: no parent for a name that
/// does not end in a dash and digits, and ordinal -1 for digits that overflow an `int32`.
pub fn parent_and_ordinal(name: &str) -> (Option<&str>, i32) {
    match name.rsplit_once('-') {
        Some((parent, digits))
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (Some(parent), digits.parse().unwrap_or(-1))
        }
        _ => (None, -1),
    }
}

pub fn ordinal(name: &str) -> i32 {
    parent_and_ordinal(name).1
}

pub fn is_member_of(set: &StatefulSet, pod_name: &str) -> bool {
    parent_and_ordinal(pod_name).0 == Some(set.name.as_str())
}

pub fn in_range(set: &StatefulSet, ordinal: i32) -> bool {
    ordinal >= set.start_ordinal && ordinal <= set.end_ordinal()
}

/// Most pods one sync may create; `spec.replicas` is tenant-controlled, so work and memory per
/// sync must not scale with it. Pod events requeue the set for the rest.
pub const MAX_CREATES_PER_SYNC: usize = 500;

/// The in-range ordinals a sync works on, ascending: those with a pod, plus the lowest
/// `MAX_CREATES_PER_SYNC` that have none. Also returns how many missing ordinals were left out,
/// which still count as unavailable.
pub fn replica_ordinals(set: &StatefulSet, pod_ordinals: &[i32]) -> (Vec<i32>, usize) {
    let have: HashSet<i32> = pod_ordinals
        .iter()
        .copied()
        .filter(|&o| in_range(set, o))
        .collect();
    let mut out: Vec<i32> = have.iter().copied().collect();
    let end = i64::from(set.end_ordinal());
    let (mut o, mut missing) = (i64::from(set.start_ordinal), 0);
    while missing < MAX_CREATES_PER_SYNC && o <= end {
        if !have.contains(&(o as i32)) {
            out.push(o as i32);
            missing += 1;
        }
        o += 1;
    }
    out.sort_unstable();
    let range = (end - i64::from(set.start_ordinal) + 1).max(0) as usize;
    let absent = range - have.len() - missing;
    (out, absent)
}

/// The slot holding `ordinal`; slots are sparse, so an ordinal is not its own index.
pub fn slot_index(slot_ordinals: &[i32], ordinal: i32) -> Option<usize> {
    slot_ordinals.binary_search(&ordinal).ok()
}

/// The index of the first slot the rolling-update partition does not protect.
pub fn partition_index(set: &StatefulSet, replicas: &[PodView]) -> usize {
    let ordinal = set
        .start_ordinal
        .saturating_add(set.rolling.as_ref().map_or(0, |r| r.partition.max(0)));
    replicas.partition_point(|v| v.ordinal < ordinal)
}

pub fn pod_name(set: &StatefulSet, ordinal: i32) -> String {
    format!("{}-{ordinal}", set.name)
}

pub fn claim_name(set: &StatefulSet, template: &str, ordinal: i32) -> String {
    format!("{template}-{}-{ordinal}", set.name)
}

/// Whether `claim` is named like one of `set_name`'s claims (`<template>-<set>-<ordinal>`). A new
/// claim carries no owner reference yet, so its name is the only link to the set.
pub fn is_claim_of(claim: &str, set_name: &str) -> bool {
    let Some((head, ordinal)) = claim.rsplit_once('-') else {
        return false;
    };
    !ordinal.is_empty()
        && ordinal.bytes().all(|b| b.is_ascii_digit())
        && head
            .strip_suffix(set_name)
            .is_some_and(|t| t.len() > 1 && t.ends_with('-'))
}

pub fn template_name(vct: &ClaimTemplate) -> &str {
    &vct.name
}

/// The pod carries this set's identity labels and name.
pub fn identity_matches(set: &StatefulSet, pod: &Pod) -> bool {
    let ord = ordinal(&pod.metadata.name);
    ord >= 0
        && is_member_of(set, &pod.metadata.name)
        && pod.metadata.name.as_ref() == pod_name(set, ord)
        && pod.metadata.labels.get(POD_NAME_LABEL) == Some(&*pod.metadata.name)
}

// ---- replica state ----------------------------------------------------------------------------

/// What the controller needs to know of one replica slot; a slot with no pod has none of the
/// states and is `unavailable`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PodView {
    pub ordinal: i32,
    /// The revision label, or for a slot with no pod the revision it would be created at.
    pub revision: String,
    pub created: bool,
    pub terminating: bool,
    pub terminal: bool,
    pub pending: bool,
    pub running_ready: bool,
    pub available: bool,
}

impl PodView {
    pub fn unavailable(&self) -> bool {
        !self.available || self.terminating
    }
}

pub fn view(
    ordinal: i32,
    pod: Option<&Pod>,
    intended_revision: &str,
    min_ready_seconds: i32,
    now_ns: i64,
) -> PodView {
    let Some(p) = pod else {
        return PodView {
            ordinal,
            revision: intended_revision.to_owned(),
            ..PodView::default()
        };
    };
    let phase = p.status.as_ref().map(|s| s.phase).unwrap_or_default();
    PodView {
        ordinal,
        revision: p
            .metadata
            .labels
            .get(REVISION_LABEL)
            .unwrap_or_default()
            .to_owned(),
        created: phase != Phase::Other,
        terminating: p.metadata.deletion_timestamp.is_some(),
        terminal: is_terminal(p),
        pending: phase == Phase::Pending,
        running_ready: phase == Phase::Running && is_ready(p),
        available: is_available(p, min_ready_seconds, now_ns),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub replicas: i32,
    pub ready: i32,
    pub available: i32,
    pub current: i32,
    pub updated: i32,
}

pub fn counts<'a>(
    views: impl IntoIterator<Item = &'a PodView>,
    current_revision: &str,
    update_revision: &str,
) -> Counts {
    let mut c = Counts::default();
    for v in views {
        c.replicas += i32::from(v.created);
        if v.running_ready {
            c.ready += 1;
            c.available += i32::from(v.available);
        }
        if v.created && !v.terminating {
            c.current += i32::from(v.revision == current_revision);
            c.updated += i32::from(v.revision == update_revision);
        }
    }
    c
}

/// Whether a replica holds up the ones after it: in OrderedReady a replica must be created,
/// not terminating, running and ready, and available before the next is touched.
pub fn replica_blocks(v: &PodView, monotonic: bool) -> bool {
    monotonic && (v.terminating || !v.running_ready || !v.available)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Condemned {
    Delete,
    /// Stop here: OrderedReady scales down one pod at a time, healthiest tail first.
    Wait,
    /// Already going away in Parallel mode.
    Skip,
}

pub fn condemned_step(v: &PodView, monotonic: bool, is_first_unavailable: bool) -> Condemned {
    if v.terminating {
        return if monotonic {
            Condemned::Wait
        } else {
            Condemned::Skip
        };
    }
    if monotonic && !is_first_unavailable && (!v.running_ready || !v.available) {
        return Condemned::Wait;
    }
    Condemned::Delete
}

/// The ordinal of the first unavailable pod: replicas in order, then condemned pods from the
/// lowest ordinal up (`condemned` is sorted descending).
pub fn first_unavailable(replicas: &[PodView], condemned: &[PodView]) -> Option<i32> {
    replicas
        .iter()
        .chain(condemned.iter().rev())
        .find(|v| v.unavailable())
        .map(|v| v.ordinal)
}

/// Upstream `newVersionedStatefulSetPod`'s choice: a pod below the partition (or below the
/// current replica count when there is no rolling section) is created from the current
/// revision, every other from the update revision.
pub fn created_at_current(set: &StatefulSet, ordinal: i32) -> bool {
    match &set.rolling {
        None => {
            set.strategy == StrategyType::RollingUpdate
                && ordinal
                    < set
                        .start_ordinal
                        .saturating_add(set.status.current_replicas)
        }
        Some(r) => ordinal < set.start_ordinal.saturating_add(r.partition),
    }
}

/// `getStatefulSetMaxUnavailable`: at least one.
pub fn max_unavailable(set: &StatefulSet) -> Result<i32, String> {
    let default = IntOrStr::Int(1);
    let v = set
        .rolling
        .as_ref()
        .and_then(|r| r.max_unavailable.as_ref())
        .unwrap_or(&default);
    Ok(scaled(v, set.replicas, false)?.max(1))
}

/// The slice indexes (ordinal minus start) of the replicas a rolling update deletes now.
/// `partition` is an index into `replicas`: those below it are never touched. `absent` counts
/// missing ordinals that have no slot; each is an unavailable pod.
pub fn rolling_deletes(
    replicas: &[PodView],
    partition: usize,
    max_unavailable: i32,
    parallel: bool,
    update_revision: &str,
    absent: usize,
) -> Vec<usize> {
    let stale = |v: &PodView| v.revision != update_revision;
    let unavailable = replicas.iter().filter(|v| v.unavailable()).count() as i32;
    let unavailable = unavailable.saturating_add(i32::try_from(absent).unwrap_or(i32::MAX));
    let needing_update = if parallel {
        replicas
            .iter()
            .filter(|v| v.unavailable() && stale(v) && !v.terminating)
            .count()
    } else {
        0
    };
    if unavailable >= max_unavailable && needing_update == 0 {
        return Vec::new();
    }
    let targets = || (partition..replicas.len()).rev();
    let mut out = Vec::new();
    if parallel {
        // A single high-to-low pass could spend the whole budget on healthy pods and never
        // reach the already unavailable ones, disrupting far more than maxUnavailable.
        out.extend(targets().filter(|&i| {
            let v = &replicas[i];
            stale(v) && !v.available && !v.terminating
        }));
        let mut budget = max_unavailable - unavailable;
        for i in targets() {
            if budget <= 0 {
                break;
            }
            let v = &replicas[i];
            if stale(v) && !v.unavailable() {
                out.push(i);
                budget -= 1;
            }
        }
        return out;
    }
    let want = (max_unavailable - unavailable).max(0) as usize;
    out.extend(
        targets()
            .filter(|&i| stale(&replicas[i]) && !replicas[i].terminating)
            .take(want),
    );
    out
}

// ---- status -----------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewStatus {
    pub observed_generation: i64,
    pub counts: Counts,
    pub current_revision: String,
    pub update_revision: String,
    pub collision_count: i32,
}

impl NewStatus {
    /// Upstream `completeUpdate`: once every replica is updated and ready, the update revision
    /// becomes the current one.
    pub fn complete(&mut self, replicas: i32) {
        let c = &self.counts;
        if c.updated == replicas && c.ready == replicas && c.replicas == replicas {
            self.counts.current = self.counts.updated;
            self.current_revision = self.update_revision.clone();
        }
    }

    /// Upstream `inconsistentStatus`.
    pub fn differs_from(&self, set: &StatefulSet) -> bool {
        let s = &set.status;
        self.observed_generation > s.observed_generation
            || self.counts.replicas != s.replicas
            || self.counts.current != s.current_replicas
            || self.counts.ready != s.ready_replicas
            || self.counts.updated != s.updated_replicas
            || self.counts.available != s.available_replicas
            || self.current_revision != s.current_revision
            || self.update_revision != s.update_revision
    }

    pub fn json(&self) -> Value {
        json!({
            "observedGeneration": self.observed_generation,
            "replicas": self.counts.replicas,
            "readyReplicas": self.counts.ready,
            "currentReplicas": self.counts.current,
            "updatedReplicas": self.counts.updated,
            "availableReplicas": self.counts.available,
            "currentRevision": self.current_revision,
            "updateRevision": self.update_revision,
            "collisionCount": self.collision_count,
        })
    }
}

// ---- ControllerRevisions ----------------------------------------------------------------------

/// Oldest first: by revision, then name.
pub fn sort_revisions(revisions: &mut [Arc<ControllerRevision>]) {
    revisions.sort_by(|a, b| (a.revision, &a.name).cmp(&(b.revision, &b.name)));
}

pub fn next_revision(sorted: &[Arc<ControllerRevision>]) -> i64 {
    sorted.last().map_or(1, |r| r.revision + 1)
}

#[derive(Debug, PartialEq, Eq)]
pub enum RevisionAction {
    /// The newest revision already is the template.
    Keep(String),
    /// An older revision is the template again (a rollback): it is renumbered above the rest.
    Renumber(String),
    Create,
}

/// Upstream `getStatefulSetRevisions`'s choice among `sorted` revisions for the template whose
/// canonical form is `canonical`.
pub fn revision_action(sorted: &[Arc<ControllerRevision>], canonical: &str) -> RevisionAction {
    let equal = sorted
        .iter()
        .rev()
        .find(|r| r.template.as_deref() == Some(canonical));
    match (equal, sorted.last()) {
        (Some(e), Some(last)) if e.name == last.name => RevisionAction::Keep(e.name.clone()),
        (Some(e), _) => RevisionAction::Renumber(e.name.clone()),
        (None, _) => RevisionAction::Create,
    }
}

/// The oldest revisions beyond `limit` that neither the status nor a pod refers to.
pub fn truncate_victims(
    sorted: &[Arc<ControllerRevision>],
    live: &HashSet<&str>,
    limit: i32,
) -> Vec<String> {
    let history: Vec<_> = sorted
        .iter()
        .filter(|r| !live.contains(r.name.as_str()))
        .collect();
    if limit < 0 || history.len() <= limit as usize {
        return Vec::new();
    }
    history[..history.len() - limit as usize]
        .iter()
        .map(|r| r.name.clone())
        .collect()
}

pub fn revision_name(set: &StatefulSet, hash: &str) -> String {
    replica_set_name(&set.name, hash)
}

pub fn canonical_template(template: &Value) -> Box<str> {
    canonical(template)
}

fn owner_ref(set: &StatefulSet) -> Value {
    json!({
        "apiVersion": "apps/v1", "kind": "StatefulSet", "name": set.name, "uid": set.uid,
        "controller": true, "blockOwnerDeletion": true,
    })
}

fn template_labels(template: &Value) -> serde_json::Map<String, Value> {
    template
        .pointer("/metadata/labels")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// The ControllerRevision recording `template`: labelled with the template's labels and the
/// hash, its data a strategic merge patch that replaces the template.
pub fn revision_body(
    set: &StatefulSet,
    template: &Value,
    hash: &str,
    revision: i64,
) -> Result<Value, String> {
    let mut t = template.clone();
    t.as_object_mut()
        .ok_or("the pod template is not an object")?
        .insert("$patch".into(), json!("replace"));
    add_value_structs(&mut t);
    let mut labels = template_labels(template);
    labels.insert(REVISION_HASH_LABEL.into(), json!(hash));
    let mut metadata = json!({
        "name": revision_name(set, hash),
        "namespace": set.namespace,
        "labels": labels,
        "ownerReferences": [owner_ref(set)],
    });
    if !set.annotations.is_empty() {
        metadata["annotations"] = json!(set.annotations);
    }
    Ok(json!({
        "apiVersion": "apps/v1", "kind": "ControllerRevision",
        "metadata": metadata,
        "data": {"spec": {"template": t}},
        "revision": revision,
    }))
}

// ---- pods and claims --------------------------------------------------------------------------

/// The Pod for `ordinal`: the template with this set's identity, a PVC volume per claim
/// template, the revision label and a controller reference.
pub fn pod_body(
    set: &StatefulSet,
    template: &Value,
    ordinal: i32,
    revision: &str,
) -> Result<Value, String> {
    let mut spec = template
        .get("spec")
        .filter(|s| s.is_object())
        .cloned()
        .ok_or("the pod template has no spec")?;
    let name = pod_name(set, ordinal);
    spec["hostname"] = json!(name);
    if !set.service_name.is_empty() {
        spec["subdomain"] = json!(set.service_name);
    }
    let claims: Vec<&str> = set
        .volume_claim_templates
        .iter()
        .map(template_name)
        .collect();
    let mut volumes: Vec<Value> = claims
        .iter()
        .map(|c| {
            json!({"name": c, "persistentVolumeClaim": {
                "claimName": claim_name(set, c, ordinal), "readOnly": false}})
        })
        .collect();
    volumes.extend(
        spec["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| !claims.contains(&v["name"].as_str().unwrap_or("")))
            .cloned(),
    );
    if !volumes.is_empty() {
        spec["volumes"] = Value::Array(volumes);
    }

    let mut labels = template_labels(template);
    labels.insert(REVISION_LABEL.into(), json!(revision));
    labels.insert(POD_NAME_LABEL.into(), json!(name));
    labels.insert(POD_INDEX_LABEL.into(), json!(ordinal.to_string()));
    let mut metadata = json!({
        "name": name,
        "namespace": set.namespace,
        "labels": labels,
        "ownerReferences": [owner_ref(set)],
    });
    for k in ["annotations", "finalizers"] {
        if let Some(v) = template.pointer(&format!("/metadata/{k}")) {
            metadata[k] = v.clone();
        }
    }
    Ok(json!({"apiVersion": "v1", "kind": "Pod", "metadata": metadata, "spec": spec}))
}

/// The PVC for claim template `vct` of the pod at `ordinal`.
pub fn claim_body(set: &StatefulSet, vct: &ClaimTemplate, ordinal: i32) -> Value {
    let mut c: Value = serde_json::from_str(&vct.json).unwrap_or_default();
    c["apiVersion"] = json!("v1");
    c["kind"] = json!("PersistentVolumeClaim");
    if !c["metadata"].is_object() {
        c["metadata"] = json!({});
    }
    c["metadata"]["name"] = json!(claim_name(set, template_name(vct), ordinal));
    c["metadata"]["namespace"] = json!(set.namespace);
    if !c["metadata"]["labels"].is_object() {
        c["metadata"]["labels"] = json!({});
    }
    for (k, v) in &set.match_labels {
        c["metadata"]["labels"][k] = json!(v);
    }
    c
}

/// The labels a pod gets back when its identity drifted.
pub fn identity_patch(set: &StatefulSet, ordinal: i32) -> Value {
    json!({"metadata": {"labels": {
        POD_NAME_LABEL: pod_name(set, ordinal),
        POD_INDEX_LABEL: ordinal.to_string(),
    }}})
}

// ---- PVC ownership under the retention policy --------------------------------------------------

/// A pod as the retention policy sees it. `uid` is empty for a pod that was just created.
pub struct PodRef<'a> {
    pub name: &'a str,
    pub uid: &'a str,
    pub ordinal: i32,
}

const SET: (&str, &str) = ("apps/v1", "StatefulSet");
const POD: (&str, &str) = ("v1", "Pod");

fn field<'a>(r: &'a Value, k: &str) -> &'a str {
    r[k].as_str().unwrap_or("")
}

fn matches_ref(r: &Value, (api_version, kind): (&str, &str), name: &str) -> bool {
    field(r, "apiVersion") == api_version && field(r, "kind") == kind && field(r, "name") == name
}

fn is_controller(r: &Value) -> bool {
    r["controller"].as_bool() == Some(true)
}

fn has_owner_ref(refs: &[Value], uid: &str) -> bool {
    refs.iter().any(|r| field(r, "uid") == uid)
}

/// A reference to this name and kind with another uid: left by a previous incarnation.
fn has_stale_owner_ref(refs: &[Value], gvk: (&str, &str), name: &str, uid: &str) -> bool {
    refs.iter()
        .find(|r| matches_ref(r, gvk, name))
        .is_some_and(|r| field(r, "uid") != uid)
}

fn has_unexpected_controller(refs: &[Value], set: &StatefulSet, pod: &PodRef) -> bool {
    let p = set.retention;
    if p.when_scaled == Retention::Retain && p.when_deleted == Retention::Retain {
        return false;
    }
    for r in refs {
        if matches_ref(r, SET, &set.name) {
            if field(r, "uid") != set.uid {
                return true;
            }
            continue;
        }
        if matches_ref(r, POD, pod.name) {
            if field(r, "uid") != pod.uid {
                return true;
            }
            continue;
        }
        if is_controller(r) {
            return true;
        }
    }
    false
}

fn has_non_controller_owner(refs: &[Value], set: &StatefulSet, pod: &PodRef) -> bool {
    refs.iter()
        .any(|r| (field(r, "uid") == set.uid || field(r, "uid") == pod.uid) && !is_controller(r))
}

/// Upstream `isClaimOwnerUpToDate`. Claims in an unknown state (a stale reference, or a foreign
/// controller with none of ours) count as up to date so they are left alone.
///   retain, retain: no reference; retain on scale, delete on delete: the set;
///   delete on scale, retain on delete: the pod once scaled down; delete, delete: the set, or
///   the pod once scaled down.
pub fn claim_owner_up_to_date(refs: &[Value], set: &StatefulSet, pod: &PodRef) -> bool {
    if has_stale_owner_ref(refs, SET, &set.name, &set.uid)
        || has_stale_owner_ref(refs, POD, pod.name, pod.uid)
    {
        return true;
    }
    if has_unexpected_controller(refs, set, pod) {
        return !(has_owner_ref(refs, &set.uid) || has_owner_ref(refs, pod.uid));
    }
    if has_non_controller_owner(refs, set, pod) {
        return false;
    }
    let RetentionPolicy {
        when_deleted,
        when_scaled,
    } = set.retention;
    let (on_set, on_pod) = (has_owner_ref(refs, &set.uid), has_owner_ref(refs, pod.uid));
    let scaled_down = !in_range(set, pod.ordinal);
    match (when_scaled, when_deleted) {
        (Retention::Retain, Retention::Retain) => !on_set && !on_pod,
        (Retention::Retain, Retention::Delete) => on_set && !on_pod,
        (Retention::Delete, Retention::Retain) => !on_set && scaled_down == on_pod,
        (Retention::Delete, Retention::Delete) => scaled_down != on_set && scaled_down == on_pod,
    }
}

fn add_controller_ref(refs: &mut Vec<Value>, gvk: (&str, &str), name: &str, uid: &str) {
    if has_owner_ref(refs, uid) {
        return;
    }
    refs.push(json!({
        "apiVersion": gvk.0, "kind": gvk.1, "name": name, "uid": uid,
        "controller": true, "blockOwnerDeletion": true,
    }));
}

/// Upstream `updateClaimOwnerRefForSetAndPod`: scrubs this set's and pod's references, then
/// adds the ones the policy wants, unless a foreign controller manages the claim.
pub fn updated_claim_refs(refs: &[Value], set: &StatefulSet, pod: &PodRef) -> Vec<Value> {
    let unexpected = has_unexpected_controller(refs, set, pod);
    let mut out: Vec<Value> = refs
        .iter()
        .filter(|r| !matches_ref(r, SET, &set.name) && !matches_ref(r, POD, pod.name))
        .cloned()
        .collect();
    if unexpected {
        return out;
    }
    let scaled_down = !in_range(set, pod.ordinal);
    let on_pod = |out: &mut Vec<Value>| add_controller_ref(out, POD, pod.name, pod.uid);
    let on_set = |out: &mut Vec<Value>| add_controller_ref(out, SET, &set.name, &set.uid);
    match (set.retention.when_scaled, set.retention.when_deleted) {
        (Retention::Retain, Retention::Retain) => {}
        (Retention::Retain, Retention::Delete) => on_set(&mut out),
        (Retention::Delete, Retention::Retain) if scaled_down => on_pod(&mut out),
        (Retention::Delete, Retention::Retain) => {}
        (Retention::Delete, Retention::Delete) if scaled_down => on_pod(&mut out),
        (Retention::Delete, Retention::Delete) => on_set(&mut out),
    }
    out
}

/// A claim of a pod being re-created whose reference to the pod names an earlier incarnation
/// blocks creation, so the garbage collector can delete it first. Only under delete-on-scale.
pub fn claim_is_stale(refs: &[Value], set: &StatefulSet, pod_name: &str) -> bool {
    set.retention.when_scaled == Retention::Delete && has_stale_owner_ref(refs, POD, pod_name, "")
}

#[cfg(test)]
mod tests;
