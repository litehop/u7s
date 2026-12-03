use super::*;
use crate::api::{classify_create, CreateOutcome};
use crate::controllers::pod_gc::rfc3339;
use serde_json::json;

const NOW: i64 = 1_800_000_000;

fn merge(base: &mut Value, over: Value) {
    for (k, v) in over.as_object().unwrap() {
        match (base.get_mut(k), v) {
            (Some(b), Value::Object(_)) if b.is_object() => merge(b, v.clone()),
            _ => base[k] = v.clone(),
        }
    }
}

fn template() -> Value {
    json!({"metadata": {"labels": {"app": "web"}},
        "spec": {"containers": [{"name": "c", "image": "v1"}]}})
}

fn dep(over: Value) -> Deployment {
    let mut base = json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "d-uid", "generation": 2},
        "spec": {"replicas": 10, "selector": {"matchLabels": {"app": "web"}},
            "strategy": {"type": "RollingUpdate",
                "rollingUpdate": {"maxSurge": "25%", "maxUnavailable": "25%"}},
            "revisionHistoryLimit": 10, "progressDeadlineSeconds": 600,
            "template": template()},
    });
    merge(&mut base, over);
    serde_json::from_value(base).unwrap()
}

/// A ReplicaSet of `web` created at `NOW + age`, all `replicas` pods available unless said.
fn rs(name: &str, replicas: i32, available: i32, age: i64, revision: i64) -> Rs {
    rs_with(name, replicas, available, age, revision, json!({}))
}

fn rs_with(name: &str, replicas: i32, available: i32, age: i64, revision: i64, over: Value) -> Rs {
    let mut base = json!({
        "metadata": {"name": name, "namespace": "ns", "uid": format!("{name}-uid"),
            "resourceVersion": "1", "generation": 1,
            "creationTimestamp": rfc3339(NOW + age),
            "annotations": {REVISION: revision.to_string()},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment", "name": "web",
                "uid": "d-uid", "controller": true}]},
        "spec": {"replicas": replicas, "selector": {"matchLabels": {"app": "web"}},
            "template": {"metadata": {"labels": {"app": "web", HASH_LABEL: name}},
                "spec": {"containers": [{"name": "c", "image": "v1"}]}}},
        "status": {"replicas": replicas, "readyReplicas": available,
            "availableReplicas": available, "observedGeneration": 1},
    });
    merge(&mut base, over);
    Arc::new(serde_json::from_value(base).unwrap())
}

fn targets(steps: &[Step]) -> Vec<(String, i32)> {
    steps.iter().map(|s| (s.rs.0.name.clone(), s.to)).collect()
}

// ---- naming -------------------------------------------------------------------------------

#[test]
fn template_hash_is_stable_so_a_kcm_restart_finds_its_replica_set_again() {
    let t = template();
    let h = pod_template_hash(&t, None);
    assert_eq!(h, pod_template_hash(&t, None));
    let reordered: Value =
        serde_json::from_str(r#"{"spec":{"containers":[{"image":"v1","name":"c"}]},"metadata":{"labels":{"app":"web"}}}"#)
            .unwrap();
    assert_eq!(
        h,
        pod_template_hash(&reordered, None),
        "key order on the wire must not change the name of the ReplicaSet"
    );
    assert_eq!(
        h, "548df6b887",
        "pinned: a change here renames every ReplicaSet of every Deployment on upgrade"
    );
}

#[test]
fn collision_count_picks_a_different_name_so_a_hash_collision_resolves() {
    let t = template();
    assert_ne!(
        pod_template_hash(&t, None),
        pod_template_hash(&t, Some(1)),
        "bumping collisionCount must move the new ReplicaSet to a free name"
    );
    assert_ne!(
        pod_template_hash(&t, Some(1)),
        pod_template_hash(&t, Some(2))
    );
}

#[test]
fn a_changed_image_is_a_different_template_and_so_a_new_replica_set() {
    let mut t = template();
    let h1 = pod_template_hash(&t, None);
    t["spec"]["containers"][0]["image"] = json!("v2");
    assert_ne!(h1, pod_template_hash(&t, None));
}

#[test]
fn replica_set_names_stay_valid_for_long_deployment_names() {
    assert_eq!(replica_set_name("web", "abc"), "web-abc");
    let long = "x".repeat(300);
    let n = replica_set_name(&long, "abc");
    assert_eq!(n.len(), 253);
    assert!(n.ends_with("-abc"));
}

#[test]
fn templates_match_apart_from_the_pod_template_hash_label() {
    let d = dep(json!({}));
    let with_hash = rs("web-abc", 1, 1, 0, 1);
    assert!(equal_ignore_hash(
        &d.template,
        with_hash.0.template.as_deref().unwrap()
    ));
    let other = rs_with(
        "web-xyz",
        1,
        1,
        0,
        1,
        json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": "v2"}]}}}}),
    );
    assert!(
        !equal_ignore_hash(&d.template, other.0.template.as_deref().unwrap()),
        "an image change must not be mistaken for the current revision"
    );
}

#[test]
fn the_oldest_replica_set_with_the_template_is_the_new_one() {
    let d = dep(json!({}));
    let old = rs_with(
        "old",
        3,
        3,
        -100,
        1,
        json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": "v0"}]}}}}),
    );
    let a = rs("a", 0, 0, -50, 2);
    let b = rs("b", 0, 0, -10, 3);
    let rss = vec![old.clone(), a.clone(), b];
    let new = find_new(&d, &rss).unwrap();
    assert_eq!(
        new.0.name, "a",
        "duplicates after an upgrade resolve to the oldest"
    );
    let olds = find_old(&rss, Some(&new));
    assert_eq!(
        olds.iter().map(|r| r.0.name.as_str()).collect::<Vec<_>>(),
        ["old", "b"]
    );
}

// ---- fenceposts ---------------------------------------------------------------------------

#[test]
fn surge_rounds_up_and_unavailable_rounds_down() {
    let d = dep(json!({"spec": {"replicas": 10}}));
    assert_eq!((max_surge(&d), max_unavailable(&d)), (3, 2));
}

#[test]
fn zero_surge_and_zero_unavailable_still_lets_one_pod_be_replaced() {
    let d = dep(json!({"spec": {"replicas": 2, "strategy": {"rollingUpdate":
        {"maxSurge": 0, "maxUnavailable": "25%"}}}}));
    assert_eq!(
        (max_surge(&d), max_unavailable(&d)),
        (0, 1),
        "without this a rollout of 2 replicas would never start"
    );
}

#[test]
fn recreate_has_no_surge_or_unavailability_budget() {
    let d = dep(json!({"spec": {"strategy": {"type": "Recreate"}}}));
    assert_eq!((max_surge(&d), max_unavailable(&d)), (0, 0));
}

// ---- rolling update steps -----------------------------------------------------------------

#[test]
fn a_rollout_starts_the_new_replica_set_at_the_surge_limit() {
    let d = dep(json!({}));
    assert_eq!(
        new_rs_new_replicas(&d, 10, 0).unwrap(),
        3,
        "10 desired + 3 surge allows 3 new pods beside the 10 old ones"
    );
    assert_eq!(
        new_rs_new_replicas(&d, 13, 3).unwrap(),
        3,
        "at the surge limit the new set must wait for old pods to go"
    );
    assert_eq!(
        new_rs_new_replicas(&d, 9, 7).unwrap(),
        10,
        "never beyond the desired size"
    );
}

#[test]
fn the_old_replica_set_shrinks_only_as_far_as_max_unavailable_allows() {
    let d = dep(json!({}));
    let old = rs("old", 10, 10, -10, 1);
    let new = rs("new", 3, 3, 0, 2);
    let all = vec![old.clone(), new.clone()];
    let steps = plan_old_rs(&d, &all, &new, &[old]).unwrap();
    assert_eq!(
        targets(&steps),
        [("old".to_string(), 5)],
        "13 pods all available, 8 must stay: exactly 5 may go"
    );
}

#[test]
fn old_pods_are_not_removed_while_the_new_ones_are_not_yet_available() {
    let d = dep(json!({}));
    let old = rs("old", 10, 10, -10, 1);
    let new = rs("new", 3, 0, 0, 2);
    let all = vec![old.clone(), new.clone()];
    let steps = plan_old_rs(&d, &all, &new, &[old]).unwrap();
    assert_eq!(
        targets(&steps),
        [("old".to_string(), 8)],
        "13 pods - 8 min available - 3 unavailable new = only 2 may go"
    );
}

#[test]
fn a_crashlooping_new_set_blocks_further_scale_down_of_healthy_old_pods() {
    let d = dep(json!({}));
    let old = rs("old", 8, 8, -10, 1);
    let new = rs("new", 5, 0, 0, 2);
    let all = vec![old.clone(), new.clone()];
    let steps = plan_old_rs(&d, &all, &new, &[old]).unwrap();
    assert!(
        steps.is_empty(),
        "13 pods - 8 min - 5 unavailable = 0: removing more would drop below minAvailable"
    );
}

#[test]
fn unhealthy_old_pods_go_first_so_they_never_block_the_rollout() {
    let d = dep(json!({}));
    let old = rs("old", 10, 7, -10, 1);
    let new = rs("new", 3, 3, 0, 2);
    let all = vec![old.clone(), new.clone()];
    let steps = plan_old_rs(&d, &all, &new, &[old]).unwrap();
    // maxScaledDown = 13 - 8 - 0 = 5; 3 unhealthy removed first, then available 7+3-8 = 2 more.
    assert_eq!(targets(&steps), [("old".to_string(), 5)]);
}

#[test]
fn the_new_replica_set_scales_up_by_the_surge_headroom() {
    let d = dep(json!({}));
    let old = rs("old", 10, 10, -10, 1);
    let new = rs("new", 3, 3, 0, 2);
    let all = vec![old, new.clone()];
    assert_eq!(plan_new_rs(&d, &all, &new).unwrap(), None);
    let old = rs("old", 7, 7, -10, 1);
    let all = vec![old, new.clone()];
    assert_eq!(
        plan_new_rs(&d, &all, &new).unwrap(),
        Some(6),
        "13 allowed - 10 running = 3 more"
    );
}

#[test]
fn an_oversized_new_replica_set_is_scaled_back_to_the_desired_size() {
    let d = dep(json!({"spec": {"replicas": 4}}));
    let new = rs("new", 6, 6, 0, 2);
    assert_eq!(
        plan_new_rs(&d, std::slice::from_ref(&new), &new).unwrap(),
        Some(4)
    );
}

#[test]
fn recreate_scales_every_old_replica_set_to_zero_before_anything_else() {
    let a = rs("a", 3, 3, -10, 1);
    let b = rs("b", 0, 0, -5, 2);
    assert_eq!(
        targets(&plan_old_rs_recreate(&[a, b])),
        [("a".to_string(), 0)]
    );
}

#[test]
fn a_recreate_rollout_waits_for_old_pods_that_still_run() {
    let new = rs("new", 0, 0, 0, 2);
    let old_gone = rs("old", 0, 0, -10, 1);
    let pod = |phase: &str| -> Arc<Pod> {
        Arc::new(
            serde_json::from_value(json!({"metadata": {"name": "p", "namespace": "ns"},
                "status": {"phase": phase}}))
            .unwrap(),
        )
    };
    let running = vec![(old_gone.clone(), pod("Running"))];
    assert!(
        old_pods_running(Some(&new), std::slice::from_ref(&old_gone), &running),
        "starting new pods beside old ones would break Recreate's no-overlap promise"
    );
    let finished = vec![(old_gone.clone(), pod("Succeeded"))];
    assert!(!old_pods_running(
        Some(&new),
        std::slice::from_ref(&old_gone),
        &finished
    ));
    let own = vec![(new.clone(), pod("Running"))];
    assert!(
        !old_pods_running(Some(&new), std::slice::from_ref(&old_gone), &own),
        "the new set's own pods are not a reason to wait"
    );
    let still = rs_with("old3", 0, 0, -10, 1, json!({"status": {"replicas": 2}}));
    assert!(
        old_pods_running(Some(&new), &[still], &[]),
        "an old ReplicaSet that reports pods has some still running"
    );
}

// ---- scaling and proportions --------------------------------------------------------------

#[test]
fn a_single_active_replica_set_takes_the_whole_new_size() {
    let d = dep(json!({"spec": {"replicas": 15}}));
    let old = rs("old", 10, 10, -10, 1);
    let new = rs("new", 0, 0, 0, 2);
    let steps = plan_scale(&d, Some(&new), &[old]);
    assert_eq!(targets(&steps), [("old".to_string(), 15)]);
}

#[test]
fn scaling_mid_rollout_splits_the_change_in_proportion_to_each_set() {
    let d = dep(json!({"spec": {"replicas": 20}}));
    let ann = |max: &str| json!({"metadata": {"annotations": {MAX_REPLICAS: max, DESIRED_REPLICAS: "10"}}});
    let old = rs_with("old", 8, 8, -10, 1, ann("13"));
    let new = rs_with("new", 5, 5, 0, 2, ann("13"));
    let steps = plan_scale(&d, Some(&new), &[old]);
    // allowed 20+5 = 25, running 13: add 12; old 8*25/13 = 15.4 -> +7, new 5*25/13 = 9.6 -> +5.
    assert_eq!(
        targets(&steps),
        [("old".to_string(), 15), ("new".to_string(), 10)],
        "a rollout in progress must keep its old:new ratio when the Deployment is scaled"
    );
    assert!(steps.iter().all(|s| s.force));
}

#[test]
fn scaling_down_removes_the_rounding_leftover_from_the_largest_set() {
    let d = dep(json!({"spec": {"replicas": 3}}));
    let ann = json!({"metadata": {"annotations": {MAX_REPLICAS: "13", DESIRED_REPLICAS: "10"}}});
    let old = rs_with("old", 7, 7, -10, 1, ann.clone());
    let new = rs_with("new", 6, 6, 0, 2, ann);
    let steps = plan_scale(&d, Some(&new), &[old]);
    let total: i32 = steps.iter().map(|s| s.to).sum();
    assert_eq!(
        total,
        3 + max_surge(&d),
        "the sets must add up to desired + surge"
    );
}

#[test]
fn a_saturated_new_replica_set_drains_every_old_one_on_scale() {
    let d = dep(json!({"spec": {"replicas": 5}}));
    let new = rs_with(
        "new",
        5,
        5,
        0,
        3,
        json!({"metadata": {"annotations": {DESIRED_REPLICAS: "5"}}}),
    );
    let a = rs("a", 2, 2, -20, 1);
    let b = rs("b", 1, 1, -10, 2);
    let steps = plan_scale(&d, Some(&new), &[a, b]);
    assert_eq!(
        targets(&steps),
        [("a".to_string(), 0), ("b".to_string(), 0)]
    );
}

#[test]
fn with_no_active_set_the_newest_is_scaled() {
    let d = dep(json!({"spec": {"replicas": 4}}));
    let a = rs("a", 0, 0, -20, 1);
    let b = rs("b", 0, 0, -10, 2);
    assert_eq!(
        find_active_or_latest(None, &[a.clone(), b.clone()])
            .unwrap()
            .0
            .name,
        "b"
    );
    assert_eq!(
        targets(&plan_scale(&d, None, &[a, b])),
        [("b".to_string(), 4)]
    );
}

// ---- history ------------------------------------------------------------------------------

#[test]
fn history_beyond_the_limit_is_deleted_oldest_revision_first() {
    let d = dep(json!({"spec": {"revisionHistoryLimit": 2}}));
    let old: Vec<Rs> = (1..=4)
        .map(|i| rs(&format!("rs{i}"), 0, 0, -100 + i, i))
        .collect();
    let victims = cleanup_victims(&d, &old);
    assert_eq!(
        victims
            .iter()
            .map(|r| r.0.name.as_str())
            .collect::<Vec<_>>(),
        ["rs1", "rs2"],
        "keeping the newest two revisions keeps rollback targets and frees the rest"
    );
}

#[test]
fn history_cleanup_never_deletes_a_set_that_still_has_pods() {
    let d = dep(json!({"spec": {"revisionHistoryLimit": 0}}));
    let busy = rs_with("busy", 2, 0, -10, 1, json!({"status": {"replicas": 0}}));
    let draining = rs_with("draining", 0, 0, -9, 2, json!({"status": {"replicas": 1}}));
    let unobserved = rs_with(
        "unobserved",
        0,
        0,
        -8,
        3,
        json!({"metadata": {"generation": 4}}),
    );
    let idle = rs("idle", 0, 0, -7, 4);
    let victims = cleanup_victims(&d, &[busy, draining, unobserved, idle]);
    assert_eq!(
        victims
            .iter()
            .map(|r| r.0.name.as_str())
            .collect::<Vec<_>>(),
        ["idle"],
        "deleting a set with live or unobserved pods would orphan them"
    );
}

#[test]
fn an_unlimited_history_deletes_nothing() {
    let d = dep(json!({"spec": {"revisionHistoryLimit": i32::MAX}}));
    let old: Vec<Rs> = (1..=20).map(|i| rs(&format!("r{i}"), 0, 0, i, i)).collect();
    assert!(cleanup_victims(&d, &old).is_empty());
}

#[test]
fn a_set_already_being_deleted_does_not_count_toward_the_history() {
    let d = dep(json!({"spec": {"revisionHistoryLimit": 1}}));
    let dying = rs_with(
        "dying",
        0,
        0,
        -20,
        1,
        json!({"metadata": {"deletionTimestamp": rfc3339(NOW)}}),
    );
    let kept = rs("kept", 0, 0, -10, 2);
    assert!(cleanup_victims(&d, &[dying, kept]).is_empty());
}

// ---- revisions and annotations ------------------------------------------------------------

#[test]
fn the_new_revision_is_one_above_the_highest_old_one() {
    let a = rs("a", 0, 0, 0, 3);
    let b = rs("b", 0, 0, 0, 7);
    assert_eq!(max_revision(&[a.clone(), b.clone()]) + 1, 8);
    assert_eq!(
        last_revision(&[a, b]),
        3,
        "rollback with no target goes to the previous one"
    );
}

#[test]
fn a_replica_set_reused_by_rollback_gets_a_higher_revision_and_remembers_the_old_one() {
    let d = dep(json!({}));
    let mut ann = BTreeMap::from([(REVISION.to_string(), "1".to_string())]);
    assert!(set_new_rs_annotations(&d, &mut ann, 3, true));
    assert_eq!(ann[REVISION], "3");
    assert_eq!(
        ann[REVISION_HISTORY], "1",
        "kubectl rollout history lists the earlier revision"
    );
    assert!(set_new_rs_annotations(&d, &mut ann, 5, true));
    assert_eq!(ann[REVISION_HISTORY], "1,3");
    assert!(
        !set_new_rs_annotations(&d, &mut ann, 4, true),
        "a revision is never lowered"
    );
    assert_eq!(ann[REVISION], "5");
}

#[test]
fn deployment_annotations_reach_the_replica_set_except_the_controllers_own() {
    let d = dep(json!({"metadata": {"annotations": {
        "kubernetes.io/change-cause": "bump", REVISION: "9", DESIRED_REPLICAS: "99",
        ROLLBACK_TO: "2", "kubectl.kubernetes.io/last-applied-configuration": "{}"}}}));
    let mut ann = BTreeMap::new();
    set_new_rs_annotations(&d, &mut ann, 1, false);
    assert_eq!(ann["kubernetes.io/change-cause"], "bump");
    assert_eq!(
        ann[REVISION], "1",
        "the ReplicaSet's own revision, not the Deployment's"
    );
    assert_eq!(ann[DESIRED_REPLICAS], "10");
    assert_eq!(ann[MAX_REPLICAS], "13");
    assert!(!ann.contains_key(ROLLBACK_TO));
    assert!(!ann.contains_key("kubectl.kubernetes.io/last-applied-configuration"));
}

#[test]
fn a_rollback_restores_the_target_sets_annotations_and_clears_the_request() {
    let d = BTreeMap::from([
        ("kubernetes.io/change-cause".to_string(), "edit".to_string()),
        (REVISION.to_string(), "2".to_string()),
        (ROLLBACK_TO.to_string(), "1".to_string()),
    ]);
    let target = BTreeMap::from([
        (
            "kubernetes.io/change-cause".to_string(),
            "create".to_string(),
        ),
        (REVISION.to_string(), "1".to_string()),
    ]);
    let after = annotations_after_rollback(&d, &target);
    assert_eq!(after["kubernetes.io/change-cause"], "create");
    assert_eq!(
        after[REVISION], "2",
        "the Deployment keeps its own revision"
    );
    assert!(
        !after.contains_key(ROLLBACK_TO),
        "otherwise the rollback would repeat forever"
    );
}

#[test]
fn rollback_request_is_read_from_the_deprecated_annotation() {
    assert_eq!(
        rollback_to(&dep(
            json!({"metadata": {"annotations": {ROLLBACK_TO: "4"}}})
        )),
        Some(4)
    );
    assert_eq!(
        rollback_to(&dep(
            json!({"metadata": {"annotations": {ROLLBACK_TO: "x"}}})
        )),
        None
    );
    assert_eq!(rollback_to(&dep(json!({}))), None);
}

#[test]
fn rollback_copies_the_old_template_without_the_hash_label() {
    let target = rs("old", 0, 0, 0, 1);
    let t = template_from_rs(&target.0).unwrap();
    assert!(t["metadata"]["labels"].get(HASH_LABEL).is_none());
    assert_eq!(t["metadata"]["labels"]["app"], "web");
}

// ---- new replica set body -----------------------------------------------------------------

#[test]
fn the_new_replica_set_selects_only_its_own_pods_by_hash() {
    let d = dep(json!({"metadata": {"annotations": {}}}));
    let body = new_replica_set(&d, "abc", 3, &BTreeMap::new()).unwrap();
    assert_eq!(body["metadata"]["name"], "web-abc");
    assert_eq!(body["spec"]["selector"]["matchLabels"][HASH_LABEL], "abc");
    assert_eq!(body["spec"]["selector"]["matchLabels"]["app"], "web");
    assert_eq!(
        body["spec"]["template"]["metadata"]["labels"][HASH_LABEL],
        "abc"
    );
    assert_eq!(body["metadata"]["labels"][HASH_LABEL], "abc");
    assert_eq!(body["spec"]["replicas"], 3);
    let owner = &body["metadata"]["ownerReferences"][0];
    assert_eq!(
        (owner["controller"].as_bool(), owner["uid"].as_str()),
        (Some(true), Some("d-uid"))
    );
}

// ---- status and conditions ----------------------------------------------------------------

#[test]
fn status_counts_every_set_and_marks_unavailable_pods() {
    let d = dep(json!({}));
    let old = rs("old", 8, 8, -10, 1);
    let new = rs("new", 5, 2, 0, 2);
    let s = calculate_status(&d, &[old], Some(&new), NOW);
    assert_eq!(
        (
            s.replicas,
            s.updated_replicas,
            s.ready_replicas,
            s.available_replicas,
            s.unavailable_replicas
        ),
        (13, 5, 10, 10, 3)
    );
    assert_eq!(s.observed_generation, 2);
    assert_eq!(get_condition(&s, AVAILABLE).unwrap().status, "True");
}

#[test]
fn availability_is_false_below_the_minimum() {
    let d = dep(json!({}));
    let old = rs("old", 10, 7, -10, 1);
    let s = calculate_status(&d, &[old], None, NOW);
    let c = get_condition(&s, AVAILABLE).unwrap();
    assert_eq!(
        (c.status.as_str(), c.reason.as_deref()),
        ("False", Some(MINIMUM_REPLICAS_UNAVAILABLE)),
        "7 available < 10 - 2 allowed unavailable"
    );
}

#[test]
fn terminating_pods_are_reported_only_when_every_synced_set_reports_them() {
    let d = dep(json!({}));
    let a = rs_with(
        "a",
        1,
        1,
        0,
        1,
        json!({"status": {"terminatingReplicas": 2}}),
    );
    let b = rs_with(
        "b",
        1,
        1,
        0,
        2,
        json!({"status": {"terminatingReplicas": 1}}),
    );
    assert_eq!(
        calculate_status(&d, std::slice::from_ref(&a), Some(&b), NOW).terminating_replicas,
        Some(3)
    );
    let silent = rs("silent", 1, 1, 0, 3);
    assert_eq!(
        calculate_status(&d, &[a], Some(&silent), NOW).terminating_replicas,
        None,
        "a partial sum would under-report pods still shutting down"
    );
}

#[test]
fn a_deployment_is_complete_only_when_all_replicas_are_updated_and_available() {
    let d = dep(json!({"spec": {"replicas": 3}}));
    let mut s = Status {
        observed_generation: 2,
        replicas: 3,
        updated_replicas: 3,
        available_replicas: 3,
        ..Default::default()
    };
    assert!(is_complete(&d, &s));
    s.replicas = 4;
    assert!(!is_complete(&d, &s), "an old pod is still around");
    s.replicas = 3;
    s.observed_generation = 1;
    assert!(
        !is_complete(&d, &s),
        "the controller has not seen the latest spec"
    );
}

fn with_progressing(d: &mut Deployment, reason: &str, status: &str, at: i64) {
    d.status.conditions.push(Condition {
        type_: PROGRESSING.into(),
        status: status.into(),
        last_update_time: Some(rfc3339(at)),
        last_transition_time: Some(rfc3339(at)),
        reason: Some(reason.into()),
        message: Some("m".into()),
    });
}

#[test]
fn progress_bumps_the_progressing_condition_so_a_slow_but_moving_rollout_never_times_out() {
    let mut d = dep(json!({"spec": {"replicas": 3, "progressDeadlineSeconds": 60}}));
    with_progressing(&mut d, NEW_REPLICA_SET, "True", NOW - 1000);
    d.status.updated_replicas = 1;
    d.status.replicas = 3;
    let old = rs("old", 2, 2, -10, 1);
    let new = rs("new", 2, 2, 0, 2);
    let s = rollout_status(&d, &[old], Some(&new), NOW);
    let c = get_condition(&s, PROGRESSING).unwrap();
    assert_eq!(c.reason.as_deref(), Some(REPLICA_SET_UPDATED));
    assert_eq!(c.status, "True");
    assert_eq!(c.last_update_time.as_deref(), Some(rfc3339(NOW).as_str()));
    assert_eq!(
        c.last_transition_time.as_deref(),
        Some(rfc3339(NOW - 1000).as_str()),
        "the transition time only moves when the status changes"
    );
}

#[test]
fn no_progress_past_the_deadline_reports_progress_deadline_exceeded() {
    let mut d = dep(json!({"spec": {"replicas": 3, "progressDeadlineSeconds": 60}}));
    with_progressing(&mut d, REPLICA_SET_UPDATED, "True", NOW - 61);
    d.status.replicas = 3;
    d.status.updated_replicas = 1;
    d.status.available_replicas = 2;
    d.status.ready_replicas = 2;
    let old = rs("old", 2, 2, -10, 1);
    let new = rs("new", 1, 0, 0, 2);
    let s = rollout_status(&d, &[old], Some(&new), NOW);
    let c = get_condition(&s, PROGRESSING).unwrap();
    assert_eq!(
        (c.status.as_str(), c.reason.as_deref()),
        ("False", Some(TIMED_OUT)),
        "a stuck rollout must surface so `kubectl rollout status` fails"
    );
}

#[test]
fn within_the_deadline_a_stuck_rollout_is_not_yet_failed_and_is_requeued_for_the_check() {
    let mut d = dep(json!({"spec": {"replicas": 3, "progressDeadlineSeconds": 60}}));
    with_progressing(&mut d, REPLICA_SET_UPDATED, "True", NOW - 20);
    d.status.replicas = 3;
    d.status.updated_replicas = 1;
    d.status.available_replicas = 2;
    d.status.ready_replicas = 2;
    let old = rs("old", 2, 2, -10, 1);
    let new = rs("new", 1, 0, 0, 2);
    let s = rollout_status(&d, &[old], Some(&new), NOW);
    assert_eq!(
        get_condition(&s, PROGRESSING).unwrap().reason.as_deref(),
        Some(REPLICA_SET_UPDATED)
    );
    assert_eq!(
        requeue_stuck(&d, &s, NOW),
        Some(Duration::from_secs(41)),
        "without a timed requeue a stuck rollout would never be noticed: 40s left plus a second"
    );
}

#[test]
fn a_finished_rollout_reports_new_replica_set_available_once() {
    let mut d = dep(json!({"spec": {"replicas": 2}}));
    with_progressing(&mut d, REPLICA_SET_UPDATED, "True", NOW - 5);
    let new = rs("new", 2, 2, 0, 2);
    let s = rollout_status(&d, &[], Some(&new), NOW);
    let c = get_condition(&s, PROGRESSING).unwrap();
    assert_eq!(c.reason.as_deref(), Some(NEW_RS_AVAILABLE));
    assert!(
        requeue_stuck(&d, &s, NOW).is_none(),
        "nothing to watch once complete"
    );

    d.status = s.clone();
    let again = rollout_status(&d, &[], Some(&new), NOW + 3600);
    assert_eq!(
        get_condition(&again, PROGRESSING)
            .unwrap()
            .reason
            .as_deref(),
        Some(NEW_RS_AVAILABLE),
        "an old completed rollout must never later be reported as timed out"
    );
}

#[test]
fn without_a_deadline_there_is_no_progressing_condition() {
    let mut d = dep(json!({"spec": {"progressDeadlineSeconds": i32::MAX}}));
    with_progressing(&mut d, NEW_REPLICA_SET, "True", NOW);
    let new = rs("new", 10, 10, 0, 1);
    let s = rollout_status(&d, &[], Some(&new), NOW);
    assert!(get_condition(&s, PROGRESSING).is_none());
}

#[test]
fn a_failing_replica_set_surfaces_as_replica_failure_on_the_deployment() {
    let d = dep(json!({}));
    let new = rs_with(
        "new",
        3,
        0,
        0,
        1,
        json!({"status": {"conditions": [{"type": "ReplicaFailure", "status": "True",
            "reason": "FailedCreate", "message": "exceeded quota",
            "lastTransitionTime": rfc3339(NOW)}]}}),
    );
    let s = rollout_status(&d, &[], Some(&new), NOW);
    let c = get_condition(&s, REPLICA_FAILURE).unwrap();
    assert_eq!(c.message.as_deref(), Some("exceeded quota"));
    let healthy = rs("new", 3, 3, 0, 1);
    let mut d2 = d.clone();
    d2.status = s;
    let cleared = rollout_status(&d2, &[], Some(&healthy), NOW);
    assert!(
        get_condition(&cleared, REPLICA_FAILURE).is_none(),
        "the failure clears when it stops"
    );
}

#[test]
fn pausing_records_a_condition_so_resuming_does_not_time_out_the_paused_time() {
    let mut d = dep(json!({"spec": {"paused": true}}));
    with_progressing(&mut d, REPLICA_SET_UPDATED, "True", NOW - 5000);
    let c = paused_condition(&d, NOW).unwrap();
    assert_eq!(
        (c.status.as_str(), c.reason.as_deref()),
        ("Unknown", Some(PAUSED))
    );
    set_condition(&mut d.status, c);
    assert!(paused_condition(&d, NOW).is_none(), "recorded once");

    d.paused = false;
    let r = paused_condition(&d, NOW).unwrap();
    assert_eq!(r.reason.as_deref(), Some(RESUMED));
    assert_eq!(
        r.last_update_time.as_deref(),
        Some(rfc3339(NOW).as_str()),
        "the deadline restarts at resume"
    );
}

#[test]
fn a_timed_out_deployment_keeps_its_failure_when_paused() {
    let mut d = dep(json!({"spec": {"paused": true}}));
    with_progressing(&mut d, TIMED_OUT, "False", NOW - 5000);
    assert!(paused_condition(&d, NOW).is_none());
}

#[test]
fn setting_a_condition_with_the_same_status_keeps_its_transition_time() {
    let mut s = Status::default();
    set_condition(&mut s, new_condition(AVAILABLE, "True", "A", "m", 100));
    set_condition(&mut s, new_condition(AVAILABLE, "True", "B", "m", 200));
    let c = get_condition(&s, AVAILABLE).unwrap();
    assert_eq!(
        c.last_transition_time.as_deref(),
        Some(rfc3339(100).as_str())
    );
    assert_eq!(c.reason.as_deref(), Some("B"));
    set_condition(&mut s, new_condition(AVAILABLE, "False", "B", "m", 300));
    assert_eq!(
        get_condition(&s, AVAILABLE)
            .unwrap()
            .last_transition_time
            .as_deref(),
        Some(rfc3339(300).as_str())
    );
}

// ---- write outcomes -----------------------------------------------------------------------

#[test]
fn a_taken_replica_set_name_is_told_apart_from_a_rejected_create() {
    let exists = r#"{"kind":"Status","reason":"AlreadyExists","code":409}"#;
    assert_eq!(classify_create(409, exists), CreateOutcome::AlreadyExists);
    assert_eq!(classify_create(201, "{}"), CreateOutcome::Created);
    assert_eq!(
        classify_create(409, r#"{"reason":"Conflict"}"#),
        CreateOutcome::Failed,
        "only AlreadyExists may trigger collision handling"
    );
    assert_eq!(
        classify_create(403, r#"{"reason":"Forbidden"}"#),
        CreateOutcome::Failed
    );
    let ns = r#"{"details":{"causes":[{"reason":"NamespaceTerminating"}]}}"#;
    assert_eq!(
        classify_create(403, ns),
        CreateOutcome::NamespaceTerminating
    );
}

#[test]
fn a_client_sent_empty_resources_does_not_make_a_rollback_target_look_different() {
    let stored = r#"{"metadata":{"labels":{"app":"web","pod-template-hash":"x"}},"spec":{"containers":[{"name":"c","image":"v1"}]}}"#;
    let from_kubectl = r#"{"metadata":{"creationTimestamp":null,"labels":{"app":"web"}},"spec":{"containers":[{"name":"c","image":"v1","resources":{}}]}}"#;
    assert!(
        equal_ignore_hash(stored, from_kubectl),
        "otherwise every `kubectl rollout undo` creates a duplicate ReplicaSet instead of reusing the old one"
    );
    let mut plain: Value = serde_json::from_str(stored).unwrap();
    plain["metadata"]["labels"]
        .as_object_mut()
        .unwrap()
        .remove(HASH_LABEL);
    let sent: Value = serde_json::from_str(from_kubectl).unwrap();
    assert_eq!(
        pod_template_hash(&plain, None),
        pod_template_hash(&sent, None),
        "the same logical template must keep the same ReplicaSet name"
    );
}

#[test]
fn an_empty_emptydir_is_not_the_same_as_no_volume_source() {
    let with = r#"{"spec":{"volumes":[{"name":"v","emptyDir":{}}]}}"#;
    let without = r#"{"spec":{"volumes":[{"name":"v"}]}}"#;
    assert!(!equal_ignore_hash(with, without));
}

fn differs_from_minimal(extra_spec: Value) -> bool {
    let minimal = r#"{"metadata":{"labels":{"app":"web"}},"spec":{"containers":[{"name":"c","image":"v1"}]}}"#;
    let mut t: Value = serde_json::from_str(minimal).unwrap();
    for (k, v) in extra_spec.as_object().unwrap() {
        t["spec"][k] = v.clone();
    }
    let differs = !equal_ignore_hash(minimal, &t.to_string());
    let min: Value = serde_json::from_str(minimal).unwrap();
    assert_eq!(
        differs,
        pod_template_hash(&min, None) != pod_template_hash(&t, None),
        "equality and the ReplicaSet name must agree"
    );
    differs
}

#[test]
fn empty_lists_and_maps_equal_absent_so_a_kubectl_round_trip_does_not_roll_out() {
    assert!(
        !differs_from_minimal(json!({"nodeSelector": {}, "tolerations": [], "volumes": []})),
        "Go treats nil and empty slices/maps as equal"
    );
}

#[test]
fn plain_zero_scalars_equal_absent_so_kubectl_rollout_undo_reuses_the_old_replica_set() {
    assert!(
        !differs_from_minimal(json!({"hostNetwork": false, "nodeName": "", "env": []})),
        "kubectl's typed round trip drops non-pointer zero fields; seeing them as a change duplicates the ReplicaSet"
    );
    let with = json!({"containers": [{"name": "c", "image": "v1", "tty": false}]});
    assert!(!differs_from_minimal(with));
}

#[test]
fn a_zero_grace_period_is_a_real_change_from_the_default_so_it_rolls_out() {
    assert!(
        differs_from_minimal(json!({"terminationGracePeriodSeconds": 0})),
        "0 differs from absent (default 30); hiding it would swallow a user's edit"
    );
}

#[test]
fn automount_false_is_a_real_change_from_absent_so_it_rolls_out() {
    assert!(
        differs_from_minimal(json!({"automountServiceAccountToken": false})),
        "false differs from absent (default true); hiding it would swallow a user's edit"
    );
}

#[test]
fn a_new_replica_set_carries_the_deployment_template_verbatim_plus_the_hash_label() {
    let d = dep(json!({"spec": {"template": {"spec": {
        "terminationGracePeriodSeconds": 0, "hostNetwork": false,
        "securityContext": {}, "volumes": [{"name": "v", "emptyDir": {}}]}}}}));
    let rs = new_replica_set(&d, "abc", 1, &BTreeMap::new()).unwrap();
    let mut got = rs["spec"]["template"].clone();
    got["metadata"]["labels"]
        .as_object_mut()
        .unwrap()
        .remove(HASH_LABEL);
    let want: Value = serde_json::from_str(&d.template).unwrap();
    assert_eq!(
        got, want,
        "a template that is not a verbatim copy never matches the Deployment again and duplicates ReplicaSets"
    );
}

#[test]
fn unhealthy_old_pods_are_cleaned_up_only_within_the_new_sets_unavailability_budget() {
    let d = dep(json!({}));
    let old = rs("old", 10, 7, -10, 1);
    let new = rs("new", 5, 0, 0, 2);
    let all = vec![old.clone(), new.clone()];
    let steps = plan_old_rs(&d, &all, &new, &[old]).unwrap();
    assert_eq!(
        targets(&steps),
        [("old".to_string(), 8)],
        "15 pods - 8 min available - 5 new pods not yet available leaves room for 2 removals, \
         not all 3 unhealthy ones: more would let a crashlooping new set push availability down"
    );
}
