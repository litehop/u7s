//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Without pod GC,
//! finished and stranded pods stay in the store forever, and pods on vanished nodes
//! never leave Running.

mod common;

use common::*;
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::pod_gc::NAME;

const PODS: &str = "/api/v1/namespaces/default/pods";

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver, threshold: i32) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args(["--controllers", NAME])
            .args(["--terminated-pod-gc-threshold", &threshold.to_string()])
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

async fn send(
    admin: &Admin,
    m: Method,
    path: &str,
    body: Option<Value>,
    ct: &str,
) -> (StatusCode, Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap();
    (st, serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn create_pod(admin: &Admin, name: &str, extra_meta: Value, node: Option<&str>) {
    let mut spec = json!({"containers": [{"name": "c", "image": "busybox"}]});
    if let Some(n) = node {
        spec["nodeName"] = json!(n);
    }
    let mut meta = json!({"name": name});
    meta.as_object_mut()
        .unwrap()
        .extend(extra_meta.as_object().unwrap().clone());
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": meta, "spec": spec});
    let (st, b) = send(admin, Method::POST, PODS, Some(pod), "application/json").await;
    assert!(st.is_success(), "create pod {name}: {st} {b}");
}

async fn set_phase(admin: &Admin, name: &str, phase: &str) {
    let (st, b) = send(
        admin,
        Method::PATCH,
        &format!("{PODS}/{name}/status"),
        Some(json!({"status": {"phase": phase}})),
        "application/merge-patch+json",
    )
    .await;
    assert!(st.is_success(), "set phase {name}: {st} {b}");
}

async fn get_pod(admin: &Admin, name: &str) -> Option<Value> {
    let (st, b) = send(
        admin,
        Method::GET,
        &format!("{PODS}/{name}"),
        None,
        "application/json",
    )
    .await;
    st.is_success().then_some(b)
}

async fn eventually(what: &str, within: Duration, mut ok: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !ok().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminated_pods_accumulate_without_bound_so_those_over_the_threshold_are_culled_oldest_first(
) {
    let api = Apiserver::start("podgc-threshold").await;
    let admin = api.admin();
    // Names sort opposite to creation order, so a name-ordered cull would pick the wrong pods.
    for (i, name) in ["z-oldest", "m-middle", "a-newest"].iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(1100)).await; // creationTimestamp is per second
        }
        create_pod(&admin, name, json!({}), None).await;
        set_phase(&admin, name, "Succeeded").await;
    }
    create_pod(&admin, "still-running", json!({}), None).await;
    let _kcm = Kcm::start(&api, 1);

    eventually(
        "terminated pods over the threshold were never culled",
        Duration::from_secs(30),
        async || {
            get_pod(&admin, "z-oldest").await.is_none()
                && get_pod(&admin, "m-middle").await.is_none()
        },
    )
    .await;
    assert!(
        get_pod(&admin, "a-newest").await.is_some(),
        "the threshold is a floor on what is kept: the newest terminated pod must survive"
    );
    assert!(
        get_pod(&admin, "still-running").await.is_some(),
        "non-terminated pods never count towards the threshold"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pod_on_a_deleted_node_is_removed_but_pod_on_a_live_node_is_kept() {
    let api = Apiserver::start("podgc-orphan").await;
    let admin = api.admin();
    for node in ["doomed", "live"] {
        let (st, b) = send(
            &admin,
            Method::POST,
            "/api/v1/nodes",
            Some(json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": node}})),
            "application/json",
        )
        .await;
        assert!(st.is_success(), "create node {node}: {st} {b}");
    }
    create_pod(&admin, "orphan", json!({}), Some("doomed")).await;
    create_pod(&admin, "survivor", json!({}), Some("live")).await;
    let (st, b) = send(
        &admin,
        Method::DELETE,
        "/api/v1/nodes/doomed",
        None,
        "application/json",
    )
    .await;
    assert!(st.is_success(), "delete node: {st} {b}");
    // Deleted before the controller starts, so its first pass starts the 40s quarantine.
    let _kcm = Kcm::start(&api, 12500);

    eventually(
        "a pod bound to a deleted node stays Running forever: no kubelet will ever finish it",
        Duration::from_secs(90),
        async || get_pod(&admin, "orphan").await.is_none(),
    )
    .await;
    assert!(
        get_pod(&admin, "survivor").await.is_some(),
        "a pod on a node that still exists must not be collected"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unscheduled_terminating_pod_is_marked_failed_instead_of_hanging_forever() {
    let api = Apiserver::start("podgc-unscheduled").await;
    let admin = api.admin();
    // The finalizer keeps the pod terminating, which is the only way an unscheduled pod
    // stays visible after DELETE.
    create_pod(
        &admin,
        "stuck",
        json!({"finalizers": ["example.com/hold"]}),
        None,
    )
    .await;
    let (st, b) = send(
        &admin,
        Method::DELETE,
        &format!("{PODS}/stuck"),
        None,
        "application/json",
    )
    .await;
    assert!(st.is_success(), "delete: {st} {b}");
    let pod = get_pod(&admin, "stuck")
        .await
        .expect("finalizer keeps the pod");
    assert!(pod["metadata"]["deletionTimestamp"].is_string());
    let _kcm = Kcm::start(&api, 12500);

    eventually(
        "an unscheduled terminating pod was left in its non-terminal phase",
        Duration::from_secs(30),
        async || {
            get_pod(&admin, "stuck")
                .await
                .is_none_or(|p| p["status"]["phase"] == "Failed")
        },
    )
    .await;
}
