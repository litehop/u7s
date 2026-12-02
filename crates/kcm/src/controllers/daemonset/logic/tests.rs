use super::*;
use crate::{
    controllers::daemonset::types::{DaemonSet, HASH_LABEL},
    time::parse_time,
};
use serde_json::json;

const NEW: &str = "h-new";
const OLD: &str = "h-old";

fn secs(n: i64) -> String {
    format!(
        "2026-01-01T{:02}:{:02}:{:02}Z",
        n / 3600,
        n / 60 % 60,
        n % 60
    )
}

fn epoch(n: i64) -> i64 {
    parse_time(&secs(0)).unwrap() + n
}

fn ns(at: i64) -> i64 {
    epoch(at) * NANOS
}

const NANOS: i64 = 1_000_000_000;

fn clock(at: i64) -> Clock {
    Clock {
        now_ns: ns(at),
        now: Instant::now(),
    }
}

fn daemon_set(strategy: Value, min_ready: i32) -> DaemonSet {
    serde_json::from_value(json!({
        "metadata": {"name": "ds", "namespace": "ns", "uid": "ds-uid", "generation": 2},
        "spec": {
            "minReadySeconds": min_ready,
            "selector": {"matchLabels": {"app": "x"}},
            "updateStrategy": strategy,
            "template": {"metadata": {"labels": {"app": "x"}},
                "spec": {"containers": [{"name": "c", "image": "i"}]}},
        },
        "status": {"observedGeneration": 1},
    }))
    .unwrap()
}

fn rolling(max_unavailable: Value, max_surge: Value) -> Value {
    json!({"type": "RollingUpdate",
        "rollingUpdate": {"maxUnavailable": max_unavailable, "maxSurge": max_surge}})
}

fn on_delete() -> Value {
    json!({"type": "OnDelete"})
}

struct P {
    name: String,
    node: Option<String>,
    pinned: Option<String>,
    hash: Option<&'static str>,
    created: i64,
    phase: &'static str,
    ready_at: Option<i64>,
    deleting: bool,
}

fn p(name: &str, node: &str) -> P {
    P {
        name: name.into(),
        node: Some(node.into()),
        pinned: None,
        hash: Some(NEW),
        created: 100,
        phase: "Running",
        ready_at: None,
        deleting: false,
    }
}

impl P {
    fn old(mut self) -> P {
        self.hash = Some(OLD);
        self
    }
    fn created(mut self, t: i64) -> P {
        self.created = t;
        self
    }
    fn ready(mut self, since: i64) -> P {
        self.ready_at = Some(since);
        self
    }
    fn phase(mut self, ph: &'static str) -> P {
        self.phase = ph;
        self
    }
    fn deleting(mut self) -> P {
        self.deleting = true;
        self
    }
    fn unscheduled_for(mut self, node: &str) -> P {
        self.node = None;
        self.pinned = Some(node.into());
        self
    }
    fn build(self) -> Arc<Pod> {
        let mut meta = json!({
            "name": self.name, "namespace": "ns", "uid": format!("uid-{}", self.name),
            "creationTimestamp": secs(self.created),
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "DaemonSet", "name": "ds",
                "uid": "ds-uid", "controller": true}],
            "labels": {"app": "x"},
        });
        if let Some(h) = self.hash {
            meta["labels"][HASH_LABEL] = json!(h);
        }
        if self.deleting {
            meta["deletionTimestamp"] = json!(secs(self.created + 1));
        }
        let mut spec = json!({});
        if let Some(n) = &self.node {
            spec["nodeName"] = json!(n);
        }
        if let Some(n) = &self.pinned {
            spec["affinity"] = json!({"nodeAffinity": {
                "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                    {"matchFields": [{"key": "metadata.name", "operator": "In", "values": [n]}]}]}}});
        }
        let conditions = match self.ready_at {
            Some(t) => json!([{"type": "Ready", "status": "True", "lastTransitionTime": secs(t)}]),
            None => json!([]),
        };
        Arc::new(
            serde_json::from_value(json!({
                "metadata": meta, "spec": spec,
                "status": {"phase": self.phase, "conditions": conditions},
            }))
            .unwrap(),
        )
    }
}

fn nodes(names: &[&str]) -> Vec<Arc<Node>> {
    names
        .iter()
        .map(|n| {
            Arc::new(serde_json::from_value(json!({"metadata": {"name": n}, "spec": {}})).unwrap())
        })
        .collect()
}

fn pods_by_node(pods: Vec<P>) -> NodePods {
    let all: Vec<_> = pods.into_iter().map(P::build).collect();
    group_by_node(&all, false)
}

fn constraints(ds: &DaemonSet) -> Constraints {
    Constraints::from_template(&serde_json::from_str(&ds.template).unwrap())
}

fn backoff() -> FailedBackoff {
    FailedBackoff::new(Duration::from_secs(1), Duration::from_secs(900))
}

fn plan_for(ds: &DaemonSet, node_list: &[&str], pods: Vec<P>, at: i64) -> Plan {
    manage(
        ds,
        NEW,
        &nodes(node_list),
        &constraints(ds),
        &pods_by_node(pods),
        clock(at),
        &mut backoff(),
    )
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

// ---- pod accounting -----------------------------------------------------------------------

#[test]
fn an_unscheduled_pod_counts_against_the_node_its_affinity_pins_it_to() {
    let pinned = p("a", "n1").unscheduled_for("n7").build();
    assert_eq!(
        target_node(&pinned),
        Some("n7"),
        "until the scheduler binds it, the pod must still occupy n7 or a second one is created"
    );
    assert_eq!(target_node(&p("b", "n2").build()), Some("n2"));
    let neither = serde_json::from_value::<Pod>(json!({
        "metadata": {"name": "x"}, "spec": {}}))
    .unwrap();
    assert_eq!(target_node(&neither), None);
    let ambiguous = serde_json::from_value::<Pod>(json!({
        "metadata": {"name": "x"}, "spec": {"affinity": {"nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                {"matchFields": [{"key": "metadata.name", "operator": "In", "values": ["a", "b"]}]}]}}}}
    })).unwrap();
    assert_eq!(
        target_node(&ambiguous),
        None,
        "a pod pinned to two nodes is not one of ours to place"
    );
}

#[test]
fn a_finished_pod_already_being_deleted_is_left_out_of_the_node_map() {
    let all = vec![
        p("done", "n1").phase("Succeeded").deleting().build(),
        p("live", "n2").build(),
    ];
    assert_eq!(
        group_by_node(&all, false).keys().collect::<Vec<_>>(),
        ["n2"]
    );
    assert_eq!(
        group_by_node(&all, true).len(),
        2,
        "history cleanup still needs the hash such a pod carries"
    );
}

#[test]
fn pods_sort_scheduled_first_then_oldest_then_name() {
    let mut v = vec![
        p("c", "n").created(5).build(),
        p("b", "n").created(5).build(),
        p("z", "n").unscheduled_for("n").created(1).build(),
        p("a", "n").created(9).build(),
    ];
    sort_pods(&mut v);
    let names: Vec<_> = v.iter().map(|p| p.metadata.name.to_string()).collect();
    assert_eq!(names, ["b", "c", "a", "z"]);
}

// ---- manage -------------------------------------------------------------------------------

#[test]
fn a_node_that_qualifies_and_has_no_pod_gets_one() {
    let ds = daemon_set(on_delete(), 0);
    let plan = plan_for(&ds, &["n1", "n2"], vec![p("a", "n1")], 200);
    assert_eq!(plan.create, ["n2"]);
    assert!(plan.delete.is_empty());
}

#[test]
fn a_pod_on_a_node_that_no_longer_qualifies_is_deleted_but_one_on_a_no_schedule_node_stays() {
    let mut ds = daemon_set(on_delete(), 0);
    ds.template =
        json!({"metadata": {"labels": {"app": "x"}}, "spec": {"nodeSelector": {"role": "w"}}})
            .to_string()
            .into();
    let mut ns = nodes(&["n1", "n2", "n3"]);
    let node = |name: &str, labels: Value, taints: Value| {
        Arc::new(
            serde_json::from_value::<Node>(json!({
            "metadata": {"name": name, "labels": labels}, "spec": {"taints": taints}}))
            .unwrap(),
        )
    };
    ns[0] = node("n1", json!({}), json!([]));
    ns[1] = node(
        "n2",
        json!({"role": "w"}),
        json!([{"key": "k", "effect": "NoSchedule"}]),
    );
    ns[2] = node(
        "n3",
        json!({"role": "w"}),
        json!([{"key": "k", "effect": "NoExecute"}]),
    );
    let pods = pods_by_node(vec![p("a", "n1"), p("b", "n2"), p("c", "n3")]);
    let plan = manage(
        &ds,
        NEW,
        &ns,
        &constraints(&ds),
        &pods,
        clock(200),
        &mut backoff(),
    );
    assert_eq!(
        sorted(plan.delete),
        ["a", "c"],
        "n1 lost its selector label and n3 evicts, but NoSchedule must not evict the running pod on n2"
    );
    assert!(plan.create.is_empty());
}

#[test]
fn excess_pods_on_a_node_are_pruned_keeping_the_oldest_scheduled_one() {
    let ds = daemon_set(on_delete(), 0);
    let plan = plan_for(
        &ds,
        &["n1"],
        vec![
            p("new", "n1").created(300),
            p("oldest", "n1").created(100),
            p("mid", "n1").created(200),
            p("pending", "n1").unscheduled_for("n1").created(50),
        ],
        400,
    );
    assert_eq!(sorted(plan.delete), ["mid", "new", "pending"]);
}

#[test]
fn a_succeeded_pod_is_deleted_so_the_node_gets_a_fresh_one() {
    let ds = daemon_set(on_delete(), 0);
    let plan = plan_for(&ds, &["n1"], vec![p("a", "n1").phase("Succeeded")], 200);
    assert_eq!(plan.delete, ["a"]);
}

#[test]
fn a_failed_pod_is_deleted_at_most_once_per_backoff_window() {
    let ds = daemon_set(on_delete(), 0);
    let mut bo = backoff();
    let start = Instant::now();
    let run = |bo: &mut FailedBackoff, at: Duration| {
        manage(
            &ds,
            NEW,
            &nodes(&["n1"]),
            &constraints(&ds),
            &pods_by_node(vec![p("a", "n1").phase("Failed")]),
            Clock {
                now_ns: 0,
                now: start + at,
            },
            bo,
        )
    };
    assert_eq!(run(&mut bo, Duration::ZERO).delete, ["a"]);
    let again = run(&mut bo, Duration::from_millis(100));
    assert!(
        again.delete.is_empty(),
        "a kubelet that rejects the pod every time would otherwise be hammered with replacements"
    );
    assert_eq!(
        again.requeue,
        Some(Duration::from_secs(1)),
        "the sync must come back when the backoff ends or the node is never retried"
    );
    assert_eq!(
        run(&mut bo, Duration::from_millis(1100)).delete,
        ["a"],
        "after the delay the failed pod is replaced"
    );
    assert_eq!(
        bo.delay(&backoff_key(&ds, "n1")),
        Duration::from_secs(2),
        "the delay doubles"
    );
}

#[test]
fn pods_stranded_on_a_node_that_no_longer_exists_are_deleted_only_if_unscheduled() {
    let ds = daemon_set(on_delete(), 0);
    let plan = plan_for(
        &ds,
        &["n1"],
        vec![
            p("pending", "x").unscheduled_for("gone"),
            p("bound", "gone2"),
        ],
        200,
    );
    assert_eq!(
        plan.delete,
        ["pending"],
        "a pod never bound to a vanished node can only be removed here; bound ones are pod GC's"
    );
    assert_eq!(plan.create, ["n1"]);
}

#[test]
fn without_surge_a_node_with_only_a_terminating_pod_waits_for_it_to_go() {
    let ds = daemon_set(rolling(1.into(), 0.into()), 0);
    let plan = plan_for(&ds, &["n1"], vec![p("a", "n1").deleting()], 200);
    assert_eq!(
        plan,
        Plan::default(),
        "two pods at once would violate maxSurge 0"
    );
}

#[test]
fn with_surge_a_node_with_only_a_terminating_pod_gets_its_replacement_at_once() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let plan = plan_for(&ds, &["n1"], vec![p("a", "n1").old().deleting()], 200);
    assert_eq!(plan.create, ["n1"]);
}

#[test]
fn surge_keeps_the_oldest_pod_of_each_revision_and_drops_the_rest() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let plan = plan_for(
        &ds,
        &["n1"],
        vec![
            p("new1", "n1").created(100),
            p("new2", "n1").created(110),
            p("old1", "n1").old().created(10).ready(11),
            p("old2", "n1").old().created(20).ready(21),
        ],
        1000,
    );
    assert_eq!(
        sorted(plan.delete),
        ["new2", "old2"],
        "the new pod is not ready so the ready old pod stays; only the extra of each kind goes"
    );
}

#[test]
fn surge_removes_the_old_pod_once_the_new_one_is_ready_and_available() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 15);
    let build = |new_ready_since: i64, now: i64| {
        plan_for(
            &ds,
            &["n1"],
            vec![
                p("new", "n1").created(100).ready(new_ready_since),
                p("old", "n1").old().created(10).ready(11),
            ],
            now,
        )
    };
    assert!(
        build(50, 60).delete.is_empty(),
        "ready for 10s of the 15s minReadySeconds: the old pod still serves"
    );
    assert_eq!(
        build(50, 70).delete,
        ["old"],
        "available for 20s: the old pod is redundant"
    );
}

#[test]
fn surge_replaces_an_old_pod_that_is_not_ready_even_before_the_new_one_is() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let plan = plan_for(
        &ds,
        &["n1"],
        vec![
            p("new", "n1").created(100),
            p("old", "n1").old().created(10),
        ],
        1000,
    );
    assert_eq!(plan.delete, ["old"]);
}

// ---- limits -----------------------------------------------------------------------------

fn limits_for(ds: &DaemonSet, node_list: &[&str]) -> Result<Limits, String> {
    limits(
        ds,
        &nodes(node_list),
        &constraints(ds),
        &mut NodePods::new(),
    )
}

#[test]
fn percentages_round_up_over_the_nodes_that_should_run_a_pod() {
    let ds = daemon_set(rolling("34%".into(), "10%".into()), 0);
    let l = limits_for(&ds, &["a", "b", "c", "d", "e"]).unwrap();
    assert_eq!((l.max_unavailable, l.max_surge, l.desired), (2, 1, 5));
}

#[test]
fn a_config_that_allows_neither_surge_nor_unavailability_is_treated_as_one_unavailable() {
    let ds = daemon_set(rolling(0.into(), 0.into()), 0);
    let l = limits_for(&ds, &["a", "b"]).unwrap();
    assert_eq!(
        (l.max_unavailable, l.max_surge),
        (1, 0),
        "otherwise the rollout could never delete the first old pod"
    );
    let none = limits_for(&ds, &[]).unwrap();
    assert_eq!(none.max_unavailable, 0, "no nodes, nothing to update");
}

#[test]
fn on_delete_never_surges_or_limits() {
    let ds = daemon_set(on_delete(), 0);
    let l = limits_for(&ds, &["a"]).unwrap();
    assert_eq!((l.max_unavailable, l.max_surge), (1, 0));
    assert!(!surge_count(&ds, 1).is_ok_and(|n| n > 0));
}

#[test]
fn a_rolling_update_without_max_unavailable_is_an_error_not_a_silent_default() {
    let ds = daemon_set(
        json!({"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 1}}),
        0,
    );
    assert!(limits_for(&ds, &["a"]).is_err());
    let bad = daemon_set(rolling("lots".into(), 0.into()), 0);
    assert!(
        limits_for(&bad, &["a"]).is_err(),
        "unparseable percentages must surface"
    );
}

#[test]
fn limits_add_an_empty_slot_for_every_qualifying_node_without_a_pod() {
    let ds = daemon_set(rolling(1.into(), 0.into()), 0);
    let mut map = pods_by_node(vec![p("a", "n1")]);
    limits(&ds, &nodes(&["n1", "n2"]), &constraints(&ds), &mut map).unwrap();
    assert!(
        map["n2"].is_empty(),
        "n2 counts as an unavailable node while it has no pod"
    );
}

// ---- rolling update -----------------------------------------------------------------------

fn roll(ds: &DaemonSet, node_list: &[&str], pods: Vec<P>, at: i64) -> Result<Plan, String> {
    let mut map = pods_by_node(pods);
    let lim = limits(ds, &nodes(node_list), &constraints(ds), &mut map)?;
    let known: Vec<String> = node_list.iter().map(|s| s.to_string()).collect();
    rolling_update(ds, NEW, &map, &lim, ns(at), |n| {
        known.iter().any(|k| k == n).then_some(true)
    })
}

#[test]
fn rolling_update_deletes_old_available_pods_up_to_max_unavailable() {
    let ds = daemon_set(rolling(2.into(), 0.into()), 0);
    let plan = roll(
        &ds,
        &["n1", "n2", "n3", "n4"],
        (1..=4)
            .map(|i| p(&format!("p{i}"), &format!("n{i}")).old().ready(1))
            .collect(),
        100,
    )
    .unwrap();
    assert_eq!(
        plan.delete,
        ["p1", "p2"],
        "never more than maxUnavailable pods at once"
    );
}

#[test]
fn an_already_unavailable_node_uses_up_the_unavailability_budget() {
    let ds = daemon_set(rolling(1.into(), 0.into()), 0);
    let plan = roll(
        &ds,
        &["n1", "n2", "n3"],
        vec![
            p("a", "n1").old().ready(1),
            p("b", "n2").old(),
            p("c", "n3").old().ready(1),
        ],
        100,
    )
    .unwrap();
    assert_eq!(
        plan.delete,
        ["b"],
        "the unready old pod is replaced at once and consumes the budget, so no healthy pod is taken down with it"
    );
}

#[test]
fn a_new_pod_that_is_not_yet_available_blocks_the_next_replacement() {
    let ds = daemon_set(rolling(1.into(), 0.into()), 0);
    let plan = roll(
        &ds,
        &["n1", "n2"],
        vec![p("new", "n1"), p("old", "n2").old().ready(1)],
        100,
    )
    .unwrap();
    assert!(
        plan.delete.is_empty(),
        "otherwise a crash-looping new revision would take every node's pod down"
    );
}

#[test]
fn a_node_without_a_pod_counts_as_unavailable_for_the_budget() {
    let ds = daemon_set(rolling(1.into(), 0.into()), 0);
    let plan = roll(&ds, &["n1", "n2"], vec![p("old", "n1").old().ready(1)], 100).unwrap();
    assert!(plan.delete.is_empty());
}

#[test]
fn a_node_with_excess_pods_is_left_for_manage_and_counts_as_unavailable() {
    let ds = daemon_set(rolling(1.into(), 0.into()), 0);
    let plan = roll(
        &ds,
        &["n1", "n2"],
        vec![
            p("x", "n1").old().ready(1),
            p("y", "n1").old().ready(1),
            p("z", "n2").old().ready(1),
        ],
        100,
    )
    .unwrap();
    assert!(plan.delete.is_empty());
}

#[test]
fn surge_creates_beside_old_pods_up_to_max_surge_and_replaces_unready_ones_freely() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let plan = roll(
        &ds,
        &["n1", "n2", "n3"],
        vec![
            p("a", "n1").old().ready(1),
            p("b", "n2").old().ready(1),
            p("c", "n3").old(),
        ],
        100,
    )
    .unwrap();
    assert_eq!(
        sorted(plan.create),
        ["n1", "n3"],
        "n3's old pod is unavailable so its replacement is free; one more surge slot goes to n1"
    );
    assert!(plan.delete.is_empty());
}

#[test]
fn surge_stops_creating_while_the_surged_pods_are_still_becoming_available() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let plan = roll(
        &ds,
        &["n1", "n2"],
        vec![
            p("new", "n1"),
            p("old1", "n1").old().ready(1),
            p("old2", "n2").old().ready(1),
        ],
        100,
    )
    .unwrap();
    assert!(
        plan.create.is_empty(),
        "the one surge slot is still occupied"
    );
    assert!(plan.delete.is_empty());
}

#[test]
fn surge_deletes_the_old_pod_when_the_new_one_on_that_node_is_available() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let plan = roll(
        &ds,
        &["n1"],
        vec![p("new", "n1").ready(1), p("old", "n1").old().ready(1)],
        100,
    )
    .unwrap();
    assert_eq!(plan.delete, ["old"]);
}

#[test]
fn surge_removes_a_pod_from_a_node_that_no_longer_qualifies_only_when_coverage_allows() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let mut map = pods_by_node(vec![
        p("keep", "n1").old().ready(1),
        p("stale", "n2").old().ready(1),
    ]);
    let ns_list = nodes(&["n1", "n2"]);
    let lim = limits(&ds, &ns_list, &constraints(&ds), &mut map).unwrap();
    assert_eq!(lim.desired, 2);
    let moving = |n: &str| Some(n == "n1");
    let plan = rolling_update(&ds, NEW, &map, &lim, ns(100), moving).unwrap();
    assert!(
        plan.delete.is_empty(),
        "two available pods for two desired: deleting n2's would leave a pod short while n1's is still old"
    );

    let map = pods_by_node(vec![
        p("keep", "n1").old().ready(1),
        p("extra", "n2").old().ready(1),
        p("extra2", "n3").old().ready(1),
    ]);
    let lim = Limits {
        max_surge: 1,
        max_unavailable: 0,
        desired: 2,
    };
    let plan = rolling_update(&ds, NEW, &map, &lim, ns(100), |n| {
        Some(n == "n1" || n == "n2")
    })
    .unwrap();
    assert_eq!(
        plan.delete,
        ["extra2"],
        "three available against two desired frees exactly one pod from the node that stopped qualifying"
    );
}

#[test]
fn surge_errors_when_a_pods_node_is_missing_from_the_cache() {
    let ds = daemon_set(rolling(0.into(), 1.into()), 0);
    let map = pods_by_node(vec![p("a", "ghost").old().ready(1)]);
    let lim = Limits {
        max_surge: 1,
        max_unavailable: 0,
        desired: 1,
    };
    let err = rolling_update(&ds, NEW, &map, &lim, ns(100), |_| None).unwrap_err();
    assert!(err.contains("ghost"), "{err}");
}

// ---- status -----------------------------------------------------------------------------

#[test]
fn status_counts_scheduled_ready_available_updated_and_misscheduled() {
    let mut ds = daemon_set(rolling(1.into(), 0.into()), 10);
    ds.template =
        json!({"metadata": {"labels": {"app": "x"}}, "spec": {"nodeSelector": {"role": "w"}}})
            .to_string()
            .into();
    let node = |name: &str, role: &str| {
        Arc::new(
            serde_json::from_value::<Node>(json!({
            "metadata": {"name": name, "labels": {"role": role}}, "spec": {}}))
            .unwrap(),
        )
    };
    let ns_list = vec![
        node("n1", "w"),
        node("n2", "w"),
        node("n3", "w"),
        node("n4", "w"),
        node("n5", "x"),
    ];
    let pods = pods_by_node(vec![
        p("a", "n1").ready(0),
        p("b", "n2").old().ready(95),
        p("c", "n3"),
        p("stray", "n5"),
    ]);
    let s = status_counts(&ds, NEW, &ns_list, &constraints(&ds), &pods, ns(100));
    assert_eq!(
        (
            s.desired_number_scheduled,
            s.current_number_scheduled,
            s.number_misscheduled,
            s.number_ready,
            s.number_available,
            s.number_unavailable,
            s.updated_number_scheduled
        ),
        (4, 3, 1, 2, 1, 3, 2),
        "n4 has no pod; n5 does not qualify but runs one; b is ready for 5 of 10 seconds"
    );
    assert_eq!(
        s.observed_generation, 1,
        "the caller decides when to advance the generation"
    );
}

#[test]
fn only_the_oldest_pod_of_a_node_is_counted_in_status() {
    let ds = daemon_set(on_delete(), 0);
    let pods = pods_by_node(vec![
        p("young", "n1").created(500).ready(1),
        p("elder", "n1").old().created(10),
    ]);
    let s = status_counts(
        &ds,
        NEW,
        &nodes(&["n1"]),
        &constraints(&ds),
        &pods,
        ns(1000),
    );
    assert_eq!((s.number_ready, s.updated_number_scheduled), (0, 0));
}

#[test]
fn status_is_written_only_when_counts_change_or_a_new_generation_was_processed() {
    let ds = daemon_set(on_delete(), 0);
    let mut caught_up = ds.clone();
    caught_up.status.observed_generation = 2;
    assert!(
        !status_needs_write(&caught_up, &caught_up.status.clone(), true),
        "an idle sync must not write"
    );
    assert!(
        !status_needs_write(&ds, &ds.status.clone(), false),
        "a sync that did not process the new generation must not claim it did"
    );
    assert!(status_needs_write(&ds, &ds.status.clone(), true));
    let mut changed = caught_up.status.clone();
    changed.number_ready = 1;
    assert!(status_needs_write(&caught_up, &changed, false));
}

#[test]
fn node_events_wake_a_daemon_set_only_when_it_has_something_to_do() {
    let cases = [
        (
            (true, true),
            0,
            0,
            true,
            "a node that now qualifies needs its pod",
        ),
        (
            (true, true),
            1,
            0,
            false,
            "qualifies and already has its pod",
        ),
        (
            (false, false),
            1,
            0,
            true,
            "no longer qualifies: the pod must go",
        ),
        (
            (false, true),
            1,
            0,
            false,
            "NoSchedule keeps the running pod",
        ),
        ((false, true), 0, 0, false, "nothing to place"),
        (
            (true, true),
            1,
            2,
            true,
            "misscheduled pods may have recovered",
        ),
    ];
    for (run, pods, miss, want, why) in cases {
        assert_eq!(node_update_wakes(run, pods, miss), want, "{why}");
    }
}

// ---- backoff ----------------------------------------------------------------------------

#[test]
fn failed_pod_backoff_doubles_to_its_cap_and_resets_after_quiet() {
    let mut b = FailedBackoff::new(Duration::from_secs(1), Duration::from_secs(8));
    let t0 = Instant::now();
    let mut at = t0;
    let mut seen = Vec::new();
    for _ in 0..6 {
        b.next("k", at);
        seen.push(b.delay("k").as_secs());
        at += Duration::from_secs(1);
    }
    assert_eq!(seen, [1, 2, 4, 8, 8, 8]);
    assert!(b.in_backoff("k", at));
    let later = at + Duration::from_secs(17);
    assert!(
        !b.in_backoff("k", later),
        "quiet for twice the cap forgets the node"
    );
    b.next("k", later);
    assert_eq!(b.delay("k"), Duration::from_secs(1));
}

// ---- history ----------------------------------------------------------------------------

fn revision(
    name: &str,
    rev: i64,
    template: Option<&Value>,
    hash: Option<&str>,
) -> Arc<ControllerRevision> {
    let mut v = json!({
        "metadata": {"name": name, "namespace": "ns", "uid": format!("u-{name}"),
            "labels": {}, "ownerReferences": [{"apiVersion": "apps/v1", "kind": "DaemonSet",
                "name": "ds", "uid": "ds-uid", "controller": true}]},
        "revision": rev,
    });
    if let Some(h) = hash {
        v["metadata"]["labels"][HASH_LABEL] = json!(h);
    }
    if let Some(t) = template {
        let mut t = t.clone();
        t["$patch"] = json!("replace");
        v["data"] = json!({"spec": {"template": t}});
    }
    Arc::new(serde_json::from_value(v).unwrap())
}

fn tmpl(image: &str) -> Value {
    json!({"metadata": {"labels": {"app": "x"}}, "spec": {"containers": [{"name": "c", "image": image}]}})
}

#[test]
fn a_revision_matches_the_daemon_set_despite_go_serialisation_noise() {
    let ds_template = tmpl("img");
    let go_style = json!({
        "metadata": {"creationTimestamp": null, "labels": {"app": "x"}},
        "spec": {"hostNetwork": false, "containers": [{"name": "c", "image": "img", "resources": {}}]},
    });
    let h = revision("ds-1", 1, Some(&go_style), Some("1"));
    assert_eq!(
        h.template.as_deref(),
        Some(&*logic_canonical(&ds_template)),
        "kubectl rollout undo round-trips the template through typed Go structs; that must not look like a new revision"
    );
    let (cur, old) = partition(
        vec![h, revision("ds-2", 2, Some(&tmpl("other")), Some("2"))],
        &logic_canonical(&ds_template),
    );
    assert_eq!((cur.len(), old.len()), (1, 1));
}

fn logic_canonical(t: &Value) -> Box<str> {
    canonical_template(t)
}

#[test]
fn a_revision_without_a_template_never_matches() {
    let (cur, old) = partition(
        vec![revision("ds-1", 1, None, Some("1"))],
        &logic_canonical(&tmpl("i")),
    );
    assert_eq!((cur.len(), old.len()), (0, 1));
}

#[test]
fn among_duplicate_current_revisions_the_highest_wins_and_the_last_wins_ties() {
    let t = tmpl("i");
    let a = revision("a", 3, Some(&t), Some("a"));
    let b = revision("b", 5, Some(&t), Some("b"));
    let c = revision("c", 5, Some(&t), Some("c"));
    assert_eq!(keep_current(&[a.clone(), b.clone()]).unwrap().name, "b");
    assert_eq!(keep_current(&[b, c, a]).unwrap().name, "c");
    assert!(keep_current(&[]).is_none());
    assert_eq!(max_revision(&[]), 0);
}

#[test]
fn history_cleanup_deletes_the_oldest_beyond_the_limit_but_never_one_a_pod_uses() {
    let old: Vec<_> = (1..=5)
        .map(|i| {
            revision(
                &format!("r{i}"),
                i,
                Some(&tmpl(&i.to_string())),
                Some(&format!("h{i}")),
            )
        })
        .collect();
    let live: HashSet<String> = ["h1".to_string()].into();
    assert_eq!(
        cleanup_victims(&old, &live, 2),
        ["r2", "r3", "r4"],
        "r1 is the oldest but running pods still carry its hash, so rollback and status need it"
    );
    assert!(cleanup_victims(&old, &HashSet::new(), 10).is_empty());
    assert_eq!(cleanup_victims(&old, &HashSet::new(), 0).len(), 5);
}

#[test]
fn live_hashes_come_from_every_pod_label_including_terminal_ones() {
    let map = group_by_node(
        &[
            p("a", "n1").build(),
            p("b", "n2").old().phase("Failed").deleting().build(),
        ],
        true,
    );
    assert_eq!(
        live_hashes(&map),
        HashSet::from([NEW.to_string(), OLD.to_string()])
    );
}

#[test]
fn the_revision_carries_a_restoring_patch_the_hash_label_and_an_owner() {
    let ds = daemon_set(on_delete(), 0);
    let t: Value = serde_json::from_str(&ds.template).unwrap();
    let body = revision_body(&ds, &t, "abc123", 4).unwrap();
    assert_eq!(body["metadata"]["name"], "ds-abc123");
    assert_eq!(body["metadata"]["labels"][HASH_LABEL], "abc123");
    assert_eq!(
        body["metadata"]["labels"]["app"], "x",
        "the template's labels make the revision selectable by the DaemonSet's selector"
    );
    assert_eq!(body["data"]["spec"]["template"]["$patch"], "replace");
    let data = &body["data"]["spec"]["template"];
    assert_eq!(
        data["spec"]["containers"][0]["resources"],
        json!({}),
        "Go's daemon.Match compares bytes with its own marshalling, which emits an empty resources \
         per container; without it the e2e suite finds no current revision"
    );
    assert!(
        data["metadata"].get("creationTimestamp").is_none(),
        "Go (1.37 types) omits the zero creationTimestamp"
    );
    assert_eq!(body["revision"], 4);
    assert_eq!(body["metadata"]["ownerReferences"][0]["uid"], "ds-uid");
    assert_eq!(body["metadata"]["ownerReferences"][0]["controller"], true);
    let decoded: ControllerRevision = serde_json::from_value(body).unwrap();
    assert_eq!(
        decoded.template.as_deref(),
        Some(&*logic_canonical(&t)),
        "a revision this controller wrote must match the template it was written from"
    );
}

#[test]
fn a_long_daemon_set_name_still_yields_a_valid_revision_name() {
    let long = "d".repeat(253);
    let n = revision_name(&long, "abc123");
    assert!(n.len() <= 253 && n.ends_with("-abc123"));
}

// ---- pods ---------------------------------------------------------------------------------

#[test]
fn the_created_pod_is_pinned_labelled_tolerant_and_owned() {
    let mut ds = daemon_set(on_delete(), 0);
    ds.annotations.insert(
        "deprecated.daemonset.template.generation".into(),
        "3".into(),
    );
    let t = json!({"metadata": {"labels": {"app": "x"}, "annotations": {"a": "b"}},
        "spec": {"containers": [{"name": "c", "image": "i"}],
            "tolerations": [{"key": "mine", "operator": "Exists"}]}});
    let c = Constraints::from_template(&t);
    let pod = pod_body(&ds, &t, &c, "hh", "n7").unwrap();
    assert_eq!(pod["metadata"]["generateName"], "ds-");
    assert_eq!(pod["metadata"]["labels"][HASH_LABEL], "hh");
    assert_eq!(pod["metadata"]["labels"][TEMPLATE_GENERATION_LABEL], "3");
    assert_eq!(pod["metadata"]["labels"]["app"], "x");
    assert_eq!(pod["metadata"]["annotations"]["a"], "b");
    assert_eq!(pod["metadata"]["ownerReferences"][0]["name"], "ds");
    let tols = pod["spec"]["tolerations"].as_array().unwrap();
    assert!(tols.iter().any(|t| t["key"] == "mine"));
    assert!(
        tols.iter()
            .any(|t| t["key"] == "node.kubernetes.io/unschedulable" && t["effect"] == "NoSchedule"),
        "a cordoned node must still admit the daemon pod"
    );
    assert_eq!(
        pod["spec"]["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
            ["nodeSelectorTerms"][0]["matchFields"][0]["values"][0],
        "n7"
    );
    assert!(pod_body(&ds, &json!({"metadata": {}}), &c, "hh", "n").is_err());
}

#[test]
fn a_pod_is_current_if_its_hash_or_template_generation_matches() {
    let by_hash = p("a", "n").build();
    assert!(is_updated(&by_hash, NEW, None));
    assert!(!is_updated(&by_hash, "other", None));
    assert!(
        !is_updated(&by_hash, "", None),
        "an empty hash matches nothing"
    );
    let mut v = serde_json::to_value(json!({
        "metadata": {"name": "g", "labels": {TEMPLATE_GENERATION_LABEL: "3"}}, "spec": {}}))
    .unwrap();
    v["metadata"]["namespace"] = json!("ns");
    let by_gen: Pod = serde_json::from_value(v).unwrap();
    assert!(is_updated(&by_gen, NEW, Some(3)));
    assert!(!is_updated(&by_gen, NEW, Some(4)));
    assert!(!is_updated(&by_gen, NEW, None));
}

// ---- eligibility x strategy ---------------------------------------------------------------

struct Case {
    name: &'static str,
    template_spec: Value,
    labels: Value,
    taints: Value,
    runs: bool,
    keeps_pod: bool,
}

fn case(
    name: &'static str,
    template_spec: Value,
    labels: Value,
    taints: Value,
    runs: bool,
    keeps_pod: bool,
) -> Case {
    Case {
        name,
        template_spec,
        labels,
        taints,
        runs,
        keeps_pod,
    }
}

#[test]
fn every_eligibility_predicate_places_and_evicts_the_same_under_every_update_strategy() {
    let sel = json!({"nodeSelector": {"role": "w"}});
    let no_sched = json!([{"key": "k", "effect": "NoSchedule"}]);
    let no_exec = json!([{"key": "k", "effect": "NoExecute"}]);
    let cases = [
        case(
            "node selector matches",
            sel.clone(),
            json!({"role": "w"}),
            json!([]),
            true,
            true,
        ),
        case(
            "node selector mismatches",
            sel,
            json!({}),
            json!([]),
            false,
            false,
        ),
        case(
            "untolerated NoSchedule taint",
            json!({}),
            json!({}),
            no_sched,
            false,
            true,
        ),
        case(
            "untolerated NoExecute taint",
            json!({}),
            json!({}),
            no_exec.clone(),
            false,
            false,
        ),
        case(
            "tolerated NoExecute taint",
            json!({"tolerations": [{"key": "k", "operator": "Exists"}]}),
            json!({}),
            no_exec,
            true,
            true,
        ),
        case(
            "default toleration covers the unschedulable taint",
            json!({}),
            json!({}),
            json!([{"key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule"}]),
            true,
            true,
        ),
        case(
            "default toleration covers not-ready NoExecute",
            json!({}),
            json!({}),
            json!([{"key": "node.kubernetes.io/not-ready", "effect": "NoExecute"}]),
            true,
            true,
        ),
    ];
    let strategies = [
        ("RollingUpdate", rolling(1.into(), 0.into())),
        ("RollingUpdate+surge", rolling(0.into(), 1.into())),
        ("OnDelete", on_delete()),
    ];
    for (sname, strategy) in strategies {
        for c in &cases {
            let mut ds = daemon_set(strategy.clone(), 0);
            let mut spec = c.template_spec.clone();
            spec["containers"] = json!([{"name": "c", "image": "i"}]);
            ds.template = json!({"metadata": {"labels": {"app": "x"}}, "spec": spec})
                .to_string()
                .into();
            let node = Arc::new(
                serde_json::from_value::<Node>(json!({
                    "metadata": {"name": "n1", "labels": c.labels},
                    "spec": {"taints": c.taints}}))
                .unwrap(),
            );
            let node_list = vec![node];
            let ctx = format!("{sname} / {}", c.name);
            let empty = manage(
                &ds,
                NEW,
                &node_list,
                &constraints(&ds),
                &NodePods::new(),
                clock(200),
                &mut backoff(),
            );
            assert_eq!(
                !empty.create.is_empty(),
                c.runs,
                "{ctx}: a daemon pod is created exactly where the node qualifies"
            );
            let with_pod = manage(
                &ds,
                NEW,
                &node_list,
                &constraints(&ds),
                &pods_by_node(vec![p("a", "n1")]),
                clock(200),
                &mut backoff(),
            );
            assert_eq!(
                !with_pod.delete.is_empty(),
                !c.keeps_pod,
                "{ctx}: a running pod is evicted only when the node selector or a NoExecute taint rejects it"
            );
            if sname == "OnDelete" || !c.runs {
                continue;
            }
            let mut map = pods_by_node(vec![p("old", "n1").old().ready(1)]);
            let lim = limits(&ds, &node_list, &constraints(&ds), &mut map).unwrap();
            let plan = rolling_update(&ds, NEW, &map, &lim, ns(100), |_| Some(true)).unwrap();
            let replaced = if sname == "RollingUpdate" {
                !plan.delete.is_empty()
            } else {
                !plan.create.is_empty()
            };
            assert!(
                replaced,
                "{ctx}: an old pod on a qualifying node is rolled to the new revision"
            );
        }
    }
}
