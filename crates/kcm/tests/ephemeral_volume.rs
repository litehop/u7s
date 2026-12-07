//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A pod with a generic
//! ephemeral volume mounts the claim `<pod>-<volume>`; if nothing creates it the pod hangs in
//! ContainerCreating with no explanation.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::ephemeral_volume::NAME;

const WITHIN: Duration = Duration::from_secs(30);
const PODS: &str = "/api/v1/namespaces/default/pods";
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

fn template() -> Value {
    json!({"metadata": {"labels": {"app": "x"}},
        "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": "fast",
                 "resources": {"requests": {"storage": "1Gi"}}}})
}

async fn create_pod(admin: &Admin, name: &str) -> Value {
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name},
        "spec": {"containers": [{"name": "c", "image": "x"}],
                 "volumes": [{"name": "scratch",
                              "ephemeral": {"volumeClaimTemplate": template()}}]}});
    call(admin, Method::POST, PODS, Some(pod)).await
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
async fn pod_with_an_ephemeral_volume_gets_its_claim_and_a_deleted_claim_is_recreated() {
    let api = Apiserver::start("ephemeral").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    let pod = create_pod(&admin, "web").await;
    let claim = wait_for(
        &admin,
        &format!("{PVCS}/web-scratch"),
        "claim never created",
        |_| true,
    )
    .await;
    let owner = &claim["metadata"]["ownerReferences"][0];
    assert_eq!(
        owner["uid"], pod["metadata"]["uid"],
        "claim must be owned by the pod so it is collected with it"
    );
    assert_eq!(owner["controller"], true);
    assert_eq!(claim["metadata"]["labels"]["app"], "x");
    assert_eq!(claim["spec"]["storageClassName"], "fast");

    let first_uid = claim["metadata"]["uid"].clone();
    call(&admin, Method::DELETE, &format!("{PVCS}/web-scratch"), None).await;
    wait_for(
        &admin,
        &format!("{PVCS}/web-scratch"),
        "deleted claim of a live pod was not recreated",
        |c| c["metadata"]["uid"] != first_uid,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreign_claim_with_the_expected_name_is_not_adopted_and_is_reported() {
    let api = Apiserver::start("ephemeral-foreign").await;
    let admin = api.admin();
    let foreign = json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": {"name": "web-scratch"}, "spec": template()["spec"]});
    call(&admin, Method::POST, PVCS, Some(foreign)).await;
    let _kcm = Kcm::start(&api, &[NAME]);
    let pod = create_pod(&admin, "web").await;

    let mut stall = Stall::new(WITHIN);
    loop {
        let ev = get(&admin, "/api/v1/namespaces/default/events")
            .await
            .unwrap();
        let hit = ev["items"].as_array().unwrap().iter().any(|e| {
            e["reason"] == "FailedBinding"
                && e["involvedObject"]["uid"] == pod["metadata"]["uid"]
                && e["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("not created for pod"))
        });
        if hit {
            break;
        }
        stall.check(
            format!("{ev}"),
            "no FailedBinding event for a foreign claim",
            &ev,
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let claim = get(&admin, &format!("{PVCS}/web-scratch")).await.unwrap();
    assert!(
        claim["metadata"]["ownerReferences"].is_null(),
        "a stranger's claim must never be adopted by the pod"
    );
}
