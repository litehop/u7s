use super::*;
use serde_json::json;

fn node(name: &str, labels: Value, taints: Value) -> Node {
    serde_json::from_value(json!({
        "metadata": {"name": name, "labels": labels},
        "spec": {"taints": taints},
    }))
    .unwrap()
}

fn plain() -> Node {
    node("n1", json!({"zone": "a", "disk": "10"}), json!([]))
}

fn tainted(taints: Value) -> Node {
    node("n1", json!({}), taints)
}

fn constraints(spec: Value) -> Constraints {
    Constraints::from_template(&json!({"spec": spec}))
}

fn affinity(terms: Value) -> Value {
    json!({"affinity": {"nodeAffinity": {
        "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": terms}}}})
}

fn expr(key: &str, op: &str, values: &[&str]) -> Value {
    json!({"key": key, "operator": op, "values": values})
}

fn runs(c: &Constraints, n: &Node) -> (bool, bool) {
    c.node_should_run(n)
}

const BOTH: (bool, bool) = (true, true);
const NEITHER: (bool, bool) = (false, false);

#[test]
fn a_template_without_constraints_runs_everywhere() {
    assert_eq!(runs(&constraints(json!({})), &plain()), BOTH);
}

#[test]
fn node_name_pins_the_pod_to_that_node_only() {
    assert_eq!(
        runs(&constraints(json!({"nodeName": "n1"})), &plain()),
        BOTH
    );
    assert_eq!(
        runs(&constraints(json!({"nodeName": "other"})), &plain()),
        NEITHER,
        "a DaemonSet naming another node must not put pods here nor keep ones already here"
    );
}

#[test]
fn node_selector_needs_every_label() {
    let ok = constraints(json!({"nodeSelector": {"zone": "a"}}));
    let wrong_value = constraints(json!({"nodeSelector": {"zone": "b"}}));
    let missing = constraints(json!({"nodeSelector": {"zone": "a", "rack": "1"}}));
    assert_eq!(runs(&ok, &plain()), BOTH);
    assert_eq!(runs(&wrong_value, &plain()), NEITHER);
    assert_eq!(
        runs(&missing, &plain()),
        NEITHER,
        "a selector on a label the node lacks must exclude it, or the pod would sit Pending"
    );
}

#[test]
fn required_affinity_operators() {
    let cases = [
        ("In match", expr("zone", "In", &["a", "b"]), true),
        ("In miss", expr("zone", "In", &["b"]), false),
        ("In on absent label", expr("rack", "In", &["1"]), false),
        ("NotIn other value", expr("zone", "NotIn", &["b"]), true),
        ("NotIn same value", expr("zone", "NotIn", &["a"]), false),
        (
            "NotIn absent label matches",
            expr("rack", "NotIn", &["1"]),
            true,
        ),
        ("Exists present", expr("zone", "Exists", &[]), true),
        ("Exists absent", expr("rack", "Exists", &[]), false),
        (
            "DoesNotExist absent",
            expr("rack", "DoesNotExist", &[]),
            true,
        ),
        (
            "DoesNotExist present",
            expr("zone", "DoesNotExist", &[]),
            false,
        ),
        ("Gt below", expr("disk", "Gt", &["5"]), true),
        ("Gt equal", expr("disk", "Gt", &["10"]), false),
        ("Lt above", expr("disk", "Lt", &["20"]), true),
        ("Lt equal", expr("disk", "Lt", &["10"]), false),
        ("Gt on non-numeric label", expr("zone", "Gt", &["1"]), false),
        ("Gt on absent label", expr("rack", "Gt", &["1"]), false),
    ];
    for (name, req, want) in cases {
        let c = constraints(affinity(json!([{"matchExpressions": [req]}])));
        assert_eq!(runs(&c, &plain()).0, want, "{name}");
        assert_eq!(runs(&c, &plain()).1, want, "{name}: continue follows run");
    }
}

#[test]
fn affinity_terms_are_ored_and_expressions_within_a_term_anded() {
    let both = constraints(affinity(json!([{"matchExpressions": [
        expr("zone", "In", &["a"]), expr("disk", "Gt", &["50"])]}])));
    assert_eq!(
        runs(&both, &plain()),
        NEITHER,
        "one failing requirement fails the term"
    );
    let either = constraints(affinity(json!([
        {"matchExpressions": [expr("zone", "In", &["b"])]},
        {"matchExpressions": [expr("disk", "Lt", &["50"])]},
    ])));
    assert_eq!(
        runs(&either, &plain()),
        BOTH,
        "any matching term admits the node"
    );
}

#[test]
fn match_fields_selects_nodes_by_name() {
    let by_name = |op: &str, v: &str| {
        constraints(affinity(json!([{"matchFields": [
            {"key": "metadata.name", "operator": op, "values": [v]}]}])))
    };
    assert_eq!(runs(&by_name("In", "n1"), &plain()), BOTH);
    assert_eq!(runs(&by_name("In", "n2"), &plain()), NEITHER);
    assert_eq!(runs(&by_name("NotIn", "n2"), &plain()), BOTH);
    assert_eq!(runs(&by_name("NotIn", "n1"), &plain()), NEITHER);
}

#[test]
fn an_empty_or_unparseable_term_matches_nothing_but_leaves_other_terms_working() {
    let empty = constraints(affinity(json!([{}])));
    assert_eq!(
        runs(&empty, &plain()),
        NEITHER,
        "a required selector with only an empty term selects no node"
    );
    let no_terms = constraints(affinity(json!([])));
    assert_eq!(runs(&no_terms, &plain()), NEITHER);
    let bad_then_good = constraints(affinity(json!([
        {"matchExpressions": [expr("zone", "Wat", &["a"])]},
        {"matchExpressions": [expr("zone", "In", &["a"])]},
    ])));
    assert_eq!(
        runs(&bad_then_good, &plain()),
        BOTH,
        "a malformed term is skipped, as upstream reports its error only when nothing matches"
    );
    let bad_only = constraints(affinity(json!([
        {"matchExpressions": [expr("zone", "In", &[])]}])));
    assert_eq!(
        runs(&bad_only, &plain()),
        NEITHER,
        "In with no values never matches"
    );
}

#[test]
fn node_selector_and_affinity_must_both_hold() {
    let mut spec = affinity(json!([{"matchExpressions": [expr("zone", "In", &["a"])]}]));
    spec["nodeSelector"] = json!({"disk": "99"});
    assert_eq!(runs(&constraints(spec), &plain()), NEITHER);
}

fn taint(key: &str, value: &str, effect: &str) -> Value {
    json!({"key": key, "value": value, "effect": effect})
}

#[test]
fn an_untolerated_no_schedule_taint_blocks_new_pods_but_not_running_ones() {
    let c = constraints(json!({}));
    assert_eq!(
        runs(&c, &tainted(json!([taint("dedicated", "gpu", "NoSchedule")]))),
        (false, true),
        "NoSchedule only keeps new pods away; evicting the running daemon pod would be a regression"
    );
}

#[test]
fn an_untolerated_no_execute_taint_evicts_the_running_pod_too() {
    let c = constraints(json!({}));
    assert_eq!(
        runs(
            &c,
            &tainted(json!([taint("dedicated", "gpu", "NoExecute")]))
        ),
        NEITHER
    );
}

#[test]
fn prefer_no_schedule_never_blocks_a_daemon_pod() {
    let c = constraints(json!({}));
    assert_eq!(
        runs(
            &c,
            &tainted(json!([taint("soft", "x", "PreferNoSchedule")]))
        ),
        BOTH
    );
}

#[test]
fn tolerations_match_by_key_value_operator_and_effect() {
    let taints = tainted(json!([taint("dedicated", "gpu", "NoSchedule")]));
    let tol = |t: Value| runs(&constraints(json!({"tolerations": [t]})), &taints);
    assert_eq!(
        tol(json!({"key": "dedicated", "value": "gpu", "effect": "NoSchedule"})),
        BOTH
    );
    assert_eq!(
        tol(
            json!({"key": "dedicated", "operator": "Equal", "value": "cpu", "effect": "NoSchedule"})
        ),
        (false, true),
        "Equal compares the value"
    );
    assert_eq!(tol(json!({"key": "dedicated", "operator": "Exists"})), BOTH);
    assert_eq!(
        tol(json!({"operator": "Exists"})),
        BOTH,
        "an empty key with Exists tolerates every taint"
    );
    assert_eq!(
        tol(json!({"key": "dedicated", "operator": "Exists", "effect": "NoExecute"})),
        (false, true),
        "a toleration for another effect does not tolerate"
    );
    assert_eq!(
        tol(json!({"key": "dedicated", "operator": "Lt", "value": "9"})),
        (false, true),
        "comparison operators are an alpha gate, off by default upstream"
    );
}

#[test]
fn daemon_pods_tolerate_node_condition_taints_by_default() {
    let c = constraints(json!({}));
    for (key, effect) in [
        ("node.kubernetes.io/not-ready", "NoExecute"),
        ("node.kubernetes.io/unreachable", "NoExecute"),
        ("node.kubernetes.io/disk-pressure", "NoSchedule"),
        ("node.kubernetes.io/memory-pressure", "NoSchedule"),
        ("node.kubernetes.io/pid-pressure", "NoSchedule"),
        ("node.kubernetes.io/unschedulable", "NoSchedule"),
    ] {
        assert_eq!(
            runs(&c, &tainted(json!([taint(key, "", effect)]))),
            BOTH,
            "{key}: a cordoned or unhealthy node must still run its daemon pod"
        );
    }
}

#[test]
fn network_unavailable_is_tolerated_only_with_host_network() {
    let t = tainted(json!([taint(
        "node.kubernetes.io/network-unavailable",
        "",
        "NoSchedule"
    )]));
    assert_eq!(
        runs(&constraints(json!({})), &t),
        (false, true),
        "an ordinary pod needs the network, so it waits for it"
    );
    assert_eq!(
        runs(&constraints(json!({"hostNetwork": true})), &t),
        BOTH,
        "the CNI daemon that clears the taint runs on the host network and must start first"
    );
}

#[test]
fn a_default_toleration_replaces_a_user_one_of_the_same_identity() {
    let user = Toleration {
        key: "node.kubernetes.io/not-ready".into(),
        operator: "Exists".into(),
        effect: "NoExecute".into(),
        toleration_seconds: Some(30),
        ..Toleration::default()
    };
    let merged = with_default_tolerations(vec![user], false);
    let t = merged
        .iter()
        .filter(|t| t.key == "node.kubernetes.io/not-ready")
        .collect::<Vec<_>>();
    assert_eq!(t.len(), 1);
    assert_eq!(
        t[0].toleration_seconds, None,
        "a daemon pod must not be evicted after tolerationSeconds when the node turns not ready"
    );
}

#[test]
fn user_tolerations_survive_next_to_the_defaults() {
    let c = constraints(json!({"tolerations": [{"key": "mine", "operator": "Exists"}]}));
    assert!(c.tolerations().iter().any(|t| t.key == "mine"));
    assert_eq!(c.tolerations().len(), 7);
}

#[test]
fn heartbeats_do_not_count_as_node_changes_but_labels_and_taints_do() {
    let base = node(
        "n1",
        json!({"a": "1"}),
        json!([taint("k", "v", "NoSchedule")]),
    );
    let mut beat: Node = base.clone();
    beat.status = Some(
        serde_json::from_value(json!({"conditions": [{"type": "Ready", "status": "True"}]}))
            .unwrap(),
    );
    assert!(!scheduling_inputs_changed(&base, &beat));
    let relabelled = node(
        "n1",
        json!({"a": "2"}),
        json!([taint("k", "v", "NoSchedule")]),
    );
    assert!(scheduling_inputs_changed(&base, &relabelled));
    let retainted = node(
        "n1",
        json!({"a": "1"}),
        json!([taint("k", "v", "NoExecute")]),
    );
    assert!(
        scheduling_inputs_changed(&base, &retainted),
        "a taint effect change decides whether the pod is evicted"
    );
}

#[test]
fn pinning_replaces_required_terms_and_keeps_the_rest_of_the_affinity() {
    let mut spec = json!({"affinity": {
        "nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {"nodeSelectorTerms": [
                {"matchExpressions": [expr("zone", "In", &["a"])]}]},
            "preferredDuringSchedulingIgnoredDuringExecution": [{"weight": 1, "preference": {}}],
        },
        "podAntiAffinity": {"x": 1},
    }});
    pin_to_node(&mut spec, "n9");
    let terms = &spec["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
        ["nodeSelectorTerms"];
    assert_eq!(
        terms,
        &json!([{"matchFields": [{"key": "metadata.name", "operator": "In", "values": ["n9"]}]}]),
        "the user's required terms were already satisfied by this node, and a stray OR term would let the scheduler pick another"
    );
    assert!(
        spec["affinity"]["nodeAffinity"]["preferredDuringSchedulingIgnoredDuringExecution"]
            .is_array()
    );
    assert_eq!(spec["affinity"]["podAntiAffinity"], json!({"x": 1}));

    let mut bare = json!({"containers": []});
    pin_to_node(&mut bare, "n9");
    assert_eq!(
        bare["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
            ["nodeSelectorTerms"][0]["matchFields"][0]["values"][0],
        "n9"
    );
}
