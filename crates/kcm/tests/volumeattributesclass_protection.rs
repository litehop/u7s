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
    let _kcm = Kcm::start(&api, &[NAME]);

    create_vac(&admin, "gold").await;
    let pvc = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {"name": "c"},
        "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}},
                 "volumeAttributesClassName": "gold"}});
    call(&admin, Method::POST, PVCS, Some(pvc)).await;

    call(&admin, Method::DELETE, &format!("{VAC}/gold"), None).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let vac = get(&admin, &format!("{VAC}/gold"))
        .await
        .expect("class removed while a claim still references it");
    assert!(vac["metadata"]["deletionTimestamp"].is_string());

    call(&admin, Method::DELETE, &format!("{PVCS}/c"), None).await;
    wait_gone(
        &admin,
        &format!("{VAC}/gold"),
        "class stayed Terminating after its last claim was deleted",
    )
    .await;
}
