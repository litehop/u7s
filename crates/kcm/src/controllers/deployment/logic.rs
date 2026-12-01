//! The decisions of the Deployment controller as pure functions of cached objects: which
//! ReplicaSet is the new one, how a rollout steps, how a scale is spread, and what the status and
//! conditions report. The controller only executes the steps these return.

use super::types::{Condition, Deployment, IntOrStr, Status, StrategyType};
use crate::{
    controllers::{
        pod_gc::rfc3339,
        replicaset::types::{Condition as RsCondition, Owner, ReplicaSet},
    },
    narrow::{Phase, Pod},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub type Rs = Arc<ReplicaSet>;

pub const HASH_LABEL: &str = "pod-template-hash";
pub const REVISION: &str = "deployment.kubernetes.io/revision";
pub const REVISION_HISTORY: &str = "deployment.kubernetes.io/revision-history";
pub const DESIRED_REPLICAS: &str = "deployment.kubernetes.io/desired-replicas";
pub const MAX_REPLICAS: &str = "deployment.kubernetes.io/max-replicas";
pub const ROLLBACK_TO: &str = "deprecated.deployment.rollback.to";
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
/// Revision history is capped at about 100 entries.
pub const MAX_REVISION_HISTORY_CHARS: usize = 2000;

pub const PROGRESSING: &str = "Progressing";
pub const AVAILABLE: &str = "Available";
pub const REPLICA_FAILURE: &str = "ReplicaFailure";

pub const REPLICA_SET_UPDATED: &str = "ReplicaSetUpdated";
pub const FAILED_RS_CREATE: &str = "ReplicaSetCreateError";
pub const NEW_REPLICA_SET: &str = "NewReplicaSetCreated";
pub const FOUND_NEW_RS: &str = "FoundNewReplicaSet";
pub const NEW_RS_AVAILABLE: &str = "NewReplicaSetAvailable";
pub const TIMED_OUT: &str = "ProgressDeadlineExceeded";
pub const PAUSED: &str = "DeploymentPaused";
pub const RESUMED: &str = "DeploymentResumed";
pub const MINIMUM_REPLICAS_AVAILABLE: &str = "MinimumReplicasAvailable";
pub const MINIMUM_REPLICAS_UNAVAILABLE: &str = "MinimumReplicasUnavailable";

fn skip_copy(key: &str) -> bool {
    matches!(
        key,
        LAST_APPLIED | REVISION | REVISION_HISTORY | DESIRED_REPLICAS | MAX_REPLICAS | ROLLBACK_TO
    )
}

// ---- hash and names -------------------------------------------------------------------------

/// FNV-32a over the template's canonical JSON (keys sorted) and the collision count, in the
/// 27-letter alphabet Kubernetes uses for pod-template-hash. Deterministic across restarts.
pub fn pod_template_hash(template: &Value, collision_count: Option<i32>) -> String {
    let mut h: u32 = 0x811c_9dc5;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= u32::from(*b);
            h = h.wrapping_mul(0x0100_0193);
        }
    };
    let mut canonical = template.clone();
    normalize(&mut canonical);
    feed(canonical.to_string().as_bytes());
    if let Some(c) = collision_count {
        feed(&(c as u32).to_le_bytes());
    }
    const ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";
    h.to_string()
        .bytes()
        .map(|b| ALPHABET[usize::from(b) % ALPHABET.len()] as char)
        .collect()
}

/// `<deployment>-<hash>`, the deployment name truncated so the whole stays a valid name.
pub fn replica_set_name(deployment: &str, hash: &str) -> String {
    let max = 253usize.saturating_sub(1 + hash.len());
    if deployment.len() > max && max > 0 {
        format!("{}-{hash}", &deployment[..max])
    } else {
        format!("{deployment}-{hash}")
    }
}

/// Map-typed fields and non-pointer structs (`Container.resources`, `PodTemplateSpec.metadata`)
/// of a pod template that Go decodes to the same value whether absent or `{}`. Pointer fields
/// (`emptyDir: {}`, `securityContext: {}`) differ from absent in Go's semantic equality.
const EMPTY_IS_ABSENT: &[&str] = &[
    "resources",
    "labels",
    "annotations",
    "nodeSelector",
    "limits",
    "requests",
    "metadata",
];

/// Pointer-typed scalars of the pod template: Go distinguishes nil from a pointer to the zero
/// value, so `terminationGracePeriodSeconds: 0` or `automountServiceAccountToken: false` is a
/// real change from absent. Every other zero scalar is a plain field (`hostNetwork: false`)
/// that Go cannot tell from absent, and that a typed client round trip (`kubectl rollout undo`)
/// omits.
const ZERO_IS_SIGNIFICANT: &[&str] = &[
    "terminationGracePeriodSeconds",
    "activeDeadlineSeconds",
    "automountServiceAccountToken",
    "shareProcessNamespace",
    "enableServiceLinks",
    "setHostnameAsFQDN",
    "hostUsers",
    "runAsUser",
    "runAsGroup",
    "runAsNonRoot",
    "privileged",
    "allowPrivilegeEscalation",
    "readOnlyRootFilesystem",
    "fsGroup",
    "defaultMode",
    "mode",
    "optional",
    "expirationSeconds",
];

/// The value with what Go's semantic equality ignores removed: nulls, empty lists, empty
/// objects under `EMPTY_IS_ABSENT` and zero scalars outside `ZERO_IS_SIGNIFICANT`. Without it
/// every `kubectl rollout undo` would create a new ReplicaSet, because kubectl re-serialises
/// the template through typed structs that omit those fields.
fn normalize(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for x in m.values_mut() {
                normalize(x);
            }
            m.retain(|k, x| match x {
                Value::Null => false,
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !(o.is_empty() && EMPTY_IS_ABSENT.contains(&k.as_str())),
                Value::Bool(false) => ZERO_IS_SIGNIFICANT.contains(&k.as_str()),
                Value::Number(n) if n.as_f64() == Some(0.0) => {
                    ZERO_IS_SIGNIFICANT.contains(&k.as_str())
                }
                Value::String(s) if s.is_empty() => ZERO_IS_SIGNIFICANT.contains(&k.as_str()),
                _ => true,
            });
        }
        Value::Array(a) => a.iter_mut().for_each(normalize),
        _ => {}
    }
}

fn template_without_hash(template: &str) -> Value {
    let mut v: Value = serde_json::from_str(template).unwrap_or(Value::Null);
    if let Some(labels) = v
        .pointer_mut("/metadata/labels")
        .and_then(Value::as_object_mut)
    {
        labels.remove(HASH_LABEL);
    }
    normalize(&mut v);
    v
}

/// Whether two pod templates are the same apart from the pod-template-hash label, which the
/// Deployment's own template never has.
pub fn equal_ignore_hash(a: &str, b: &str) -> bool {
    template_without_hash(a) == template_without_hash(b)
}

// ---- fenceposts -----------------------------------------------------------------------------

/// `GetScaledValueFromIntOrPercent`.
pub fn scaled(v: &IntOrStr, total: i32, round_up: bool) -> Result<i32, String> {
    match v {
        IntOrStr::Int(i) => Ok(*i),
        IntOrStr::Str(s) => {
            let pct = s
                .strip_suffix('%')
                .ok_or("invalid value for IntOrString: string is not a percentage")?
                .parse::<i64>()
                .map_err(|e| format!("invalid value for IntOrString: {e}"))?;
            let x = f64::from(total) * pct as f64 / 100.0;
            Ok(if round_up { x.ceil() } else { x.floor() } as i32)
        }
    }
}

pub fn is_rolling(d: &Deployment) -> bool {
    d.strategy.type_ == StrategyType::RollingUpdate
}

/// `ResolveFenceposts`; both zero after rounding means one pod may be unavailable.
fn fenceposts(d: &Deployment) -> (i32, i32) {
    let zero = IntOrStr::Int(0);
    let surge = scaled(
        d.strategy.max_surge.as_ref().unwrap_or(&zero),
        d.replicas,
        true,
    );
    let unavailable = scaled(
        d.strategy.max_unavailable.as_ref().unwrap_or(&zero),
        d.replicas,
        false,
    );
    match (surge, unavailable) {
        (Ok(0), Ok(0)) => (0, 1),
        (Ok(s), Ok(u)) => (s, u),
        _ => (0, 0),
    }
}

pub fn max_surge(d: &Deployment) -> i32 {
    if is_rolling(d) {
        fenceposts(d).0
    } else {
        0
    }
}

pub fn max_unavailable(d: &Deployment) -> i32 {
    if !is_rolling(d) || d.replicas == 0 {
        return 0;
    }
    fenceposts(d).1.min(d.replicas)
}

pub fn has_progress_deadline(d: &Deployment) -> bool {
    d.progress_deadline_seconds.is_some_and(|s| s != i32::MAX)
}

// ---- ReplicaSet sets ------------------------------------------------------------------------

pub fn sort_by_creation(rss: &mut [Rs]) {
    rss.sort_by(|a, b| (a.0.creation, &a.0.name).cmp(&(b.0.creation, &b.0.name)));
}

fn active(rs: &Rs) -> bool {
    rs.0.replicas > 0
}

fn sum(rss: &[Rs], f: impl Fn(&Owner) -> i32) -> i32 {
    rss.iter().map(|r| f(&r.0)).sum()
}

fn all<'a>(old: &'a [Rs], new: Option<&'a Rs>) -> impl Iterator<Item = &'a Rs> {
    old.iter().chain(new)
}

pub fn spec_replicas(rss: &[Rs]) -> i32 {
    sum(rss, |o| o.replicas)
}

/// The oldest ReplicaSet with the Deployment's template (`rss` in creation order).
pub fn find_new(d: &Deployment, rss: &[Rs]) -> Option<Rs> {
    let want = template_without_hash(&d.template);
    rss.iter()
        .find(|r| {
            r.0.template
                .as_deref()
                .is_some_and(|t| template_without_hash(t) == want)
        })
        .cloned()
}

pub fn find_old(rss: &[Rs], new: Option<&Rs>) -> Vec<Rs> {
    rss.iter()
        .filter(|r| new.is_none_or(|n| n.0.uid != r.0.uid))
        .cloned()
        .collect()
}

pub fn revision(o: &Owner) -> Result<i64, ()> {
    o.annotation(REVISION)
        .map_or(Ok(0), |v| v.parse().map_err(|_| ()))
}

pub fn max_revision(rss: &[Rs]) -> i64 {
    rss.iter()
        .filter_map(|r| revision(&r.0).ok())
        .max()
        .unwrap_or(0)
        .max(0)
}

/// The second-highest revision, the one a rollback with no target goes back to.
pub fn last_revision(rss: &[Rs]) -> i64 {
    let (mut max, mut second) = (0, 0);
    for v in rss.iter().filter_map(|r| revision(&r.0).ok()) {
        if v >= max {
            second = max;
            max = v;
        } else if v > second {
            second = v;
        }
    }
    second
}

// ---- annotations ----------------------------------------------------------------------------

pub fn annotations_of(o: &Owner) -> BTreeMap<String, String> {
    o.annotations
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn copy_annotations(d: &Deployment, rs: &mut BTreeMap<String, String>) -> bool {
    let mut changed = false;
    for (k, v) in &d.annotations {
        if skip_copy(k) || rs.get(k) == Some(v) {
            continue;
        }
        rs.insert(k.clone(), v.clone());
        changed = true;
    }
    changed
}

/// `SetReplicasAnnotations`: true if either changed.
pub fn set_replicas_annotations(rs: &mut BTreeMap<String, String>, desired: i32, max: i32) -> bool {
    let mut changed = false;
    for (k, v) in [(DESIRED_REPLICAS, desired), (MAX_REPLICAS, max)] {
        let v = v.to_string();
        if rs.get(k) != Some(&v) {
            rs.insert(k.to_owned(), v);
            changed = true;
        }
    }
    changed
}

pub fn replicas_annotations_need_update(rs: &Owner, desired: i32, max: i32) -> bool {
    rs.annotation(DESIRED_REPLICAS) != Some(&desired.to_string())
        || rs.annotation(MAX_REPLICAS) != Some(&max.to_string())
}

/// `SetNewReplicaSetAnnotations`: copies the Deployment's annotations onto the ReplicaSet and
/// raises its revision to `new_revision` (never lowers it), keeping the revisions it served
/// before in the history annotation. True if `rs` changed.
pub fn set_new_rs_annotations(
    d: &Deployment,
    rs: &mut BTreeMap<String, String>,
    new_revision: i64,
    exists: bool,
) -> bool {
    let mut changed = copy_annotations(d, rs);
    let old = rs.get(REVISION).cloned();
    let old_int = match old.as_deref() {
        None | Some("") => 0,
        Some(s) => match s.parse::<i64>() {
            Ok(v) => v,
            Err(_) => return false,
        },
    };
    if old_int < new_revision {
        rs.insert(REVISION.to_owned(), new_revision.to_string());
        changed = true;
        if let Some(old) = old {
            let history = rs.get(REVISION_HISTORY).cloned().unwrap_or_default();
            let mut revisions: Vec<&str> = history.split(',').collect();
            if revisions[0].is_empty() {
                rs.insert(REVISION_HISTORY.to_owned(), old);
            } else {
                let mut total = history.len() + old.len() + 1;
                let mut start = 0;
                while total > MAX_REVISION_HISTORY_CHARS && start < revisions.len() {
                    total -= revisions[start].len() + 1;
                    start += 1;
                }
                if total <= MAX_REVISION_HISTORY_CHARS {
                    revisions.drain(..start);
                    revisions.push(&old);
                    let joined = revisions.join(",");
                    rs.insert(REVISION_HISTORY.to_owned(), joined);
                }
            }
        }
    }
    if !exists && set_replicas_annotations(rs, d.replicas, d.replicas + max_surge(d)) {
        changed = true;
    }
    changed
}

/// The Deployment's annotations after a rollback to `rs`: its own skipped ones plus the target's
/// copyable ones, so the next new ReplicaSet inherits what the old one had.
pub fn annotations_after_rollback(
    d: &BTreeMap<String, String>,
    rs: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = d
        .iter()
        .filter(|(k, _)| skip_copy(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in rs {
        if !skip_copy(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out.remove(ROLLBACK_TO);
    out
}

/// The revision a `deprecated.deployment.rollback.to` annotation asks for.
pub fn rollback_to(d: &Deployment) -> Option<i64> {
    d.annotations.get(ROLLBACK_TO)?.parse().ok()
}

/// The pod template of `rs` as the Deployment's own: without the pod-template-hash label.
pub fn template_from_rs(rs: &Owner) -> Option<Value> {
    let mut v: Value = serde_json::from_str(rs.template.as_deref()?).ok()?;
    if let Some(labels) = v
        .pointer_mut("/metadata/labels")
        .and_then(Value::as_object_mut)
    {
        labels.remove(HASH_LABEL);
    }
    Some(v)
}

// ---- new ReplicaSet -------------------------------------------------------------------------

/// The ReplicaSet to create for `d`: named from the template hash, carrying the hash as a label
/// on the pods and in the selector so it never selects a sibling's pods.
pub fn new_replica_set(
    d: &Deployment,
    hash: &str,
    replicas: i32,
    annotations: &BTreeMap<String, String>,
) -> Result<Value, String> {
    let mut template: Value = serde_json::from_str(&d.template)
        .map_err(|e| format!("deployment template is unreadable: {e}"))?;
    if !template["metadata"].is_object() {
        template["metadata"] = json!({});
    }
    if !template["metadata"]["labels"].is_object() {
        template["metadata"]["labels"] = json!({});
    }
    template["metadata"]["labels"][HASH_LABEL] = json!(hash);
    let mut selector = d.selector_json.clone().unwrap_or_else(|| json!({}));
    if !selector["matchLabels"].is_object() {
        selector["matchLabels"] = json!({});
    }
    selector["matchLabels"][HASH_LABEL] = json!(hash);
    Ok(json!({
        "apiVersion": "apps/v1",
        "kind": "ReplicaSet",
        "metadata": {
            "name": replica_set_name(&d.name, hash),
            "namespace": d.namespace,
            "labels": template["metadata"]["labels"],
            "annotations": annotations,
            "ownerReferences": [{
                "apiVersion": "apps/v1", "kind": "Deployment", "name": d.name, "uid": d.uid,
                "controller": true, "blockOwnerDeletion": true,
            }],
        },
        "spec": {
            "replicas": replicas,
            "minReadySeconds": d.min_ready_seconds,
            "selector": selector,
            "template": template,
        },
    }))
}

/// `NewRSNewReplicas`: how many replicas the new ReplicaSet may have now, given the surge limit.
pub fn new_rs_new_replicas(
    d: &Deployment,
    current_pods: i32,
    new_replicas: i32,
) -> Result<i32, String> {
    match &d.strategy.type_ {
        StrategyType::RollingUpdate => {
            let surge = scaled(
                d.strategy.max_surge.as_ref().unwrap_or(&IntOrStr::Int(0)),
                d.replicas,
                true,
            )?;
            let max_total = d.replicas + surge;
            if current_pods >= max_total {
                return Ok(new_replicas);
            }
            let up = (max_total - current_pods).min(d.replicas - new_replicas);
            Ok(new_replicas + up)
        }
        StrategyType::Recreate => Ok(d.replicas),
        StrategyType::Unknown(t) => Err(format!("deployment type {t} isn't supported")),
    }
}

/// Every pod of the new ReplicaSet is available and Deployment and ReplicaSet agree on the size.
pub fn is_saturated(d: &Deployment, rs: Option<&Rs>) -> bool {
    let Some(rs) = rs else { return false };
    let Some(desired) =
        rs.0.annotation(DESIRED_REPLICAS)
            .and_then(|v| v.parse::<i32>().ok())
    else {
        return false;
    };
    rs.0.replicas == d.replicas
        && desired == d.replicas
        && rs.0.status.available_replicas == d.replicas
}

// ---- scaling --------------------------------------------------------------------------------

/// Set `rs` to `to` replicas; `force` also refreshes the replicas annotations.
#[derive(Clone, Debug)]
pub struct Step {
    pub rs: Rs,
    pub to: i32,
    pub force: bool,
}

/// The one active ReplicaSet, or the latest if none is active; `None` when several are active.
pub fn find_active_or_latest(new: Option<&Rs>, old: &[Rs]) -> Option<Rs> {
    if new.is_none() && old.is_empty() {
        return None;
    }
    let mut newest_first = old.to_vec();
    sort_by_creation(&mut newest_first);
    newest_first.reverse();
    let mut act = all(&newest_first, new).filter(|r| active(r));
    match (act.next(), act.next()) {
        (None, _) => Some(new.cloned().unwrap_or_else(|| newest_first[0].clone())),
        (Some(only), None) => Some(only.clone()),
        _ => None,
    }
}

fn round_to_i32(x: f64) -> i32 {
    if x < 0.0 {
        (x - 0.5) as i32
    } else {
        (x + 0.5) as i32
    }
}

fn max_replicas_before_scale(rs: &Owner, d: &Deployment) -> i32 {
    match rs
        .annotation(MAX_REPLICAS)
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|v| *v <= i32::MAX as u32)
    {
        Some(v) if v != 0 => v as i32,
        _ => d.status.replicas,
    }
}

/// What share of the replicas being added (or removed) goes to `rs`, in proportion to its size.
fn proportion(rs: &Owner, d: &Deployment, to_add: i32, added: i32) -> i32 {
    if rs.replicas == 0 || to_add == 0 || to_add == added {
        return 0;
    }
    let fraction = if d.replicas == 0 {
        -rs.replicas
    } else {
        let before = max_replicas_before_scale(rs, d);
        if before == 0 {
            0
        } else {
            let size =
                f64::from(rs.replicas) * f64::from(d.replicas + max_surge(d)) / f64::from(before);
            round_to_i32(size) - rs.replicas
        }
    };
    let allowed = to_add - added;
    if to_add > 0 {
        fraction.min(allowed)
    } else {
        fraction.max(allowed)
    }
}

/// `scale`: spreads a change of the Deployment's size (or a paused Deployment's) over its
/// ReplicaSets without hastening the rollout.
pub fn plan_scale(d: &Deployment, new: Option<&Rs>, old: &[Rs]) -> Vec<Step> {
    if let Some(a) = find_active_or_latest(new, old) {
        return if a.0.replicas == d.replicas {
            Vec::new()
        } else {
            vec![Step {
                rs: a,
                to: d.replicas,
                force: false,
            }]
        };
    }
    if is_saturated(d, new) {
        return old
            .iter()
            .filter(|r| active(r))
            .map(|r| Step {
                rs: r.clone(),
                to: 0,
                force: false,
            })
            .collect();
    }
    if !is_rolling(d) {
        return Vec::new();
    }
    let mut rss: Vec<Rs> = all(old, new).filter(|r| active(r)).cloned().collect();
    let allowed = if d.replicas > 0 {
        d.replicas + max_surge(d)
    } else {
        0
    };
    let to_add = allowed - spec_replicas(&rss);
    // Larger first; among equals, a scale-up favours the newer and a scale-down the older.
    if to_add != 0 {
        rss.sort_by(|a, b| {
            b.0.replicas.cmp(&a.0.replicas).then_with(|| {
                let by_age = (a.0.creation, &a.0.name).cmp(&(b.0.creation, &b.0.name));
                if to_add > 0 {
                    by_age.reverse()
                } else {
                    by_age
                }
            })
        });
    }
    let mut added = 0;
    let mut sizes = Vec::with_capacity(rss.len());
    for rs in &rss {
        if to_add != 0 {
            let p = proportion(&rs.0, d, to_add, added);
            sizes.push(rs.0.replicas + p);
            added += p;
        } else {
            sizes.push(rs.0.replicas);
        }
    }
    if to_add != 0 {
        if let Some(first) = sizes.first_mut() {
            *first = (*first + to_add - added).max(0);
        }
    }
    rss.into_iter()
        .zip(sizes)
        .map(|(rs, to)| Step {
            rs,
            to,
            force: true,
        })
        .collect()
}

/// `reconcileNewReplicaSet`: the size the new ReplicaSet should be set to, if it differs.
pub fn plan_new_rs(d: &Deployment, all_rss: &[Rs], new: &Rs) -> Result<Option<i32>, String> {
    let cur = new.0.replicas;
    let to = match cur.cmp(&d.replicas) {
        std::cmp::Ordering::Equal => return Ok(None),
        std::cmp::Ordering::Greater => d.replicas,
        std::cmp::Ordering::Less => new_rs_new_replicas(d, spec_replicas(all_rss), cur)?,
    };
    Ok((to != cur).then_some(to))
}

/// `reconcileOldReplicaSets`: scales down old ReplicaSets, unhealthy pods first, as far as
/// `maxUnavailable` allows given how many pods of the new one are not yet available. At most one
/// step per ReplicaSet.
pub fn plan_old_rs(
    d: &Deployment,
    all_rss: &[Rs],
    new: &Rs,
    old_active: &[Rs],
) -> Result<Vec<Step>, String> {
    if spec_replicas(old_active) == 0 {
        return Ok(Vec::new());
    }
    let min_available = d.replicas - max_unavailable(d);
    let new_unavailable = new.0.replicas - new.0.status.available_replicas;
    let max_scaled_down = spec_replicas(all_rss) - min_available - new_unavailable;
    if max_scaled_down <= 0 {
        return Ok(Vec::new());
    }
    let mut old = old_active.to_vec();
    sort_by_creation(&mut old);
    let mut sizes: Vec<i32> = old.iter().map(|r| r.0.replicas).collect();

    let mut cleaned = 0;
    for (i, rs) in old.iter().enumerate() {
        if cleaned >= max_scaled_down {
            break;
        }
        let avail = rs.0.status.available_replicas;
        if sizes[i] == 0 || sizes[i] == avail {
            continue;
        }
        let down = (max_scaled_down - cleaned).min(sizes[i] - avail);
        if sizes[i] - down > sizes[i] {
            return Err(format!(
                "when cleaning up unhealthy replicas, got invalid request to scale down {}/{} {} -> {}",
                rs.0.namespace,
                rs.0.name,
                sizes[i],
                sizes[i] - down
            ));
        }
        sizes[i] -= down;
        cleaned += down;
    }

    let available = sum(&old, |o| o.status.available_replicas) + new.0.status.available_replicas;
    if available > min_available {
        let want = available - min_available;
        let mut done = 0;
        for (i, rs) in old.iter().enumerate() {
            if done >= want {
                break;
            }
            if sizes[i] == 0 {
                continue;
            }
            let down = sizes[i].min(want - done);
            if sizes[i] - down > sizes[i] {
                return Err(format!(
                    "when scaling down old RS, got invalid request to scale down {}/{} {} -> {}",
                    rs.0.namespace,
                    rs.0.name,
                    sizes[i],
                    sizes[i] - down
                ));
            }
            sizes[i] -= down;
            done += down;
        }
    }
    Ok(old
        .into_iter()
        .zip(sizes)
        .filter(|(rs, to)| rs.0.replicas != *to)
        .map(|(rs, to)| Step {
            rs,
            to,
            force: false,
        })
        .collect())
}

/// Recreate: every old ReplicaSet that has replicas goes to zero.
pub fn plan_old_rs_recreate(old_active: &[Rs]) -> Vec<Step> {
    old_active
        .iter()
        .filter(|r| r.0.replicas != 0)
        .map(|r| Step {
            rs: r.clone(),
            to: 0,
            force: false,
        })
        .collect()
}

/// Whether any pod of an old ReplicaSet may still be running (terminating pods are not in
/// `pods`); a Recreate rollout must not start the new pods until none is.
pub fn old_pods_running(new: Option<&Rs>, old: &[Rs], pods: &[(Rs, Arc<Pod>)]) -> bool {
    if sum(old, |o| o.status.replicas) > 0 {
        return true;
    }
    pods.iter().any(|(rs, pod)| {
        new.is_none_or(|n| n.0.uid != rs.0.uid)
            && !matches!(
                pod.status.as_ref().map(|s| s.phase),
                Some(Phase::Succeeded | Phase::Failed)
            )
    })
}

// ---- history --------------------------------------------------------------------------------

/// The old ReplicaSets beyond `revisionHistoryLimit` that may be deleted, oldest revision first.
pub fn cleanup_victims(d: &Deployment, old: &[Rs]) -> Vec<Rs> {
    let Some(limit) = d.revision_history_limit.filter(|l| *l != i32::MAX) else {
        return Vec::new();
    };
    let mut alive: Vec<Rs> = old.iter().filter(|r| !r.0.deleting).cloned().collect();
    let diff = alive.len() as i64 - i64::from(limit);
    if diff <= 0 {
        return Vec::new();
    }
    alive.sort_by_key(|r| (revision(&r.0).unwrap_or(0), r.0.creation, r.0.name.clone()));
    alive
        .into_iter()
        .take(diff as usize)
        .filter(|r| {
            let rs = &r.0;
            rs.status.replicas == 0
                && rs.replicas == 0
                && rs.generation <= rs.status.observed_generation
        })
        .collect()
}

// ---- conditions and status ------------------------------------------------------------------

pub fn new_condition(
    type_: &str,
    status: &str,
    reason: &str,
    message: &str,
    now: i64,
) -> Condition {
    let t = rfc3339(now);
    Condition {
        type_: type_.into(),
        status: status.into(),
        last_update_time: Some(t.clone()),
        last_transition_time: Some(t),
        reason: Some(reason.into()),
        message: Some(message.into()),
    }
}

pub fn get_condition<'a>(s: &'a Status, type_: &str) -> Option<&'a Condition> {
    s.conditions.iter().find(|c| c.type_ == type_)
}

/// A condition already present with the same status and reason is left alone; one whose status
/// is unchanged keeps its transition time.
pub fn set_condition(s: &mut Status, mut c: Condition) {
    if let Some(cur) = get_condition(s, &c.type_) {
        if cur.status == c.status && cur.reason == c.reason {
            return;
        }
        if cur.status == c.status {
            c.last_transition_time = cur.last_transition_time.clone();
        }
    }
    s.conditions.retain(|x| x.type_ != c.type_);
    s.conditions.push(c);
}

pub fn remove_condition(s: &mut Status, type_: &str) {
    s.conditions.retain(|c| c.type_ != type_);
}

fn rs_failure_condition(c: &RsCondition) -> Condition {
    Condition {
        type_: c.type_.clone(),
        status: c.status.clone(),
        last_update_time: c.last_transition_time.clone(),
        last_transition_time: c.last_transition_time.clone(),
        reason: c.reason.clone(),
        message: c.message.clone(),
    }
}

/// The new ReplicaSet's failure, else the first old one's.
fn replica_failure(old: &[Rs], new: Option<&Rs>) -> Option<Condition> {
    let failure = |r: &Rs| {
        r.0.status
            .conditions
            .iter()
            .find(|c| c.type_ == REPLICA_FAILURE)
            .map(rs_failure_condition)
    };
    new.and_then(failure)
        .or_else(|| all(old, new).find_map(failure))
}

/// `calculateStatus`.
pub fn calculate_status(d: &Deployment, old: &[Rs], new: Option<&Rs>, now: i64) -> Status {
    let rss: Vec<&Rs> = all(old, new).collect();
    let available: i32 = rss.iter().map(|r| r.0.status.available_replicas).sum();
    let total: i32 = rss.iter().map(|r| r.0.replicas).sum();
    let mut terminating = Some(0);
    for r in &rss {
        match (
            r.0.status.terminating_replicas,
            r.0.status.observed_generation,
        ) {
            (None, 0) => {}
            (None, _) => {
                terminating = None;
                break;
            }
            (Some(t), _) => terminating = terminating.map(|s| s + t),
        }
    }
    let mut status = Status {
        observed_generation: d.generation,
        replicas: rss.iter().map(|r| r.0.status.replicas).sum(),
        updated_replicas: new.map_or(0, |r| r.0.status.replicas),
        ready_replicas: rss.iter().map(|r| r.0.status.ready_replicas).sum(),
        available_replicas: available,
        unavailable_replicas: (total - available).max(0),
        terminating_replicas: terminating,
        collision_count: d.status.collision_count,
        conditions: d.status.conditions.clone(),
    };
    let cond = if available >= d.replicas - max_unavailable(d) {
        new_condition(
            AVAILABLE,
            "True",
            MINIMUM_REPLICAS_AVAILABLE,
            "Deployment has minimum availability.",
            now,
        )
    } else {
        new_condition(
            AVAILABLE,
            "False",
            MINIMUM_REPLICAS_UNAVAILABLE,
            "Deployment does not have minimum availability.",
            now,
        )
    };
    set_condition(&mut status, cond);
    status
}

/// All desired replicas updated and available, and no old pods left.
pub fn is_complete(d: &Deployment, s: &Status) -> bool {
    s.updated_replicas == d.replicas
        && s.replicas == d.replicas
        && s.available_replicas == d.replicas
        && s.observed_generation >= d.generation
}

/// Pods were scaled up, became ready or available, or old pods were scaled down.
fn is_progressing(d: &Deployment, new: &Status) -> bool {
    let old = &d.status;
    new.updated_replicas > old.updated_replicas
        || new.replicas - new.updated_replicas < old.replicas - old.updated_replicas
        || new.ready_replicas > old.ready_replicas
        || new.available_replicas > old.available_replicas
}

fn timed_out(d: &Deployment, new: &Status, now: i64) -> bool {
    let Some(deadline) = d
        .progress_deadline_seconds
        .filter(|_| has_progress_deadline(d))
    else {
        return false;
    };
    let Some(cond) = get_condition(new, PROGRESSING) else {
        return false;
    };
    match cond.reason.as_deref() {
        Some(NEW_RS_AVAILABLE) => return false,
        Some(TIMED_OUT) => return true,
        _ => {}
    }
    let from = cond
        .last_update_time
        .as_deref()
        .and_then(crate::time::parse_time)
        .unwrap_or(0);
    from + i64::from(deadline) < now
}

/// `syncRolloutStatus`'s status: `calculate_status` plus the Progressing condition (progress,
/// completion or timeout against `progressDeadlineSeconds`) and a promoted ReplicaFailure.
pub fn rollout_status(d: &Deployment, old: &[Rs], new: Option<&Rs>, now: i64) -> Status {
    let mut s = calculate_status(d, old, new, now);
    if !has_progress_deadline(d) {
        remove_condition(&mut s, PROGRESSING);
    }
    let current = get_condition(&d.status, PROGRESSING).cloned();
    let complete_already = s.replicas == s.updated_replicas
        && current
            .as_ref()
            .is_some_and(|c| c.reason.as_deref() == Some(NEW_RS_AVAILABLE));
    if has_progress_deadline(d) && !complete_already {
        let subject = new.map_or_else(
            || format!("Deployment {:?}", d.name),
            |r| format!("ReplicaSet {:?}", r.0.name),
        );
        if is_complete(d, &s) {
            let msg = format!("{subject} has successfully progressed.");
            set_condition(
                &mut s,
                new_condition(PROGRESSING, "True", NEW_RS_AVAILABLE, &msg, now),
            );
        } else if is_progressing(d, &s) {
            let msg = format!("{subject} is progressing.");
            let mut c = new_condition(PROGRESSING, "True", REPLICA_SET_UPDATED, &msg, now);
            if let Some(cur) = &current {
                if cur.status == "True" {
                    c.last_transition_time = cur.last_transition_time.clone();
                }
                remove_condition(&mut s, PROGRESSING);
            }
            set_condition(&mut s, c);
        } else if timed_out(d, &s, now) {
            let msg = format!("{subject} has timed out progressing.");
            set_condition(
                &mut s,
                new_condition(PROGRESSING, "False", TIMED_OUT, &msg, now),
            );
        }
    }
    match replica_failure(old, new) {
        Some(c) => set_condition(&mut s, c),
        None => remove_condition(&mut s, REPLICA_FAILURE),
    }
    s
}

/// When a rollout whose status did not change must be looked at again to notice a timeout:
/// `None` if no progress check applies, `Some(ZERO)` if it is due now.
pub fn requeue_stuck(d: &Deployment, new: &Status, now: i64) -> Option<Duration> {
    let cond = get_condition(&d.status, PROGRESSING)?;
    if !has_progress_deadline(d) || is_complete(d, new) || cond.reason.as_deref() == Some(TIMED_OUT)
    {
        return None;
    }
    let from = cond
        .last_update_time
        .as_deref()
        .and_then(crate::time::parse_time)
        .unwrap_or(0);
    let after = from + i64::from(d.progress_deadline_seconds?) - now;
    Some(if after < 1 {
        Duration::ZERO
    } else {
        Duration::from_secs(after as u64 + 1)
    })
}

/// The Progressing condition to record when a Deployment is paused or resumed, so a resumed one
/// is not reported as timed out for the time it sat paused.
pub fn paused_condition(d: &Deployment, now: i64) -> Option<Condition> {
    if !has_progress_deadline(d) {
        return None;
    }
    let cond = get_condition(&d.status, PROGRESSING);
    if cond.is_some_and(|c| c.reason.as_deref() == Some(TIMED_OUT)) {
        return None;
    }
    let paused_cond = cond.is_some_and(|c| c.reason.as_deref() == Some(PAUSED));
    if d.paused && !paused_cond {
        Some(new_condition(
            PROGRESSING,
            "Unknown",
            PAUSED,
            "Deployment is paused",
            now,
        ))
    } else if !d.paused && paused_cond {
        Some(new_condition(
            PROGRESSING,
            "Unknown",
            RESUMED,
            "Deployment is resumed",
            now,
        ))
    } else {
        None
    }
}

/// Wire form of a Deployment status.
pub fn status_json(s: &Status) -> Value {
    let mut v = json!({
        "observedGeneration": s.observed_generation,
        "replicas": s.replicas,
        "updatedReplicas": s.updated_replicas,
        "readyReplicas": s.ready_replicas,
        "availableReplicas": s.available_replicas,
        "unavailableReplicas": s.unavailable_replicas,
    });
    if let Some(t) = s.terminating_replicas {
        v["terminatingReplicas"] = json!(t);
    }
    if let Some(c) = s.collision_count {
        v["collisionCount"] = json!(c);
    }
    if !s.conditions.is_empty() {
        v["conditions"] = s
            .conditions
            .iter()
            .map(|c| {
                json!({
                    "type": c.type_, "status": c.status,
                    "lastUpdateTime": c.last_update_time,
                    "lastTransitionTime": c.last_transition_time,
                    "reason": c.reason, "message": c.message,
                })
            })
            .collect();
    }
    v
}

// ---- write outcomes -------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    Created,
    /// The deterministic name is taken: ours from a slow cache, or a hash collision.
    AlreadyExists,
    NamespaceTerminating,
    Failed,
}

pub fn classify_create(status: u16, body: &str) -> CreateOutcome {
    let reason = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["reason"].as_str().map(str::to_owned));
    match status {
        200..=299 => CreateOutcome::Created,
        409 if reason.as_deref() == Some("AlreadyExists") => CreateOutcome::AlreadyExists,
        _ if crate::controllers::replicaset::namespace_terminating(body) => {
            CreateOutcome::NamespaceTerminating
        }
        _ => CreateOutcome::Failed,
    }
}

#[cfg(test)]
mod tests;
