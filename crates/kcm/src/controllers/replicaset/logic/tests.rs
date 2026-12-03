use super::*;
use crate::controllers::replicaset::types::{ReplicaSet, ReplicationController};
use serde_json::json;

const NOW: i64 = 1_800_000_000 * NANOS;

fn rs(v: Value) -> Owner {
    let mut base = json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "rs-uid", "generation": 3},
        "spec": {"replicas": 3, "selector": {"matchLabels": {"app": "web"}},
            "template": {"metadata": {"labels": {"app": "web", "tier": "fe"}},
                "spec": {"containers": [{"name": "c", "image": "i"}]}}},
    });
    json_patch(&mut base, v);
    serde_json::from_value::<ReplicaSet>(base).unwrap().0
}

fn json_patch(base: &mut Value, over: Value) {
    for (k, v) in over.as_object().unwrap() {
        match (base.get_mut(k), v) {
            (Some(b), Value::Object(_)) => json_patch(b, v.clone()),
            _ => base[k] = v.clone(),
        }
    }
}

struct P(Value);

fn pod(name: &str) -> P {
    P(json!({
        "metadata": {"name": name, "namespace": "ns", "uid": format!("uid-{name}"),
            "labels": {"app": "web"},
            "creationTimestamp": "2026-01-01T00:00:00Z"},
        "spec": {"nodeName": "n1"},
        "status": {"phase": "Running", "conditions": [
            {"type": "Ready", "status": "True", "lastTransitionTime": "2026-01-01T00:01:00Z"}]},
    }))
}

impl P {
    fn set(mut self, pointer: &str, v: Value) -> P {
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        let slot = if parent.is_empty() {
            &mut self.0
        } else {
            self.0.pointer_mut(parent).unwrap()
        };
        slot[key] = v;
        self
    }
    fn owned_by(self, uid: &str) -> P {
        self.set(
            "/metadata/ownerReferences",
            json!([{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web", "uid": uid,
                "controller": true}]),
        )
    }
    fn node(self, n: &str) -> P {
        self.set("/spec/nodeName", json!(n))
    }
    fn not_ready(self) -> P {
        self.set("/status/conditions", json!([]))
    }
    fn ready_at(self, t: &str) -> P {
        self.set(
            "/status/conditions",
            json!([{"type": "Ready", "status": "True", "lastTransitionTime": t}]),
        )
    }
    fn built(self) -> Arc<Pod> {
        Arc::new(serde_json::from_value(self.0).unwrap())
    }
}

fn names(pods: &[Arc<Pod>]) -> Vec<&str> {
    pods.iter().map(|p| &*p.metadata.name).collect()
}

fn victims(active: Vec<Arc<Pod>>, diff: usize) -> Vec<String> {
    let related = active.clone();
    pods_to_delete(active, &related, diff, NOW)
        .iter()
        .map(|p| p.metadata.name.to_string())
        .collect()
}

#[test]
fn scale_down_removes_pods_that_are_not_yet_serving_before_ready_ones() {
    let active = vec![
        pod("ready").built(),
        pod("pending-unscheduled")
            .set("/spec/nodeName", json!(""))
            .set("/status", json!({"phase": "Pending"}))
            .built(),
        pod("pending-scheduled")
            .set("/status", json!({"phase": "Pending"}))
            .built(),
        pod("running-not-ready").not_ready().built(),
    ];
    assert_eq!(
        victims(active, 3),
        [
            "pending-unscheduled",
            "pending-scheduled",
            "running-not-ready"
        ],
        "killing a ready pod while a Pending one exists drops serving capacity for nothing"
    );
}

#[test]
fn scale_down_prefers_the_lowest_pod_deletion_cost() {
    let active = vec![
        pod("cheap")
            .set(
                "/metadata/annotations",
                json!({"controller.kubernetes.io/pod-deletion-cost": "-10"}),
            )
            .built(),
        pod("default").built(),
        pod("pricey")
            .set(
                "/metadata/annotations",
                json!({"controller.kubernetes.io/pod-deletion-cost": "100"}),
            )
            .built(),
    ];
    assert_eq!(
        victims(active, 1),
        ["cheap"],
        "operators set the cost annotation to protect expensive pods from scale-down"
    );
}

#[test]
fn scale_down_spreads_the_remaining_pods_across_nodes() {
    let active = vec![
        pod("a1").node("n1").built(),
        pod("a2").node("n1").built(),
        pod("b1").node("n2").built(),
    ];
    let got = victims(active, 1);
    assert!(
        got == ["a1"] || got == ["a2"],
        "removing the pod on the node with two replicas keeps one per node, got {got:?}"
    );
}

#[test]
fn scale_down_counts_pods_of_sibling_replicasets_when_spreading() {
    let mine = vec![
        pod("m-n1").node("n1").built(),
        pod("m-n2").node("n2").built(),
    ];
    let mut related = mine.clone();
    related.push(pod("old-1").node("n1").built());
    related.push(pod("old-2").node("n1").built());
    let got = pods_to_delete(mine, &related, 1, NOW);
    assert_eq!(
        names(&got),
        ["m-n1"],
        "during a rollout the node already crowded with old-ReplicaSet pods loses the new pod"
    );
}

#[test]
fn scale_down_removes_the_newest_ready_pod_and_keeps_the_longest_serving() {
    let active = vec![
        pod("old").ready_at("2026-01-01T00:00:00Z").built(),
        pod("new").ready_at("2027-06-01T00:00:00Z").built(),
    ];
    assert_eq!(victims(active, 1), ["new"]);
}

#[test]
fn scale_down_removes_the_pod_that_keeps_restarting() {
    let flappy = pod("flappy")
        .set(
            "/status/containerStatuses",
            json!([{"name": "c", "restartCount": 9}]),
        )
        .built();
    assert_eq!(victims(vec![pod("steady").built(), flappy], 1), ["flappy"]);
}

#[test]
fn scale_down_to_zero_removes_every_pod() {
    let active = vec![pod("a").built(), pod("b").built()];
    assert_eq!(victims(active, 2).len(), 2);
}

#[test]
fn a_running_pod_is_not_deleted_before_a_pending_one_even_if_older() {
    let running = pod("running").built();
    let pending = pod("pending")
        .set("/status", json!({"phase": "Pending"}))
        .set("/metadata/creationTimestamp", json!("2020-01-01T00:00:00Z"))
        .built();
    assert_eq!(victims(vec![running, pending], 1), ["pending"]);
}

#[test]
fn only_pods_that_are_neither_finished_nor_being_deleted_count_as_replicas() {
    let live = pod("live").built();
    let done = pod("done").set("/status/phase", json!("Succeeded")).built();
    let failed = pod("failed").set("/status/phase", json!("Failed")).built();
    let dying = pod("dying")
        .set("/metadata/deletionTimestamp", json!("2026-01-01T00:00:00Z"))
        .built();
    assert!(is_active(&live));
    assert!(!is_active(&done) && !is_active(&failed));
    assert!(
        !is_active(&dying),
        "a terminating pod must be replaced immediately, not wait for the kubelet"
    );
    assert!(is_terminating(&dying) && !is_terminating(&live) && !is_terminating(&done));
}

#[test]
fn adoption_takes_matching_orphans_and_nothing_else() {
    let o = rs(json!({}));
    let sel = o.selector.clone().unwrap();
    assert_eq!(claim(&o, &sel, &pod("orphan").built()), Claim::Adopt);
    assert_eq!(
        claim(
            &o,
            &sel,
            &pod("other")
                .set("/metadata/labels", json!({"app": "db"}))
                .built()
        ),
        Claim::Ignore,
        "adopting pods the selector does not match would steal another workload's pods"
    );
    assert_eq!(
        claim(&o, &sel, &pod("theirs").owned_by("someone-else").built()),
        Claim::Ignore,
        "a pod with another controller must never be taken over"
    );
    assert_eq!(
        claim(
            &o,
            &sel,
            &pod("dying")
                .set("/metadata/deletionTimestamp", json!("2026-01-01T00:00:00Z"))
                .built()
        ),
        Claim::Ignore,
        "adopting a pod that is going away would count it as a replica"
    );
    assert_eq!(
        claim(
            &o,
            &sel,
            &pod("elsewhere")
                .set("/metadata/namespace", json!("other"))
                .built()
        ),
        Claim::Ignore
    );
}

#[test]
fn a_replicaset_being_deleted_adopts_and_releases_nothing() {
    let o = rs(json!({"metadata": {"deletionTimestamp": "2026-01-01T00:00:00Z"}}));
    let sel = o.selector.clone().unwrap();
    assert_eq!(
        claim(&o, &sel, &pod("orphan").built()),
        Claim::Ignore,
        "adopting into a deleting owner races the garbage collector that is orphaning its pods"
    );
    let drifted = pod("drifted")
        .owned_by("rs-uid")
        .set("/metadata/labels", json!({"app": "other"}))
        .built();
    assert_eq!(claim(&o, &sel, &drifted), Claim::Ignore);
    assert_eq!(
        claim(&o, &sel, &pod("mine").owned_by("rs-uid").built()),
        Claim::Keep,
        "pods it already owns stay counted until the deletion finishes"
    );
}

#[test]
fn changing_a_pods_labels_releases_it_so_the_replicaset_makes_a_replacement() {
    let o = rs(json!({}));
    let sel = o.selector.clone().unwrap();
    let relabelled = pod("p")
        .owned_by("rs-uid")
        .set("/metadata/labels", json!({"app": "debug"}))
        .built();
    assert_eq!(claim(&o, &sel, &relabelled), Claim::Release);
    assert_eq!(
        claim(&o, &sel, &pod("p").owned_by("rs-uid").built()),
        Claim::Keep
    );
}

#[test]
fn match_expressions_select_pods_like_upstream_label_selectors() {
    let o = rs(
        json!({"spec": {"selector": {"matchLabels": null, "matchExpressions": [
        {"key": "app", "operator": "In", "values": ["web", "api"]},
        {"key": "canary", "operator": "DoesNotExist"},
        {"key": "tier", "operator": "NotIn", "values": ["db"]}]}}}),
    );
    let sel = o.selector.unwrap();
    let m = |labels: Value| {
        let p = pod("x").set("/metadata/labels", labels).built();
        sel.matches(&p.metadata.labels)
    };
    assert!(m(json!({"app": "api"})));
    assert!(m(json!({"app": "web", "tier": "fe"})));
    assert!(
        !m(json!({"app": "web", "canary": ""})),
        "DoesNotExist rejects any value"
    );
    assert!(!m(json!({"app": "web", "tier": "db"})));
    assert!(!m(json!({"app": "cache"})));
    assert!(!m(json!({})), "In requires the key");
}

#[test]
fn an_invalid_selector_leaves_the_owner_alone_instead_of_matching_everything() {
    let o = rs(json!({"spec": {"selector": {"matchExpressions": [
        {"key": "app", "operator": "Bogus", "values": ["x"]}]}}}));
    assert!(o.selector.is_none());
    let empty_in = rs(json!({"spec": {"selector": {"matchExpressions": [
        {"key": "app", "operator": "In"}]}}}));
    assert!(empty_in.selector.is_none());
}

#[test]
fn replication_controllers_select_with_a_plain_label_map() {
    let rc: ReplicationController = serde_json::from_value(json!({
        "metadata": {"name": "old", "namespace": "ns", "uid": "u"},
        "spec": {"selector": {"app": "web"}, "template": {"metadata": {"labels": {"app": "web"}}}},
    }))
    .unwrap();
    let sel = rc.0.selector.unwrap();
    assert!(sel.matches(&pod("p").built().metadata.labels));
    assert!(!sel.matches(
        &pod("q")
            .set("/metadata/labels", json!({"app": "x"}))
            .built()
            .metadata
            .labels
    ));
    assert_eq!(
        rc.0.replicas, 1,
        "replicas defaults to 1 as the apiserver does"
    );
}

#[test]
fn created_pods_carry_the_template_and_a_controller_reference() {
    let o = rs(json!({"spec": {"template": {"metadata": {
        "annotations": {"a": "b"}, "finalizers": ["example.com/f"]}}}}));
    let p = pod_from_template(&o, "apps/v1", "ReplicaSet").unwrap();
    assert_eq!(p["metadata"]["generateName"], "web-");
    assert_eq!(p["metadata"]["labels"], json!({"app": "web", "tier": "fe"}));
    assert_eq!(p["metadata"]["annotations"], json!({"a": "b"}));
    assert_eq!(p["metadata"]["finalizers"], json!(["example.com/f"]));
    assert_eq!(
        p["metadata"]["ownerReferences"],
        json!([{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web", "uid": "rs-uid",
            "controller": true, "blockOwnerDeletion": true}]),
        "without blockOwnerDeletion foreground deletion would not wait for the pods"
    );
    assert_eq!(p["spec"]["containers"][0]["image"], "i");
}

#[test]
fn a_template_without_labels_is_refused_because_its_pods_would_be_orphaned_at_once() {
    let o = rs(json!({"spec": {"template": {"metadata": {"labels": null}}}}));
    assert!(pod_from_template(&o, "apps/v1", "ReplicaSet")
        .unwrap_err()
        .contains("no labels"));
}

#[test]
fn the_patches_name_the_pod_uid_so_a_recreated_pod_is_never_touched() {
    let o = rs(json!({}));
    let a = adopt_patch(&o, "apps/v1", "ReplicaSet", "pod-uid");
    assert_eq!(a["metadata"]["uid"], "pod-uid");
    assert_eq!(a["metadata"]["ownerReferences"][0]["uid"], "rs-uid");
    let r = release_patch(&o, "pod-uid");
    assert_eq!(r["metadata"]["uid"], "pod-uid");
    assert_eq!(
        r["metadata"]["ownerReferences"],
        json!([{"$patch": "delete", "uid": "rs-uid"}])
    );
}

fn status_of(o: &Owner, active: &[Arc<Pod>], err: Option<&str>) -> Status {
    calculate_status(o, active, Some(0), err, NOW, "2027-01-01T00:00:00Z")
}

#[test]
fn status_counts_ready_available_and_fully_labeled_replicas() {
    let o = rs(json!({"spec": {"minReadySeconds": 30}}));
    let long_ready = pod("a")
        .set("/metadata/labels", json!({"app": "web", "tier": "fe"}))
        .ready_at("2026-01-01T00:00:00Z")
        .built();
    let just_ready = pod("b")
        .ready_at("2027-01-15T07:59:50Z")
        .set("/metadata/labels", json!({"app": "web", "tier": "fe"}))
        .built();
    let unready = pod("c").not_ready().built();
    let just_ready = Arc::new({
        let mut p = (*just_ready).clone();
        p.status.as_mut().unwrap().ready_since = Some(NOW / NANOS - 10);
        p
    });
    let s = status_of(&o, &[long_ready, just_ready, unready], None);
    assert_eq!(
        (s.replicas, s.fully_labeled_replicas, s.ready_replicas, s.available_replicas),
        (3, 2, 2, 1),
        "availableReplicas must exclude pods ready for less than minReadySeconds; Deployments gate rollouts on it"
    );
    assert_eq!(s.terminating_replicas, Some(0));
}

#[test]
fn a_failed_create_sets_replica_failure_and_success_clears_it() {
    let o = rs(json!({}));
    let failing = status_of(&o, &[pod("a").built()], Some("exceeded quota: q"));
    let c = &failing.conditions[0];
    assert_eq!(
        (
            c.type_.as_str(),
            c.status.as_str(),
            c.reason.as_deref(),
            c.message.as_deref()
        ),
        (
            "ReplicaFailure",
            "True",
            Some("FailedCreate"),
            Some("exceeded quota: q")
        ),
        "users diagnose a stuck ReplicaSet from this condition"
    );
    let stuck =
        rs(json!({"status": {"conditions": [{"type": "ReplicaFailure", "status": "True"}]}}));
    assert!(
        status_of(&stuck, &[pod("a").built()], None)
            .conditions
            .is_empty(),
        "the condition must disappear once pods can be created again"
    );
    let too_many = status_of(&o, &vec![pod("a").built(); 4], Some("boom"));
    assert_eq!(
        too_many.conditions[0].reason.as_deref(),
        Some("FailedDelete")
    );
}

#[test]
fn an_existing_failure_condition_is_not_rewritten_on_every_failed_sync() {
    let o = rs(json!({"status": {"conditions": [
        {"type": "ReplicaFailure", "status": "True", "reason": "FailedCreate",
         "message": "old", "lastTransitionTime": "2026-01-01T00:00:00Z"}]}}));
    let s = status_of(&o, &[pod("a").built()], Some("new message"));
    assert_eq!(
        s.conditions, o.status.conditions,
        "rewriting would churn status each retry"
    );
}

#[test]
fn status_is_written_only_when_something_changed_or_the_spec_generation_moved() {
    let mut o = rs(
        json!({"status": {"replicas": 1, "fullyLabeledReplicas": 0, "readyReplicas": 1,
        "availableReplicas": 1, "terminatingReplicas": 0, "observedGeneration": 3}}),
    );
    let active = [pod("a").built()];
    let same = status_of(&o, &active, None);
    assert!(
        !status_needs_update(&o, &same),
        "an unchanged status written on every sync would double apiserver load"
    );
    o.generation = 4;
    assert!(
        status_needs_update(&o, &same),
        "observedGeneration must catch up after a spec edit even when counts are equal"
    );
    o.generation = 3;
    let changed = status_of(&o, &[], None);
    assert!(status_needs_update(&o, &changed));
}

#[test]
fn status_json_reports_the_generation_it_acted_on() {
    let o = rs(json!({}));
    let s = status_of(&o, &[pod("a").built()], None);
    let v = status_json(&s, 7);
    assert_eq!(v["observedGeneration"], 7);
    assert_eq!(v["replicas"], 1);
    assert!(v.get("conditions").is_none());
    let rc_style = calculate_status(&o, &[], None, None, NOW, "t");
    assert!(
        status_json(&rc_style, 1)
            .get("terminatingReplicas")
            .is_none(),
        "ReplicationController has no such field"
    );
}

#[test]
fn the_next_availability_check_fires_when_the_first_ready_pod_becomes_available() {
    let ready_at = NOW / NANOS - 20;
    let p = pod("a").built();
    let p = Arc::new({
        let mut p = (*p).clone();
        p.status.as_mut().unwrap().ready_since = Some(ready_at);
        p
    });
    let wait = next_availability_check(std::slice::from_ref(&p), 30, NOW, NOW).unwrap();
    assert_eq!(
        wait,
        10 * NANOS,
        "the Deployment must see availability as soon as it happens"
    );
    assert_eq!(
        next_availability_check(std::slice::from_ref(&p), 30, NOW, NOW + 20 * NANOS),
        Some(0)
    );
    assert_eq!(
        next_availability_check(&[p], 10, NOW, NOW),
        None,
        "already available"
    );
}

/// A mix of every key the deletion order reads: unassigned/assigned, phases, ready with and
/// without a ready time (several within one log bucket, some exactly equal), restarts, ages.
fn mixed_pods(n: usize) -> Vec<Arc<Pod>> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move |m: u64| {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (x >> 33) % m
    };
    (0..n)
        .map(|i| {
            let mut p = pod(&format!("p{i:03}"));
            p = if next(5) == 0 {
                p.node("")
            } else {
                p.node(&format!("n{}", next(3)))
            };
            p = match next(6) {
                0 => p.set("/status", json!({"phase": "Pending"})),
                1 => p.set("/status/phase", json!("Unknown")),
                2 => p.not_ready(),
                3 => p.set(
                    "/status/conditions",
                    json!([{"type": "Ready", "status": "True"}]),
                ),
                _ => p.ready_at(&format!("2026-01-01T00:00:{:02}Z", next(4))),
            };
            p = p.set(
                "/status/containerStatuses",
                json!([{"name": "c", "restartCount": next(3)}]),
            );
            p.set(
                "/metadata/creationTimestamp",
                json!(format!("2026-01-01T00:00:{:02}Z", next(4))),
            )
            .built()
        })
        .collect()
}

#[test]
fn scale_down_of_many_mixed_pods_does_not_panic_the_sort() {
    let got = victims(mixed_pods(250), 247);
    assert_eq!(
        got.len(),
        247,
        "a panicking sort crash-loops the controller-manager on every restart"
    );
}

#[test]
fn scale_down_must_never_crash_the_controller_manager_for_every_controller() {
    let pods = mixed_pods(40);
    let rank = |p: &Pod| node_name(p).len() % 3;
    let ord = |a: &Arc<Pod>, b: &Arc<Pod>| deletion_order(a, rank(a), b, rank(b), NOW);
    for a in &pods {
        assert_eq!(ord(a, a), Ordering::Equal);
        for b in &pods {
            assert_eq!(
                ord(a, b),
                ord(b, a).reverse(),
                "antisymmetry: sort_by panics when a<b and b<a both hold"
            );
            for c in &pods {
                if ord(a, b) != Ordering::Greater && ord(b, c) != Ordering::Greater {
                    assert_ne!(
                        ord(a, c),
                        Ordering::Greater,
                        "transitivity: {} <= {} <= {} but {} > {}",
                        a.metadata.name,
                        b.metadata.name,
                        c.metadata.name,
                        a.metadata.name,
                        c.metadata.name
                    );
                }
                if ord(a, b) == Ordering::Equal && ord(b, c) == Ordering::Equal {
                    assert_eq!(ord(a, c), Ordering::Equal, "equality must be transitive");
                }
            }
        }
    }
}
