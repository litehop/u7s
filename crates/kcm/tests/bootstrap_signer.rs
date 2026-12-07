//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A node joining with a
//! bootstrap token trusts the cluster CA only if `kube-public/cluster-info` carries a signature
//! under that token; no signature, or one for a revoked token, must never be there.

mod common;

use base64::Engine as _;
use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::bootstrap_signer::{detached_jws, NAME};

const WITHIN: Duration = Duration::from_secs(30);

async fn send(admin: &Admin, m: Method, path: &str, body: Option<Value>) -> Value {
    let (st, b) = admin
        .0
        .request(m, path, body.map(|b| b.to_string()))
        .await
        .unwrap();
    assert!(st.is_success() || st.as_u16() == 404, "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn create_token(admin: &Admin, id: &str, secret: &str, signing: bool) {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let mut data = json!({"token-id": b64(id), "token-secret": b64(secret)});
    if signing {
        data["usage-bootstrap-signing"] = json!(b64("true"));
    }
    send(
        admin,
        Method::POST,
        "/api/v1/namespaces/kube-system/secrets",
        Some(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": format!("bootstrap-token-{id}"), "namespace": "kube-system"},
            "type": "bootstrap.kubernetes.io/token", "data": data,
        })),
    )
    .await;
}

async fn cluster_info(admin: &Admin) -> Value {
    send(
        admin,
        Method::GET,
        "/api/v1/namespaces/kube-public/configmaps/cluster-info",
        None,
    )
    .await["data"]
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn token_signs_cluster_info_and_revoking_it_removes_the_signature() {
    let api = Apiserver::start("bootsign").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);
    let kubeconfig = cluster_info(&admin).await["kubeconfig"]
        .as_str()
        .expect("the apiserver seeds cluster-info")
        .to_owned();
    create_token(&admin, "abcdef", "0123456789abcdef", true).await;
    create_token(&admin, "ghijkl", "0123456789abcdef", false).await;

    let want = detached_jws(&kubeconfig, "abcdef", "0123456789abcdef");
    let data = eventually(
        "cluster-info never got the join signature; install.sh join refuses without it",
        WITHIN,
        || cluster_info(&admin),
        |d| d["jws-kubeconfig-abcdef"] == json!(want),
    )
    .await;
    assert!(
        data.get("jws-kubeconfig-ghijkl").is_none(),
        "a token without usage-bootstrap-signing must not vouch for the cluster: {data}"
    );

    send(
        &admin,
        Method::DELETE,
        "/api/v1/namespaces/kube-system/secrets/bootstrap-token-abcdef",
        None,
    )
    .await;
    eventually(
        "signature of a deleted token stayed in cluster-info",
        WITHIN,
        || cluster_info(&admin),
        |d| d.get("jws-kubeconfig-abcdef").is_none(),
    )
    .await;
}
