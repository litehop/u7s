//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Without the binder no claim
//! binds, so no pod with a persistent volume (the WordPress fixture) ever starts.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::persistentvolume_binder::NAME;

const WITHIN: Duration = Duration::from_secs(30);
const PVS: &str = "/api/v1/persistentvolumes";
const PVCS: &str = "/api/v1/namespaces/default/persistentvolumeclaims";
const CLASSES: &str = "/apis/storage.k8s.io/v1/storageclasses";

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

async fn create_pv(admin: &Admin, name: &str, size: &str, extra: Value) {
    let mut pv = json!({"apiVersion": "v1", "kind": "PersistentVolume",
        "metadata": {"name": name},
        "spec": {"capacity": {"storage": size}, "accessModes": ["ReadWriteOnce"],
                 "persistentVolumeReclaimPolicy": "Retain", "storageClassName": "",
                 "hostPath": {"path": "/tmp/x"}}});
    for (k, v) in extra.as_object().unwrap() {
        pv["spec"][k] = v.clone();
    }
    call(admin, Method::POST, PVS, Some(pv)).await;
}

async fn create_pvc(admin: &Admin, name: &str, size: &str, class: &str) -> Value {
    let pvc = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {"name": name},
        "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": class,
                 "resources": {"requests": {"storage": size}}}});
    call(admin, Method::POST, PVCS, Some(pvc)).await
}

async fn wait_for(admin: &Admin, path: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let mut stall = Stall::new(WITHIN);
    loop {
        let o = get(admin, path).await;
        if let Some(v) = o.as_ref().filter(|v| ok(v)) {
            return v.clone();
        }
        stall.check(format!("{o:?}"), what, &o);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_binds_the_smallest_fitting_static_volume_and_release_follows_claim_deletion() {
    let api = Apiserver::start("binder-static").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_pv(&admin, "big", "10Gi", json!({})).await;
    create_pv(&admin, "fit", "2Gi", json!({})).await;
    wait_for(
        &admin,
        &format!("{PVS}/fit"),
        "volume never became Available",
        |p| p["status"]["phase"] == "Available",
    )
    .await;
    let claim = create_pvc(&admin, "data", "1Gi", "").await;

    let bound = wait_for(&admin, &format!("{PVCS}/data"), "claim never bound", |c| {
        c["status"]["phase"] == "Bound"
    })
    .await;
    assert_eq!(
        bound["spec"]["volumeName"], "fit",
        "the 10Gi volume must stay free for a big claim"
    );
    assert_eq!(bound["status"]["capacity"]["storage"], "2Gi");
    assert_eq!(
        bound["metadata"]["annotations"]["pv.kubernetes.io/bind-completed"],
        "yes"
    );
    let pv = wait_for(
        &admin,
        &format!("{PVS}/fit"),
        "volume never became Bound",
        |p| p["status"]["phase"] == "Bound",
    )
    .await;
    assert_eq!(pv["spec"]["claimRef"]["uid"], claim["metadata"]["uid"]);

    call(&admin, Method::DELETE, &format!("{PVCS}/data"), None).await;
    wait_for(
        &admin,
        &format!("{PVS}/fit"),
        "volume of a deleted claim was not Released",
        |p| p["status"]["phase"] == "Released",
    )
    .await;
}

const OWN_IDENTITY: &[&str] = &["--use-service-account-credentials"];

/// The role grants update on persistentvolumes, persistentvolumes/status, persistentvolumeclaims
/// and persistentvolumeclaims/status, not patch; any other write verb is a 403 and no claim binds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_identity_binds_and_releases_with_update_verbs() {
    let api = Apiserver::start("binder-sa").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create_pv(&admin, "vol", "2Gi", json!({})).await;
    create_pvc(&admin, "data", "1Gi", "").await;
    wait_for(&admin, &format!("{PVCS}/data"), "claim never bound", |c| {
        c["status"]["phase"] == "Bound" && c["spec"]["volumeName"] == "vol"
    })
    .await;
    wait_for(&admin, &format!("{PVS}/vol"), "volume never Bound", |p| {
        p["status"]["phase"] == "Bound"
    })
    .await;
    call(&admin, Method::DELETE, &format!("{PVCS}/data"), None).await;
    wait_for(
        &admin,
        &format!("{PVS}/vol"),
        "volume never Released",
        |p| p["status"]["phase"] == "Released",
    )
    .await;
}

async fn label(admin: &Admin, path: &str, gen: usize) {
    let (st, b) = admin
        .0
        .request_with_content_type(
            Method::PATCH,
            path,
            Some(json!({"metadata": {"labels": {"gen": gen.to_string()}}}).to_string()),
            "application/merge-patch+json",
        )
        .await
        .unwrap();
    assert!(st.is_success(), "{path}: {st} {b}");
}

/// Smoke test under label churn, not conflict coverage: the binder GETs fresh state before each PUT,
/// so this passes even if the resourceVersion pin is removed; the pin is covered by the unit tests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn label_churn_smoke_the_claim_still_binds() {
    let api = Apiserver::start("binder-conflict").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, &[NAME], OWN_IDENTITY);

    create_pv(&admin, "vol", "2Gi", json!({})).await;
    create_pvc(&admin, "data", "1Gi", "").await;
    for i in 0..40 {
        label(&admin, &format!("{PVS}/vol"), i).await;
        label(&admin, &format!("{PVCS}/data"), i).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let claim = wait_for(&admin, &format!("{PVCS}/data"), "claim never bound", |c| {
        c["status"]["phase"] == "Bound" && c["spec"]["volumeName"] == "vol"
    })
    .await;
    let pv = wait_for(&admin, &format!("{PVS}/vol"), "volume never Bound", |p| {
        p["status"]["phase"] == "Bound"
    })
    .await;
    assert_eq!(claim["metadata"]["labels"]["gen"], "39");
    assert_eq!(
        pv["metadata"]["labels"]["gen"], "39",
        "label churn smoke: the binder rewrote the labels"
    );
    assert_eq!(pv["spec"]["claimRef"]["uid"], claim["metadata"]["uid"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn volume_the_provisioner_reserved_for_a_claim_is_bound_to_it() {
    let api = Apiserver::start("binder-provisioned").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    let claim = create_pvc(&admin, "wp", "1Gi", "").await;
    create_pv(
        &admin,
        "pvc-wp",
        "1Gi",
        json!({"claimRef": {"kind": "PersistentVolumeClaim", "namespace": "default",
            "name": "wp", "uid": claim["metadata"]["uid"]}}),
    )
    .await;
    let bound = wait_for(
        &admin,
        &format!("{PVCS}/wp"),
        "claim never bound to its reserved volume",
        |c| c["status"]["phase"] == "Bound",
    )
    .await;
    assert_eq!(bound["spec"]["volumeName"], "pvc-wp");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unmatched_claim_is_handed_to_the_external_provisioner_and_stays_pending() {
    let api = Apiserver::start("binder-external").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    let class = json!({"apiVersion": "storage.k8s.io/v1", "kind": "StorageClass",
        "metadata": {"name": "csi"}, "provisioner": "hostpath.csi.k8s.io",
        "volumeBindingMode": "Immediate"});
    call(&admin, Method::POST, CLASSES, Some(class)).await;
    create_pvc(&admin, "dyn", "1Gi", "csi").await;
    let c = wait_for(
        &admin,
        &format!("{PVCS}/dyn"),
        "provisioner annotation never set",
        |c| c["metadata"]["annotations"]["volume.kubernetes.io/storage-provisioner"].is_string(),
    )
    .await;
    assert_eq!(
        c["metadata"]["annotations"]["volume.beta.kubernetes.io/storage-provisioner"],
        "hostpath.csi.k8s.io",
        "the external provisioner only reacts to claims carrying its name"
    );
    assert_ne!(c["status"]["phase"], "Bound");
}
