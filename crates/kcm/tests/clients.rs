//! Black-box: the per-controller client factory against a real u7s-apiserver. A controller that
//! authenticated as anything but its own ServiceAccount would silently run with the wrong
//! (or no) permissions.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};
use u7s_kcm::{clients, clients::ClientFactory, controllers::NAMES};

async fn whoami(c: &u7s_kcm::client::ApiClient) -> String {
    let review = json!({"apiVersion": "authentication.k8s.io/v1", "kind": "SelfSubjectReview"});
    let (st, body) = c
        .request(
            Method::POST,
            "/apis/authentication.k8s.io/v1/selfsubjectreviews",
            Some(review.to_string()),
        )
        .await
        .unwrap();
    assert!(st.is_success(), "selfsubjectreviews: {st} {body}");
    let v: Value = serde_json::from_str(&body).unwrap();
    v["status"]["userInfo"]["username"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

async fn items(admin: &Admin, path: &str) -> Vec<Value> {
    let (st, body) = admin.0.request(Method::GET, path, None).await.unwrap();
    assert!(st.is_success(), "{path}: {st} {body}");
    serde_json::from_str::<Value>(&body).unwrap()["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn factory(api: &Apiserver) -> ClientFactory {
    let kubeconfig = api.dir.join("kcm-kubeconfig");
    let text = std::fs::read_to_string(api.dir.join("kubeconfig"))
        .unwrap()
        .replace(":6443", &format!(":{}", api.port));
    std::fs::write(&kubeconfig, text).unwrap();
    let root = Arc::new(u7s_kcm::client::ApiClient::from(
        politeia::kubeconfig_client(kubeconfig.to_str().unwrap()).unwrap(),
    ));
    ClientFactory::new(root, kubeconfig.to_str().unwrap(), &api.dir).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_controller_client_carries_its_own_service_account_identity() {
    let api = Apiserver::start("clients-identity").await;
    let admin = api.admin();
    let factory = factory(&api);
    let mut bound = BTreeSet::new();
    for b in items(
        &admin,
        "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings",
    )
    .await
    .into_iter()
    .chain(items(&admin, "/apis/rbac.authorization.k8s.io/v1/rolebindings").await)
    {
        for s in b["subjects"].as_array().into_iter().flatten() {
            if s["kind"] == "ServiceAccount" && s["namespace"] == clients::NAMESPACE {
                if let (Some(sa), Some(role)) = (s["name"].as_str(), b["roleRef"]["name"].as_str())
                {
                    if role == format!("system:controller:{sa}") {
                        bound.insert(sa.to_owned());
                    }
                }
            }
        }
    }
    for name in NAMES {
        let sa = clients::service_account(name).unwrap();
        let client = factory.client_for(sa).await.unwrap();
        assert_eq!(
            whoami(&client).await,
            format!("system:serviceaccount:kube-system:{sa}"),
            "{name} must run as its own service account, not the root identity"
        );
        assert!(
            bound.contains(sa),
            "{name}: service account {sa} has no system:controller:{sa} binding, so it would have no permissions"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controllers_sharing_a_service_account_share_one_client_and_it_is_created_once() {
    let api = Apiserver::start("clients-shared").await;
    let factory = factory(&api);
    let a = factory.client_for("node-controller").await.unwrap();
    let b = factory.client_for("node-controller").await.unwrap();
    assert!(Arc::ptr_eq(&a, &b));
    let other = factory.client_for("job-controller").await.unwrap();
    assert!(!Arc::ptr_eq(&a, &other));
    assert_ne!(whoami(&a).await, whoami(&other).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn binary_with_the_flag_runs_a_controller_on_its_service_account_token_alone() {
    let api = Apiserver::start("clients-flag").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &["serviceaccount-controller"]);
    let ns = json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "fresh"}});
    admin
        .0
        .request(Method::POST, "/api/v1/namespaces", Some(ns.to_string()))
        .await
        .unwrap();
    eventually_true(
        "default ServiceAccount created through the controller's own token",
        std::time::Duration::from_secs(30),
        async || {
            let (st, _) = admin
                .0
                .request(
                    Method::GET,
                    "/api/v1/namespaces/fresh/serviceaccounts/default",
                    None,
                )
                .await
                .unwrap();
            st.is_success()
        },
    )
    .await;
    let (st, _) = admin
        .0
        .request(
            Method::GET,
            "/api/v1/namespaces/kube-system/serviceaccounts/service-account-controller",
            None,
        )
        .await
        .unwrap();
    assert!(
        st.is_success(),
        "the flag must provision the controller's own service account"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flag_off_runs_controllers_on_the_kcms_own_identity_without_provisioning_service_accounts()
{
    let api = Apiserver::start("clients-flag-off").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(
        &api,
        &["serviceaccount-controller"],
        &["--use-service-account-credentials=false"],
    );
    let ns = json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "fresh"}});
    admin
        .0
        .request(Method::POST, "/api/v1/namespaces", Some(ns.to_string()))
        .await
        .unwrap();
    eventually_true(
        "default ServiceAccount created through the KCM's own credentials",
        std::time::Duration::from_secs(30),
        async || {
            let (st, _) = admin
                .0
                .request(
                    Method::GET,
                    "/api/v1/namespaces/fresh/serviceaccounts/default",
                    None,
                )
                .await
                .unwrap();
            st.is_success()
        },
    )
    .await;
    let (st, _) = admin
        .0
        .request(
            Method::GET,
            "/api/v1/namespaces/kube-system/serviceaccounts/service-account-controller",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        st.as_u16(),
        404,
        "flag-off must not mint per-controller service accounts; silently treating it as flag-on \
         would give users per-controller RBAC identities they opted out of"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn service_account_is_created_when_missing() {
    let api = Apiserver::start("clients-ensure-sa").await;
    let admin = api.admin();
    let factory = factory(&api);
    factory.client_for("made-up-controller").await.unwrap();
    let (st, _) = admin
        .0
        .request(
            Method::GET,
            "/api/v1/namespaces/kube-system/serviceaccounts/made-up-controller",
            None,
        )
        .await
        .unwrap();
    assert!(
        st.is_success(),
        "a fresh cluster has no controller service accounts; the factory must provision them"
    );
}
