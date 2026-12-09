//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. The apiserver stamps no
//! PVC finalizer, so without this controller an in-use claim deletes immediately and its
//! provisioner can delete a volume a pod still has mounted.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::persistentvolumeclaim_protection::NAME;
use u7s_kcm::protection::PVC_FINALIZER;

const WITHIN: Duration = Duration::from_secs(30);
const NS: &str = "default";

async fn call(admin: &Admin, m: Method, path: &str, body: Option<Value>) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), "application/json")
        .await
        .unwrap();
    assert!(st.is_success(), "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

fn pvc_path(name: &str) -> String {
    format!("/api/v1/namespaces/{NS}/persistentvolumeclaims/{name}")
}

async fn get(admin: &Admin, path: &str) -> Option<Value> {
    let (st, b) = admin.0.request(Method::GET, path, None).await.unwrap();
    st.is_success().then(|| serde_json::from_str(&b).unwrap())
}

async fn create_pvc(admin: &Admin, name: &str) {
    let pvc = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {"name": name},
        "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}});
    call(
        admin,
        Method::POST,
        &format!("/api/v1/namespaces/{NS}/persistentvolumeclaims"),
        Some(pvc),
    )
    .await;
}

async fn create_pod(admin: &Admin, name: &str, claim: &str, node: &str) {
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name},
        "spec": {"nodeName": node, "containers": [{"name": "c", "image": "x"}],
                 "volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": claim}}]}});
    call(
        admin,
        Method::POST,
        &format!("/api/v1/namespaces/{NS}/pods"),
        Some(pod),
    )
    .await;
}

fn has_finalizer(pvc: &Value) -> bool {
    pvc["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|f| f.iter().any(|x| x == PVC_FINALIZER))
}

async fn wait_for(admin: &Admin, path: &str, what: &str, ok: impl Fn(Option<&Value>) -> bool) {
    let mut stall = Stall::new(WITHIN);
    loop {
        let o = get(admin, path).await;
        if ok(o.as_ref()) {
            return;
        }
        stall.check(format!("{o:?}"), what, &o);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_used_by_a_scheduled_pod_stays_terminating_until_the_pod_is_gone() {
    let api = Apiserver::start("pvcprot").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_pvc(&admin, "data").await;
    wait_for(
        &admin,
        &pvc_path("data"),
        "finalizer was never added",
        |p| p.is_some_and(has_finalizer),
    )
    .await;
    create_pod(&admin, "user", "data", "node1").await;

    call(&admin, Method::DELETE, &pvc_path("data"), None).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let pvc = get(&admin, &pvc_path("data")).await.expect(
        "claim was removed while a pod still uses it; its volume could be deleted under the pod",
    );
    assert!(pvc["metadata"]["deletionTimestamp"].is_string());
    assert!(has_finalizer(&pvc));

    call(
        &admin,
        Method::DELETE,
        &format!("/api/v1/namespaces/{NS}/pods/user?gracePeriodSeconds=0"),
        None,
    )
    .await;
    wait_for(
        &admin,
        &pvc_path("data"),
        "claim stayed Terminating after its last pod was deleted",
        |p| p.is_none(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unused_claim_deletes_promptly() {
    let api = Apiserver::start("pvcprot-free").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_pvc(&admin, "idle").await;
    create_pod(&admin, "unscheduled", "idle", "").await;
    wait_for(
        &admin,
        &pvc_path("idle"),
        "finalizer was never added",
        |p| p.is_some_and(has_finalizer),
    )
    .await;
    call(&admin, Method::DELETE, &pvc_path("idle"), None).await;
    wait_for(
        &admin,
        &pvc_path("idle"),
        "claim referenced only by an unscheduled pod is stuck Terminating",
        |p| p.is_none(),
    )
    .await;
}

const OWN_IDENTITY: &[&str] = &["--use-service-account-credentials"];

/// The role grants get, list, watch and update on persistentvolumeclaims, not patch; any other
/// write verb is a 403 and the claim is never protected or released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_identity_protects_and_releases_with_update() {
    let api = Apiserver::start("pvcprot-sa").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create_pvc(&admin, "own").await;
    wait_for(
        &admin,
        &pvc_path("own"),
        "finalizer add under own SA",
        |p| p.is_some_and(has_finalizer),
    )
    .await;
    call(&admin, Method::DELETE, &pvc_path("own"), None).await;
    wait_for(
        &admin,
        &pvc_path("own"),
        "finalizer removal under own SA",
        |p| p.is_none(),
    )
    .await;
}

/// Smoke test under label churn, not conflict coverage: the controller GETs fresh state before each
/// PUT, so this passes even if the resourceVersion pin is removed.
/// The pin is covered by the unit tests on the patch builders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn label_churn_smoke_the_finalizer_is_stamped_and_the_labels_survive() {
    let api = Apiserver::start("pvcprot-conflict").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create_pvc(&admin, "busy").await;
    for i in 0..40 {
        let (st, b) = admin
            .0
            .request_with_content_type(
                Method::PATCH,
                &pvc_path("busy"),
                Some(json!({"metadata": {"labels": {"gen": i.to_string()}}}).to_string()),
                "application/merge-patch+json",
            )
            .await
            .unwrap();
        assert!(st.is_success(), "patch: {st} {b}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for(
        &admin,
        &pvc_path("busy"),
        "finalizer lost to conflicts",
        |p| p.is_some_and(has_finalizer),
    )
    .await;
    let pvc = get(&admin, &pvc_path("busy")).await.unwrap();
    assert_eq!(
        pvc["metadata"]["labels"]["gen"], "39",
        "label churn smoke: the controller rewrote the labels"
    );
}
