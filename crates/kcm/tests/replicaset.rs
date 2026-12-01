//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. There is no kubelet, so
//! pods stay Pending unless a test marks them Ready itself.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::{replicaset, replicationcontroller, serviceaccount};

const WITHIN: Duration = Duration::from_secs(30);
const NS: &str = "default";

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        // The serviceaccount controller gives the namespace the `default` ServiceAccount that
        // pod admission requires.
        let names = [
            replicaset::NAME,
            replicationcontroller::NAME,
            serviceaccount::NAME,
        ]
        .join(",");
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

async fn call(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> (u16, Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap_or_else(|e| panic!("{path}: {e:#}"));
    (st.as_u16(), serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn must(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, v) = call(admin, m, path, body, ct).await;
    assert!((200..300).contains(&st), "{path}: HTTP {st}: {v}");
    v
}

const JSON: &str = "application/json";
const MERGE: &str = "application/merge-patch+json";

fn template(app: &str) -> Value {
    json!({"metadata": {"labels": {"app": app}},
        "spec": {"containers": [{"name": "c", "image": "registry.k8s.io/pause:3.10"}]}})
}

async fn create_rs(admin: &Admin, name: &str, replicas: i32, app: &str) {
    let body = json!({"apiVersion": "apps/v1", "kind": "ReplicaSet",
        "metadata": {"name": name},
        "spec": {"replicas": replicas, "selector": {"matchLabels": {"app": app}},
            "template": template(app)}});
    must(
        admin,
        Method::POST,
        &format!("/apis/apps/v1/namespaces/{NS}/replicasets"),
        Some(body),
        JSON,
    )
    .await;
}

async fn pods(admin: &Admin) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/pods"),
        None,
        JSON,
    )
    .await;
    v["items"].as_array().cloned().unwrap_or_default()
}

fn controller_uid(p: &Value) -> Option<String> {
    p["metadata"]["ownerReferences"]
        .as_array()?
        .iter()
        .find(|r| r["controller"] == true)
        .map(|r| r["uid"].as_str().unwrap().to_owned())
}

fn live(p: &Value) -> bool {
    p["metadata"]["deletionTimestamp"].is_null()
}

/// Polls `get` until `ok` accepts its value; panics with the last value.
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

async fn live_pods_owned_by(admin: &Admin, uid: &str) -> Vec<Value> {
    pods(admin)
        .await
        .into_iter()
        .filter(|p| live(p) && controller_uid(p).as_deref() == Some(uid))
        .collect()
}

async fn rs_uid(admin: &Admin, name: &str) -> String {
    let rs = must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/replicasets/{name}"),
        None,
        JSON,
    )
    .await;
    rs["metadata"]["uid"].as_str().unwrap().to_owned()
}

async fn rs_status(admin: &Admin, name: &str) -> Value {
    must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/replicasets/{name}"),
        None,
        JSON,
    )
    .await["status"]
        .clone()
}

async fn wait_for_pods(admin: &Admin, uid: &str, n: usize, what: &str) -> Vec<Value> {
    eventually(what, || live_pods_owned_by(admin, uid), |p| p.len() == n).await
}

async fn mark_ready(admin: &Admin, name: &str) {
    let path = format!("/api/v1/namespaces/{NS}/pods/{name}/status");
    must(
        admin,
        Method::PATCH,
        &path,
        Some(json!({"status": {"phase": "Running", "conditions": [
            {"type": "Ready", "status": "True", "lastTransitionTime": "2026-01-01T00:00:00Z"}]}})),
        MERGE,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replicaset_gets_its_pods_and_reports_them_in_status() {
    let api = Apiserver::start("rs-create").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_rs(&admin, "web", 3, "web").await;
    let uid = rs_uid(&admin, "web").await;

    let created = wait_for_pods(
        &admin,
        &uid,
        3,
        "pods were never created for the ReplicaSet",
    )
    .await;
    let p = &created[0];
    assert!(
        p["metadata"]["generateName"] == "web-" && p["metadata"]["labels"]["app"] == "web",
        "pods must come from the template: {p}"
    );
    assert_eq!(
        p["metadata"]["ownerReferences"][0]["blockOwnerDeletion"], true,
        "foreground deletion of the ReplicaSet would not wait for its pods"
    );

    let status = eventually(
        "status.replicas never reached 3",
        || rs_status(&admin, "web"),
        |s| s["replicas"] == 3 && s["observedGeneration"] == 1,
    )
    .await;
    assert_eq!(status["fullyLabeledReplicas"], 3);
    assert_eq!(
        status["terminatingReplicas"], 0,
        "Deployments read terminatingReplicas from the ReplicaSet status"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ready_pods_are_reported_ready_and_available() {
    let api = Apiserver::start("rs-ready").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_rs(&admin, "web", 2, "web").await;
    let uid = rs_uid(&admin, "web").await;
    let created = wait_for_pods(&admin, &uid, 2, "pods never created").await;
    for p in &created {
        mark_ready(&admin, p["metadata"]["name"].as_str().unwrap()).await;
    }
    eventually(
        "readyReplicas never reached 2",
        || rs_status(&admin, "web"),
        |s| s["readyReplicas"] == 2 && s["availableReplicas"] == 2,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_pod_is_replaced_and_scaling_down_deletes_the_surplus() {
    let api = Apiserver::start("rs-scale").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_rs(&admin, "web", 3, "web").await;
    let uid = rs_uid(&admin, "web").await;
    let created = wait_for_pods(&admin, &uid, 3, "initial pods").await;

    let victim = created[0]["metadata"]["name"].as_str().unwrap();
    must(
        &admin,
        Method::DELETE,
        &format!("/api/v1/namespaces/{NS}/pods/{victim}?gracePeriodSeconds=0"),
        None,
        JSON,
    )
    .await;
    let now = wait_for_pods(&admin, &uid, 3, "a deleted pod was not replaced").await;
    assert!(
        now.iter().all(|p| p["metadata"]["name"] != victim),
        "the replacement is a new pod"
    );

    must(
        &admin,
        Method::PATCH,
        &format!("/apis/apps/v1/namespaces/{NS}/replicasets/web"),
        Some(json!({"spec": {"replicas": 1}})),
        MERGE,
    )
    .await;
    wait_for_pods(&admin, &uid, 1, "scale-down never removed the surplus pods").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_relabelled_out_of_the_selector_is_released_and_replaced() {
    let api = Apiserver::start("rs-release").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_rs(&admin, "web", 2, "web").await;
    let uid = rs_uid(&admin, "web").await;
    let created = wait_for_pods(&admin, &uid, 2, "initial pods").await;

    let name = created[0]["metadata"]["name"].as_str().unwrap().to_owned();
    must(
        &admin,
        Method::PATCH,
        &format!("/api/v1/namespaces/{NS}/pods/{name}"),
        Some(json!({"metadata": {"labels": {"app": "debug"}}})),
        MERGE,
    )
    .await;

    eventually(
        "the relabelled pod was never released (still owned, or deleted)",
        || async {
            pods(&admin)
                .await
                .into_iter()
                .find(|p| p["metadata"]["name"] == name.as_str())
        },
        |p| p.as_ref().is_some_and(|p| controller_uid(p).is_none()),
    )
    .await;
    let owned = wait_for_pods(&admin, &uid, 2, "no replacement for the relabelled pod").await;
    assert!(
        owned.iter().all(|p| p["metadata"]["name"] != name.as_str()),
        "the relabelled pod stays running for debugging; the replacement is a new pod"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_matching_orphan_pod_is_adopted_instead_of_creating_another() {
    let api = Apiserver::start("rs-adopt").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    // The default ServiceAccount must exist before any pod is admitted.
    eventually(
        "default ServiceAccount",
        || async {
            call(
                &admin,
                Method::GET,
                &format!("/api/v1/namespaces/{NS}/serviceaccounts/default"),
                None,
                JSON,
            )
            .await
            .0
        },
        |st| *st == 200,
    )
    .await;
    must(
        &admin,
        Method::POST,
        &format!("/api/v1/namespaces/{NS}/pods"),
        Some(json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "stray", "labels": {"app": "web"}},
            "spec": template("web")["spec"].clone()})),
        JSON,
    )
    .await;
    create_rs(&admin, "web", 1, "web").await;
    let uid = rs_uid(&admin, "web").await;

    let owned = wait_for_pods(&admin, &uid, 1, "the orphan was never adopted").await;
    assert_eq!(
        owned[0]["metadata"]["name"], "stray",
        "creating a new pod while a matching orphan exists would over-provision"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(pods(&admin).await.len(), 1, "no extra pod may appear");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replication_controller_is_driven_by_the_same_code() {
    let api = Apiserver::start("rc-create").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    must(
        &admin,
        Method::POST,
        &format!("/api/v1/namespaces/{NS}/replicationcontrollers"),
        Some(json!({"apiVersion": "v1", "kind": "ReplicationController",
            "metadata": {"name": "old"},
            "spec": {"replicas": 2, "selector": {"app": "old"}, "template": template("old")}})),
        JSON,
    )
    .await;
    let rc = must(
        &admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/replicationcontrollers/old"),
        None,
        JSON,
    )
    .await;
    let uid = rc["metadata"]["uid"].as_str().unwrap().to_owned();
    let created = wait_for_pods(&admin, &uid, 2, "RC pods never created").await;
    assert_eq!(
        created[0]["metadata"]["ownerReferences"][0]["kind"],
        "ReplicationController"
    );
    let status = eventually(
        "RC status never updated",
        || async {
            must(
                &admin,
                Method::GET,
                &format!("/api/v1/namespaces/{NS}/replicationcontrollers/old"),
                None,
                JSON,
            )
            .await["status"]
                .clone()
        },
        |s| s["replicas"] == 2,
    )
    .await;
    assert!(
        status.get("terminatingReplicas").is_none(),
        "the ReplicationController API has no terminatingReplicas"
    );
}
