use super::{logic::*, parse_duration, Flags, Monitor, Shared, COMPONENT};
use crate::{
    events::Recorder,
    informer::Informer,
    narrow::{Lease, Node, Pod},
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

const T0: i64 = 1_800_000_000;
const GRACE: i64 = 50_000;
const STARTUP: i64 = 60_000;

fn node(v: Value) -> Node {
    serde_json::from_value(v).unwrap()
}

fn ts(secs: i64) -> String {
    crate::controllers::pod_gc::rfc3339(secs)
}

/// A node whose kubelet last reported at `heartbeat` (epoch seconds).
fn reporting(name: &str, status: &str, heartbeat: i64) -> Node {
    node(json!({
        "metadata": {"name": name, "creationTimestamp": ts(T0 - 1000)},
        "status": {"conditions": [{
            "type": "Ready", "status": status,
            "lastHeartbeatTime": ts(heartbeat), "lastTransitionTime": ts(T0 - 500),
        }]},
    }))
}

fn lease(rv: &str, renew_micros: &str) -> Lease {
    serde_json::from_value(json!({
        "metadata": {"name": "n1", "namespace": "kube-node-lease", "resourceVersion": rv},
        "spec": {"renewTime": renew_micros},
    }))
    .unwrap()
}

fn rates() -> Rates {
    Rates {
        eviction_qps: 0.1,
        secondary_eviction_qps: 0.01,
        large_cluster_threshold: 50,
        unhealthy_zone_threshold: 0.55,
    }
}

fn ready<'a>(zone: &str, status: &[&'a str]) -> BTreeMap<String, Vec<Option<&'a str>>> {
    BTreeMap::from([(zone.to_owned(), status.iter().map(|s| Some(*s)).collect())])
}

#[test]
fn a_node_is_silent_only_after_a_full_grace_period_without_a_heartbeat() {
    let n = reporting("n1", "True", T0 - 5);
    let first = observe(None, &n, None, T0 * 1000, GRACE, STARTUP);
    assert!(!expired(&first.health, GRACE, T0 * 1000 + GRACE));
    assert!(
        expired(&first.health, GRACE, T0 * 1000 + GRACE + 1),
        "a node that is never judged silent keeps receiving pods it cannot run"
    );

    let same = observe(Some(&first.health), &n, None, T0 * 1000 + 40_000, GRACE, STARTUP);
    assert_eq!(
        same.health.probe_ms, first.health.probe_ms,
        "an unchanged heartbeat must not restart the clock"
    );
    let beat = reporting("n1", "True", T0 + 20);
    let fresh = observe(Some(&first.health), &beat, None, T0 * 1000 + 40_000, GRACE, STARTUP);
    assert_eq!(fresh.health.probe_ms, T0 * 1000 + 40_000);
}

#[test]
fn a_renewed_lease_keeps_a_node_alive_while_its_status_is_quiet() {
    let n = reporting("n1", "True", T0 - 5);
    let l1 = lease("10", &format!("{}.000001Z", ts(T0).trim_end_matches('Z')));
    let first = observe(None, &n, Some(&l1), T0 * 1000, GRACE, STARTUP);
    let l2 = lease("11", &format!("{}.000002Z", ts(T0 + 10).trim_end_matches('Z')));
    let later = observe(Some(&first.health), &n, Some(&l2), T0 * 1000 + 10_000, GRACE, STARTUP);
    assert_eq!(
        later.health.probe_ms,
        T0 * 1000 + 10_000,
        "status is only posted every few minutes; the lease is the heartbeat"
    );
    let stale = observe(Some(&later.health), &n, Some(&l2), T0 * 1000 + 30_000, GRACE, STARTUP);
    assert_eq!(
        stale.health.probe_ms, later.health.probe_ms,
        "re-reading the same renewal is not a heartbeat"
    );
}

#[test]
fn a_node_that_never_reported_gets_the_longer_startup_grace() {
    let n = node(json!({"metadata": {"name": "n1", "creationTimestamp": ts(T0)}}));
    let o = observe(None, &n, None, T0 * 1000 + 1000, GRACE, STARTUP);
    assert_eq!(o.grace_ms, STARTUP);
    assert_eq!(&*o.observed_ready.status, "Unknown");
    assert!(!expired(&o.health, o.grace_ms, T0 * 1000 + STARTUP));
    assert!(expired(&o.health, o.grace_ms, T0 * 1000 + STARTUP + 1));
}

#[test]
fn silence_marks_ready_and_pressure_unknown_but_never_the_network_condition() {
    let mut c = vec![
        json!({"type": "Ready", "status": "True", "lastTransitionTime": "old"}),
        json!({"type": "MemoryPressure", "status": "False"}),
        json!({"type": "NetworkUnavailable", "status": "False"}),
    ];
    mark_unknown(&mut c, "created", "now");
    assert_eq!(c[0]["status"], "Unknown");
    assert_eq!(c[0]["reason"], "NodeStatusUnknown");
    assert_eq!(c[0]["lastTransitionTime"], "now");
    assert_eq!(c[1]["status"], "Unknown");
    assert_eq!(c[2]["status"], "False", "the network plugin owns this one");
    let never = c.iter().find(|c| c["type"] == "DiskPressure").unwrap();
    assert_eq!(never["reason"], "NodeStatusNeverUpdated");
    assert_eq!(never["lastHeartbeatTime"], "created");
}

#[test]
fn a_node_already_unknown_is_not_rewritten() {
    let n = reporting("n1", "Unknown", T0 - 500);
    let o = observe(None, &n, None, T0 * 1000, GRACE, STARTUP);
    assert!(!needs_unknown(&o.observed_ready, true));
    assert!(needs_unknown(&o.observed_ready, false));
    let n = reporting("n1", "True", T0 - 500);
    assert!(needs_unknown(&observe(None, &n, None, T0, GRACE, STARTUP).observed_ready, true));
}

#[test]
fn zone_state_needs_three_unready_nodes_to_be_partial() {
    use ZoneState::*;
    let st = |v: &[&str]| zone_state(&v.iter().map(|s| Some(*s)).collect::<Vec<_>>(), 0.55);
    assert_eq!(st(&["Unknown"]), (1, FullDisruption));
    assert_eq!(st(&["False", "Unknown"]), (2, FullDisruption));
    assert_eq!(st(&["True", "Unknown"]), (1, Normal));
    assert_eq!(st(&["True", "False", "False"]), (2, Normal), "two bad nodes are never partial");
    assert_eq!(st(&["True", "False", "False", "False"]), (3, PartialDisruption));
    assert_eq!(st(&["True", "True", "True", "False", "False", "False"]), (3, Normal));
    assert_eq!(zone_state(&[None], 0.55), (1, FullDisruption), "no Ready condition counts as not ready");
}

#[test]
fn a_dead_node_beside_a_live_one_is_tainted_at_the_eviction_rate() {
    let mut z = Zones::new(rates());
    z.ensure_zone("", 0);
    assert_eq!(
        z.handle_disruption(&ready("", &["True", "Unknown"]), 0),
        Disruption::None
    );
    assert!(z.mark_for_tainting("", "dead", false, 0));
    assert_eq!(
        z.queue("").unwrap().next_due(0).as_deref(),
        Some("dead"),
        "with a healthy peer the dead node must be tainted so its pods can be evicted"
    );
    z.queue("").unwrap().done("dead");

    z.mark_for_tainting("", "dead2", false, 1_000);
    assert_eq!(
        z.queue("").unwrap().next_due(5_000),
        None,
        "0.1 nodes per second: the next taint waits ten seconds"
    );
    assert_eq!(z.queue("").unwrap().next_due(11_000).as_deref(), Some("dead2"));
}

#[test]
fn a_cluster_with_no_ready_node_is_never_tainted_even_on_the_first_pass() {
    let mut z = Zones::new(rates());
    z.ensure_zone("", 0);
    assert!(z.mark_for_tainting("", "only", false, 0));
    assert_eq!(
        z.handle_disruption(&ready("", &["Unknown"]), 0),
        Disruption::EnteredFull
    );
    assert!(
        z.remove("", "only"),
        "entering full disruption must drop the node that this very pass queued"
    );
    assert_eq!(z.queue("").unwrap().queued(), 0);

    // The next pass queues it again; the limiter must keep it there.
    assert_eq!(z.handle_disruption(&ready("", &["Unknown"]), 5_000), Disruption::None);
    z.mark_for_tainting("", "only", false, 5_000);
    for t in [5_000, 60_000, 3_600_000] {
        assert_eq!(
            z.queue("").unwrap().next_due(t),
            None,
            "evicting every pod of a cluster that merely lost its network is data loss"
        );
    }
}

#[test]
fn a_taint_queued_before_the_disruption_check_would_be_taken_if_tainting_ran_between() {
    let mut z = Zones::new(rates());
    z.ensure_zone("", 0);
    z.mark_for_tainting("", "only", false, 0);
    assert_eq!(
        z.queue("").unwrap().next_due(0).as_deref(),
        Some("only"),
        "this is the window upstream's concurrent tainting goroutine can hit; the port closes it \
         by running the tainting pass and the monitor pass on one task"
    );
}

#[test]
fn losing_the_last_ready_node_stops_evictions_and_regaining_one_resumes_them() {
    let mut z = Zones::new(rates());
    z.ensure_zone("", 0);
    assert_eq!(z.handle_disruption(&ready("", &["True", "Unknown"]), 0), Disruption::None);
    assert_eq!(z.state(""), Some(ZoneState::Normal));
    assert_eq!(
        z.handle_disruption(&ready("", &["Unknown", "Unknown"]), 10_000),
        Disruption::EnteredFull
    );
    assert_eq!(z.queue("").unwrap().qps(), 0.0);
    assert_eq!(
        z.handle_disruption(&ready("", &["True", "Unknown"]), 20_000),
        Disruption::ExitedFull,
        "the caller restarts every node's probe clock so none is judged on stale silence"
    );
    assert_eq!(z.queue("").unwrap().qps(), 0.1);
    assert_eq!(z.state(""), Some(ZoneState::Normal));
}

#[test]
fn a_mostly_dead_small_zone_stops_evicting_but_a_large_one_slows_down() {
    let mut z = Zones::new(rates());
    z.ensure_zone("", 0);
    let bad: Vec<&str> = ["True"].into_iter().chain(["False"; 3]).collect();
    z.handle_disruption(&ready("", &bad), 0);
    assert_eq!(z.state(""), Some(ZoneState::PartialDisruption));
    assert_eq!(z.queue("").unwrap().qps(), 0.0, "four nodes is below the large-cluster size");

    let mut z = Zones::new(rates());
    z.ensure_zone("", 0);
    let big: Vec<&str> = ["True"; 40].into_iter().chain(["False"; 60]).collect();
    z.handle_disruption(&ready("", &big), 0);
    assert_eq!(z.queue("").unwrap().qps(), 0.01);
}

#[test]
fn a_zone_that_lost_its_nodes_is_forgotten() {
    let mut z = Zones::new(rates());
    z.ensure_zone("a", 0);
    z.ensure_zone("b", 0);
    let mut both = ready("a", &["True"]);
    both.extend(ready("b", &["True"]));
    z.handle_disruption(&both, 0);
    z.handle_disruption(&ready("a", &["True"]), 1);
    assert_eq!(z.state("b"), None);
}

#[test]
fn a_node_is_queued_again_only_after_it_was_forgotten() {
    let mut q = TaintQueue::new(1.0, 0);
    assert!(q.add("n", 0));
    q.done("n");
    assert!(!q.add("n", 1), "a tainted node is not re-queued every pass");
    assert!(q.remove("n"));
    assert!(q.add("n", 2));
}

#[test]
fn a_swap_to_a_slower_rate_does_not_hand_out_a_free_token() {
    let mut q = TaintQueue::new(1.0, 0);
    q.add("a", 0);
    q.add("b", 0);
    assert_eq!(q.next_due(0).as_deref(), Some("a"));
    q.done("a");
    q.swap_limiter(0.1, 0);
    assert_eq!(q.next_due(0), None, "the bucket was empty when the rate changed");
}

#[test]
fn only_unschedulable_and_condition_taints_are_managed_on_nodes() {
    let n = node(json!({
        "metadata": {"name": "n1"},
        "spec": {"unschedulable": true, "taints": [
            {"key": "node.kubernetes.io/memory-pressure", "effect": "NoSchedule"},
            {"key": "dedicated", "effect": "NoSchedule"},
            {"key": "node.kubernetes.io/unreachable", "effect": "NoExecute"},
        ]},
        "status": {"conditions": [
            {"type": "Ready", "status": "Unknown"},
            {"type": "MemoryPressure", "status": "False"},
        ]},
    }));
    let (add, del) = no_schedule_diff(&n);
    assert_eq!(add, ["node.kubernetes.io/unreachable", "node.kubernetes.io/unschedulable"]);
    assert_eq!(
        del,
        ["node.kubernetes.io/memory-pressure"],
        "a user's NoSchedule taint and the NoExecute one are not this pass's to remove"
    );
}

#[test]
fn beta_os_and_arch_labels_follow_the_stable_ones() {
    let labels = BTreeMap::from([
        ("kubernetes.io/os".to_owned(), "linux".to_owned()),
        ("kubernetes.io/arch".to_owned(), "arm64".to_owned()),
        ("beta.kubernetes.io/arch".to_owned(), "amd64".to_owned()),
    ]);
    let fixes = label_fixes(&labels);
    assert_eq!(fixes["beta.kubernetes.io/os"], "linux");
    assert_eq!(fixes["beta.kubernetes.io/arch"], "arm64");
    assert!(label_fixes(&BTreeMap::from([("beta.kubernetes.io/os".to_owned(), "x".to_owned())])).is_empty());
}

#[test]
fn zone_key_prefers_the_failure_domain_labels_and_is_empty_without_any() {
    let n = |labels: Value| node(json!({"metadata": {"name": "n", "labels": labels}}));
    assert_eq!(zone_key(&n(json!({}))), "");
    assert_eq!(
        zone_key(&n(json!({"topology.kubernetes.io/zone": "z", "topology.kubernetes.io/region": "r"}))),
        "r:\0:z"
    );
    assert_eq!(
        zone_key(&n(json!({"failure-domain.beta.kubernetes.io/zone": "old", "topology.kubernetes.io/zone": "new"}))),
        ":\0:old"
    );
}

#[test]
fn swapping_taints_keeps_what_is_there_and_reports_no_change_when_nothing_moves() {
    let mut n = json!({"spec": {"taints": [
        {"key": "node.kubernetes.io/not-ready", "effect": "NoExecute", "timeAdded": "old"},
        {"key": "keep", "effect": "NoSchedule"},
    ]}});
    assert!(swap_taints(
        &mut n,
        &[("node.kubernetes.io/unreachable", "NoExecute")],
        &[("node.kubernetes.io/not-ready", "NoExecute")],
        "now"
    ));
    let keys: Vec<_> = n["spec"]["taints"].as_array().unwrap().iter().map(|t| t["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["keep", "node.kubernetes.io/unreachable"]);
    assert!(
        !swap_taints(&mut n, &[("node.kubernetes.io/unreachable", "NoExecute")], &[], "later"),
        "an existing taint keeps its timeAdded instead of being rewritten every pass"
    );
}

#[test]
fn the_lease_cache_is_caught_up_once_it_reaches_the_live_version() {
    assert!(lease_cache_caught_up(Some("12"), "12"));
    assert!(lease_cache_caught_up(Some("13"), "12"));
    assert!(!lease_cache_caught_up(Some("9"), "12"));
    assert!(!lease_cache_caught_up(None, "12"));
}

#[test]
fn go_durations_parse() {
    assert_eq!(parse_duration("5s"), Ok(Duration::from_secs(5)));
    assert_eq!(parse_duration("1m30s"), Ok(Duration::from_secs(90)));
    assert_eq!(parse_duration("250ms"), Ok(Duration::from_millis(250)));
    assert_eq!(parse_duration("1.5h"), Ok(Duration::from_secs(5400)));
    assert!(parse_duration("5").is_err());
    assert!(parse_duration("").is_err());
    assert!(parse_duration("5x").is_err());
}

#[test]
fn a_grace_period_not_longer_than_the_monitor_period_is_accepted_as_upstream_does() {
    let flags = Flags {
        node_monitor_grace_period: Duration::from_secs(1),
        node_monitor_period: Duration::from_secs(5),
        ..Flags::default()
    };
    assert_eq!(
        flags.validate(),
        Ok(()),
        "a config the stock kube-controller-manager runs must not crash-loop this one"
    );
    let zero = Flags {
        node_monitor_period: Duration::ZERO,
        ..Flags::default()
    };
    assert!(zero.validate().is_err(), "a zero period would spin the monitor loop");
}

/// A client whose every request is a TCP connection to a listener that hangs up, so tests can
/// tell whether the controller tried to reach the apiserver.
struct Unreachable {
    monitor: Monitor,
    nodes: Arc<Informer<Node>>,
    connections: Arc<AtomicUsize>,
    _dir: std::path::PathBuf,
}

async fn unreachable_monitor(grace: Duration, period: Duration) -> Unreachable {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let seen = connections.clone();
    tokio::spawn(async move {
        while let Ok((_s, _)) = listener.accept().await {
            seen.fetch_add(1, SeqCst);
        }
    });
    let dir = std::env::temp_dir().join(format!("u7s-nlc-{}-{port}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
    let kubeconfig = dir.join("kubeconfig");
    let d = dir.display();
    std::fs::write(
        &kubeconfig,
        format!(
            "server: https://127.0.0.1:{port}\ncertificate-authority: {d}/cert.pem\n\
             client-certificate: {d}/cert.pem\nclient-key: {d}/key.pem\n"
        ),
    )
    .unwrap();
    let client = Arc::new(crate::client::ApiClient::from(politeia::kubeconfig_client(kubeconfig.to_str().unwrap()).unwrap()));
    // Events go to a dead port so only the controller's own reads and writes are counted.
    let mut events = politeia::kubeconfig_client(kubeconfig.to_str().unwrap()).unwrap();
    events.server = "https://127.0.0.1:1".into();
    let events = Arc::new(crate::client::ApiClient::from(events));
    let nodes = Arc::new(Informer::<Node>::detached());
    let shared = Arc::new(Shared {
        client,
        recorder: Recorder::new(events, COMPONENT),
        nodes: nodes.clone(),
        pods: Arc::new(Informer::<Pod>::detached()),
        leases: Arc::new(Informer::<Lease>::detached()),
        flags: Flags {
            node_monitor_period: period,
            node_monitor_grace_period: grace,
            node_startup_grace_period: grace,
            ..Flags::default()
        },
    });
    Unreachable {
        monitor: Monitor::new(shared, ReadyView::default()),
        nodes,
        connections,
        _dir: dir,
    }
}

fn beating(name: &str, status: &str, beat: i64) -> Node {
    reporting(name, status, beat)
}

#[tokio::test]
async fn a_node_that_could_not_be_judged_does_not_make_its_zone_look_fully_disrupted() {
    let mut t = unreachable_monitor(Duration::from_millis(50), Duration::from_secs(5)).await;
    t.nodes.apply(beating("dead", "False", T0 - 5));
    t.nodes.apply(beating("live", "True", T0 - 5));
    t.monitor.monitor_node_health().await;
    assert_eq!(t.monitor.zones.state(""), Some(ZoneState::Normal));

    // `live` now goes silent past grace and its verification read fails, as the stale-lease
    // deferral does; only `dead` (still reporting) gets judged.
    tokio::time::sleep(Duration::from_millis(120)).await;
    t.nodes.apply(beating("dead", "False", T0 + 1));
    t.monitor.monitor_node_health().await;

    assert!(t.connections.load(SeqCst) > 0, "the silent node was never verified; the test proves nothing");
    assert_eq!(
        t.monitor.zones.state(""),
        Some(ZoneState::Normal),
        "judging only the dead node reads as 'every node is NotReady': entering full disruption \
         strips every NoExecute taint of a cluster that still has a live node"
    );
}

#[tokio::test]
async fn a_cluster_whose_only_node_is_not_ready_is_never_tainted_by_the_run_loop() {
    let mut t = unreachable_monitor(Duration::from_secs(60), Duration::from_millis(10)).await;
    t.nodes.apply(beating("only", "Unknown", T0 - 5));
    let _ = tokio::time::timeout(Duration::from_millis(450), t.monitor.run()).await;
    assert_eq!(
        t.connections.load(SeqCst),
        0,
        "a taint write was attempted in a fully disrupted zone: the tainting pass ran between the \
         node being queued and the disruption check that cancels it, so evictions would flap"
    );
}

#[tokio::test]
async fn the_run_loop_does_taint_a_dead_node_beside_a_live_one() {
    let mut t = unreachable_monitor(Duration::from_secs(60), Duration::from_millis(10)).await;
    t.nodes.apply(beating("dead", "Unknown", T0 - 5));
    t.nodes.apply(beating("live", "True", T0 - 5));
    let _ = tokio::time::timeout(Duration::from_millis(450), t.monitor.run()).await;
    assert!(
        t.connections.load(SeqCst) > 0,
        "control for the test above: without it, 'no connection' could mean the loop never ran"
    );
}

#[tokio::test]
async fn a_node_stuck_unjudgeable_neither_blocks_entering_nor_leaving_full_disruption() {
    let mut t = unreachable_monitor(Duration::from_millis(50), Duration::from_secs(5)).await;
    t.nodes.apply(beating("dead", "False", T0 - 5));
    t.nodes.apply(beating("stuck", "Unknown", T0 - 5));
    t.monitor.monitor_node_health().await;

    tokio::time::sleep(Duration::from_millis(120)).await;
    t.nodes.apply(beating("dead", "False", T0 + 1));
    t.monitor.monitor_node_health().await;
    assert!(t.connections.load(SeqCst) > 0, "the stuck node was never verified; the test proves nothing");
    assert_eq!(
        t.monitor.zones.state(""),
        Some(ZoneState::FullDisruption),
        "every node is last known not Ready: freezing on the unjudgeable one keeps evicting from a \
         cluster whose nodes are all unreachable"
    );

    tokio::time::sleep(Duration::from_millis(120)).await;
    t.nodes.apply(beating("dead", "True", T0 + 2));
    t.monitor.monitor_node_health().await;
    assert_eq!(
        t.monitor.zones.state(""),
        Some(ZoneState::Normal),
        "a Ready node is back: freezing on the unjudgeable one leaves the zone stuck in full \
         disruption, so it never evicts again"
    );
}

#[tokio::test]
async fn a_single_zone_leaves_full_disruption_when_its_node_recovers() {
    let mut t = unreachable_monitor(Duration::from_secs(60), Duration::from_secs(5)).await;
    t.nodes.apply(beating("only", "Unknown", T0 - 5));
    t.monitor.monitor_node_health().await;
    assert_eq!(t.monitor.zones.state(""), Some(ZoneState::FullDisruption));

    t.nodes.apply(beating("only", "True", T0 + 1));
    t.monitor.monitor_node_health().await;
    assert_eq!(
        t.monitor.zones.state(""),
        Some(ZoneState::Normal),
        "a recovered node must end master disruption mode or evictions stay off forever"
    );
}
