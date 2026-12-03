//! The status arithmetic: what a PodDisruptionBudget allows, from its spec, its pods and the
//! scale of their controllers. Pure; `mod.rs` supplies the cache reads and the writes.

use super::types::{Budget, Condition, IntOrString, Status};
use crate::{
    narrow::Pod,
    time::parse_time,
};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::Arc};

/// How long after the apiserver records an eviction the pod is expected to show a deletion
/// timestamp; past that the entry is dropped.
pub const DELETION_TIMEOUT_MS: i64 = 120_000;
/// How long a `DisruptionTarget` condition may sit on a pod that is not being deleted.
pub const STALE_DISRUPTION_SECS: i64 = 120;

const DISRUPTION_ALLOWED: &str = "DisruptionAllowed";
const SYNC_FAILED: &str = "SyncFailed";
const SUFFICIENT_PODS: &str = "SufficientPods";
const INSUFFICIENT_PODS: &str = "InsufficientPods";

/// Whether the expected pod count has to come from the pods' controllers: any `maxUnavailable`,
/// and a percentage `minAvailable`. An integer `minAvailable` just counts the selected pods.
pub fn needs_scale(b: &Budget) -> bool {
    b.max_unavailable.is_some() || matches!(b.min_available, Some(IntOrString::Str(_)))
}

/// `v` of `total`, rounded up so a percentage never rounds a protection away.
pub fn scaled_value(v: &IntOrString, total: i32) -> Result<i32, String> {
    match v {
        IntOrString::Int(i) => Ok(*i),
        IntOrString::Str(s) => {
            let percent: i32 = s
                .strip_suffix('%')
                .ok_or_else(|| {
                    format!("invalid value for IntOrString: string {s:?} is not a percentage")
                })?
                .parse()
                .map_err(|e| format!("invalid value for IntOrString: invalid value {s:?}: {e}"))?;
            Ok((f64::from(percent) * f64::from(total) / 100.0).ceil() as i32)
        }
    }
}

/// `(expectedPods, desiredHealthy)`. `pods` is how many pods the selector picks; `scale` the
/// summed scale of their controllers, only read when `needs_scale`.
pub fn expected_and_desired(b: &Budget, pods: i32, scale: i32) -> Result<(i32, i32), String> {
    if let Some(max) = &b.max_unavailable {
        let unavailable = scaled_value(max, scale)?;
        return Ok((scale, scale.wrapping_sub(unavailable).max(0)));
    }
    match &b.min_available {
        Some(IntOrString::Int(n)) => Ok((pods, *n)),
        Some(min @ IntOrString::Str(_)) => Ok((scale, scaled_value(min, scale)?)),
        None => Ok((0, 0)),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Disrupted {
    /// The recorded entries that are still within their grace window.
    pub live: BTreeMap<String, String>,
    /// When the earliest surviving entry expires, in epoch milliseconds.
    pub recheck_at_ms: Option<i64>,
    /// Pods whose entry expired without the pod being deleted.
    pub not_deleted: Vec<String>,
}

fn recorded_ms(t: &str) -> i64 {
    parse_time(t).unwrap_or(0) * 1000
}

/// Drops entries of pods that are already being deleted (the delete is no longer pending), of
/// pods that no longer match, and of pods that were not deleted in time.
pub fn build_disrupted(
    pods: &[Arc<Pod>],
    recorded: &BTreeMap<String, String>,
    now_ms: i64,
) -> Disrupted {
    let mut out = Disrupted::default();
    for pod in pods {
        if pod.metadata.deletion_timestamp.is_some() {
            continue;
        }
        let Some(at) = recorded.get(&*pod.metadata.name) else {
            continue;
        };
        let expected_deletion = recorded_ms(at) + DELETION_TIMEOUT_MS;
        if expected_deletion < now_ms {
            out.not_deleted.push(pod.metadata.name.to_string());
        } else {
            out.recheck_at_ms = Some(out.recheck_at_ms.map_or(expected_deletion, |r| r.min(expected_deletion)));
            out.live.insert(pod.metadata.name.to_string(), at.clone());
        }
    }
    out
}

/// Ready pods that are neither being deleted nor expected to be soon.
pub fn count_healthy(pods: &[Arc<Pod>], disrupted: &BTreeMap<String, String>, now_ms: i64) -> i32 {
    pods.iter()
        .filter(|p| {
            if p.metadata.deletion_timestamp.is_some() {
                return false;
            }
            let pending = disrupted
                .get(&*p.metadata.name)
                .is_some_and(|at| recorded_ms(at) + DELETION_TIMEOUT_MS > now_ms);
            !pending && p.status.as_ref().is_some_and(|s| s.conditions.is_true("Ready"))
        })
        .count() as i32
}

fn set_condition(conds: &mut Vec<Condition>, new: Condition, now: &str) {
    match conds.iter_mut().find(|c| c.type_ == new.type_) {
        Some(c) => {
            if c.status != new.status {
                c.status = new.status;
                c.last_transition_time = now.to_owned();
            }
            c.reason = new.reason;
            c.message = new.message;
            c.observed_generation = new.observed_generation;
        }
        None => conds.push(Condition {
            last_transition_time: now.to_owned(),
            ..new
        }),
    }
}

/// Sets `DisruptionAllowed` from the status's own counts: `SyncFailed` while the status lags the
/// spec, else whether any disruption is allowed.
fn update_disruption_allowed(s: &mut Status, generation: i64, now: &str) {
    let (status, reason) = if s.observed_generation != generation {
        ("False", SYNC_FAILED)
    } else if s.disruptions_allowed > 0 {
        ("True", SUFFICIENT_PODS)
    } else {
        ("False", INSUFFICIENT_PODS)
    };
    let cond = Condition {
        type_: DISRUPTION_ALLOWED.into(),
        status: status.into(),
        reason: reason.into(),
        observed_generation: s.observed_generation,
        ..Default::default()
    };
    set_condition(&mut s.conditions, cond, now);
}

fn conditions_up_to_date(b: &Budget) -> bool {
    let Some(c) = b.status.conditions.iter().find(|c| c.type_ == DISRUPTION_ALLOWED) else {
        return false;
    };
    let want = if b.status.observed_generation != b.generation {
        ("False", SYNC_FAILED)
    } else if b.status.disruptions_allowed > 0 {
        ("True", SUFFICIENT_PODS)
    } else {
        ("False", INSUFFICIENT_PODS)
    };
    (c.status.as_str(), c.reason.as_str()) == want
}

/// The status to write, or `None` if the budget already says it. No disruption is allowed for a
/// budget that expects no pods, so one that has just started matching pods is safe until counted.
pub fn new_status(
    b: &Budget,
    healthy: i32,
    desired: i32,
    expected: i32,
    disrupted: BTreeMap<String, String>,
    now: &str,
) -> Option<Status> {
    let allowed = if expected <= 0 { 0 } else { (healthy - desired).max(0) };
    if b.status.current_healthy == healthy
        && b.status.desired_healthy == desired
        && b.status.expected_pods == expected
        && b.status.disruptions_allowed == allowed
        && b.status.disrupted_pods == disrupted
        && b.status.observed_generation == b.generation
        && conditions_up_to_date(b)
    {
        return None;
    }
    let mut s = Status {
        current_healthy: healthy,
        desired_healthy: desired,
        expected_pods: expected,
        disruptions_allowed: allowed,
        disrupted_pods: disrupted,
        observed_generation: b.generation,
        conditions: b.status.conditions.clone(),
    };
    update_disruption_allowed(&mut s, b.generation, now);
    Some(s)
}

/// When the status cannot be computed, at least stop approving evictions: the apiserver reads
/// `disruptionsAllowed`.
pub fn fail_safe_status(b: &Budget, err: &str, now: &str) -> Status {
    let mut s = b.status.clone();
    s.disruptions_allowed = 0;
    let cond = Condition {
        type_: DISRUPTION_ALLOWED.into(),
        status: "False".into(),
        reason: SYNC_FAILED.into(),
        message: err.to_owned(),
        observed_generation: s.observed_generation,
        ..Default::default()
    };
    set_condition(&mut s.conditions, cond, now);
    s
}

pub fn status_json(s: &Status) -> Value {
    let mut o = Map::new();
    o.insert("currentHealthy".into(), s.current_healthy.into());
    o.insert("desiredHealthy".into(), s.desired_healthy.into());
    o.insert("expectedPods".into(), s.expected_pods.into());
    o.insert("disruptionsAllowed".into(), s.disruptions_allowed.into());
    o.insert("observedGeneration".into(), s.observed_generation.into());
    if !s.disrupted_pods.is_empty() {
        o.insert("disruptedPods".into(), json!(s.disrupted_pods));
    }
    let conds: Vec<Value> = s
        .conditions
        .iter()
        .map(|c| {
            let mut v = json!({
                "type": c.type_,
                "status": c.status,
                "lastTransitionTime": c.last_transition_time,
                "reason": c.reason,
                "message": c.message,
            });
            if c.observed_generation != 0 {
                v["observedGeneration"] = c.observed_generation.into();
            }
            v
        })
        .collect();
    if !conds.is_empty() {
        o.insert("conditions".into(), conds.into());
    }
    Value::Object(o)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stale {
    /// Nothing to clear, now or later.
    No,
    /// A `DisruptionTarget` condition that may turn stale in this many seconds.
    Wait(i64),
    Clean,
}

/// A `DisruptionTarget=True` condition on a pod that is neither being deleted nor finished means
/// the disruption never happened. One the kubelet set is not stale: its pod is terminating.
pub fn stale_disruption(pod: &Value, now_secs: i64) -> Stale {
    if pod["metadata"]["deletionTimestamp"].is_string()
        || matches!(pod["status"]["phase"].as_str(), Some("Succeeded" | "Failed"))
    {
        return Stale::No;
    }
    let cond = pod["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["type"] == "DisruptionTarget");
    let Some(c) = cond.filter(|c| c["status"] == "True" && c["reason"] != "TerminationByKubelet")
    else {
        return Stale::No;
    };
    let since = c["lastTransitionTime"].as_str().and_then(parse_time).unwrap_or(0);
    match STALE_DISRUPTION_SECS - (now_secs - since) {
        wait if wait > 0 => Stale::Wait(wait),
        _ => Stale::Clean,
    }
}

/// Sets the pod's `DisruptionTarget` condition to False, dropping its reason and message.
pub fn clear_disruption_target(pod: &mut Value, now: &str) {
    let pod_generation = pod["metadata"]["generation"].clone();
    let Some(conds) = pod["status"]["conditions"].as_array_mut() else {
        return;
    };
    for c in conds.iter_mut().filter(|c| c["type"] == "DisruptionTarget") {
        let mut cleared = json!({"type": "DisruptionTarget", "status": "False"});
        cleared["lastTransitionTime"] = if c["status"] == "False" {
            c["lastTransitionTime"].clone()
        } else {
            now.into()
        };
        if c["observedGeneration"].as_i64().unwrap_or(0) != 0 {
            cleared["observedGeneration"] = pod_generation.clone();
        }
        *c = cleared;
    }
}
