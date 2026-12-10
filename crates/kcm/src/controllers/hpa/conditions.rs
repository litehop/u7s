//! `setCondition` and friends: the HPA's `status.conditions` list.

use super::types::{Condition, SCALED_TO_ZERO, SCALING_ACTIVE};
use crate::controllers::pod_gc::rfc3339;

/// Sets `type_` to the given state, adding it if absent. `lastTransitionTime` moves only when
/// `status` changes, so `kubectl describe` keeps showing how long a condition has held.
pub fn set_condition(
    conditions: &mut Vec<Condition>,
    type_: &str,
    status: &str,
    reason: &str,
    message: &str,
    now_ms: i64,
) {
    let idx = match conditions.iter().position(|c| c.type_ == type_) {
        Some(i) => i,
        None => {
            conditions.push(Condition {
                type_: type_.to_string(),
                ..Default::default()
            });
            conditions.len() - 1
        }
    };
    let c = &mut conditions[idx];
    if c.status != status {
        c.last_transition_time = Some(rfc3339(now_ms.div_euclid(1000)));
    }
    c.status = status.to_string();
    c.reason = reason.to_string();
    c.message = message.to_string();
}

pub fn set_from(conditions: &mut Vec<Condition>, c: &Condition, now_ms: i64) {
    set_condition(
        conditions, &c.type_, &c.status, &c.reason, &c.message, now_ms,
    );
}

pub fn remove_condition(conditions: &mut Vec<Condition>, type_: &str) {
    conditions.retain(|c| c.type_ != type_);
}

/// True only when a `ScaledToZero` condition exists and is `True`.
pub fn scaled_to_zero(conditions: &[Condition]) -> bool {
    conditions
        .iter()
        .find(|c| c.type_ == SCALED_TO_ZERO)
        .is_some_and(|c| c.status == "True")
}

/// The `ScalingActive=False` condition for a metric that could not be computed; the caller
/// records `err` as a Warning event with the same `reason`.
pub fn unable_to_compute(reason: &str, err: &str) -> Condition {
    Condition {
        type_: SCALING_ACTIVE.to_string(),
        status: "False".to_string(),
        reason: reason.to_string(),
        message: format!("the HPA was unable to compute the replica count: {err}"),
        last_transition_time: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::hpa::types::ABLE_TO_SCALE;

    #[test]
    fn transition_time_moves_only_when_status_flips() {
        let mut conds = Vec::new();
        set_condition(
            &mut conds,
            ABLE_TO_SCALE,
            "True",
            "ReadyForNewScale",
            "a",
            1_000_000,
        );
        let first = conds[0].last_transition_time.clone();
        assert!(first.is_some());
        set_condition(
            &mut conds,
            ABLE_TO_SCALE,
            "True",
            "SucceededRescale",
            "b",
            9_000_000,
        );
        assert_eq!(
            conds[0].last_transition_time, first,
            "refreshing reason/message must not reset how long the condition has held"
        );
        assert_eq!(
            (conds[0].reason.as_str(), conds[0].message.as_str()),
            ("SucceededRescale", "b")
        );
        set_condition(&mut conds, ABLE_TO_SCALE, "False", "x", "y", 9_000_000);
        assert_ne!(conds[0].last_transition_time, first);
        assert_eq!(conds.len(), 1, "one entry per condition type");
    }

    #[test]
    fn remove_drops_only_the_named_type() {
        let mut conds = Vec::new();
        set_condition(&mut conds, SCALED_TO_ZERO, "True", "r", "m", 0);
        set_condition(&mut conds, SCALING_ACTIVE, "True", "r", "m", 0);
        remove_condition(&mut conds, SCALED_TO_ZERO);
        assert_eq!(conds.len(), 1);
        assert_eq!(conds[0].type_, SCALING_ACTIVE);
    }

    #[test]
    fn scaled_to_zero_requires_the_condition_to_be_true() {
        let mut conds = Vec::new();
        assert!(
            !scaled_to_zero(&conds),
            "absent means the target was not scaled to zero by the HPA"
        );
        set_condition(&mut conds, SCALED_TO_ZERO, "False", "r", "m", 0);
        assert!(!scaled_to_zero(&conds));
        set_condition(&mut conds, SCALED_TO_ZERO, "True", "r", "m", 0);
        assert!(scaled_to_zero(&conds));
    }

    #[test]
    fn unable_to_compute_reports_scaling_inactive_with_the_cause() {
        let c = unable_to_compute("FailedGetPodsMetric", "boom");
        assert_eq!(
            (c.type_.as_str(), c.status.as_str()),
            (SCALING_ACTIVE, "False")
        );
        assert_eq!(
            c.message,
            "the HPA was unable to compute the replica count: boom"
        );
    }
}
