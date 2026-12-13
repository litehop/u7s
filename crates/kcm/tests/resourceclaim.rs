//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A pod with a
//! `resourceClaimTemplateName` waits for its ResourceClaim; if nothing creates it, the pod never
//! starts.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::resourceclaim::NAME;

const WITHIN: Duration = Duration::from_secs(30);
const PODS: &str = "/api/v1/namespaces/default/pods";
const CLAIMS: &str = "/apis/resource.k8s.io/v1/namespaces/default/resourceclaims";
const TEMPLATES: &str = "/apis/resource.k8s.io/v1/namespaces/default/resourceclaimtemplates";
const ANNOTATION: &str = "resource.kubernetes.io/pod-claim-name";

async fn send(admin: &Admin, m: Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), "application/json")
        .await
        .unwrap();
    (st.as_u16(), serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn call(admin: &Admin, m: Method, path: &str, body: Option<Value>) -> Value {
    let (st, b) = send(admin, m, path, body).await;
    assert!((200..300).contains(&st), "{path}: {st} {b}");
    b
}

async fn get(admin: &Admin, path: &str) -> Option<Value> {
    let (st, b) = send(admin, Method::GET, path, None).await;
    (st == 200).then_some(b)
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

async fn wait_gone(admin: &Admin, path: &str, what: &str) {
    let mut stall = Stall::new(WITHIN);
    loop {
        let o = get(admin, path).await;
        let Some(v) = o else { return };
        let marker = v["metadata"]["resourceVersion"].to_string();
        stall.check(marker, what, &v);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn create_template(admin: &Admin, name: &str) {
    let t = json!({"apiVersion": "resource.k8s.io/v1", "kind": "ResourceClaimTemplate",
        "metadata": {"name": name},
        "spec": {"metadata": {"labels": {"app": "x"}, "annotations": {"note": "y"}},
            "spec": {"devices": {"requests": [
                {"name": "gpu", "exactly": {"deviceClassName": "any"}}]}}}});
    call(admin, Method::POST, TEMPLATES, Some(t)).await;
}

async fn create_pod(admin: &Admin, name: &str, node: Option<&str>) -> Value {
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": name},
        "spec": {"nodeName": node,
            "containers": [{"name": "c", "image": "x", "resources": {"claims": [{"name": "gpu"}]}}],
            "resourceClaims": [{"name": "gpu", "resourceClaimTemplateName": "gpu-tpl"}]}});
    call(admin, Method::POST, PODS, Some(pod)).await
}

async fn claim_of(admin: &Admin, pod: &str) -> Value {
    let path = format!("{PODS}/{pod}");
    let p = wait_for(admin, &path, "claim never recorded in pod status", |p| {
        p["status"]["resourceClaimStatuses"][0]["resourceClaimName"].is_string()
    })
    .await;
    let name = p["status"]["resourceClaimStatuses"][0]["resourceClaimName"]
        .as_str()
        .unwrap();
    call(admin, Method::GET, &format!("{CLAIMS}/{name}"), None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pod_with_a_template_claim_gets_a_claim_it_owns_and_records_it_in_its_status() {
    let api = Apiserver::start("resourceclaim-create").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_template(&admin, "gpu-tpl").await;
    let pod = create_pod(&admin, "web", None).await;
    let claim = claim_of(&admin, "web").await;

    let name = claim["metadata"]["name"].as_str().unwrap();
    assert!(
        name.starts_with("web-gpu-"),
        "generated from <pod>-<claim>-: {name}"
    );
    let o = &claim["metadata"]["ownerReferences"][0];
    assert_eq!(
        o["uid"], pod["metadata"]["uid"],
        "the pod must own the claim so it is collected with it"
    );
    assert_eq!(
        (&o["kind"], &o["controller"]),
        (&json!("Pod"), &json!(true))
    );
    assert_eq!(claim["metadata"]["annotations"][ANNOTATION], "gpu");
    assert_eq!(claim["metadata"]["annotations"]["note"], "y");
    assert_eq!(claim["metadata"]["labels"]["app"], "x");
    assert_eq!(claim["spec"]["devices"]["requests"][0]["name"], "gpu");

    let all = call(&admin, Method::GET, CLAIMS, None).await;
    assert_eq!(
        all["items"].as_array().unwrap().len(),
        1,
        "one pod claim, one claim"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pod_created_before_its_template_gets_the_claim_once_the_template_exists() {
    let api = Apiserver::start("resourceclaim-late-template").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_pod(&admin, "web", None).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    create_template(&admin, "gpu-tpl").await;
    claim_of(&admin, "web").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_deleted_from_under_a_live_pod_is_recreated() {
    let api = Apiserver::start("resourceclaim-recreate").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_template(&admin, "gpu-tpl").await;
    create_pod(&admin, "web", None).await;
    let first = claim_of(&admin, "web").await;
    let first_name = first["metadata"]["name"].as_str().unwrap();
    call(
        &admin,
        Method::DELETE,
        &format!("{CLAIMS}/{first_name}"),
        None,
    )
    .await;

    wait_for(
        &admin,
        &format!("{PODS}/web"),
        "pod status kept the deleted claim",
        |p| p["status"]["resourceClaimStatuses"][0]["resourceClaimName"] != json!(first_name),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn generated_claim_is_deleted_once_its_pod_has_terminated() {
    let api = Apiserver::start("resourceclaim-cleanup").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_template(&admin, "gpu-tpl").await;
    create_pod(&admin, "web", None).await;
    let claim = claim_of(&admin, "web").await;
    let name = claim["metadata"]["name"].as_str().unwrap();

    let mut pod = call(&admin, Method::GET, &format!("{PODS}/web"), None).await;
    pod["status"]["phase"] = json!("Failed");
    call(
        &admin,
        Method::PUT,
        &format!("{PODS}/web/status"),
        Some(pod),
    )
    .await;

    wait_gone(
        &admin,
        &format!("{CLAIMS}/{name}"),
        "claim of a finished pod was not deleted: the pod object can linger, holding devices",
    )
    .await;
}

async fn allocate(admin: &Admin, claim: &Value) {
    let name = claim["metadata"]["name"].as_str().unwrap();
    let mut c = call(admin, Method::GET, &format!("{CLAIMS}/{name}"), None).await;
    c["metadata"]["finalizers"] = json!(["resource.kubernetes.io/delete-protection"]);
    let c = call(admin, Method::PUT, &format!("{CLAIMS}/{name}"), Some(c)).await;
    let mut c = c;
    c["status"] = json!({"allocation": {"devices": {"results": []}}});
    call(
        admin,
        Method::PUT,
        &format!("{CLAIMS}/{name}/status"),
        Some(c),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_pod_is_reserved_on_its_allocated_claim_and_released_when_the_pod_is_gone() {
    let api = Apiserver::start("resourceclaim-reserve").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    create_template(&admin, "gpu-tpl").await;
    let pod = create_pod(&admin, "web", Some("node-1")).await;
    let claim = claim_of(&admin, "web").await;
    let name = claim["metadata"]["name"].as_str().unwrap().to_owned();
    allocate(&admin, &claim).await;

    let path = format!("{CLAIMS}/{name}");
    let reserved = wait_for(
        &admin,
        &path,
        "an allocated claim of a scheduled pod was never reserved",
        |c| c["status"]["reservedFor"][0]["uid"] == pod["metadata"]["uid"],
    )
    .await;
    assert_eq!(reserved["status"]["reservedFor"][0]["resource"], "pods");

    // Without a GC the claim stays; the reservation must go, and with it the allocation.
    call(
        &admin,
        Method::DELETE,
        &format!("{PODS}/web?gracePeriodSeconds=0"),
        None,
    )
    .await;
    let released = wait_for(
        &admin,
        &path,
        "reservation of a deleted pod was not released",
        |c| {
            c["status"]["reservedFor"]
                .as_array()
                .is_none_or(Vec::is_empty)
        },
    )
    .await;
    assert!(
        released["status"]["allocation"].is_null(),
        "an unused claim must be deallocated so its devices can be given to someone else"
    );
    assert!(
        released["metadata"]["finalizers"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "the delete protection goes with the allocation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reservation_of_a_live_pod_on_a_user_claim_is_kept() {
    let api = Apiserver::start("resourceclaim-keep").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);

    let user_claim = json!({"apiVersion": "resource.k8s.io/v1", "kind": "ResourceClaim",
        "metadata": {"name": "mine"},
        "spec": {"devices": {"requests": [{"name": "gpu", "exactly": {"deviceClassName": "any"}}]}}});
    call(&admin, Method::POST, CLAIMS, Some(user_claim)).await;
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "web"},
        "spec": {"nodeName": "node-1", "containers": [{"name": "c", "image": "x"}],
            "resourceClaims": [{"name": "gpu", "resourceClaimName": "mine"}]}});
    let pod = call(&admin, Method::POST, PODS, Some(pod)).await;
    let mut c = call(&admin, Method::GET, &format!("{CLAIMS}/mine"), None).await;
    c["status"] = json!({"allocation": {"devices": {"results": []}},
        "reservedFor": [{"resource": "pods", "name": "web", "uid": pod["metadata"]["uid"]}]});
    call(
        &admin,
        Method::PUT,
        &format!("{CLAIMS}/mine/status"),
        Some(c),
    )
    .await;

    tokio::time::sleep(Duration::from_secs(2)).await;
    let c = call(&admin, Method::GET, &format!("{CLAIMS}/mine"), None).await;
    assert_eq!(
        c["status"]["reservedFor"][0]["uid"], pod["metadata"]["uid"],
        "a running pod's reservation must survive: releasing it would let the devices be shared"
    );
}
