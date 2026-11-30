//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Pods that
//! project a service account token mount `kube-root-ca.crt`; a namespace
//! without it, or with a wrong CA in it, leaves those pods unable to start or
//! unable to verify the apiserver.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::root_ca_cert_publisher::{apply, Action, CONFIGMAP, NAME};

const WITHIN: Duration = Duration::from_secs(30);

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args(["--controllers", NAME])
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

async fn create_ns(admin: &Admin, name: &str) {
    let body = json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name}});
    let (st, b) = admin
        .0
        .request(Method::POST, "/api/v1/namespaces", Some(body.to_string()))
        .await
        .unwrap();
    assert!(st.is_success(), "create namespace {name}: {st} {b}");
}

async fn get_cm(admin: &Admin, ns: &str) -> Option<Value> {
    let (st, b) = admin
        .0
        .request(
            Method::GET,
            &format!("/api/v1/namespaces/{ns}/configmaps/{CONFIGMAP}"),
            None,
        )
        .await
        .unwrap();
    st.is_success().then(|| serde_json::from_str(&b).unwrap())
}

async fn patch_cm(admin: &Admin, ns: &str, patch: Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(
            Method::PATCH,
            &format!("/api/v1/namespaces/{ns}/configmaps/{CONFIGMAP}"),
            Some(patch.to_string()),
            "application/merge-patch+json",
        )
        .await
        .unwrap();
    assert!(st.is_success(), "patch: {st} {b}");
}

async fn delete_cm(admin: &Admin, ns: &str) {
    let (st, b) = admin
        .0
        .request(
            Method::DELETE,
            &format!("/api/v1/namespaces/{ns}/configmaps/{CONFIGMAP}"),
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success(), "delete: {st} {b}");
}

/// Waits until the ConfigMap in `ns` satisfies `ok`, returning it; panics with the last state.
async fn eventually(admin: &Admin, ns: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + WITHIN;
    loop {
        let cm = get_cm(admin, ns).await;
        if let Some(c) = cm.as_ref().filter(|c| ok(c)) {
            return c.clone();
        }
        assert!(
            Instant::now() < deadline,
            "{what}: last state in {ns}: {cm:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn holds_root_ca(root_ca: &str) -> impl Fn(&Value) -> bool + '_ {
    move |c| c["data"] == json!({"ca.crt": root_ca})
}

fn root_ca(api: &Apiserver) -> String {
    std::fs::read_to_string(api.dir.join("ca-bundle.pem")).unwrap()
}

/// The apiserver seeds a bare `kube-root-ca.crt` into a new namespace itself; only the
/// publisher stamps upstream's description annotation, so waiting for it proves the
/// publisher reconciled the namespace.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_namespace_gets_the_ca_configmap_pods_need_for_projected_tokens() {
    let api = Apiserver::start("rootca-new").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_ns(&admin, "fresh").await;
    let ca = root_ca(&api);
    eventually(
        &admin,
        "fresh",
        "namespace never reconciled; pods mounting a projected SA token depend on this ConfigMap",
        |c| holds_root_ca(&ca)(c) && has_description(c),
    )
    .await;
}

fn has_description(c: &Value) -> bool {
    c["metadata"]["annotations"]["kubernetes.io/description"]
        .as_str()
        .is_some_and(|d| !d.is_empty())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_configmap_is_recreated_so_new_pods_still_start() {
    let api = Apiserver::start("rootca-del").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_ns(&admin, "victim").await;
    let ca = root_ca(&api);
    let first = eventually(&admin, "victim", "initial publish", holds_root_ca(&ca)).await;

    delete_cm(&admin, "victim").await;
    let again = eventually(
        &admin,
        "victim",
        "deleted kube-root-ca.crt was never recreated",
        |c| holds_root_ca(&ca)(c) && c["metadata"]["uid"] != first["metadata"]["uid"],
    )
    .await;
    assert_ne!(again["metadata"]["uid"], first["metadata"]["uid"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edited_configmap_is_restored_so_pods_never_trust_a_wrong_ca() {
    let api = Apiserver::start("rootca-edit").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_ns(&admin, "tampered").await;
    let ca = root_ca(&api);
    eventually(&admin, "tampered", "initial publish", holds_root_ca(&ca)).await;

    patch_cm(
        &admin,
        "tampered",
        json!({"data": {"ca.crt": "not a certificate", "junk": "1"},
               "metadata": {"annotations": {"kubernetes.io/description": null}}}),
    )
    .await;
    eventually(
        &admin,
        "tampered",
        "edited kube-root-ca.crt was never restored",
        |c| holds_root_ca(&ca)(c) && has_description(c),
    )
    .await;
}

/// The apiserver seeds the ConfigMap at namespace creation, so a controller whose cache has not
/// seen it yet plans a create and loses with 409. `apply` must turn that into a patch right away;
/// otherwise the wrong CA stays until the retry backoff, and forever if the cache never catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_losing_to_an_existing_configmap_patches_it_instead_of_backing_off() {
    let api = Apiserver::start("rootca-409").await;
    let admin = api.admin();
    create_ns(&admin, "raced").await;
    patch_cm(
        &admin,
        "raced",
        json!({"data": {"ca.crt": "wrong", "junk": "1"}}),
    )
    .await;
    let ca = root_ca(&api);

    apply(&admin.0, "raced", Action::Create, &ca)
        .await
        .expect("a 409 on create means the ConfigMap exists; it must be reconciled, not failed");

    let cm = get_cm(&admin, "raced").await.unwrap();
    assert_eq!(
        cm["data"]["ca.crt"], ca,
        "pods in the namespace would verify the apiserver against the wrong CA"
    );
    assert!(has_description(&cm));
}

#[test]
fn unknown_controller_name_fails_instead_of_silently_running_nothing() {
    let out = Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
        .args([
            "--kubeconfig=/nonexistent",
            "--root-ca-file=/nonexistent",
            "--controllers=root-ca-cert-publisher",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "a misspelt name would leave the controller unowned by both KCMs"
    );
}
