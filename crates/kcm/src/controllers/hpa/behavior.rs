//! Stabilization windows and `behavior` scale-rate policies: the per-HPA history of
//! recommendations and scale events, and the clamps derived from it. All times are epoch
//! milliseconds supplied by the caller.

use super::{
    conditions::set_condition,
    types::{
        Condition, HpaBehavior, HpaScalingRules, ABLE_TO_SCALE, DISABLED, MAX_CHANGE, MIN_CHANGE,
        PERCENT_POLICY, PODS_POLICY, SCALING_LIMITED,
    },
};
use std::collections::HashMap;

const SCALE_UP_LIMIT_FACTOR: f64 = 2.0;
const SCALE_UP_LIMIT_MINIMUM: f64 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Recommendation {
    replicas: i32,
    at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScaleEvent {
    /// Absolute value, non-negative.
    change: i32,
    at_ms: i64,
    outdated: bool,
}

/// Latest unstabilized recommendations and scale events per HPA key (`namespace/name`).
pub struct Engine {
    pub downscale_stabilisation_window_secs: i32,
    recommendations: HashMap<String, Vec<Recommendation>>,
    scale_up_events: HashMap<String, Vec<ScaleEvent>>,
    scale_down_events: HashMap<String, Vec<ScaleEvent>>,
}

fn secs_ms(secs: i32) -> i64 {
    i64::from(secs) * 1000
}

impl Engine {
    pub fn new(downscale_stabilisation_window_secs: i32) -> Self {
        Self {
            downscale_stabilisation_window_secs,
            recommendations: HashMap::new(),
            scale_up_events: HashMap::new(),
            scale_down_events: HashMap::new(),
        }
    }

    /// Drops everything remembered for a deleted HPA.
    pub fn forget(&mut self, key: &str) {
        self.recommendations.remove(key);
        self.scale_up_events.remove(key);
        self.scale_down_events.remove(key);
    }

    /// `recordInitialRecommendation`: a first-seen HPA starts from its current replicas, so a
    /// controller restart does not scale a target down before the window has history.
    pub fn record_initial_recommendation(&mut self, current_replicas: i32, key: &str, now_ms: i64) {
        self.recommendations
            .entry(key.to_string())
            .or_insert_with(|| {
                vec![Recommendation {
                    replicas: current_replicas,
                    at_ms: now_ms,
                }]
            });
    }

    /// `stabilizeRecommendation`: records `prenormalized` (reusing a slot older than the window)
    /// and returns the maximum recommendation inside the downscale window.
    pub fn stabilize_recommendation(&mut self, key: &str, prenormalized: i32, now_ms: i64) -> i32 {
        let mut max_recommendation = prenormalized;
        let mut old_sample = None;
        let cutoff = now_ms - secs_ms(self.downscale_stabilisation_window_secs);
        let recs = self.recommendations.entry(key.to_string()).or_default();
        for (i, rec) in recs.iter().enumerate() {
            if rec.at_ms < cutoff {
                old_sample = Some(i);
            } else if rec.replicas > max_recommendation {
                max_recommendation = rec.replicas;
            }
        }
        let new = Recommendation {
            replicas: prenormalized,
            at_ms: now_ms,
        };
        match old_sample {
            Some(i) => recs[i] = new,
            None => recs.push(new),
        }
        max_recommendation
    }

    /// `normalizeDesiredReplicas`: the no-`behavior` path.
    #[allow(clippy::too_many_arguments)]
    pub fn normalize_desired_replicas(
        &mut self,
        conditions: &mut Vec<Condition>,
        key: &str,
        current: i32,
        prenormalized: i32,
        min_replicas: i32,
        max_replicas: i32,
        now_ms: i64,
    ) -> i32 {
        let stabilized = self.stabilize_recommendation(key, prenormalized, now_ms);
        if stabilized != prenormalized {
            set_condition(conditions, ABLE_TO_SCALE, "True", "ScaleDownStabilized", "recent recommendations were higher than current one, applying the highest recent recommendation", now_ms);
        } else {
            set_condition(
                conditions,
                ABLE_TO_SCALE,
                "True",
                "ReadyForNewScale",
                "recommended size matches current size",
                now_ms,
            );
        }
        let (desired, reason, message) =
            convert_desired_replicas_with_rules(current, stabilized, min_replicas, max_replicas);
        let limited = if desired == stabilized {
            "False"
        } else {
            "True"
        };
        set_condition(
            conditions,
            SCALING_LIMITED,
            limited,
            reason,
            message,
            now_ms,
        );
        desired
    }

    /// `normalizeDesiredReplicasWithBehaviors`: stabilize, then rate-limit by the policies.
    #[allow(clippy::too_many_arguments)]
    pub fn normalize_desired_replicas_with_behaviors(
        &mut self,
        conditions: &mut Vec<Condition>,
        behavior: &mut HpaBehavior,
        key: &str,
        current: i32,
        prenormalized: i32,
        min_replicas: i32,
        max_replicas: i32,
        now_ms: i64,
    ) -> i32 {
        self.maybe_init_scale_down_stabilization_window(behavior);
        let arg = Normalization {
            key,
            scale_up: behavior.scale_up.clone().unwrap_or_default(),
            scale_down: behavior.scale_down.clone().unwrap_or_default(),
            min_replicas,
            max_replicas,
            current,
            desired: prenormalized,
        };
        let (stabilized, reason, message) =
            self.stabilize_recommendation_with_behaviors(&arg, now_ms);
        let arg = Normalization {
            desired: stabilized,
            ..arg
        };
        if stabilized != prenormalized {
            set_condition(conditions, ABLE_TO_SCALE, "True", reason, message, now_ms);
        } else {
            set_condition(
                conditions,
                ABLE_TO_SCALE,
                "True",
                "ReadyForNewScale",
                "recommended size matches current size",
                now_ms,
            );
        }
        let (desired, reason, message) =
            self.convert_desired_replicas_with_behavior_rate(&arg, now_ms);
        let limited = if desired == stabilized {
            "False"
        } else {
            "True"
        };
        set_condition(
            conditions,
            SCALING_LIMITED,
            limited,
            reason,
            message,
            now_ms,
        );
        desired
    }

    /// `maybeInitScaleDownStabilizationWindow`: an unset scale-down window takes the controller's.
    pub fn maybe_init_scale_down_stabilization_window(&self, behavior: &mut HpaBehavior) {
        if let Some(down) = behavior.scale_down.as_mut() {
            if down.stabilization_window_seconds.is_none() {
                down.stabilization_window_seconds = Some(self.downscale_stabilisation_window_secs);
            }
        }
    }

    /// `stabilizeRecommendationWithBehaviors`: the recommendation clamped between the lowest
    /// recommendation in the scale-up window and the highest in the scale-down window.
    fn stabilize_recommendation_with_behaviors(
        &mut self,
        arg: &Normalization,
        now_ms: i64,
    ) -> (i32, &'static str, &'static str) {
        let up_cutoff = now_ms - secs_ms(arg.scale_up.stabilization_window_seconds.unwrap_or(0));
        let down_cutoff =
            now_ms - secs_ms(arg.scale_down.stabilization_window_seconds.unwrap_or(0));
        let mut up_recommendation = arg.desired;
        let mut down_recommendation = arg.desired;
        let mut old_sample = None;
        let recs = self.recommendations.entry(arg.key.to_string()).or_default();
        for (i, rec) in recs.iter().enumerate() {
            if rec.at_ms > up_cutoff {
                up_recommendation = up_recommendation.min(rec.replicas);
            }
            if rec.at_ms > down_cutoff {
                down_recommendation = down_recommendation.max(rec.replicas);
            }
            if rec.at_ms < up_cutoff && rec.at_ms < down_cutoff {
                old_sample = Some(i);
            }
        }
        let mut recommendation = arg.current;
        if recommendation < up_recommendation {
            recommendation = up_recommendation;
        }
        if recommendation > down_recommendation {
            recommendation = down_recommendation;
        }
        let new = Recommendation {
            replicas: arg.desired,
            at_ms: now_ms,
        };
        match old_sample {
            Some(i) => recs[i] = new,
            None => recs.push(new),
        }
        if arg.desired >= arg.current {
            (
                recommendation,
                "ScaleUpStabilized",
                "recent recommendations were lower than current one, applying the lowest recent recommendation",
            )
        } else {
            (
                recommendation,
                "ScaleDownStabilized",
                "recent recommendations were higher than current one, applying the highest recent recommendation",
            )
        }
    }

    /// `convertDesiredReplicasWithBehaviorRate`: clamps to min/max and the policy rate limits.
    fn convert_desired_replicas_with_behavior_rate(
        &self,
        arg: &Normalization,
        now_ms: i64,
    ) -> (i32, &'static str, &'static str) {
        let ups = self
            .scale_up_events
            .get(arg.key)
            .map_or(&[][..], Vec::as_slice);
        let downs = self
            .scale_down_events
            .get(arg.key)
            .map_or(&[][..], Vec::as_slice);
        if arg.desired > arg.current {
            let mut limit = calculate_scale_up_limit_with_scaling_rules(
                arg.current,
                ups,
                downs,
                &arg.scale_up,
                now_ms,
            );
            if limit < arg.current {
                limit = arg.current;
            }
            let (maximum, reason, message) = if arg.max_replicas > limit {
                (
                    limit,
                    "ScaleUpLimit",
                    "the desired replica count is increasing faster than the maximum scale rate",
                )
            } else {
                (
                    arg.max_replicas,
                    "TooManyReplicas",
                    "the desired replica count is more than the maximum replica count",
                )
            };
            if arg.desired > maximum {
                return (maximum, reason, message);
            }
        } else if arg.desired < arg.current {
            let mut limit = calculate_scale_down_limit_with_behaviors(
                arg.current,
                ups,
                downs,
                &arg.scale_down,
                now_ms,
            );
            if limit > arg.current {
                limit = arg.current;
            }
            let (minimum, reason, message) = if arg.min_replicas < limit {
                (
                    limit,
                    "ScaleDownLimit",
                    "the desired replica count is decreasing faster than the maximum scale rate",
                )
            } else {
                (
                    arg.min_replicas,
                    "TooFewReplicas",
                    "the desired replica count is less than the minimum replica count",
                )
            };
            if arg.desired < minimum {
                return (minimum, reason, message);
            }
        }
        (
            arg.desired,
            "DesiredWithinRange",
            "the desired count is within the acceptable range",
        )
    }

    /// `storeScaleEvent`: remembers a rescale so policies can count what changed per period.
    /// Nothing is stored without `behavior`, as nothing would read it.
    pub fn store_scale_event(
        &mut self,
        behavior: Option<&HpaBehavior>,
        key: &str,
        prev_replicas: i32,
        new_replicas: i32,
        now_ms: i64,
    ) {
        let Some(behavior) = behavior else {
            return;
        };
        let (events, rules, change) = if new_replicas > prev_replicas {
            (
                &mut self.scale_up_events,
                behavior.scale_up.as_ref(),
                new_replicas - prev_replicas,
            )
        } else {
            (
                &mut self.scale_down_events,
                behavior.scale_down.as_ref(),
                prev_replicas - new_replicas,
            )
        };
        let list = events.entry(key.to_string()).or_default();
        mark_scale_events_outdated(list, rules.map_or(0, longest_policy_period), now_ms);
        let new = ScaleEvent {
            change,
            at_ms: now_ms,
            outdated: false,
        };
        match list.iter().rposition(|e| e.outdated) {
            Some(i) => list[i] = new,
            None => list.push(new),
        }
    }
}

struct Normalization<'a> {
    key: &'a str,
    scale_up: HpaScalingRules,
    scale_down: HpaScalingRules,
    min_replicas: i32,
    max_replicas: i32,
    current: i32,
    desired: i32,
}

/// `convertDesiredReplicasWithRules`: clamp to min/max and the default scale-up rate cap.
pub fn convert_desired_replicas_with_rules(
    current: i32,
    desired: i32,
    min_replicas: i32,
    max_replicas: i32,
) -> (i32, &'static str, &'static str) {
    let scale_up_limit = calculate_scale_up_limit(current);
    let (maximum, reason, message) = if max_replicas > scale_up_limit {
        (
            scale_up_limit,
            "ScaleUpLimit",
            "the desired replica count is increasing faster than the maximum scale rate",
        )
    } else {
        (
            max_replicas,
            "TooManyReplicas",
            "the desired replica count is more than the maximum replica count",
        )
    };
    if desired < min_replicas {
        return (
            min_replicas,
            "TooFewReplicas",
            "the desired replica count is less than the minimum replica count",
        );
    } else if desired > maximum {
        return (maximum, reason, message);
    }
    (
        desired,
        "DesiredWithinRange",
        "the desired count is within the acceptable range",
    )
}

/// `calculateScaleUpLimit`: at most double, but always room for 4.
pub fn calculate_scale_up_limit(current: i32) -> i32 {
    (SCALE_UP_LIMIT_FACTOR * f64::from(current)).max(SCALE_UP_LIMIT_MINIMUM) as i32
}

fn mark_scale_events_outdated(events: &mut [ScaleEvent], longest_policy_period: i32, now_ms: i64) {
    let cutoff = now_ms - secs_ms(longest_policy_period);
    for e in events {
        if e.at_ms < cutoff {
            e.outdated = true;
        }
    }
}

fn longest_policy_period(rules: &HpaScalingRules) -> i32 {
    rules
        .policies
        .iter()
        .map(|p| p.period_seconds)
        .max()
        .unwrap_or(0)
        .max(0)
}

/// `getReplicasChangePerPeriod`: replicas changed by events newer than the period.
fn replicas_change_per_period(period_secs: i32, events: &[ScaleEvent], now_ms: i64) -> i32 {
    let cutoff = now_ms - secs_ms(period_secs);
    events
        .iter()
        .filter(|e| e.at_ms > cutoff)
        .fold(0i32, |a, e| a.wrapping_add(e.change))
}

fn select_policy(rules: &HpaScalingRules) -> &str {
    rules.select_policy.as_deref().unwrap_or(MAX_CHANGE)
}

/// `calculateScaleUpLimitWithScalingRules`: the highest replica count the policies allow now.
fn calculate_scale_up_limit_with_scaling_rules(
    current: i32,
    scale_up_events: &[ScaleEvent],
    scale_down_events: &[ScaleEvent],
    rules: &HpaScalingRules,
    now_ms: i64,
) -> i32 {
    let select_min = match select_policy(rules) {
        DISABLED => return current,
        MIN_CHANGE => true,
        _ => false,
    };
    let mut result = if select_min { i32::MAX } else { i32::MIN };
    let mut proposed = 0;
    for policy in &rules.policies {
        let added = replicas_change_per_period(policy.period_seconds, scale_up_events, now_ms);
        let deleted = replicas_change_per_period(policy.period_seconds, scale_down_events, now_ms);
        let period_start = current.wrapping_sub(added).wrapping_add(deleted);
        if policy.type_ == PODS_POLICY {
            proposed = period_start.wrapping_add(policy.value);
        } else if policy.type_ == PERCENT_POLICY {
            proposed =
                (f64::from(period_start) * (1.0 + f64::from(policy.value) / 100.0)).ceil() as i32;
        }
        result = if select_min {
            result.min(proposed)
        } else {
            result.max(proposed)
        };
    }
    result
}

/// `calculateScaleDownLimitWithBehaviors`: the lowest replica count the policies allow now.
fn calculate_scale_down_limit_with_behaviors(
    current: i32,
    scale_up_events: &[ScaleEvent],
    scale_down_events: &[ScaleEvent],
    rules: &HpaScalingRules,
    now_ms: i64,
) -> i32 {
    let select_min = match select_policy(rules) {
        DISABLED => return current,
        MIN_CHANGE => true,
        _ => false,
    };
    let mut result = if select_min { i32::MIN } else { i32::MAX };
    let mut proposed = 0;
    for policy in &rules.policies {
        let added = replicas_change_per_period(policy.period_seconds, scale_up_events, now_ms);
        let deleted = replicas_change_per_period(policy.period_seconds, scale_down_events, now_ms);
        let period_start = current.wrapping_sub(added).wrapping_add(deleted);
        if policy.type_ == PODS_POLICY {
            proposed = period_start.wrapping_sub(policy.value);
        } else if policy.type_ == PERCENT_POLICY {
            proposed = (f64::from(period_start) * (1.0 - f64::from(policy.value) / 100.0)) as i32;
        }
        result = if select_min {
            result.max(proposed)
        } else {
            result.min(proposed)
        };
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::hpa::types::HpaScalingPolicy;

    const KEY: &str = "ns/web";
    const T0: i64 = 1_000_000_000;

    fn policy(type_: &str, value: i32, period_seconds: i32) -> HpaScalingPolicy {
        HpaScalingPolicy {
            type_: type_.into(),
            value,
            period_seconds,
        }
    }

    fn rules(
        select: &str,
        window: Option<i32>,
        policies: Vec<HpaScalingPolicy>,
    ) -> HpaScalingRules {
        HpaScalingRules {
            stabilization_window_seconds: window,
            select_policy: Some(select.into()),
            policies,
            tolerance: None,
        }
    }

    fn behavior(up: HpaScalingRules, down: HpaScalingRules) -> HpaBehavior {
        HpaBehavior {
            scale_up: Some(up),
            scale_down: Some(down),
        }
    }

    fn cond<'a>(c: &'a [Condition], t: &str) -> &'a Condition {
        c.iter().find(|c| c.type_ == t).unwrap()
    }

    #[test]
    fn default_scale_up_cap_is_double_with_a_floor_of_four() {
        for (current, want) in [(0, 4), (1, 4), (2, 4), (3, 6), (10, 20)] {
            assert_eq!(
                calculate_scale_up_limit(current),
                want,
                "a bogus CPU spike must not multiply a small fleet more than this per sync"
            );
        }
    }

    #[test]
    fn rules_clamp_to_min_max_and_scale_rate_and_name_the_reason() {
        for (current, desired, min, max, want) in [
            (3, 5, 1, 10, (5, "DesiredWithinRange")),
            (1, 50, 1, 100, (4, "ScaleUpLimit")),
            (10, 50, 1, 15, (15, "TooManyReplicas")),
            (5, 0, 2, 10, (2, "TooFewReplicas")),
        ] {
            let (n, reason, _) = convert_desired_replicas_with_rules(current, desired, min, max);
            assert_eq!((n, reason), want, "current={current} desired={desired}");
        }
    }

    #[test]
    fn downscale_waits_for_the_highest_recent_recommendation() {
        let mut e = Engine::new(300);
        assert_eq!(e.stabilize_recommendation(KEY, 8, T0), 8);
        assert_eq!(
            e.stabilize_recommendation(KEY, 3, T0 + 60_000),
            8,
            "a dip inside the window must not shrink the fleet: load often returns"
        );
        assert_eq!(
            e.stabilize_recommendation(KEY, 3, T0 + 301_000),
            3,
            "once the 8 has aged out the lower recommendation wins"
        );
        assert_eq!(
            e.recommendations[KEY].len(),
            2,
            "an aged slot is reused so the history stays bounded"
        );
    }

    #[test]
    fn initial_recommendation_is_recorded_once() {
        let mut e = Engine::new(300);
        e.record_initial_recommendation(5, KEY, T0);
        e.record_initial_recommendation(1, KEY, T0 + 1000);
        assert_eq!(
            e.stabilize_recommendation(KEY, 2, T0 + 2000),
            5,
            "after a restart the current size counts as a recent recommendation"
        );
        e.forget(KEY);
        assert!(
            e.recommendations.is_empty(),
            "a deleted HPA must not leak history"
        );
    }

    #[test]
    fn normalize_without_behavior_reports_stabilization_and_limits_in_conditions() {
        let mut e = Engine::new(300);
        let mut conds = Vec::new();
        e.normalize_desired_replicas(&mut conds, KEY, 6, 6, 1, 20, T0);
        let n = e.normalize_desired_replicas(&mut conds, KEY, 6, 2, 1, 20, T0 + 1000);
        assert_eq!(n, 6);
        assert_eq!(cond(&conds, ABLE_TO_SCALE).reason, "ScaleDownStabilized");
        assert_eq!(cond(&conds, SCALING_LIMITED).status, "False");
        let n = e.normalize_desired_replicas(&mut conds, KEY, 6, 100, 1, 20, T0 + 2000);
        assert_eq!(n, 12);
        assert_eq!(cond(&conds, ABLE_TO_SCALE).reason, "ReadyForNewScale");
        assert_eq!(
            (
                cond(&conds, SCALING_LIMITED).status.as_str(),
                cond(&conds, SCALING_LIMITED).reason.as_str()
            ),
            ("True", "ScaleUpLimit")
        );
    }

    #[test]
    fn pods_policy_counts_what_already_changed_this_period() {
        let mut e = Engine::new(300);
        let mut b = behavior(
            rules("Max", Some(0), vec![policy("Pods", 4, 60)]),
            rules("Max", Some(0), vec![policy("Percent", 100, 15)]),
        );
        let mut conds = Vec::new();
        let n =
            e.normalize_desired_replicas_with_behaviors(&mut conds, &mut b, KEY, 3, 20, 1, 100, T0);
        assert_eq!(n, 7, "3 + 4 pods per minute");
        e.store_scale_event(Some(&b), KEY, 3, 7, T0);
        let n = e.normalize_desired_replicas_with_behaviors(
            &mut conds,
            &mut b,
            KEY,
            7,
            20,
            1,
            100,
            T0 + 10_000,
        );
        assert_eq!(
            n, 7,
            "the 4 pods added 10s ago already used this minute's budget"
        );
        assert_eq!(cond(&conds, SCALING_LIMITED).reason, "ScaleUpLimit");
        let n = e.normalize_desired_replicas_with_behaviors(
            &mut conds,
            &mut b,
            KEY,
            7,
            20,
            1,
            100,
            T0 + 61_000,
        );
        assert_eq!(n, 11, "the budget refills once the period has passed");
    }

    #[test]
    fn select_policy_picks_the_extreme_proposal_and_disabled_freezes() {
        let pols = vec![policy("Pods", 1, 60), policy("Percent", 50, 60)];
        let now = T0;
        // current 10: Pods -> 9, Percent -> 5.
        assert_eq!(
            calculate_scale_down_limit_with_behaviors(
                10,
                &[],
                &[],
                &rules("Max", None, pols.clone()),
                now
            ),
            5,
            "Max change = the policy allowing the biggest cut"
        );
        assert_eq!(
            calculate_scale_down_limit_with_behaviors(
                10,
                &[],
                &[],
                &rules("Min", None, pols.clone()),
                now
            ),
            9
        );
        assert_eq!(
            calculate_scale_down_limit_with_behaviors(
                10,
                &[],
                &[],
                &rules("Disabled", None, pols.clone()),
                now
            ),
            10,
            "Disabled must hold the replica count"
        );
        // current 10: Pods -> 11, Percent -> 15.
        assert_eq!(
            calculate_scale_up_limit_with_scaling_rules(
                10,
                &[],
                &[],
                &rules("Max", None, pols.clone()),
                now
            ),
            15
        );
        assert_eq!(
            calculate_scale_up_limit_with_scaling_rules(
                10,
                &[],
                &[],
                &rules("Min", None, pols.clone()),
                now
            ),
            11
        );
        assert_eq!(
            calculate_scale_up_limit_with_scaling_rules(
                10,
                &[],
                &[],
                &rules("Disabled", None, pols),
                now
            ),
            10
        );
    }

    #[test]
    fn percent_rounds_up_when_scaling_up_and_down_when_scaling_down() {
        let p = vec![policy("Percent", 10, 60)];
        assert_eq!(
            calculate_scale_up_limit_with_scaling_rules(
                5,
                &[],
                &[],
                &rules("Max", None, p.clone()),
                T0
            ),
            6,
            "rounding down would let a small fleet never grow"
        );
        assert_eq!(
            calculate_scale_down_limit_with_behaviors(5, &[], &[], &rules("Max", None, p), T0),
            4,
            "4.5 truncates to 4: scale-down never rounds in favour of removing fewer pods"
        );
    }

    #[test]
    fn scale_down_window_holds_a_recent_peak_and_releases_it_later() {
        let mut e = Engine::new(300);
        let mut b = behavior(
            rules("Max", Some(0), vec![policy("Pods", 100, 60)]),
            rules("Max", Some(120), vec![policy("Percent", 100, 15)]),
        );
        let mut conds = Vec::new();
        e.normalize_desired_replicas_with_behaviors(&mut conds, &mut b, KEY, 8, 8, 1, 100, T0);
        let n = e.normalize_desired_replicas_with_behaviors(
            &mut conds,
            &mut b,
            KEY,
            8,
            4,
            1,
            100,
            T0 + 30_000,
        );
        assert_eq!(n, 8);
        assert_eq!(cond(&conds, ABLE_TO_SCALE).reason, "ScaleDownStabilized");
        let n = e.normalize_desired_replicas_with_behaviors(
            &mut conds,
            &mut b,
            KEY,
            8,
            4,
            1,
            100,
            T0 + 200_000,
        );
        assert_eq!(n, 4, "the 120s window has passed");
        assert_eq!(cond(&conds, ABLE_TO_SCALE).reason, "ReadyForNewScale");
    }

    #[test]
    fn scale_up_window_holds_back_until_the_lowest_recent_recommendation_agrees() {
        let mut e = Engine::new(300);
        let mut b = behavior(
            rules("Max", Some(60), vec![policy("Pods", 100, 60)]),
            rules("Max", Some(300), vec![policy("Percent", 100, 15)]),
        );
        let mut conds = Vec::new();
        e.normalize_desired_replicas_with_behaviors(&mut conds, &mut b, KEY, 4, 4, 1, 100, T0);
        let n = e.normalize_desired_replicas_with_behaviors(
            &mut conds,
            &mut b,
            KEY,
            4,
            10,
            1,
            100,
            T0 + 10_000,
        );
        assert_eq!(
            n, 4,
            "a spike seen after 4 recommended 4 a moment ago is not trusted yet"
        );
        assert_eq!(cond(&conds, ABLE_TO_SCALE).reason, "ScaleUpStabilized");
    }

    #[test]
    fn unset_scale_down_window_takes_the_controller_default() {
        let e = Engine::new(300);
        let mut b = behavior(rules("Max", Some(0), vec![]), rules("Max", None, vec![]));
        e.maybe_init_scale_down_stabilization_window(&mut b);
        assert_eq!(
            b.scale_down.unwrap().stabilization_window_seconds,
            Some(300)
        );
        assert_eq!(
            b.scale_up.unwrap().stabilization_window_seconds,
            Some(0),
            "only scaleDown inherits"
        );
    }

    #[test]
    fn scale_events_reuse_outdated_slots_and_are_skipped_without_behavior() {
        let mut e = Engine::new(300);
        e.store_scale_event(None, KEY, 1, 5, T0);
        assert!(
            e.scale_up_events.is_empty(),
            "nothing reads events without behavior"
        );
        let b = behavior(
            rules("Max", None, vec![policy("Pods", 4, 60)]),
            rules("Max", None, vec![policy("Pods", 4, 60)]),
        );
        e.store_scale_event(Some(&b), KEY, 1, 5, T0);
        e.store_scale_event(Some(&b), KEY, 5, 6, T0 + 10_000);
        assert_eq!(e.scale_up_events[KEY].len(), 2);
        e.store_scale_event(Some(&b), KEY, 6, 7, T0 + 100_000);
        assert_eq!(
            e.scale_up_events[KEY].len(),
            2,
            "an event older than the longest policy is overwritten"
        );
        e.store_scale_event(Some(&b), KEY, 7, 3, T0 + 100_000);
        assert_eq!(
            e.scale_down_events[KEY][0].change, 4,
            "scale-down events carry the absolute change"
        );
    }

    #[test]
    fn rescale_history_shifts_the_period_start_for_percent_policies() {
        let up = [ScaleEvent {
            change: 5,
            at_ms: T0,
            outdated: false,
        }];
        let p = vec![policy("Percent", 100, 60)];
        assert_eq!(
            calculate_scale_up_limit_with_scaling_rules(
                10,
                &up,
                &[],
                &rules("Max", None, p),
                T0 + 1000
            ),
            10,
            "10 now, 5 of them added this period: start 5, doubling to 10 means no more growth"
        );
    }
}
