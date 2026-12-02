//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. There is no scheduler or
//! kubelet, so a DaemonSet's pods stay unbound (pinned to their node by affinity) until a test
//! marks them Ready itself.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::{daemonset, serviceaccount};

const WITHIN: Duration = Duration::from_secs(40);
/// Ceiling on one rollout however steadily it progresses.
const ROLLOUT_CAP: Duration = Duration::from_secs(150);
const NS: &str = "default";
const JSON: &str = "application/json";
const MERGE: &str = "application/merge-patch+json";

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        let names = [daemonset::NAME, serviceaccount::NAME].join(",");
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args(["--controllers", &names])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap())
    }
}

impl Drop for Kcm {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn must(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap_or_else(|e| panic!("{path}: {e:#}"));
    assert!((200..300).contains(&st.as_u16()), "{path}: HTTP {st}: {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn eventually<F, Fut, T: std::fmt::Debug>(what: &str, get: F, ok: impl Fn(&T) -> bool) -> T
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let deadline = Instant::now() + WITHIN;
    loop {
        let v = get().await;
        if ok(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "{what}: last state {v:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn add_node(admin: &Admin, name: &str, labels: Value, taints: Value) {
    must(
        admin,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"apiVersion": "v1", "kind": "Node",
            "metadata": {"name": name, "labels": labels}, "spec": {"taints": taints}})),
        JSON,
    )
    .await;
}

async fn patch_node(admin: &Admin, name: &str, patch: Value) {
    must(
        admin,
        Method::PATCH,
        &format!("/api/v1/nodes/{name}"),
        Some(patch),
        MERGE,
    )
    .await;
}

fn daemon_set_body(name: &str, image: &str, spec: Value) -> Value {
    let mut body = json!({"apiVersion": "apps/v1", "kind": "DaemonSet",
        "metadata": {"name": name},
        "spec": {"selector": {"matchLabels": {"app": name}},
            "template": {"metadata": {"labels": {"app": name}},
                "spec": {"containers": [{"name": "c", "image": image}]}}}});
    for (k, v) in spec.as_object().unwrap() {
        if k == "templateSpec" {
            for (tk, tv) in v.as_object().unwrap() {
                body["spec"]["template"]["spec"][tk] = tv.clone();
            }
        } else {
            body["spec"][k] = v.clone();
        }
    }
    body
}

async fn create(admin: &Admin, body: Value) {
    must(
        admin,
        Method::POST,
        &format!("/apis/apps/v1/namespaces/{NS}/daemonsets"),
        Some(body),
        JSON,
    )
    .await;
}

async fn get_ds(admin: &Admin, name: &str) -> Value {
    must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/daemonsets/{name}"),
        None,
        JSON,
    )
    .await
}

async fn set_image(admin: &Admin, name: &str, image: &str) {
    must(
        admin,
        Method::PATCH,
        &format!("/apis/apps/v1/namespaces/{NS}/daemonsets/{name}"),
        Some(json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": image}]}}}})),
        "application/strategic-merge-patch+json",
    )
    .await;
}

async fn pods(admin: &Admin, app: &str) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/pods?labelSelector=app%3D{app}"),
        None,
        JSON,
    )
    .await;
    v["items"].as_array().cloned().unwrap_or_default()
}

async fn revisions(admin: &Admin, app: &str) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/controllerrevisions?labelSelector=app%3D{app}"),
        None,
        JSON,
    )
    .await;
    let mut items = v["items"].as_array().cloned().unwrap_or_default();
    items.sort_by_key(|r| r["revision"].as_i64().unwrap_or(0));
    items
}

fn pinned_node(pod: &Value) -> String {
    pod["spec"]["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
        ["nodeSelectorTerms"][0]["matchFields"][0]["values"][0]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

fn live(pods: &[Value]) -> Vec<&Value> {
    pods.iter()
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null())
        .collect()
}

/// The nodes that have a live pod of the DaemonSet.
async fn nodes_with_pods(admin: &Admin, app: &str) -> BTreeSet<String> {
    live(&pods(admin, app).await)
        .into_iter()
        .map(pinned_node)
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn hash(pod: &Value) -> String {
    pod["metadata"]["labels"]["controller-revision-hash"]
        .as_str()
        .unwrap_or("")
        .to_owned()
}

/// Plays the kubelet: finishes the deletion of terminating pods and marks every other pod
/// Running and Ready.
async fn ready_all_pods(admin: &Admin) {
    let v = must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/pods"),
        None,
        JSON,
    )
    .await;
    for p in v["items"].as_array().cloned().unwrap_or_default() {
        let name = p["metadata"]["name"].as_str().unwrap();
        if !p["metadata"]["deletionTimestamp"].is_null() {
            must(
                admin,
                Method::DELETE,
                &format!("/api/v1/namespaces/{NS}/pods/{name}?gracePeriodSeconds=0"),
                None,
                JSON,
            )
            .await;
            continue;
        }
        if p["status"]["phase"] == "Running" {
            continue;
        }
        must(
            admin,
            Method::PATCH,
            &format!("/api/v1/namespaces/{NS}/pods/{name}/status"),
            Some(json!({"status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True", "lastTransitionTime": "2026-01-01T00:00:00Z"}]}})),
            MERGE,
        )
        .await;
    }
}

fn ready_count(pods: &[Value]) -> usize {
    live(pods)
        .iter()
        .filter(|p| p["status"]["phase"] == "Running")
        .count()
}

/// Any pod or DaemonSet write moves this, so a slow but advancing rollout is not a failure.
fn progress_marker(ds: &Value, pods: &[Value]) -> String {
    let mut parts: Vec<String> = pods
        .iter()
        .map(|p| {
            format!(
                "{}@{}",
                p["metadata"]["name"], p["metadata"]["resourceVersion"]
            )
        })
        .collect();
    parts.push(format!("ds@{}", ds["metadata"]["resourceVersion"]));
    parts.join(",")
}

fn log_tail(api: &Apiserver) -> String {
    let log = std::fs::read_to_string(api.dir.join("apiserver.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

/// Plays the kubelet until every node in `want` runs one live pod of `hash`'s revision and no
/// other pod is left, returning the fewest ready pods seen and the most pods alive at once.
async fn run_to_updated(
    api: &Apiserver,
    admin: &Admin,
    app: &str,
    want: &BTreeSet<String>,
    image: &str,
) -> (usize, usize) {
    let started = Instant::now();
    let mut stall_deadline = started + WITHIN;
    let mut last_progress = String::new();
    let (mut fewest_ready, mut most_pods) = (usize::MAX, 0);
    loop {
        let ps = pods(admin, app).await;
        fewest_ready = fewest_ready.min(ready_count(&ps));
        most_pods = most_pods.max(live(&ps).len());
        ready_all_pods(admin).await;
        let ps = pods(admin, app).await;
        let done = live(&ps).len() == want.len()
            && ps.len() == want.len()
            && live(&ps).iter().all(|p| {
                p["spec"]["containers"][0]["image"] == image && p["status"]["phase"] == "Running"
            });
        let ds = get_ds(admin, app).await;
        if done && ds["status"]["updatedNumberScheduled"] == want.len() as i64 {
            return (fewest_ready, most_pods);
        }
        let progress = progress_marker(&ds, &ps);
        if progress != last_progress {
            last_progress = progress;
            stall_deadline = Instant::now() + WITHIN;
        }
        assert!(
            Instant::now() < stall_deadline && started.elapsed() < ROLLOUT_CAP,
            "rollout stalled (no pod or DaemonSet change for {WITHIN:?}, {:?} since start): {ds} {ps:?}\napiserver log tail:\n{}",
            started.elapsed(),
            log_tail(api)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

const STRATEGIES: [&str; 2] = ["RollingUpdate", "OnDelete"];

/// Every placement predicate decides at creation time and again as nodes change.
async fn placement_follows_node_labels_and_taints(strategy: &str) {
    let api = Apiserver::start(&format!("ds-place-{}", strategy.to_lowercase())).await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    add_node(&admin, "w1", json!({"role": "w"}), json!([])).await;
    add_node(&admin, "w2", json!({"role": "w"}), json!([])).await;
    add_node(&admin, "x1", json!({}), json!([])).await;
    add_node(
        &admin,
        "cordoned",
        json!({"role": "w"}),
        json!([{"key": "node.kubernetes.io/unschedulable", "effect": "NoSchedule"}]),
    )
    .await;
    add_node(
        &admin,
        "dedicated",
        json!({"role": "w"}),
        json!([{"key": "dedicated", "value": "gpu", "effect": "NoSchedule"}]),
    )
    .await;
    create(
        &admin,
        daemon_set_body(
            "agent",
            "pause:1",
            json!({"updateStrategy": {"type": strategy},
                "templateSpec": {"nodeSelector": {"role": "w"}}}),
        ),
    )
    .await;

    eventually(
        "pods should be pinned to the selected, tolerable nodes only",
        || nodes_with_pods(&admin, "agent"),
        |n| *n == set(&["cordoned", "w1", "w2"]),
    )
    .await;
    let ps = pods(&admin, "agent").await;
    assert!(
        ps.iter().all(|p| p["spec"]["nodeName"].is_null()),
        "the controller pins by affinity and leaves binding to the scheduler"
    );
    let d = eventually(
        "status never counted the pods",
        || get_ds(&admin, "agent"),
        |d| d["status"]["currentNumberScheduled"] == 3 && d["status"]["observedGeneration"] == 1,
    )
    .await;
    assert_eq!(d["status"]["desiredNumberScheduled"], 3);
    assert_eq!(d["status"]["numberMisscheduled"], 0);

    // A node that gains the selector label gets a pod.
    patch_node(&admin, "x1", json!({"metadata": {"labels": {"role": "w"}}})).await;
    eventually(
        "a newly labelled node must get a pod",
        || nodes_with_pods(&admin, "agent"),
        |n| *n == set(&["cordoned", "w1", "w2", "x1"]),
    )
    .await;

    // A node that loses it loses its pod.
    patch_node(
        &admin,
        "w1",
        json!({"metadata": {"labels": {"role": null}}}),
    )
    .await;
    eventually(
        "a node that stops matching must lose its pod",
        || nodes_with_pods(&admin, "agent"),
        |n| *n == set(&["cordoned", "w2", "x1"]),
    )
    .await;

    // NoSchedule keeps new pods away but leaves the running one alone; NoExecute evicts it.
    patch_node(
        &admin,
        "w2",
        json!({"spec": {"taints": [{"key": "k", "effect": "NoSchedule"}]}}),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(nodes_with_pods(&admin, "agent").await.contains("w2"));
    patch_node(
        &admin,
        "w2",
        json!({"spec": {"taints": [{"key": "k", "effect": "NoExecute"}]}}),
    )
    .await;
    eventually(
        "an untolerated NoExecute taint must evict the daemon pod",
        || nodes_with_pods(&admin, "agent"),
        |n| *n == set(&["cordoned", "x1"]),
    )
    .await;

    // A toleration in the template admits the tainted node.
    must(
        &admin,
        Method::PATCH,
        &format!("/apis/apps/v1/namespaces/{NS}/daemonsets/agent"),
        Some(json!({"spec": {"template": {"spec": {"tolerations": [
            {"key": "dedicated", "operator": "Exists"}]}}}})),
        "application/strategic-merge-patch+json",
    )
    .await;
    eventually(
        "a tolerated NoSchedule node must get a pod",
        || nodes_with_pods(&admin, "agent"),
        |n| n.contains("dedicated"),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn placement_follows_node_labels_and_taints_under_rolling_update() {
    placement_follows_node_labels_and_taints(STRATEGIES[0]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn placement_follows_node_labels_and_taints_under_on_delete() {
    placement_follows_node_labels_and_taints(STRATEGIES[1]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rolling_update_replaces_pods_within_max_unavailable_and_trims_history() {
    let api = Apiserver::start("ds-rolling").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    for n in ["n1", "n2", "n3"] {
        add_node(&admin, n, json!({}), json!([])).await;
    }
    create(
        &admin,
        daemon_set_body(
            "agent",
            "pause:1",
            json!({"revisionHistoryLimit": 1,
                "updateStrategy": {"type": "RollingUpdate", "rollingUpdate": {"maxUnavailable": 1}}}),
        ),
    )
    .await;
    let all = set(&["n1", "n2", "n3"]);
    run_to_updated(&api, &admin, "agent", &all, "pause:1").await;
    let first = revisions(&admin, "agent").await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0]["revision"], 1);
    let h1 = hash(&pods(&admin, "agent").await[0]);
    assert_eq!(
        first[0]["metadata"]["labels"]["controller-revision-hash"], h1,
        "pods are labelled with the hash of the revision recording their template"
    );
    assert_eq!(
        first[0]["data"]["spec"]["template"]["$patch"], "replace",
        "kubectl rollout undo applies this data as a strategic merge patch"
    );

    set_image(&admin, "agent", "pause:2").await;
    let (fewest_ready, _) = run_to_updated(&api, &admin, "agent", &all, "pause:2").await;
    assert!(
        fewest_ready >= 2,
        "maxUnavailable=1 of 3 nodes: at least 2 pods must stay ready, saw {fewest_ready}"
    );
    set_image(&admin, "agent", "pause:3").await;
    run_to_updated(&api, &admin, "agent", &all, "pause:3").await;

    let revs = eventually(
        "history was not trimmed to revisionHistoryLimit",
        || revisions(&admin, "agent"),
        |r| r.len() == 2,
    )
    .await;
    assert_eq!(
        revs[1]["revision"], 3,
        "the current revision is numbered above every old one"
    );
    let d = get_ds(&admin, "agent").await;
    assert_eq!(d["status"]["updatedNumberScheduled"], 3);
    assert_eq!(d["status"]["numberAvailable"], 3);
    assert_eq!(d["status"]["numberUnavailable"], 0);
    assert_eq!(
        d["status"]["observedGeneration"],
        d["metadata"]["generation"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_surge_starts_the_new_pod_beside_the_old_one_and_never_exceeds_the_budget() {
    let api = Apiserver::start("ds-surge").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    for n in ["n1", "n2"] {
        add_node(&admin, n, json!({}), json!([])).await;
    }
    create(
        &admin,
        daemon_set_body(
            "agent",
            "pause:1",
            json!({"updateStrategy": {"type": "RollingUpdate",
                "rollingUpdate": {"maxUnavailable": 0, "maxSurge": 1}}}),
        ),
    )
    .await;
    let all = set(&["n1", "n2"]);
    run_to_updated(&api, &admin, "agent", &all, "pause:1").await;
    set_image(&admin, "agent", "pause:2").await;
    let (fewest_ready, most_pods) = run_to_updated(&api, &admin, "agent", &all, "pause:2").await;
    assert!(
        most_pods <= 3,
        "maxSurge=1 over 2 nodes allows 3 pods at once, saw {most_pods}"
    );
    assert!(
        fewest_ready >= 2,
        "with maxUnavailable=0 a node is never left without a ready pod, saw {fewest_ready}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_delete_leaves_old_pods_until_they_are_deleted_then_recreates_from_the_new_revision() {
    let api = Apiserver::start("ds-ondelete").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    for n in ["n1", "n2"] {
        add_node(&admin, n, json!({}), json!([])).await;
    }
    create(
        &admin,
        daemon_set_body(
            "agent",
            "pause:1",
            json!({"updateStrategy": {"type": "OnDelete"}}),
        ),
    )
    .await;
    let all = set(&["n1", "n2"]);
    run_to_updated(&api, &admin, "agent", &all, "pause:1").await;
    let old_hash = hash(&pods(&admin, "agent").await[0]);

    set_image(&admin, "agent", "pause:2").await;
    let revs = eventually(
        "the template change was not recorded as a revision",
        || revisions(&admin, "agent"),
        |r| r.len() == 2,
    )
    .await;
    assert_eq!(revs[1]["revision"], 2);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        pods(&admin, "agent")
            .await
            .iter()
            .all(|p| hash(p) == old_hash),
        "OnDelete must not replace a pod the user has not deleted"
    );
    let d = get_ds(&admin, "agent").await;
    assert_eq!(d["status"]["updatedNumberScheduled"], 0);

    let victim = pods(&admin, "agent").await[0]["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    must(
        &admin,
        Method::DELETE,
        &format!("/api/v1/namespaces/{NS}/pods/{victim}"),
        None,
        JSON,
    )
    .await;
    let after = eventually(
        "a deleted pod must be recreated from the new revision",
        || async {
            ready_all_pods(&admin).await;
            pods(&admin, "agent").await
        },
        |p| live(p).len() == 2 && live(p).iter().any(|p| hash(p) != old_hash),
    )
    .await;
    assert_eq!(
        live(&after).iter().filter(|p| hash(p) == old_hash).count(),
        1,
        "only the deleted pod's node moves to the new revision"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_matching_orphan_pod_is_adopted_instead_of_duplicated() {
    let api = Apiserver::start("ds-adopt").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    add_node(&admin, "n1", json!({}), json!([])).await;
    must(
        &admin,
        Method::POST,
        &format!("/api/v1/namespaces/{NS}/pods"),
        Some(json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "orphan", "labels": {"app": "agent"}},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "pause:1"}]}})),
        JSON,
    )
    .await;
    create(&admin, daemon_set_body("agent", "pause:1", json!({}))).await;
    let ps = eventually(
        "the orphan was not adopted",
        || pods(&admin, "agent"),
        |p| {
            p.len() == 1
                && p[0]["metadata"]["ownerReferences"][0]["kind"] == "DaemonSet"
                && p[0]["metadata"]["ownerReferences"][0]["controller"] == true
        },
    )
    .await;
    assert_eq!(ps[0]["metadata"]["name"], "orphan");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        pods(&admin, "agent").await.len(),
        1,
        "the adopted pod already covers n1; a second pod there would be a duplicate"
    );
}

/// A rollout slowed by load but still writing pods must not be failed by the stall deadline;
/// only an unchanged cluster state counts as no progress.
#[test]
fn progress_marker_moves_on_any_pod_or_daemonset_write_and_is_stable_otherwise() {
    let pod = |rv: &str| json!({"metadata": {"name": "p", "resourceVersion": rv}});
    let ds = |rv: &str| json!({"metadata": {"resourceVersion": rv}});
    let base = progress_marker(&ds("1"), &[pod("5")]);
    assert_eq!(base, progress_marker(&ds("1"), &[pod("5")]));
    assert_ne!(base, progress_marker(&ds("1"), &[pod("6")]));
    assert_ne!(base, progress_marker(&ds("2"), &[pod("5")]));
    assert_ne!(base, progress_marker(&ds("1"), &[pod("5"), pod("5")]));
}
