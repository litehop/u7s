use super::{logic::*, *};
use crate::narrow::Toleration;
use serde_json::{json, Value};

const NOW: i64 = 1_800_000_000_000;

fn taint(key: &str, effect: &str) -> Taint {
    Taint {
        key: key.into(),
        value: None,
        effect: Some(effect.into()),
    }
}

fn tol(v: Value) -> Toleration {
    serde_json::from_value(v).unwrap()
}

/// The two tolerations admission gives every pod, for 300 s.
fn default_tolerations() -> Value {
    json!([
        {"key": "node.kubernetes.io/not-ready", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 300},
        {"key": "node.kubernetes.io/unreachable", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 300},
    ])
}

fn pod(name: &str, uid: &str, node: &str, tolerations: Value) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"name": name, "namespace": "ns", "uid": uid},
        "spec": {"nodeName": node, "tolerations": tolerations},
    }))
    .unwrap()
}

fn node(name: &str, taints: Value) -> Node {
    serde_json::from_value(json!({"metadata": {"name": name}, "spec": {"taints": taints}}))
        .unwrap()
}

fn unreachable_taint() -> Value {
    json!([{"key": "node.kubernetes.io/unreachable", "effect": "NoExecute"}])
}

fn core() -> Core {
    Core {
        nodes: Arc::new(Informer::detached()),
        pods: Arc::new(Informer::detached()),
        tainted: Default::default(),
        evictions: Evictions::default(),
    }
}

fn evicted(effects: &[Effect]) -> Vec<&str> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Evict(d) => Some(d.key.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn pod_without_toleration_is_evicted_the_moment_its_node_is_tainted() {
    let mut c = core();
    c.pods.apply(pod("bare", "u1", "n1", json!([])));
    c.nodes.apply(node("n1", unreachable_taint()));
    let effects = c.node_updated("n1", NOW);
    assert_eq!(
        evicted(&effects),
        ["ns/bare"],
        "a pod that tolerates nothing must not sit on a dead node waiting for a timer"
    );
}

#[tokio::test]
async fn toleration_seconds_keeps_the_pod_until_they_run_out_and_no_longer() {
    let mut c = core();
    c.pods.apply(pod("slow", "u1", "n1", default_tolerations()));
    c.nodes.apply(node("n1", unreachable_taint()));
    assert!(c.node_updated("n1", NOW).is_empty());
    assert_eq!(c.evictions.next_fire(), Some(NOW + 300_000));
    assert!(
        c.due(NOW + 299_999).is_empty(),
        "evicting early would kill a pod during its promised grace"
    );
    assert_eq!(evicted(&c.due(NOW + 300_000)), ["ns/slow"]);
}

#[tokio::test]
async fn removing_the_taint_cancels_the_pending_eviction() {
    let mut c = core();
    c.pods.apply(pod("p", "u1", "n1", default_tolerations()));
    c.nodes.apply(node("n1", unreachable_taint()));
    c.node_updated("n1", NOW);
    assert_eq!(c.evictions.next_fire(), Some(NOW + 300_000));

    c.nodes.apply(node("n1", json!([])));
    let effects = c.node_updated("n1", NOW + 10_000);
    assert_eq!(
        effects,
        [Effect::Cancelled {
            key: "ns/p".into(),
            uid: "u1".into()
        }]
    );
    assert!(
        c.due(NOW + 400_000).is_empty(),
        "a node that recovered must not lose a pod to a timer set while it was down"
    );
}

#[tokio::test]
async fn each_pod_leaves_when_its_own_shortest_matching_toleration_expires() {
    let mut c = core();
    let secs = |s: i64| {
        json!([
            {"key": "node.kubernetes.io/unreachable", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": s},
            {"key": "other", "operator": "Exists", "tolerationSeconds": 1},
        ])
    };
    c.pods.apply(pod("five", "u1", "n1", secs(5)));
    c.pods.apply(pod("ten", "u2", "n1", secs(10)));
    c.nodes.apply(node("n1", unreachable_taint()));
    c.node_updated("n1", NOW);
    assert_eq!(
        evicted(&c.due(NOW + 5_000)),
        ["ns/five"],
        "a toleration for a taint the node does not carry must not shorten the stay"
    );
    assert_eq!(evicted(&c.due(NOW + 10_000)), ["ns/ten"]);
}

#[tokio::test]
async fn pod_tolerating_the_taint_forever_is_never_evicted() {
    let mut c = core();
    c.pods.apply(pod(
        "keeper",
        "u1",
        "n1",
        json!([{"key": "node.kubernetes.io/unreachable", "operator": "Exists"}]),
    ));
    c.nodes.apply(node("n1", unreachable_taint()));
    assert!(c.node_updated("n1", NOW).is_empty());
    assert_eq!(c.evictions.next_fire(), None);
}

#[tokio::test]
async fn pods_on_other_nodes_are_left_alone() {
    let mut c = core();
    c.pods.apply(pod("elsewhere", "u1", "n2", json!([])));
    c.nodes.apply(node("n1", unreachable_taint()));
    assert!(c.node_updated("n1", NOW).is_empty());
}

#[tokio::test]
async fn a_pod_deleted_before_its_timer_fires_is_never_evicted() {
    let mut c = core();
    let p = pod("gone", "u1", "n1", default_tolerations());
    c.pods.apply(p.clone());
    c.nodes.apply(node("n1", unreachable_taint()));
    c.node_updated("n1", NOW);

    c.pods.remove(p);
    let effects = c.pod_updated("ns", "gone", "n1", NOW + 1_000);
    assert!(matches!(effects.as_slice(), [Effect::Cancelled { .. }]));
    assert!(c.due(NOW + 400_000).is_empty());
}

#[tokio::test]
async fn a_pod_recreated_under_the_same_name_is_judged_afresh() {
    let mut c = core();
    c.pods.apply(pod("web-0", "old", "n1", default_tolerations()));
    c.nodes.apply(node("n1", unreachable_taint()));
    c.node_updated("n1", NOW);

    c.pods.apply(pod("web-0", "new", "n1", default_tolerations()));
    let effects = c.pod_updated("ns", "web-0", "n1", NOW + 200_000);
    assert_eq!(
        effects,
        [Effect::Cancelled {
            key: "ns/web-0".into(),
            uid: "old".into()
        }],
        "the predecessor's timer must not run against its successor"
    );
    assert_eq!(
        c.evictions.pending("ns/web-0").map(|p| (&*p.uid, p.fire_at)),
        Some(("new", NOW + 200_000 + 300_000)),
        "the successor gets its own full toleration period"
    );
}

#[tokio::test]
async fn a_pod_update_does_not_push_back_a_pending_eviction() {
    let mut c = core();
    c.pods.apply(pod("p", "u1", "n1", default_tolerations()));
    c.nodes.apply(node("n1", unreachable_taint()));
    c.node_updated("n1", NOW);
    assert!(c.pod_updated("ns", "p", "n1", NOW + 100_000).is_empty());
    assert_eq!(
        c.evictions.next_fire(),
        Some(NOW + 300_000),
        "a resync must not restart the clock, or a pod would outlive its tolerationSeconds"
    );
}

#[tokio::test]
async fn a_pod_has_at_most_one_timer_however_often_it_is_queued() {
    let mut e = Evictions::default();
    assert_eq!(e.add("ns/p", "u1", NOW, NOW + 5_000, NOW), None);
    assert_eq!(e.add("ns/p", "u1", NOW, NOW + 1_000, NOW), None);
    assert_eq!(
        e.next_fire(),
        Some(NOW + 5_000),
        "the first deadline stands; a second add must not shorten or duplicate it"
    );
    assert_eq!(e.pop_due(NOW + 5_000).len(), 1);
    assert!(e.pop_due(NOW + 9_000).is_empty());
}

#[test]
fn a_new_taint_a_pod_does_not_tolerate_beats_a_long_toleration_for_another() {
    let taints = [taint("a", "NoExecute"), taint("b", "NoExecute")];
    let tolerations = [tol(json!({"key": "a", "operator": "Exists", "tolerationSeconds": 600}))];
    assert_eq!(plan(&taints, &tolerations, None, NOW), Plan::EvictNow);
}

#[test]
fn toleration_matching_follows_the_kubernetes_rules() {
    let t = Taint {
        key: "k".into(),
        value: Some("v".into()),
        effect: Some("NoExecute".into()),
    };
    assert!(tolerates(&tol(json!({"operator": "Exists"})), &t), "empty key and effect match all");
    assert!(tolerates(&tol(json!({"key": "k", "value": "v"})), &t), "Equal is the default operator");
    assert!(!tolerates(&tol(json!({"key": "k", "value": "x"})), &t));
    assert!(tolerates(&tol(json!({"key": "k", "operator": "Exists"})), &t));
    assert!(!tolerates(&tol(json!({"key": "k", "operator": "Exists", "effect": "NoSchedule"})), &t));
    assert!(
        !tolerates(&tol(json!({"key": "k", "operator": "Gt", "value": "1"})), &t),
        "an operator that is not understood must keep a pod nowhere"
    );
}

#[test]
fn zero_toleration_seconds_ends_the_stay_even_beside_longer_ones() {
    let long = tol(json!({"tolerationSeconds": 600}));
    let zero = tol(json!({"tolerationSeconds": 0}));
    assert_eq!(min_toleration_time(&[&long, &zero]), Stay::For(0));
    let none = tol(json!({"key": "k"}));
    assert_eq!(min_toleration_time(&[&none, &long]), Stay::For(600_000));
    assert_eq!(min_toleration_time(&[&none]), Stay::Forever);
}

#[test]
fn eviction_records_why_unless_the_pod_already_says_so() {
    let live = json!({"metadata": {"uid": "u1", "generation": 3}, "status": {"conditions": []}});
    let patch = disruption_patch(&live, "2026-01-01T00:00:00Z").unwrap();
    assert_eq!(patch["metadata"]["uid"], "u1", "the patch must not stamp a recreated pod");
    let c = &patch["status"]["conditions"][0];
    assert_eq!(
        (&c["type"], &c["status"], &c["reason"], &c["observedGeneration"]),
        (&json!("DisruptionTarget"), &json!("True"), &json!(REASON), &json!(3))
    );
    assert_eq!(c["lastTransitionTime"], "2026-01-01T00:00:00Z");

    let done = json!({"metadata": {"uid": "u1", "generation": 3}, "status": {"conditions": [
        {"type": "DisruptionTarget", "status": "True", "reason": REASON, "message": MESSAGE, "observedGeneration": 3}
    ]}});
    assert_eq!(disruption_patch(&done, "x"), None);

    let other = json!({"metadata": {"uid": "u1"}, "status": {"conditions": [
        {"type": "DisruptionTarget", "status": "True", "reason": "Else", "message": "m"}
    ]}});
    let patch = disruption_patch(&other, "x").unwrap();
    assert!(
        patch["status"]["conditions"][0].get("lastTransitionTime").is_none(),
        "a condition that was already True keeps its transition time"
    );
}

#[test]
fn identical_toleration_lists_share_one_allocation() {
    let a = pod("a", "u1", "n1", default_tolerations());
    let b = pod("b", "u2", "n1", default_tolerations());
    let (ta, tb) = (
        &a.spec.as_ref().unwrap().tolerations,
        &b.spec.as_ref().unwrap().tolerations,
    );
    assert!(
        Arc::ptr_eq(ta, tb),
        "per-pod tolerations would cost every pod two heap strings for nothing"
    );
    assert_eq!(ta.len(), 2);
}

#[test]
fn a_pod_replaced_under_the_same_name_on_the_same_node_is_looked_at_again() {
    let old = pod("p", "u1", "n1", default_tolerations());
    let new = pod("p", "u2", "n1", default_tolerations());
    assert!(
        pod_needs_attention(&old, &new),
        "a relist that swaps the pod for a new uid emits only an update; skipping it leaves the new pod on a tainted node with no timer"
    );
    assert!(!pod_needs_attention(&old, &old), "an unrelated update must not re-queue the pod");
}

#[test]
fn a_delete_that_lost_the_uid_race_or_found_the_pod_gone_is_not_retried() {
    use hyper::StatusCode;
    assert!(delete_settled(StatusCode::CONFLICT), "409 means a different pod now has the name");
    assert!(delete_settled(StatusCode::NOT_FOUND));
    assert!(!delete_settled(StatusCode::INTERNAL_SERVER_ERROR), "a failed delete leaves the pod on a dead node");
}
