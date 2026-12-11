use crate::narrow::{Phase, Pod};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use u7s_quota::{quantity::parse_quantity_milli, source_of, Source};

fn same_quantity(a: &Value, b: &Value) -> bool {
    match (a.as_str(), b.as_str()) {
        (Some(x), Some(y)) => {
            x == y
                || matches!((parse_quantity_milli(x), parse_quantity_milli(y)), (Some(p), Some(q)) if p == q)
        }
        _ => a == b,
    }
}

/// Upstream `quota.Equals`: the same names with equal quantities. A missing list is an empty one.
pub fn quantities_equal(a: &Value, b: &Value) -> bool {
    let empty = Map::new();
    let (a, b) = (a.as_object().unwrap_or(&empty), b.as_object().unwrap_or(&empty));
    a.len() == b.len()
        && a.iter()
            .all(|(k, v)| b.get(k).is_some_and(|w| same_quantity(v, w)))
}

/// Whether a quota syncs ahead of the others: its `spec.hard` is not yet in `status.hard`, or it
/// has a measurable limit without usage. These are quotas whose status a user is waiting on.
pub fn needs_priority(quota: &Value) -> bool {
    if !quantities_equal(&quota["spec"]["hard"], &quota["status"]["hard"]) {
        return true;
    }
    quota["status"]["hard"]
        .as_object()
        .into_iter()
        .flatten()
        .any(|(k, _)| quota["status"]["used"].get(k).is_none() && source_of(k).is_some())
}

/// Whether the quota tracks a resource that pods consume, so a pod leaving quota changes it.
pub fn tracks_pods(quota: &Value) -> bool {
    quota["status"]["hard"]
        .as_object()
        .into_iter()
        .flatten()
        .any(|(k, _)| source_of(k) == Some(Source::Pods))
}

/// `status.used` after a sync: the previous usage, overwritten by what was measured, restricted
/// to the names `hard` still limits. An entry nothing here can measure keeps what another writer
/// put there.
pub fn next_used(
    previous: &Value,
    hard: &Value,
    measured: &BTreeMap<String, String>,
) -> Map<String, Value> {
    let mut used = previous.as_object().cloned().unwrap_or_default();
    for (k, v) in measured {
        used.insert(k.clone(), Value::String(v.clone()));
    }
    used.retain(|k, _| hard.get(k).is_some());
    used
}

/// Whether the cached quota's status differs from what a sync would write. Like upstream's
/// semantic comparison, a missing list equals an empty one; only a quota with no status at all
/// (never synced) is dirty by default.
pub fn is_dirty(quota: &Value, measured: &BTreeMap<String, String>) -> bool {
    let status = &quota["status"];
    if !quantities_equal(&quota["spec"]["hard"], &status["hard"])
        || status.is_null()
    {
        return true;
    }
    let used = Value::Object(next_used(&status["used"], &quota["spec"]["hard"], measured));
    !quantities_equal(&used, &status["used"])
}

/// The status to write onto the live quota: its current limits and the next usage. An empty
/// list is omitted, as upstream's `omitempty` ResourceLists are, never written as null.
pub fn status_of(live: &Value, measured: &BTreeMap<String, String>) -> Value {
    let hard = live["spec"]["hard"].clone();
    let used = next_used(&live["status"]["used"], &hard, measured);
    let mut status = Map::new();
    if hard.as_object().is_some_and(|h| !h.is_empty()) {
        status.insert("hard".into(), hard);
    }
    if !used.is_empty() {
        status.insert("used".into(), Value::Object(used));
    }
    Value::Object(status)
}

/// Whether the pod still holds quota (upstream `QuotaV1Pod`) as the cache sees it.
fn holds_quota(p: &Pod, now: i64) -> bool {
    if p.status
        .as_ref()
        .is_some_and(|s| matches!(s.phase, Phase::Succeeded | Phase::Failed))
    {
        return false;
    }
    match p.metadata.deletion_timestamp {
        Some(at) => now <= at + i64::from(p.metadata.deletion_grace),
        None => true,
    }
}

/// A pod update that frees quota: it held quota and no longer does. Upstream replenishes on
/// exactly this transition and on deletion; every other pod update leaves usage as it was.
pub fn pod_released(old: &Pod, new: &Pod, now: i64) -> bool {
    holds_quota(old, now) && !holds_quota(new, now)
}
