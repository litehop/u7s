//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A ResourceQuota's
//! `status.used` is what a user reads to see why a pod was refused, and what admission trusts as
//! the baseline for the next create, so a stale value either blocks work that fits or admits
//! work that does not.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::resourcequota::NAME;

/// Shorter than the apiserver's own 30 s quota reconciliation, so a status that only that sweep
/// would have fixed cannot pass for the controller's work.
const WITHIN: Duration = Duration::from_secs(10);
const MERGE: &str = "application/merge-patch+json";
const PODS: &str = "/api/v1/namespaces/default/pods";
const QUOTAS: &str = "/api/v1/namespaces/default/resourcequotas";

/// Starts the controller and returns once its caches have synced. A test that changes things
/// while the process is still booting would be passing on the controller's first sync, which
/// reads the final state whatever the replenishment triggers do.
async fn controller_running(api: &Apiserver) -> Kcm {
    controller_running_with(api, &[]).await
}

async fn controller_running_with(api: &Apiserver, extra_args: &[&str]) -> Kcm {
    let kcm = Kcm::start_logged_with(api, &[NAME], extra_args);
    eventually_true(
        "resourcequota controller started",
        Duration::from_secs(30),
        async || kcm.log().contains("resourcequota-controller started"),
    )
    .await;
    kcm
}

async fn call(admin: &Admin, method: Method, path: &str, body: Value, ct: Option<&str>) -> Value {
    let body = Some(body.to_string());
    let (st, b) = match ct {
        Some(ct) => admin
            .0
            .request_with_content_type(method, path, body, ct)
            .await
            .unwrap(),
        None => admin.0.request(method, path, body).await.unwrap(),
    };
    assert!(st.is_success(), "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn get(admin: &Admin, path: &str) -> Value {
    call(admin, Method::GET, path, Value::Null, None).await
}

async fn create_pod(admin: &Admin, name: &str, cpu: &str) {
    call(
        admin,
        Method::POST,
        PODS,
        json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name},
            "spec": {"containers": [{"name": "c", "image": "busybox",
                "resources": {"requests": {"cpu": cpu}}}]}}),
        None,
    )
    .await;
}

async fn set_phase(admin: &Admin, name: &str, phase: &str) {
    call(
        admin,
        Method::PATCH,
        &format!("{PODS}/{name}/status"),
        json!({"status": {"phase": phase}}),
        Some(MERGE),
    )
    .await;
}

async fn create_quota(admin: &Admin, name: &str, hard: Value) {
    call(
        admin,
        Method::POST,
        QUOTAS,
        json!({"apiVersion": "v1", "kind": "ResourceQuota", "metadata": {"name": name},
            "spec": {"hard": hard}}),
        None,
    )
    .await;
}

async fn used_where(admin: &Admin, name: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    eventually(
        what,
        WITHIN,
        || async { get(admin, &format!("{QUOTAS}/{name}")).await["status"].clone() },
        |s| ok(&s["used"]),
    )
    .await["used"]
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_pod_is_released_in_status_used_end_to_end() {
    let api = Apiserver::start("rq-finished").await;
    let admin = api.admin();
    let _kcm = controller_running(&api).await;
    create_quota(
        &admin,
        "q",
        json!({"pods": "2", "requests.cpu": "2", "count/pods": "5"}),
    )
    .await;
    create_pod(&admin, "a", "1").await;
    create_pod(&admin, "b", "500m").await;
    used_where(&admin, "q", "both pods charged", |u| {
        u["pods"] == "2" && u["requests.cpu"] == "1500m"
    })
    .await;

    set_phase(&admin, "a", "Succeeded").await;
    let u = used_where(&admin, "q", "finished pod released", |u| u["pods"] == "1").await;
    assert_eq!(
        (&u["requests.cpu"], &u["count/pods"]),
        (&json!("500m"), &json!("2")),
        "end to end, with the apiserver's own recompute also firing (so this does not isolate the \
         controller's pod-release trigger, which `pod_released` unit tests cover): a Succeeded pod must free its CPU and its slot but still be counted as an object: \
         a Job namespace otherwise stays full after every run"
    );
}

/// Under its own `system:controller:resourcequota-controller` role (no `get resourcequotas`), the
/// status must still be written, from the cache; a live GET would be refused and every quota's
/// status would stay empty in a hardened cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_is_written_under_the_upstream_role_without_a_live_get() {
    let api = Apiserver::start("rq-own-role").await;
    let admin = api.admin();
    let kcm = controller_running_with(&api, &["--use-service-account-credentials"]).await;
    create_pod(&admin, "a", "1").await;
    create_pod(&admin, "b", "500m").await;
    create_quota(&admin, "q", json!({"pods": "2", "requests.cpu": "2"})).await;
    used_where(&admin, "q", "both pods charged", |u| u["pods"] == "2").await;
    set_phase(&admin, "a", "Succeeded").await;
    used_where(&admin, "q", "finished pod released", |u| {
        u["pods"] == "1" && u["requests.cpu"] == "500m"
    })
    .await;
    let log = kcm.log();
    assert!(
        !log.contains("is not allowed") && !log.contains("HTTP 403"),
        "the controller must not need a verb its upstream role lacks (a bare \"403\" would match a \
         log timestamp such as .140386Z):\n{log}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pod_delete_recalculates_so_drifted_usage_is_corrected() {
    let api = Apiserver::start("rq-drift").await;
    let admin = api.admin();
    let _kcm = controller_running(&api).await;
    create_quota(&admin, "q", json!({"pods": "10"})).await;
    create_pod(&admin, "a", "1").await;
    create_pod(&admin, "b", "1").await;
    used_where(&admin, "q", "pods charged", |u| u["pods"] == "2").await;

    call(
        &admin,
        Method::PATCH,
        &format!("{QUOTAS}/q/status"),
        json!({"status": {"used": {"pods": "7"}}}),
        Some(MERGE),
    )
    .await;
    call(
        &admin,
        Method::DELETE,
        &format!("{PODS}/a"),
        Value::Null,
        None,
    )
    .await;

    let u = used_where(&admin, "q", "recalculated after the delete", |u| {
        u["pods"] == "1"
    })
    .await;
    assert_eq!(
        u["pods"], "1",
        "deleting a pod must trigger a full recalculation, not a -1 on a drifted counter (7 - 1 = 6)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_created_after_its_objects_reports_their_usage() {
    let api = Apiserver::start("rq-late").await;
    let admin = api.admin();
    let _kcm = controller_running(&api).await;
    create_pod(&admin, "a", "1").await;
    call(
        &admin,
        Method::POST,
        "/api/v1/namespaces/default/persistentvolumeclaims",
        json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": "pvc"},
            "spec": {"storageClassName": "gold", "accessModes": ["ReadWriteOnce"],
                "resources": {"requests": {"storage": "1Gi"}}}}),
        None,
    )
    .await;
    create_quota(
        &admin,
        "q",
        json!({"pods": "5", "requests.storage": "10Gi",
            "gold.storageclass.storage.k8s.io/persistentvolumeclaims": "3"}),
    )
    .await;

    let u = used_where(&admin, "q", "existing objects counted", |u| {
        u["pods"] == "1" && u["requests.storage"] == "1Gi"
    })
    .await;
    assert_eq!(
        u["gold.storageclass.storage.k8s.io/persistentvolumeclaims"], "1",
        "a quota created after its objects must still account for them, including per storage class"
    );
    let status = get(&admin, &format!("{QUOTAS}/q")).await["status"].clone();
    assert_eq!(status["hard"]["pods"], "5", "status.hard mirrors spec.hard");
}
