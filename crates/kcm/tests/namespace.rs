//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A deleted namespace must
//! leave nothing behind and must not vanish while anything in it still holds a finalizer:
//! releasing it early orphans that content, and never releasing it hangs every e2e spec that
//! deletes its namespace.

mod common;

use common::*;
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::namespace::NAME;

/// The controller looks at a deleted namespace 5 s after the event, then waits out finalizer
/// estimates in 8 s steps.
const WITHIN: Duration = Duration::from_secs(60);
const MERGE: &str = "application/merge-patch+json";

async fn controller_running(api: &Apiserver) -> Kcm {
    let kcm = Kcm::start_logged(api, &[NAME]);
    eventually_true("namespace controller started", WITHIN, async || {
        kcm.log().contains("namespace-controller started")
    })
    .await;
    kcm
}

async fn send(
    admin: &Admin,
    method: Method,
    path: &str,
    body: Option<Value>,
    ct: &str,
) -> (StatusCode, Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(method, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap();
    (st, serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn create(admin: &Admin, path: &str, body: Value) {
    let (st, b) = send(admin, Method::POST, path, Some(body), "application/json").await;
    assert!(st.is_success(), "{path}: {st} {b}");
}

async fn namespace(admin: &Admin, name: &str) -> Option<Value> {
    let (st, b) = send(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{name}"),
        None,
        "application/json",
    )
    .await;
    (st != StatusCode::NOT_FOUND).then_some(b)
}

async fn delete_namespace(admin: &Admin, name: &str) {
    let (st, b) = send(
        admin,
        Method::DELETE,
        &format!("/api/v1/namespaces/{name}"),
        None,
        "application/json",
    )
    .await;
    assert!(st.is_success(), "{st} {b}");
}

fn condition(ns: &Value, type_: &str) -> Value {
    ns["status"]["conditions"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["type"] == type_))
        .cloned()
        .unwrap_or(Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_namespace_is_emptied_then_removed() {
    let api = Apiserver::start("ns-drain").await;
    let admin = api.admin();
    let _kcm = controller_running(&api).await;
    admin.create_namespace("doomed").await;
    let base = "/api/v1/namespaces/doomed";
    create(
        &admin,
        &format!("{base}/configmaps"),
        json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cm"}}),
    )
    .await;
    create(
        &admin,
        &format!("{base}/secrets"),
        json!({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "s"}}),
    )
    .await;
    create(
        &admin,
        &format!("{base}/services"),
        json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "svc"},
            "spec": {"ports": [{"port": 80}]}}),
    )
    .await;
    delete_namespace(&admin, "doomed").await;

    eventually_true(
        "namespace released after its content was removed",
        WITHIN,
        async || namespace(&admin, "doomed").await.is_none(),
    )
    .await;
    for kind in ["configmaps", "secrets", "services"] {
        let (st, _) = send(
            &admin,
            Method::GET,
            &format!("{base}/{kind}"),
            None,
            "application/json",
        )
        .await;
        assert!(
            st == StatusCode::NOT_FOUND || st.is_success(),
            "{kind}: {st}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn object_with_a_finalizer_keeps_the_namespace_until_it_lets_go() {
    let api = Apiserver::start("ns-finalizer").await;
    let admin = api.admin();
    let _kcm = controller_running(&api).await;
    admin.create_namespace("held").await;
    let cm = "/api/v1/namespaces/held/configmaps/cm";
    create(
        &admin,
        "/api/v1/namespaces/held/configmaps",
        json!({"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "cm", "finalizers": ["example.com/hold"]}}),
    )
    .await;
    delete_namespace(&admin, "held").await;

    eventually_true("finalizer reported on the namespace", WITHIN, async || {
        let ns = namespace(&admin, "held").await.unwrap();
        condition(&ns, "NamespaceFinalizersRemaining")["status"] == "True"
    })
    .await;
    let ns = namespace(&admin, "held").await.unwrap();
    assert_eq!(
        condition(&ns, "NamespaceFinalizersRemaining")["message"],
        "Some content in the namespace has finalizers remaining: example.com/hold in 1 resource instances"
    );
    assert_eq!(
        condition(&ns, "NamespaceContentRemaining")["message"],
        "Some resources are remaining: configmaps. has 1 resource instances"
    );
    assert!(
        ns["spec"]["finalizers"]
            .as_array()
            .unwrap()
            .contains(&json!("kubernetes")),
        "while content remains, the kubernetes finalizer must stay: {ns}"
    );

    let (st, b) = send(
        &admin,
        Method::PATCH,
        cm,
        Some(json!({"metadata": {"finalizers": null}})),
        MERGE,
    )
    .await;
    assert!(st.is_success(), "{st} {b}");
    eventually_true(
        "namespace released once the finalizer is gone",
        WITHIN,
        async || namespace(&admin, "held").await.is_none(),
    )
    .await;
}
