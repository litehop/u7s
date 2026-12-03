use super::*;
use crate::controllers::statefulset::types::Rolling;

const NOW: i64 = 1_000_000 * 1_000_000_000;

fn set(spec: Value) -> StatefulSet {
    let mut s = json!({
        "replicas": 3,
        "serviceName": "svc",
        "selector": {"matchLabels": {"app": "x"}},
        "template": {"metadata": {"labels": {"app": "x"}},
            "spec": {"containers": [{"name": "c", "image": "i"}]}},
    });
    for (k, v) in spec.as_object().unwrap() {
        s[k] = v.clone();
    }
    serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "set-uid", "generation": 4},
        "spec": s,
    }))
    .unwrap()
}

fn pod(name: &str, phase: &str, ready: bool, revision: &str) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"name": name, "namespace": "ns", "uid": format!("{name}-uid"),
            "labels": {"app": "x", REVISION_LABEL: revision, POD_NAME_LABEL: name}},
        "status": {"phase": phase, "conditions": [{
            "type": "Ready", "status": if ready { "True" } else { "False" },
            "lastTransitionTime": "2001-01-01T00:00:00Z"}]},
    }))
    .unwrap()
}

fn v(ordinal: i32, revision: &str, ready: bool) -> PodView {
    PodView {
        ordinal,
        revision: revision.into(),
        created: true,
        running_ready: ready,
        available: ready,
        ..PodView::default()
    }
}

fn terminating(mut p: PodView) -> PodView {
    p.terminating = true;
    p
}

#[test]
fn ordinals_come_from_the_trailing_digits_and_a_foreign_name_has_none() {
    assert_eq!(parent_and_ordinal("web-2"), (Some("web"), 2));
    assert_eq!(parent_and_ordinal("web-db-10"), (Some("web-db"), 10));
    assert_eq!(parent_and_ordinal("web"), (None, -1));
    assert_eq!(parent_and_ordinal("web-"), (None, -1));
    assert_eq!(parent_and_ordinal("web-x"), (None, -1));
    assert_eq!(
        parent_and_ordinal("web-99999999999"),
        (Some("web"), -1),
        "an overflowing ordinal still names a member, so the pod is claimed but never run"
    );
    let s = set(json!({}));
    assert!(is_member_of(&s, "web-0"));
    assert!(
        !is_member_of(&s, "web-db-0"),
        "another set's pod must not be claimed"
    );
}

#[test]
fn ordinals_start_where_the_set_says_and_only_replicas_pods_are_in_range() {
    let s = set(json!({"replicas": 3, "ordinals": {"start": 5}}));
    let range: Vec<i32> = (3..10).filter(|o| in_range(&s, *o)).collect();
    assert_eq!(range, [5, 6, 7], "ordinals.start shifts the whole window");
    assert_eq!(pod_name(&s, 5), "web-5");
    assert_eq!(claim_name(&s, "data", 5), "data-web-5");
}

#[test]
fn a_pod_below_the_partition_is_created_from_the_current_revision() {
    let s = set(
        json!({"updateStrategy": {"type": "RollingUpdate", "rollingUpdate": {"partition": 2}}}),
    );
    assert!(created_at_current(&s, 0) && created_at_current(&s, 1));
    assert!(
        !created_at_current(&s, 2),
        "the partition protects only the pods below it; the rest follow the update"
    );
    let no_rolling = set(json!({"updateStrategy": {"type": "RollingUpdate"}}));
    assert!(
        !created_at_current(&no_rolling, 0),
        "with no current replicas a rebuilt set starts on the update revision"
    );
}

#[test]
fn pod_state_decides_availability_and_what_counts_toward_the_status() {
    let ready = pod("web-0", "Running", true, "r1");
    let unready = pod("web-1", "Running", false, "r1");
    let pending = pod("web-2", "Pending", false, "r2");
    let a = view(0, Some(&ready), "", 0, NOW);
    let b = view(1, Some(&unready), "", 0, NOW);
    let c = view(2, Some(&pending), "", 0, NOW);
    let missing = view(3, None, "r2", 0, NOW);
    assert!(a.running_ready && a.available && !a.unavailable());
    assert!(b.unavailable() && c.pending && !c.running_ready);
    assert!(!missing.created && missing.unavailable());
    assert_eq!(
        missing.revision, "r2",
        "a slot with no pod is created at its intended revision"
    );

    let counts = counts([&a, &b, &c, &missing], "r1", "r2");
    assert_eq!(
        counts,
        Counts {
            replicas: 3,
            ready: 1,
            available: 1,
            current: 2,
            updated: 1
        }
    );
}

#[test]
fn min_ready_seconds_keeps_a_just_ready_pod_unavailable() {
    let mut p = pod("web-0", "Running", true, "r1");
    p.status.as_mut().unwrap().ready_since = Some(NOW / 1_000_000_000 - 5);
    assert!(
        !view(0, Some(&p), "", 10, NOW).available,
        "ready 5s ago with a 10s minimum"
    );
    assert!(view(0, Some(&p), "", 3, NOW).available);
}

#[test]
fn ordered_ready_blocks_on_any_replica_that_is_not_settled_but_parallel_never_does() {
    let ok = v(0, "r", true);
    assert!(!replica_blocks(&ok, true));
    assert!(
        replica_blocks(&v(0, "r", false), true),
        "not ready blocks the next ordinal"
    );
    assert!(replica_blocks(&terminating(ok.clone()), true));
    assert!(!replica_blocks(&terminating(v(0, "r", false)), false));
}

#[test]
fn scale_down_removes_the_tail_only_when_the_pods_before_it_are_healthy() {
    let healthy = v(4, "r", true);
    assert_eq!(condemned_step(&healthy, true, false), Condemned::Delete);
    let sick = v(4, "r", false);
    assert_eq!(
        condemned_step(&sick, true, false),
        Condemned::Wait,
        "OrderedReady must not scale down past an unhealthy pod that is not the first one"
    );
    assert_eq!(
        condemned_step(&sick, true, true),
        Condemned::Delete,
        "the first unhealthy pod is the one that may go"
    );
    assert_eq!(
        condemned_step(&terminating(healthy.clone()), true, false),
        Condemned::Wait
    );
    assert_eq!(
        condemned_step(&terminating(healthy), false, false),
        Condemned::Skip
    );
    assert_eq!(condemned_step(&sick, false, false), Condemned::Delete);
}

#[test]
fn the_first_unavailable_pod_is_the_lowest_ordinal_across_replicas_then_condemned() {
    let replicas = [v(0, "r", true), v(1, "r", true)];
    let condemned = [v(4, "r", false), v(3, "r", false)];
    assert_eq!(first_unavailable(&replicas, &condemned), Some(3));
    let sick = [v(0, "r", true), v(1, "r", false)];
    assert_eq!(first_unavailable(&sick, &condemned), Some(1));
    assert_eq!(first_unavailable(&replicas, &[]), None);
}

fn replicas(revs: &[(&str, bool)]) -> Vec<PodView> {
    revs.iter()
        .enumerate()
        .map(|(i, (r, ready))| v(i as i32, r, *ready))
        .collect()
}

#[test]
fn ordered_rolling_update_replaces_from_the_highest_ordinal_down_to_the_partition() {
    let r = replicas(&[("old", true), ("old", true), ("old", true)]);
    assert_eq!(rolling_deletes(&r, 0, 1, false, "new", 0), [2]);
    assert_eq!(
        rolling_deletes(&r, 0, 2, false, "new", 0),
        [2, 1],
        "maxUnavailable 2 may take two pods at once"
    );
    assert_eq!(
        rolling_deletes(&r, 2, 2, false, "new", 0),
        [2],
        "the partition protects ordinals below it"
    );
    assert!(rolling_deletes(&r, 3, 1, false, "new", 0).is_empty());
}

#[test]
fn a_rolling_update_waits_while_the_unavailable_budget_is_spent() {
    let r = replicas(&[("old", true), ("old", false), ("old", true)]);
    assert!(
        rolling_deletes(&r, 0, 1, false, "new", 0).is_empty(),
        "one pod is already down and maxUnavailable is 1"
    );
    assert_eq!(rolling_deletes(&r, 0, 2, false, "new", 0), [2]);
    let updated = replicas(&[("old", true), ("new", true), ("new", true)]);
    assert_eq!(rolling_deletes(&updated, 0, 1, false, "new", 0), [0]);
    let done = replicas(&[("new", true), ("new", true)]);
    assert!(rolling_deletes(&done, 0, 1, false, "new", 0).is_empty());
}

#[test]
fn a_terminating_old_pod_is_not_deleted_again_but_still_spends_the_budget() {
    let mut r = replicas(&[("old", true), ("old", true)]);
    r[1] = terminating(r[1].clone());
    assert!(rolling_deletes(&r, 0, 1, false, "new", 0).is_empty());
    assert_eq!(rolling_deletes(&r, 0, 2, false, "new", 0), [0]);
}

#[test]
fn parallel_rolling_update_clears_broken_old_pods_first_then_spends_the_rest_of_the_budget() {
    let r = replicas(&[("old", true), ("old", true), ("old", false), ("old", true)]);
    assert_eq!(
        rolling_deletes(&r, 0, 2, true, "new", 0),
        [2, 3],
        "the unavailable old pod goes first, then one available pod fills the budget of 2"
    );
    let all_down = replicas(&[("old", false), ("old", false), ("old", true)]);
    assert_eq!(
        rolling_deletes(&all_down, 0, 1, true, "new", 0),
        [1, 0],
        "pods that are already unavailable are replaced even when the budget is spent: \
         they cost no extra disruption"
    );
}

#[test]
fn max_unavailable_defaults_to_one_and_percentages_round_down_but_never_below_one() {
    let with = |mu: Value| {
        set(
            json!({"replicas": 10, "updateStrategy": {"type": "RollingUpdate",
            "rollingUpdate": {"maxUnavailable": mu}}}),
        )
    };
    assert_eq!(max_unavailable(&set(json!({}))).unwrap(), 1);
    assert_eq!(max_unavailable(&with(json!("35%"))).unwrap(), 3);
    assert_eq!(max_unavailable(&with(json!("5%"))).unwrap(), 1);
    assert_eq!(max_unavailable(&with(json!(4))).unwrap(), 4);
    assert!(max_unavailable(&with(json!("lots"))).is_err());
    let _ = Rolling::default();
}

#[test]
fn completing_an_update_promotes_the_update_revision_only_when_every_replica_is_updated_and_ready()
{
    let mut s = NewStatus {
        observed_generation: 4,
        counts: Counts {
            replicas: 3,
            ready: 3,
            available: 3,
            current: 1,
            updated: 3,
        },
        current_revision: "old".into(),
        update_revision: "new".into(),
        collision_count: 0,
    };
    let mut partial = s.clone();
    partial.counts.updated = 2;
    partial.complete(3);
    assert_eq!(partial.current_revision, "old");
    s.complete(3);
    assert_eq!((s.current_revision.as_str(), s.counts.current), ("new", 3));
}

#[test]
fn a_status_is_written_only_when_something_a_reader_sees_changed() {
    let mut set = set(json!({}));
    set.status.observed_generation = 4;
    set.status.replicas = 3;
    set.status.ready_replicas = 3;
    set.status.current_replicas = 3;
    set.status.updated_replicas = 3;
    set.status.available_replicas = 3;
    set.status.current_revision = "r".into();
    set.status.update_revision = "r".into();
    let same = NewStatus {
        observed_generation: 4,
        counts: Counts {
            replicas: 3,
            ready: 3,
            available: 3,
            current: 3,
            updated: 3,
        },
        current_revision: "r".into(),
        update_revision: "r".into(),
        collision_count: 0,
    };
    assert!(
        !same.differs_from(&set),
        "an unchanged status must not cost a write per sync"
    );
    let mut older_generation = same.clone();
    older_generation.observed_generation = 3;
    assert!(!older_generation.differs_from(&set));
    let mut newer = same.clone();
    newer.observed_generation = 5;
    assert!(
        newer.differs_from(&set),
        "kubectl rollout status waits on observedGeneration"
    );
    let mut available = same;
    available.counts.available = 2;
    assert!(available.differs_from(&set));
}

fn rev(name: &str, revision: i64, template: Option<&str>) -> Arc<ControllerRevision> {
    Arc::new(
        serde_json::from_value(json!({
            "metadata": {"name": name, "namespace": "ns"},
            "revision": revision,
            "data": template.map(|t| json!({"spec": {"template": {"metadata": {"labels": {"v": t}}}}})),
        }))
        .unwrap(),
    )
}

fn canon(t: &str) -> String {
    canonical_template(&json!({"metadata": {"labels": {"v": t}}})).into()
}

#[test]
fn an_unchanged_template_keeps_the_newest_revision_and_a_rollback_renumbers_the_old_one() {
    let mut revs = vec![rev("web-b", 2, Some("b")), rev("web-a", 1, Some("a"))];
    sort_revisions(&mut revs);
    assert_eq!(next_revision(&revs), 3);
    assert_eq!(
        revision_action(&revs, &canon("b")),
        RevisionAction::Keep("web-b".into())
    );
    assert_eq!(
        revision_action(&revs, &canon("a")),
        RevisionAction::Renumber("web-a".into()),
        "rolling back to a recorded template reuses its revision instead of duplicating it"
    );
    assert_eq!(revision_action(&revs, &canon("c")), RevisionAction::Create);
    assert_eq!(revision_action(&[], &canon("c")), RevisionAction::Create);
    assert_eq!(next_revision(&[]), 1);
}

#[test]
fn history_keeps_live_revisions_and_trims_the_oldest_dead_ones_to_the_limit() {
    let mut revs: Vec<_> = (1..=5)
        .map(|i| rev(&format!("web-{i}"), i, Some("x")))
        .collect();
    sort_revisions(&mut revs);
    let live: HashSet<&str> = ["web-2", "web-5"].into();
    assert_eq!(
        truncate_victims(&revs, &live, 1),
        ["web-1", "web-3"],
        "the oldest dead revisions go first and a revision a pod still uses never does"
    );
    assert!(truncate_victims(&revs, &live, 3).is_empty());
    assert!(
        truncate_victims(&revs, &live, -1).is_empty(),
        "a negative limit keeps everything"
    );
}

#[test]
fn the_pod_carries_identity_storage_and_the_revision_but_not_the_set_templates_volumes_of_the_same_name(
) {
    let s = set(json!({
        "volumeClaimTemplates": [{"metadata": {"name": "data"}, "spec": {"accessModes": ["ReadWriteOnce"]}}],
        "template": {"metadata": {"labels": {"app": "x"}, "annotations": {"a": "b"}},
            "spec": {"containers": [{"name": "c", "image": "i"}],
                "volumes": [{"name": "data", "emptyDir": {}}, {"name": "cfg", "emptyDir": {}}]}},
    }));
    let t: Value = serde_json::from_str(&s.template).unwrap();
    let p = pod_body(&s, &t, 2, "web-abc").unwrap();
    assert_eq!(p["metadata"]["name"], "web-2");
    assert_eq!(p["metadata"]["labels"][REVISION_LABEL], "web-abc");
    assert_eq!(p["metadata"]["labels"][POD_NAME_LABEL], "web-2");
    assert_eq!(p["metadata"]["labels"][POD_INDEX_LABEL], "2");
    assert_eq!(p["metadata"]["annotations"]["a"], "b");
    assert_eq!(p["spec"]["hostname"], "web-2");
    assert_eq!(p["spec"]["subdomain"], "svc");
    let owner = &p["metadata"]["ownerReferences"][0];
    assert_eq!(
        (owner["kind"].as_str(), owner["controller"].as_bool()),
        (Some("StatefulSet"), Some(true))
    );
    assert_eq!(
        p["spec"]["volumes"],
        json!([
            {"name": "data", "persistentVolumeClaim": {"claimName": "data-web-2", "readOnly": false}},
            {"name": "cfg", "emptyDir": {}},
        ]),
        "the claim replaces a same-named template volume, whose data would not survive a reschedule"
    );
}

#[test]
fn the_claim_is_named_per_pod_and_labelled_with_the_selector() {
    let s = set(json!({"volumeClaimTemplates": [{
        "metadata": {"name": "data", "labels": {"mine": "1", "app": "other"}},
        "spec": {"resources": {"requests": {"storage": "1Gi"}}}}]}));
    let c = claim_body(&s, &s.volume_claim_templates[0], 1);
    assert_eq!(c["metadata"]["name"], "data-web-1");
    assert_eq!(c["metadata"]["namespace"], "ns");
    assert_eq!(c["metadata"]["labels"], json!({"mine": "1", "app": "x"}));
    assert_eq!(c["spec"]["resources"]["requests"]["storage"], "1Gi");
}

#[test]
fn the_revision_body_matches_what_go_marshals_for_the_template() {
    let s = set(json!({
        "template": {"metadata": {"labels": {"app": "x"}},
            "spec": {"containers": [{"name": "c", "image": "i"}],
                "volumes": [{"name": "e", "ephemeral": {"volumeClaimTemplate": {"spec": {}}}}]}},
    }));
    let t: Value = serde_json::from_str(&s.template).unwrap();
    let b = revision_body(&s, &t, "h", 3).unwrap();
    assert_eq!(b["metadata"]["name"], "web-h");
    assert_eq!(
        b["metadata"]["labels"],
        json!({"app": "x", REVISION_HASH_LABEL: "h"})
    );
    assert_eq!(b["revision"], 3);
    let t = &b["data"]["spec"]["template"];
    assert_eq!(t["$patch"], "replace");
    assert_eq!(
        t["spec"]["containers"][0]["resources"],
        json!({}),
        "Go writes a container's resources struct even when empty"
    );
    assert_eq!(
        t["spec"]["volumes"][0]["ephemeral"]["volumeClaimTemplate"]["spec"]["resources"],
        json!({}),
        "and every other non-pointer struct, such as a volumeClaimTemplate's resources"
    );
}

fn claim_refs(refs: Value) -> Vec<Value> {
    refs.as_array().unwrap().clone()
}

fn set_ref() -> Value {
    json!({"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "web", "uid": "set-uid",
        "controller": true, "blockOwnerDeletion": true})
}

#[test]
fn a_tenant_must_not_be_able_to_crash_the_controller_manager_for_every_controller_with_huge_replicas(
) {
    let s = set(json!({"replicas": i32::MAX}));
    let got = replica_ordinals(&s, &[0, 1]).0;
    assert!(got.len() <= 10_000, "{} slots for 2 pods", got.len());
    assert_eq!(
        got.len(),
        2 + MAX_CREATES_PER_SYNC,
        "slots must not scale with spec.replicas"
    );
    assert_eq!(
        &got[..3],
        &[0, 1, 2],
        "existing pods and the lowest missing ordinals come first"
    );

    let s = set(
        json!({"replicas": i32::MAX, "ordinals": {"start": i32::MAX - 10},
        "updateStrategy": {"rollingUpdate": {"partition": i32::MAX}}}),
    );
    assert_eq!(
        s.end_ordinal(),
        i32::MAX,
        "end ordinal saturates instead of wrapping"
    );
    assert_eq!(replica_ordinals(&s, &[]).0.len(), 11);
    assert!(
        created_at_current(&s, 0),
        "partition math must not overflow"
    );
}

#[test]
fn a_far_away_adopted_pod_costs_one_slot_not_the_gap_below_it() {
    let s = set(json!({"replicas": i32::MAX}));
    let got = replica_ordinals(&s, &[2_000_000_000]).0;
    assert_eq!(got.len(), 1 + MAX_CREATES_PER_SYNC);
    assert!(got.contains(&2_000_000_000));
}

#[test]
fn normal_replica_counts_keep_every_ordinal_in_order() {
    let s = set(json!({"replicas": 5}));
    assert_eq!(replica_ordinals(&s, &[1, 3, 9]).0, vec![0, 1, 2, 3, 4]);
}

fn views_of(ordinals: &[i32], revision: &str) -> Vec<PodView> {
    ordinals.iter().map(|&o| v(o, revision, true)).collect()
}

#[test]
fn a_slot_is_found_by_ordinal_not_by_position_when_ordinals_start_above_zero() {
    let s = set(json!({"replicas": 3, "ordinals": {"start": 5}}));
    let (slots, absent) = replica_ordinals(&s, &[6]);
    assert_eq!(slots, [5, 6, 7]);
    assert_eq!(absent, 0);
    assert_eq!(
        slot_index(&slots, 6),
        Some(1),
        "pod web-6 belongs in slot 1; indexing by ordinal would pick the wrong slot"
    );
    assert_eq!(slot_index(&slots, 9), None);
}

#[test]
fn a_far_away_adopted_pod_does_not_shift_the_slot_of_the_pods_below_it() {
    let s = set(json!({"replicas": i32::MAX}));
    let (slots, _) = replica_ordinals(&s, &[2_000_000_000, 3]);
    assert_eq!(
        slot_index(&slots, 3),
        Some(3),
        "ordinal 3 sits at index 3 only because 0..=2 are present"
    );
    assert_eq!(
        slot_index(&slots, 2_000_000_000),
        Some(slots.len() - 1),
        "a pod at ordinal 2e9 must land in the last slot, not at index 2e9"
    );
}

#[test]
fn the_partition_selects_by_ordinal_even_when_slots_are_sparse() {
    let s = set(json!({"replicas": i32::MAX,
        "updateStrategy": {"rollingUpdate": {"partition": 600}}}));
    let slots = views_of(&[0, 1, 2, 700, 2_000_000_000], "old");
    assert_eq!(
        partition_index(&s, &slots),
        3,
        "ordinals below 600 are protected: three slots, not 600"
    );
    let s = set(json!({"replicas": 10, "ordinals": {"start": 5},
        "updateStrategy": {"rollingUpdate": {"partition": 2}}}));
    assert_eq!(
        partition_index(&s, &views_of(&[5, 6, 7, 8], "old")),
        2,
        "the partition counts from ordinals.start"
    );
}

#[test]
fn a_rolling_update_over_sparse_slots_goes_highest_ordinal_first_and_keeps_the_partition() {
    let s = set(json!({"replicas": i32::MAX,
        "updateStrategy": {"rollingUpdate": {"partition": 6, "maxUnavailable": 2}}}));
    let slots = views_of(&[0, 1, 7, 9], "old");
    let part = partition_index(&s, &slots);
    assert_eq!(part, 2);
    let got = rolling_deletes(&slots, part, 2, false, "new", 0);
    assert_eq!(
        got,
        [3, 2],
        "slot 3 (ordinal 9) then slot 2 (ordinal 7); ordinals 0 and 1 are under the partition"
    );
}

#[test]
fn missing_ordinals_without_a_slot_still_spend_the_unavailable_budget() {
    let s = set(json!({"replicas": 100_000}));
    let pods: Vec<i32> = (0..10).collect();
    let (slots, absent) = replica_ordinals(&s, &pods);
    assert_eq!(slots.len(), 10 + MAX_CREATES_PER_SYNC);
    assert_eq!(
        absent,
        100_000 - 10 - MAX_CREATES_PER_SYNC,
        "every missing ordinal beyond the slot cap is counted"
    );
    let ready = views_of(&pods, "old");
    assert!(
        rolling_deletes(&ready, 0, 1, true, "new", absent).is_empty(),
        "thousands of pods are missing: nothing healthy may be taken down on top of them"
    );
    assert_eq!(
        rolling_deletes(&ready, 0, 1, true, "new", 0),
        [9],
        "without the absent pods the same set would lose a pod"
    );
}

fn pod_ref_json() -> Value {
    json!({"apiVersion": "v1", "kind": "Pod", "name": "web-1", "uid": "pod-uid",
        "controller": true, "blockOwnerDeletion": true})
}

fn policy_set(when_deleted: &str, when_scaled: &str) -> StatefulSet {
    set(json!({"persistentVolumeClaimRetentionPolicy":
        {"whenDeleted": when_deleted, "whenScaled": when_scaled}}))
}

fn pr(ordinal: i32) -> PodRef<'static> {
    PodRef {
        name: "web-1",
        uid: "pod-uid",
        ordinal,
    }
}

/// What each policy wants on a claim of a pod that is in range, and of one scaled down.
#[test]
fn each_retention_policy_puts_the_owner_where_deleting_the_set_or_scaling_down_must_cascade() {
    let cases = [
        ("Retain", "Retain", (false, false), (false, false)),
        ("Delete", "Retain", (true, false), (true, false)),
        ("Retain", "Delete", (false, false), (false, true)),
        ("Delete", "Delete", (true, false), (false, true)),
    ];
    for (deleted, scaled, in_range_wants, scaled_down_wants) in cases {
        let s = policy_set(deleted, scaled);
        let owners = |p: &PodRef| {
            let refs = updated_claim_refs(&[], &s, p);
            (
                refs.iter().any(|r| r["kind"] == "StatefulSet"),
                refs.iter().any(|r| r["kind"] == "Pod"),
            )
        };
        assert_eq!(
            owners(&pr(1)),
            in_range_wants,
            "whenDeleted={deleted} whenScaled={scaled}: (set, pod) owners of a live pod's claim"
        );
        assert_eq!(
            owners(&pr(7)),
            scaled_down_wants,
            "whenDeleted={deleted} whenScaled={scaled}: (set, pod) owners of a scaled-down pod's claim"
        );
    }
}

#[test]
fn a_claim_is_up_to_date_exactly_when_updating_it_would_change_nothing() {
    for deleted in ["Retain", "Delete"] {
        for scaled in ["Retain", "Delete"] {
            let s = policy_set(deleted, scaled);
            for ord in [1, 7] {
                for start in [
                    vec![],
                    claim_refs(json!([set_ref()])),
                    claim_refs(json!([pod_ref_json()])),
                ] {
                    let p = PodRef {
                        name: "web-1",
                        uid: "pod-uid",
                        ordinal: ord,
                    };
                    let updated = updated_claim_refs(&start, &s, &p);
                    assert_eq!(
                        claim_owner_up_to_date(&start, &s, &p),
                        updated == start,
                        "{deleted}/{scaled} ordinal {ord} refs {start:?}"
                    );
                    assert!(
                        claim_owner_up_to_date(&updated, &s, &p),
                        "the result of an update must satisfy the policy: {deleted}/{scaled} ordinal {ord}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_claim_managed_by_a_foreign_controller_keeps_its_owner_and_loses_ours() {
    let s = policy_set("Delete", "Delete");
    let foreign = json!({"apiVersion": "x/v1", "kind": "Other", "name": "o", "uid": "o-uid", "controller": true});
    let refs = vec![foreign.clone(), set_ref()];
    assert!(
        !claim_owner_up_to_date(&refs, &s, &pr(1)),
        "our stale reference beside a foreign controller must be cleaned up"
    );
    assert_eq!(
        updated_claim_refs(&refs, &s, &pr(1)),
        std::slice::from_ref(&foreign)
    );
    assert!(
        claim_owner_up_to_date(&[foreign], &s, &pr(1)),
        "no reference of ours is added on top of another controller"
    );
}

#[test]
fn a_reference_to_a_deleted_incarnation_is_left_for_the_garbage_collector() {
    let s = policy_set("Delete", "Delete");
    let mut old_pod = pod_ref_json();
    old_pod["uid"] = json!("previous-uid");
    assert!(claim_owner_up_to_date(&[old_pod.clone()], &s, &pr(1)));
    assert!(
        claim_is_stale(&[old_pod.clone()], &s, "web-1"),
        "creating web-1 now would race the collection of its old claim"
    );
    assert!(!claim_is_stale(
        &[old_pod],
        &policy_set("Delete", "Retain"),
        "web-1"
    ));
    assert!(!claim_is_stale(&[], &s, "web-1"));
}

#[test]
fn a_non_controller_owner_reference_is_rewritten_as_the_policy_requires() {
    let s = policy_set("Delete", "Retain");
    let mut r = set_ref();
    r["controller"] = json!(false);
    assert!(!claim_owner_up_to_date(&[r.clone()], &s, &pr(1)));
    assert_eq!(updated_claim_refs(&[r], &s, &pr(1)), [set_ref()]);
}

#[test]
fn identity_is_the_name_and_the_pod_name_label() {
    let s = set(json!({}));
    assert!(identity_matches(&s, &pod("web-1", "Running", true, "r")));
    let mut wrong_label = pod("web-1", "Running", true, "r");
    wrong_label.metadata.labels = serde_json::from_value(json!({"app": "x"})).unwrap();
    assert!(
        !identity_matches(&s, &wrong_label),
        "a pod without its name label gets it back"
    );
    assert!(!identity_matches(&s, &pod("other-1", "Running", true, "r")));
    assert_eq!(
        identity_patch(&s, 3),
        json!({"metadata": {"labels": {POD_NAME_LABEL: "web-3", POD_INDEX_LABEL: "3"}}})
    );
}

#[test]
fn a_claim_is_matched_to_its_set_by_name_so_a_new_unowned_claim_wakes_the_right_set() {
    assert!(is_claim_of("data-web-0", "web"));
    assert!(is_claim_of("my-data-web-12", "web"));
    assert!(
        !is_claim_of("data-webby-0", "web"),
        "a set named like a prefix must not be woken for its neighbour's claims"
    );
    assert!(
        !is_claim_of("web-0", "web"),
        "a claim needs a template name"
    );
    assert!(!is_claim_of("data-web-x", "web"), "the ordinal is numeric");
    assert!(!is_claim_of("data-web-", "web"));
    assert!(!is_claim_of("web", "web"));
}
