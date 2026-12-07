//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A CSI driver that requires
//! attach (the default) needs a VolumeAttachment, and the kubelet waits for the node to list the
//! volume as attached before it mounts: without this controller such a pod never starts.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::persistentvolume_attach_detach::{
    plan::{attach_id, unique_name},
    NAME,
};

const WITHIN: Duration = Duration::from_secs(30);
const DRIVER: &str = "hostpath.csi.k8s.io";
const HANDLE: &str = "vol-1";
const VAS: &str = "/apis/storage.k8s.io/v1/volumeattachments";

async fn call(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap();
    assert!(st.is_success(), "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn post(admin: &Admin, path: &str, body: Value) -> Value {
    call(admin, Method::POST, path, Some(body), "application/json").await
}

async fn patch(admin: &Admin, path: &str, body: Value) {
    call(
        admin,
        Method::PATCH,
        path,
        Some(body),
        "application/merge-patch+json",
    )
    .await;
}

async fn get(admin: &Admin, path: &str) -> Option<Value> {
    let (st, b) = admin.0.request(Method::GET, path, None).await.unwrap();
    st.is_success().then(|| serde_json::from_str(&b).unwrap())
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

fn advertised(node: Option<&Value>) -> Vec<String> {
    node.map(|n| &n["status"]["volumesAttached"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v["name"].as_str().map(str::to_owned))
        .collect()
}

async fn setup(admin: &Admin, attach_required: Option<bool>) {
    post(
        admin,
        "/api/v1/nodes",
        json!({"apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "node1", "annotations":
                {"volumes.kubernetes.io/controller-managed-attach-detach": "true"}}}),
    )
    .await;
    if let Some(a) = attach_required {
        post(
            admin,
            "/apis/storage.k8s.io/v1/csidrivers",
            json!({"apiVersion": "storage.k8s.io/v1", "kind": "CSIDriver",
                "metadata": {"name": DRIVER}, "spec": {"attachRequired": a}}),
        )
        .await;
    }
    let claim = post(
        admin,
        "/api/v1/namespaces/default/persistentvolumeclaims",
        json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": "data"},
            "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": "",
                     "resources": {"requests": {"storage": "1Gi"}}}}),
    )
    .await;
    post(
        admin,
        "/api/v1/persistentvolumes",
        json!({"apiVersion": "v1", "kind": "PersistentVolume", "metadata": {"name": "pv1"},
            "spec": {"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"],
                     "storageClassName": "",
                     "claimRef": {"kind": "PersistentVolumeClaim", "namespace": "default",
                                  "name": "data", "uid": claim["metadata"]["uid"]},
                     "csi": {"driver": DRIVER, "volumeHandle": HANDLE}}}),
    )
    .await;
    patch(
        admin,
        "/api/v1/persistentvolumes/pv1/status",
        json!({"status": {"phase": "Bound"}}),
    )
    .await;
}

async fn pod(admin: &Admin) {
    post(
        admin,
        "/api/v1/namespaces/default/pods",
        json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "web"},
            "spec": {"nodeName": "node1", "containers": [{"name": "c", "image": "x"}],
                     "volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": "data"}}]}}),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_pod_gets_its_volume_attached_advertised_and_detached_when_it_is_gone() {
    let api = Apiserver::start("attach").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);
    setup(&admin, None).await;
    pod(&admin).await;

    let id = attach_id(HANDLE, DRIVER, "node1");
    let va_path = format!("{VAS}/{id}");
    wait_for(
        &admin,
        &va_path,
        "no VolumeAttachment created for the pod's CSI volume",
        |v| {
            v.is_some_and(|v| {
                v["spec"]["attacher"] == DRIVER
                    && v["spec"]["nodeName"] == "node1"
                    && v["spec"]["source"]["persistentVolumeName"] == "pv1"
            })
        },
    )
    .await;
    assert!(
        advertised(get(&admin, "/api/v1/nodes/node1").await.as_ref()).is_empty(),
        "the kubelet would mount a volume the driver has not attached"
    );

    patch(
        &admin,
        &format!("{va_path}/status"),
        json!({"status": {"attached": true}}),
    )
    .await;
    let name = unique_name(DRIVER, HANDLE);
    wait_for(
        &admin,
        "/api/v1/nodes/node1",
        "attached volume never advertised on the node",
        |n| advertised(n) == [name.clone()],
    )
    .await;

    call(
        &admin,
        Method::DELETE,
        "/api/v1/namespaces/default/pods/web?gracePeriodSeconds=0",
        None,
        "application/json",
    )
    .await;
    wait_for(
        &admin,
        &va_path,
        "VolumeAttachment outlived the last pod using the volume",
        |v| v.is_none_or(|v| v["metadata"]["deletionTimestamp"].is_string()),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn driver_that_needs_no_attach_gets_no_attachment() {
    let api = Apiserver::start("attach-none").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);
    setup(&admin, Some(false)).await;
    pod(&admin).await;

    tokio::time::sleep(Duration::from_secs(3)).await;
    let list = get(&admin, VAS).await.unwrap();
    assert_eq!(
        list["items"].as_array().map(Vec::len),
        Some(0),
        "attachRequired=false means the driver has no ControllerPublish to run"
    );
}

const ROLE: &str =
    "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:controller:attachdetach-controller";
const FLAG: &[&str] = &["--use-service-account-credentials"];

/// With the pod created before the controller starts, the existing pods are recorded from the
/// pod cache; the controller's own role grants pods only list and watch, so a live GET there is
/// refused and, formerly, ended the controller and the whole KCM.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn existing_pod_is_attached_under_the_upstream_role_without_a_live_pod_get() {
    let api = Apiserver::start("attach-own-role").await;
    let admin = api.admin();
    setup(&admin, None).await;
    pod(&admin).await;
    let mut kcm = Kcm::start_logged_with(&api, &[NAME], FLAG);

    wait_for(
        &admin,
        &format!("{VAS}/{}", attach_id(HANDLE, DRIVER, "node1")),
        "no VolumeAttachment for a pod that existed before the controller started",
        |v| v.is_some(),
    )
    .await;
    let log = kcm.log();
    assert!(
        !kcm.exited() && !log.contains("is not allowed"),
        "the controller must work within its upstream role and stay up:\n{log}"
    );
}

/// An API error on one read must retry that item, not end the controller: upstream never exits
/// the process on an API error, and a KCM that exits takes every other controller with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_read_is_retried_and_does_not_end_the_controller() {
    let api = Apiserver::start("attach-refused").await;
    let admin = api.admin();
    let role = get(&admin, ROLE).await.unwrap();
    let rules = role["rules"].clone();
    let without_node_get: Vec<Value> = rules
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["resources"] != json!(["nodes"]))
        .cloned()
        .collect();
    assert_eq!(without_node_get.len() + 1, rules.as_array().unwrap().len());
    patch(&admin, ROLE, json!({"rules": without_node_get})).await;
    setup(&admin, None).await;
    pod(&admin).await;
    let mut kcm = Kcm::start_logged_with(&api, &[NAME], FLAG);

    eventually_true("a node read refused", WITHIN, async || {
        kcm.log()
            .contains("is not allowed to get resource \"nodes\"")
            || kcm.log().contains("not allowed to get nodes")
    })
    .await;
    assert!(
        !kcm.exited(),
        "a refused read ended the controller:\n{}",
        kcm.log()
    );

    patch(&admin, ROLE, json!({"rules": rules})).await;
    wait_for(
        &admin,
        &format!("{VAS}/{}", attach_id(HANDLE, DRIVER, "node1")),
        "the refused item was never retried once the read was allowed",
        |v| v.is_some(),
    )
    .await;
    assert!(!kcm.exited());
}
