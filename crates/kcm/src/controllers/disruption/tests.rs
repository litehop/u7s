use super::{logic::*, parse_group_version, stale_recheck_delay, types::*};
use crate::narrow::Pod;
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const NOW: &str = "2026-12-03T10:00:00Z";
const NOW_MS: i64 = 1_796_292_000_000;

fn budget(spec: Value, status: Value) -> Budget {
    serde_json::from_value(json!({
        "metadata": {"name": "pdb", "namespace": "ns", "uid": "u", "generation": 3},
        "spec": spec,
        "status": status,
    }))
    .unwrap()
}

fn pod(name: &str, ready: bool, deleting: bool) -> Arc<Pod> {
    let mut meta = json!({"name": name, "namespace": "ns", "labels": {"app": "x"}});
    if deleting {
        meta["deletionTimestamp"] = json!(NOW);
    }
    Arc::new(
        serde_json::from_value(json!({
            "metadata": meta,
            "status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": if ready {"True"} else {"False"}}
            ]},
        }))
        .unwrap(),
    )
}

fn recorded(entries: &[(&str, i64)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(n, ms)| ((*n).into(), crate::controllers::pod_gc::rfc3339(ms / 1000)))
        .collect()
}

fn counts(spec: Value, pods: i32, scale: i32) -> Result<(i32, i32), String> {
    expected_and_desired(&budget(spec, json!({})), pods, scale)
}

#[test]
fn max_unavailable_percent_rounds_up_so_drains_are_not_blocked() {
    assert_eq!(
        counts(json!({"maxUnavailable": "25%"}), 10, 10),
        Ok((10, 7)),
        "25% of 10 is 2.5; rounding down to 2 would allow fewer disruptions than upstream"
    );
}

#[test]
fn min_available_percent_rounds_up_so_protection_is_not_weakened() {
    assert_eq!(
        counts(json!({"minAvailable": "25%"}), 10, 10),
        Ok((10, 3)),
        "25% of 10 is 2.5; rounding down to 2 would let one pod too many be evicted"
    );
}

#[test]
fn integer_min_available_expects_the_selected_pods_not_the_controller_scale() {
    assert_eq!(
        counts(json!({"minAvailable": 2}), 5, 99),
        Ok((5, 2)),
        "an integer budget must work for pods without a controller, so scale is never consulted"
    );
}

#[test]
fn max_unavailable_wins_when_both_are_set() {
    assert_eq!(
        counts(json!({"minAvailable": 9, "maxUnavailable": 1}), 4, 4),
        Ok((4, 3))
    );
}

#[test]
fn max_unavailable_above_scale_floors_desired_at_zero() {
    assert_eq!(
        counts(json!({"maxUnavailable": 10}), 3, 3),
        Ok((3, 0)),
        "a negative desiredHealthy would report a budget that allows more than exists"
    );
}

#[test]
fn only_percentages_and_integers_are_accepted_so_a_typo_fails_safe() {
    for bad in ["50", "abc%", "%", "1.5%"] {
        assert!(
            counts(json!({"minAvailable": bad}), 3, 3).is_err(),
            "{bad:?} must be an error: the sync then writes disruptionsAllowed=0 instead of guessing"
        );
    }
}

#[test]
fn needs_scale_only_for_percent_min_available_or_any_max_unavailable() {
    let n = |spec| needs_scale(&budget(spec, json!({})));
    assert!(!n(json!({"minAvailable": 1})));
    assert!(n(json!({"minAvailable": "50%"})));
    assert!(n(json!({"maxUnavailable": 1})));
}

#[test]
fn disruptions_allowed_is_zero_when_no_pods_are_expected() {
    let b = budget(json!({"minAvailable": 0}), json!({}));
    let s = new_status(&b, 3, 1, 0, BTreeMap::new(), NOW).unwrap();
    assert_eq!(
        s.disruptions_allowed, 0,
        "a budget that just started matching pods must not allow evictions before it counted them"
    );
}

#[test]
fn disruptions_allowed_is_healthy_minus_desired_never_negative() {
    let b = budget(json!({"minAvailable": 2}), json!({}));
    let s = new_status(&b, 5, 2, 5, BTreeMap::new(), NOW).unwrap();
    assert_eq!(s.disruptions_allowed, 3);
    let s = new_status(&b, 1, 2, 5, BTreeMap::new(), NOW).unwrap();
    assert_eq!(s.disruptions_allowed, 0);
}

#[test]
fn status_follows_the_spec_generation_and_reports_the_right_condition() {
    let b = budget(json!({"minAvailable": 1}), json!({}));
    let s = new_status(&b, 2, 1, 2, BTreeMap::new(), NOW).unwrap();
    assert_eq!(s.observed_generation, 3, "eviction answers 429 until this catches up");
    let c = &s.conditions[0];
    assert_eq!(
        (c.type_.as_str(), c.status.as_str(), c.reason.as_str(), c.observed_generation),
        ("DisruptionAllowed", "True", "SufficientPods", 3)
    );
    assert_eq!(c.last_transition_time, NOW);
    let s = new_status(&b, 1, 1, 2, BTreeMap::new(), NOW).unwrap();
    assert_eq!(
        (s.conditions[0].status.as_str(), s.conditions[0].reason.as_str()),
        ("False", "InsufficientPods")
    );
}

#[test]
fn an_up_to_date_status_is_not_rewritten() {
    let status = json!({
        "currentHealthy": 2, "desiredHealthy": 1, "expectedPods": 2, "disruptionsAllowed": 1,
        "observedGeneration": 3,
        "conditions": [{"type": "DisruptionAllowed", "status": "True", "reason": "SufficientPods",
            "observedGeneration": 3, "lastTransitionTime": "2026-12-03T09:00:00Z", "message": ""}],
    });
    let b = budget(json!({"minAvailable": 1}), status);
    assert!(
        new_status(&b, 2, 1, 2, BTreeMap::new(), NOW).is_none(),
        "every pod event reaches this check; rewriting each time would flood the apiserver with PUTs"
    );
    assert!(new_status(&b, 1, 1, 2, BTreeMap::new(), NOW).is_some());
}

#[test]
fn a_stale_condition_is_rewritten_even_when_the_numbers_match() {
    let status = json!({
        "currentHealthy": 2, "desiredHealthy": 1, "expectedPods": 2, "disruptionsAllowed": 1,
        "observedGeneration": 3,
        "conditions": [{"type": "DisruptionAllowed", "status": "False", "reason": "SyncFailed",
            "lastTransitionTime": "2026-12-03T09:00:00Z", "message": "boom"}],
    });
    let b = budget(json!({"minAvailable": 1}), status);
    let s = new_status(&b, 2, 1, 2, BTreeMap::new(), NOW).expect("recovers from a failed sync");
    let c = &s.conditions[0];
    assert_eq!((c.status.as_str(), c.reason.as_str(), c.message.as_str()), ("True", "SufficientPods", ""));
    assert_eq!(c.last_transition_time, NOW, "the status flipped, so the transition time moves");
}

#[test]
fn transition_time_is_kept_while_the_condition_status_does_not_change() {
    let status = json!({
        "currentHealthy": 3, "desiredHealthy": 1, "expectedPods": 3, "disruptionsAllowed": 2,
        "observedGeneration": 3,
        "conditions": [{"type": "DisruptionAllowed", "status": "True", "reason": "SufficientPods",
            "observedGeneration": 3, "lastTransitionTime": "2026-12-03T09:00:00Z", "message": ""}],
    });
    let b = budget(json!({"minAvailable": 1}), status);
    let s = new_status(&b, 2, 1, 3, BTreeMap::new(), NOW).unwrap();
    assert_eq!(s.conditions[0].last_transition_time, "2026-12-03T09:00:00Z");
}

#[test]
fn fail_safe_closes_the_budget_and_keeps_the_rest_of_the_status() {
    let status = json!({"currentHealthy": 2, "desiredHealthy": 1, "expectedPods": 2,
        "disruptionsAllowed": 1, "observedGeneration": 3});
    let b = budget(json!({"minAvailable": 1}), status);
    let s = fail_safe_status(&b, "no scale", NOW);
    assert_eq!(
        s.disruptions_allowed, 0,
        "when the status cannot be computed the eviction API must stop approving evictions"
    );
    assert_eq!(s.current_healthy, 2);
    let c = &s.conditions[0];
    assert_eq!((c.status.as_str(), c.reason.as_str(), c.message.as_str()), ("False", "SyncFailed", "no scale"));
}

#[test]
fn status_json_omits_empty_disrupted_pods_and_keeps_zero_counts() {
    let s = new_status(&budget(json!({"minAvailable": 1}), json!({})), 0, 1, 1, BTreeMap::new(), NOW).unwrap();
    let v = status_json(&s);
    assert_eq!(v["disruptionsAllowed"], 0, "zero counts are part of the status, not absent");
    assert!(v.get("disruptedPods").is_none());
    let s = new_status(
        &budget(json!({"minAvailable": 1}), json!({})),
        1, 1, 1, recorded(&[("a", NOW_MS)]), NOW,
    )
    .unwrap();
    assert_eq!(status_json(&s)["disruptedPods"]["a"], NOW);
}

#[test]
fn eviction_entries_expire_after_two_minutes_and_report_the_pod_that_survived() {
    let pods = [pod("fresh", true, false), pod("old", true, false), pod("gone", true, true)];
    let rec = recorded(&[
        ("fresh", NOW_MS - 30_000),
        ("old", NOW_MS - 121_000),
        ("gone", NOW_MS - 10_000),
        ("elsewhere", NOW_MS - 10_000),
    ]);
    let d = build_disrupted(&pods, &rec, NOW_MS);
    assert_eq!(d.live.keys().collect::<Vec<_>>(), ["fresh"], "pending delete stays; deleted, expired and unmatched go");
    assert_eq!(d.not_deleted, ["old"], "an eviction that never became a delete must be surfaced");
    assert_eq!(
        d.recheck_at_ms,
        Some(NOW_MS - 30_000 + DELETION_TIMEOUT_MS),
        "the sync must run again exactly when the entry expires, with no pod event to trigger it"
    );
}

#[test]
fn recheck_is_the_earliest_expiry() {
    let pods = [pod("a", true, false), pod("b", true, false)];
    let rec = recorded(&[("a", NOW_MS - 10_000), ("b", NOW_MS - 90_000)]);
    assert_eq!(
        build_disrupted(&pods, &rec, NOW_MS).recheck_at_ms,
        Some(NOW_MS - 90_000 + DELETION_TIMEOUT_MS)
    );
}

#[test]
fn healthy_count_skips_unready_deleting_and_pods_awaiting_their_evicted_delete() {
    let pods = [
        pod("ready", true, false),
        pod("unready", false, false),
        pod("deleting", true, true),
        pod("evicted", true, false),
    ];
    let disrupted = recorded(&[("evicted", NOW_MS - 5_000)]);
    assert_eq!(
        count_healthy(&pods, &disrupted, NOW_MS),
        1,
        "an evicted pod no longer counts, or concurrent evictions would each see the old budget"
    );
    assert_eq!(count_healthy(&pods, &BTreeMap::new(), NOW_MS), 2);
}

fn pod_json(phase: &str, cond: Value, deleting: bool) -> Value {
    let mut p = json!({"metadata": {"name": "p"}, "status": {"phase": phase, "conditions": [cond]}});
    if deleting {
        p["metadata"]["deletionTimestamp"] = json!(NOW);
    }
    p
}

fn target(status: &str, reason: &str, at: &str) -> Value {
    json!({"type": "DisruptionTarget", "status": status, "reason": reason, "lastTransitionTime": at})
}

#[test]
fn a_disruption_target_that_never_became_a_deletion_is_cleaned_after_two_minutes() {
    let now = 1_796_292_000;
    let p = kube_pod("Running", target("True", "EvictionByEvictionAPI", "2026-12-03T09:57:00Z"), false);
    assert_eq!(stale_disruption(&p, now), Stale::Clean);
    let p = kube_pod("Running", target("True", "EvictionByEvictionAPI", "2026-12-03T09:59:00Z"), false);
    assert_eq!(
        stale_disruption(&p, now),
        Stale::Wait(60),
        "cleaning early would race the delete that the eviction is about to issue"
    );
}

#[test]
fn a_disruption_target_is_left_alone_when_the_pod_is_terminating_finished_or_kubelet_owned() {
    let now = 1_796_292_000;
    let old = "2026-12-03T09:00:00Z";
    assert_eq!(stale_disruption(&kube_pod("Running", target("True", "X", old), true), now), Stale::No);
    assert_eq!(stale_disruption(&kube_pod("Failed", target("True", "X", old), false), now), Stale::No);
    assert_eq!(
        stale_disruption(&kube_pod("Running", target("True", "TerminationByKubelet", old), false), now),
        Stale::No,
        "the kubelet sets it before the pod is deleted, which can take arbitrarily long"
    );
    assert_eq!(stale_disruption(&kube_pod("Running", target("False", "X", old), false), now), Stale::No);
}

#[test]
fn clearing_sets_false_and_drops_reason_so_a_new_disruption_is_distinguishable() {
    let mut j = pod_json("Running", target("True", "EvictionByEvictionAPI", "2026-12-03T09:00:00Z"), false);
    j["metadata"]["resourceVersion"] = json!("42");
    j["metadata"]["generation"] = json!(3);
    j["status"]["conditions"][0]["observedGeneration"] = json!(2);
    let p: Pod = serde_json::from_value(j).unwrap();
    let patch = clear_disruption_target_patch(&p, NOW).unwrap();
    assert_eq!(
        patch["metadata"]["resourceVersion"], "42",
        "the write must lose to a concurrent change of the pod rather than overwrite it"
    );
    let c = &patch["status"]["conditions"][0];
    assert_eq!(c["status"], "False");
    assert_eq!(c["lastTransitionTime"], NOW);
    assert!(c["reason"].is_null() && c["message"].is_null(), "null deletes the field in a merge patch");
    assert_eq!(c["observedGeneration"], 3, "a generation-tracking condition follows the pod's generation");
}

#[test]
fn pod_cache_keeps_the_version_only_for_a_live_disruption_target() {
    let mut j = pod_json("Running", target("True", "X", "2026-12-03T09:00:00Z"), false);
    j["metadata"]["resourceVersion"] = json!("42");
    let p: Pod = serde_json::from_value(j).unwrap();
    assert_eq!(p.metadata.resource_version.as_deref(), Some("42"));
    let mut j = pod_json("Running", target("False", "X", "2026-12-03T09:00:00Z"), false);
    j["metadata"]["resourceVersion"] = json!("42");
    let p: Pod = serde_json::from_value(j).unwrap();
    assert!(
        p.metadata.resource_version.is_none(),
        "every other pod would pay for a version nobody reads"
    );
    assert!(clear_disruption_target_patch(&p, NOW).is_none());
}

#[test]
fn owner_api_versions_parse_like_group_versions() {
    assert_eq!(parse_group_version("v1"), Ok(("", "v1")));
    assert_eq!(parse_group_version("apps/v1"), Ok(("apps", "v1")));
    assert!(parse_group_version("a/b/c").is_err());
}

#[test]
fn an_absent_selector_selects_nothing_while_an_empty_one_selects_everything() {
    let none = budget(json!({"minAvailable": 1}), json!({}));
    assert!(none.selector.is_none());
    let all = budget(json!({"minAvailable": 1, "selector": {}}), json!({}));
    assert!(all.selector.unwrap().is_empty());
}

fn kube_pod(phase: &str, cond: Value, deleting: bool) -> Pod {
    let mut p = pod_json(phase, cond, deleting);
    p["metadata"]["namespace"] = json!("ns");
    serde_json::from_value(p).unwrap()
}

#[test]
fn a_condition_that_turns_stale_via_update_is_rechecked_after_the_window_not_before() {
    let p = kube_pod("Running", target("True", "EvictionByEvictionAPI", "2026-12-03T09:59:00Z"), false);
    assert_eq!(
        stale_recheck_delay(&p, false),
        Some(Duration::from_secs(STALE_DISRUPTION_SECS as u64)),
        "an update that sets the condition may be an eviction about to delete the pod; resetting at \
         once would race that delete"
    );
    assert_eq!(
        stale_recheck_delay(&p, true),
        Some(Duration::ZERO),
        "a pod first seen with the condition (controller restart) has unknown age and must be examined at once"
    );
}

#[test]
fn no_stale_recheck_is_scheduled_without_a_live_disruption_target() {
    let at = "2026-12-03T09:59:00Z";
    let none = |p| stale_recheck_delay(&p, false);
    assert_eq!(none(kube_pod("Running", target("False", "X", at), false)), None);
    assert_eq!(none(kube_pod("Running", target("True", "X", at), true)), None);
    assert_eq!(none(kube_pod("Failed", target("True", "X", at), false)), None);
}
