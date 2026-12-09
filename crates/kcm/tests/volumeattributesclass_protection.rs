//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. The apiserver stamps
//! `kubernetes.io/vac-protection` on every VolumeAttributesClass and only this controller removes
//! it, so without it a deleted class stays Terminating forever.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::volumeattributesclass_protection::NAME;

const WITHIN: Duration = Duration::from_secs(30);
const VAC: &str = "/apis/storage.k8s.io/v1/volumeattributesclasses";
const PVCS: &str = "/api/v1/namespaces/default/persistentvolumeclaims";

async fn call(admin: &Admin, m: Method, path: &str, body: Option<Value>) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), "application/json")
        .await
        .unwrap();
    assert!(st.is_success(), "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn get(admin: &Admin, path: &str) -> Option<Value> {
    let (st, b) = admin.0.request(Method::GET, path, None).await.unwrap();
    st.is_success().then(|| serde_json::from_str(&b).unwrap())
}

async fn create_vac(admin: &Admin, name: &str) {
    let vac = json!({"apiVersion": "storage.k8s.io/v1", "kind": "VolumeAttributesClass",
        "metadata": {"name": name}, "driverName": "csi.example.com",
        "parameters": {"iops": "100"}});
    call(admin, Method::POST, VAC, Some(vac)).await;
}

async fn wait_gone(admin: &Admin, path: &str, what: &str) {
    let mut stall = Stall::new(WITHIN);
    loop {
        let o = get(admin, path).await;
        if o.is_none() {
            return;
        }
        stall.check(format!("{o:?}"), what, &o);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_unused_class_is_released_instead_of_hanging_terminating() {
    let api = Apiserver::start("vacprot-free").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_vac(&admin, "free").await;
    call(&admin, Method::DELETE, &format!("{VAC}/free"), None).await;
    wait_gone(
        &admin,
        &format!("{VAC}/free"),
        "unused VolumeAttributesClass is stuck Terminating; the apiserver relies on this controller",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn class_referenced_by_a_claim_survives_deletion_until_the_claim_is_gone() {
    let api = Apiserver::start("vacprot-used").await;
    let admin = api.admin();

    // The claim exists before the controller starts, so it is in the informer's initial list.
    // Creating it after start races the PVC and VAC watch streams: upstream decides on informer
    // caches only, so a class delete that overtakes the claim's event legitimately releases it.
    create_vac(&admin, "gold").await;
    let pvc = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {"name": "c"},
        "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}},
                 "volumeAttributesClassName": "gold"}});
    call(&admin, Method::POST, PVCS, Some(pvc)).await;

    let kcm = Kcm::start_logged(&api, &[NAME]);
    eventually_true(
        "controller never reached its sync loop",
        WITHIN,
        async || kcm.log().contains(&format!("{NAME} started")),
    )
    .await;

    call(&admin, Method::DELETE, &format!("{VAC}/gold"), None).await;
    let path = format!("{VAC}/gold");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let vac = get(&admin, &path)
            .await
            .expect("class removed while a claim still references it");
        assert!(vac["metadata"]["deletionTimestamp"].is_string());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    call(&admin, Method::DELETE, &format!("{PVCS}/c"), None).await;
    wait_gone(
        &admin,
        &format!("{VAC}/gold"),
        "class stayed Terminating after its last claim was deleted",
    )
    .await;
}

const OWN_IDENTITY: &[&str] = &["--use-service-account-credentials"];
const FINALIZER: &str = "kubernetes.io/vac-protection";

fn has_finalizer(vac: &Value) -> bool {
    vac["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|f| f.iter().any(|x| x == FINALIZER))
}

/// The role grants get, list, watch and update on volumeattributesclasses, not patch; any other
/// write verb is a 403 and a deleted class stays Terminating.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_identity_releases_a_deleted_class_with_update() {
    let api = Apiserver::start("vacprot-sa").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create_vac(&admin, "own").await;
    call(&admin, Method::DELETE, &format!("{VAC}/own"), None).await;
    wait_gone(
        &admin,
        &format!("{VAC}/own"),
        "class stuck Terminating under own SA",
    )
    .await;
}

/// Smoke test under label churn, not conflict coverage: the controller GETs fresh state before each
/// PUT, so this passes even if the resourceVersion pin is removed.
/// The pin is covered by the unit tests on the patch builders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn label_churn_smoke_the_class_is_still_released() {
    let api = Apiserver::start("vacprot-conflict").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create_vac(&admin, "busy").await;
    let path = format!("{VAC}/busy");
    let mut stall = Stall::new(WITHIN);
    while !get(&admin, &path).await.is_some_and(|v| has_finalizer(&v)) {
        stall.check(String::new(), "vac-protection finalizer never stamped", &());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    call(&admin, Method::DELETE, &path, None).await;
    for i in 0..40 {
        let (st, _) = admin
            .0
            .request_with_content_type(
                Method::PATCH,
                &path,
                Some(json!({"metadata": {"labels": {"gen": i.to_string()}}}).to_string()),
                "application/merge-patch+json",
            )
            .await
            .unwrap();
        assert!(st.is_success() || st.as_u16() == 404, "patch: {st}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_gone(&admin, &path, "label churn smoke: class stayed Terminating").await;
}
