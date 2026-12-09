//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. The apiserver stamps no
//! PersistentVolume finalizer, so without this controller a PV deletes while a claim is still
//! bound to it.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::persistentvolume_protection::NAME;
use u7s_kcm::protection::PV_FINALIZER;

const WITHIN: Duration = Duration::from_secs(30);

async fn call(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap();
    assert!(st.is_success(), "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn get(admin: &Admin, name: &str) -> Option<Value> {
    let (st, b) = admin
        .0
        .request(
            Method::GET,
            &format!("/api/v1/persistentvolumes/{name}"),
            None,
        )
        .await
        .unwrap();
    st.is_success().then(|| serde_json::from_str(&b).unwrap())
}

async fn create(admin: &Admin, name: &str) {
    let pv = json!({"apiVersion": "v1", "kind": "PersistentVolume",
        "metadata": {"name": name},
        "spec": {"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"],
                 "hostPath": {"path": "/tmp/x"}}});
    call(
        admin,
        Method::POST,
        "/api/v1/persistentvolumes",
        Some(pv),
        "application/json",
    )
    .await;
}

async fn set_phase(admin: &Admin, name: &str, phase: &str) {
    call(
        admin,
        Method::PATCH,
        &format!("/api/v1/persistentvolumes/{name}/status"),
        Some(json!({"status": {"phase": phase}})),
        "application/merge-patch+json",
    )
    .await;
}

async fn delete(admin: &Admin, name: &str) {
    call(
        admin,
        Method::DELETE,
        &format!("/api/v1/persistentvolumes/{name}"),
        None,
        "application/json",
    )
    .await;
}

fn has_finalizer(pv: &Value) -> bool {
    pv["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|f| f.iter().any(|x| x == PV_FINALIZER))
}

async fn wait_for(admin: &Admin, name: &str, what: &str, ok: impl Fn(Option<&Value>) -> bool) {
    let mut stall = Stall::new(WITHIN);
    loop {
        let pv = get(admin, name).await;
        if ok(pv.as_ref()) {
            return;
        }
        stall.check(format!("{pv:?}"), what, &pv);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bound_pv_stays_terminating_until_released_then_goes_away() {
    let api = Apiserver::start("pvprot").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create(&admin, "pv1").await;
    wait_for(
        &admin,
        "pv1",
        "finalizer was never added to a new PV",
        |p| p.is_some_and(has_finalizer),
    )
    .await;

    set_phase(&admin, "pv1", "Bound").await;
    delete(&admin, "pv1").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let pv = get(&admin, "pv1").await.expect(
        "a Bound PV was removed on delete; its claim would lose the volume it is mounted from",
    );
    assert!(pv["metadata"]["deletionTimestamp"].is_string());
    assert!(
        has_finalizer(&pv),
        "finalizer dropped while the PV is Bound"
    );

    set_phase(&admin, "pv1", "Released").await;
    wait_for(&admin, "pv1", "Released PV never finished deleting", |p| {
        p.is_none()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unbound_pv_deletes_promptly() {
    let api = Apiserver::start("pvprot-free").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create(&admin, "pv2").await;
    wait_for(&admin, "pv2", "finalizer was never added", |p| {
        p.is_some_and(has_finalizer)
    })
    .await;
    delete(&admin, "pv2").await;
    wait_for(&admin, "pv2", "an Available PV is stuck Terminating", |p| {
        p.is_none()
    })
    .await;
}

const OWN_IDENTITY: &[&str] = &["--use-service-account-credentials"];

/// The role grants get, list, watch and update on persistentvolumes, not patch; any other write
/// verb is a 403 and the PV is never protected or released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_identity_protects_and_releases_with_update() {
    let api = Apiserver::start("pvprot-sa").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create(&admin, "pv3").await;
    wait_for(&admin, "pv3", "finalizer add under own SA", |p| {
        p.is_some_and(has_finalizer)
    })
    .await;
    delete(&admin, "pv3").await;
    wait_for(&admin, "pv3", "finalizer removal under own SA", |p| {
        p.is_none()
    })
    .await;
}

/// Smoke test under label churn, not conflict coverage: the controller GETs fresh state before each
/// PUT, so this passes even if the resourceVersion pin is removed.
/// The pin is covered by the unit tests on the patch builders.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn label_churn_smoke_the_finalizer_is_stamped_and_the_labels_survive() {
    let api = Apiserver::start("pvprot-conflict").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create(&admin, "pv4").await;
    for i in 0..40 {
        call(
            &admin,
            Method::PATCH,
            "/api/v1/persistentvolumes/pv4",
            Some(json!({"metadata": {"labels": {"gen": i.to_string()}}})),
            "application/merge-patch+json",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    wait_for(&admin, "pv4", "finalizer lost to conflicts", |p| {
        p.is_some_and(has_finalizer)
    })
    .await;
    let pv = get(&admin, "pv4").await.unwrap();
    assert_eq!(
        pv["metadata"]["labels"]["gen"], "39",
        "label churn smoke: the controller rewrote the labels"
    );
}
