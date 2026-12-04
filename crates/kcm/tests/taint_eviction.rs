//! `delete_pod` against a real u7s-apiserver: the uid it was asked to evict is the only pod it
//! may touch, because a recreated pod of the same name is a different workload.

mod common;

use common::*;
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use u7s_kcm::controllers::taint_eviction::delete_pod;

const PODS: &str = "/api/v1/namespaces/default/pods";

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

async fn create_pod(admin: &Admin, name: &str) -> String {
    let pod = json!({"apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "finalizers": ["test/hold"]},
        "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]}});
    let (st, b) = send(admin, Method::POST, PODS, Some(pod), "application/json").await;
    assert!(st.is_success(), "create {name}: {st} {b}");
    b["metadata"]["uid"].as_str().unwrap().to_owned()
}

async fn get(admin: &Admin, name: &str) -> Option<Value> {
    let (st, b) = send(
        admin,
        Method::GET,
        &format!("{PODS}/{name}"),
        None,
        "application/json",
    )
    .await;
    (st != StatusCode::NOT_FOUND).then_some(b)
}

async fn release(admin: &Admin, name: &str) {
    let (st, b) = send(
        admin,
        Method::PATCH,
        &format!("{PODS}/{name}"),
        Some(json!({"metadata": {"finalizers": null}})),
        "application/merge-patch+json",
    )
    .await;
    assert!(
        st.is_success() || st == StatusCode::NOT_FOUND,
        "release {name}: {st} {b}"
    );
}

fn disrupted(pod: &Value) -> bool {
    pod["status"]["conditions"]
        .as_array()
        .is_some_and(|c| c.iter().any(|c| c["type"] == "DisruptionTarget"))
}

#[tokio::test]
async fn evicting_a_pod_that_is_already_gone_is_a_no_op() {
    let api = Apiserver::start("taint-evict-gone").await;
    let admin = api.admin();
    delete_pod(&admin.0, "default", "never-existed", "u")
        .await
        .expect("a missing pod needs nothing, and an error would be retried");
}

#[tokio::test]
async fn an_eviction_aimed_at_a_replaced_pod_leaves_its_replacement_alone() {
    let api = Apiserver::start("taint-evict-reborn").await;
    let admin = api.admin();
    let old = create_pod(&admin, "reborn").await;
    release(&admin, "reborn").await;
    let (st, _) = send(
        &admin,
        Method::DELETE,
        &format!("{PODS}/reborn?gracePeriodSeconds=0"),
        None,
        "application/json",
    )
    .await;
    assert!(st.is_success());
    eventually_true(
        "old pod gone",
        std::time::Duration::from_secs(10),
        async || get(&admin, "reborn").await.is_none(),
    )
    .await;
    let new = create_pod(&admin, "reborn").await;
    assert_ne!(old, new);

    delete_pod(&admin.0, "default", "reborn", &old)
        .await
        .unwrap();

    let live = get(&admin, "reborn")
        .await
        .expect("replacement must still exist");
    assert!(
        live["metadata"]["deletionTimestamp"].is_null() && !disrupted(&live),
        "evicting the old uid must not delete or mark the new workload: {live}"
    );
}

#[tokio::test]
async fn eviction_marks_the_pod_disrupted_then_deletes_that_uid() {
    let api = Apiserver::start("taint-evict-delete").await;
    let admin = api.admin();
    let uid = create_pod(&admin, "victim").await;

    delete_pod(&admin.0, "default", "victim", &uid)
        .await
        .unwrap();

    let live = get(&admin, "victim")
        .await
        .expect("the finalizer keeps the pod visible");
    assert!(
        !live["metadata"]["deletionTimestamp"].is_null(),
        "a pod on a tainted node must be deleted: {live}"
    );
    assert!(
        disrupted(&live),
        "the pod must record why it was deleted: {live}"
    );
    release(&admin, "victim").await;
}
