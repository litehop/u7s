//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A pod
//! created in a namespace without a `default` ServiceAccount is rejected by
//! admission, so the controller is what makes a fresh namespace usable.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::serviceaccount::NAME;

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

async fn get_sa(admin: &Admin, ns: &str) -> Option<Value> {
    let (st, b) = admin
        .0
        .request(
            Method::GET,
            &format!("/api/v1/namespaces/{ns}/serviceaccounts/default"),
            None,
        )
        .await
        .unwrap();
    st.is_success().then(|| serde_json::from_str(&b).unwrap())
}

/// Waits until `default` exists in `ns` and `ok` accepts it.
async fn eventually_sa(admin: &Admin, ns: &str, what: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + WITHIN;
    loop {
        let sa = get_sa(admin, ns).await;
        if let Some(s) = sa.as_ref().filter(|s| ok(s)) {
            return s.clone();
        }
        assert!(
            Instant::now() < deadline,
            "{what}: last state in {ns}: {sa:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_namespace_gets_a_default_sa_so_pods_pass_admission() {
    let api = Apiserver::start("sa-new").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_ns(&admin, "fresh").await;
    eventually_sa(
        &admin,
        "fresh",
        "namespace never got a default ServiceAccount; pods created in it would be rejected",
        |_| true,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_default_sa_is_recreated_so_pods_keep_being_admitted() {
    let api = Apiserver::start("sa-del").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_ns(&admin, "victim").await;
    let first = eventually_sa(&admin, "victim", "initial default SA", |_| true).await;

    let (st, b) = admin
        .0
        .request(
            Method::DELETE,
            "/api/v1/namespaces/victim/serviceaccounts/default",
            None,
        )
        .await
        .unwrap();
    assert!(st.is_success(), "delete: {st} {b}");
    eventually_sa(
        &admin,
        "victim",
        "deleted default ServiceAccount was never recreated",
        |s| s["metadata"]["uid"] != first["metadata"]["uid"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminating_namespace_is_not_given_a_default_sa() {
    let api = Apiserver::start("sa-term").await;
    let admin = api.admin();
    create_ns(&admin, "dying").await;
    // A finalizer keeps the namespace Terminating, so recreating the SA would be rejected forever.
    let (st, b) = admin
        .0
        .request_with_content_type(
            Method::PATCH,
            "/api/v1/namespaces/dying",
            Some(json!({"metadata": {"finalizers": ["example.com/hold"]}}).to_string()),
            "application/merge-patch+json",
        )
        .await
        .unwrap();
    assert!(st.is_success(), "finalizer: {st} {b}");
    let (st, b) = admin
        .0
        .request(Method::DELETE, "/api/v1/namespaces/dying", None)
        .await
        .unwrap();
    assert!(st.is_success(), "delete ns: {st} {b}");

    let _kcm = Kcm::start(&api);
    create_ns(&admin, "marker").await;
    eventually_sa(&admin, "marker", "controller never started", |_| true).await;
    assert!(
        get_sa(&admin, "dying").await.is_none(),
        "a terminating namespace must not be repopulated"
    );
}
