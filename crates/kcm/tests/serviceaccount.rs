//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A pod
//! created in a namespace without a `default` ServiceAccount is rejected by
//! admission, so the controller is what makes a fresh namespace usable.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::serviceaccount::NAME;

const CONTROLLERS: &[&str] = &[NAME];

const WITHIN: Duration = Duration::from_secs(30);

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
    let mut stall = Stall::new(WITHIN);
    loop {
        let sa = get_sa(admin, ns).await;
        if let Some(s) = sa.as_ref().filter(|s| ok(s)) {
            return s.clone();
        }
        stall.check(format!("{sa:?}"), &format!("{what} (in {ns})"), &sa);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_namespace_gets_a_default_sa_so_pods_pass_admission() {
    let api = Apiserver::start("sa-new").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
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
    let _kcm = Kcm::start(&api, CONTROLLERS);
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

    let kcm = Kcm::start_logged(&api, CONTROLLERS);
    create_ns(&admin, "marker").await;
    eventually_sa(&admin, "marker", "controller never started", |_| true).await;
    let log = kcm.log();
    assert!(
        log.contains("creating default ServiceAccount in namespace marker"),
        "the create log line is the probe below; without it the assertion proves nothing"
    );
    assert!(
        !log.contains("creating default ServiceAccount in namespace dying"),
        "the Active check must stop the create itself: a rejected create is swallowed as tolerated, so the SA absence alone cannot show it"
    );
    assert!(
        get_sa(&admin, "dying").await.is_none(),
        "a terminating namespace must not be repopulated"
    );
}
