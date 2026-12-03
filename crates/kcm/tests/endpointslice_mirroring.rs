//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Without mirroring, a
//! hand-written Endpoints for a selectorless Service is invisible to kube-proxy, which reads only
//! EndpointSlices.

mod common;

use common::*;
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::endpointslice_mirroring::NAME;

const CONTROLLERS: &[&str] = &[NAME];

const SERVICES: &str = "/api/v1/namespaces/default/services";
const ENDPOINTS: &str = "/api/v1/namespaces/default/endpoints";
const SLICES: &str = "/apis/discovery.k8s.io/v1/namespaces/default/endpointslices";
const MANAGED_BY: &str = "endpointslicemirroring-controller.k8s.io";

async fn send(
    admin: &Admin,
    m: Method,
    path: &str,
    body: Option<Value>,
    ct: &str,
) -> (StatusCode, Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap();
    (st, serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn ok(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, b) = send(admin, m, path, body, ct).await;
    assert!(st.is_success(), "{path}: {st} {b}");
    b
}

async fn create_service(admin: &Admin, name: &str, selector: Option<Value>) {
    let mut spec = json!({"ports": [{"name": "http", "port": 80}]});
    if let Some(s) = selector {
        spec["selector"] = s;
    }
    ok(
        admin,
        Method::POST,
        SERVICES,
        Some(json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": name}, "spec": spec})),
        "application/json",
    )
    .await;
}

async fn create_endpoints(admin: &Admin, name: &str, meta: Value, ips: &[&str]) {
    let mut m = json!({"name": name});
    m.as_object_mut()
        .unwrap()
        .extend(meta.as_object().unwrap().clone());
    let addrs: Vec<_> = ips.iter().map(|ip| json!({"ip": ip})).collect();
    ok(
        admin,
        Method::POST,
        ENDPOINTS,
        Some(json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": m,
                    "subsets": [{"addresses": addrs, "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}]})),
        "application/json",
    )
    .await;
}

async fn slices_of(admin: &Admin, service: &str) -> Vec<Value> {
    let path = format!("{SLICES}?labelSelector=kubernetes.io/service-name={service}");
    let list = ok(admin, Method::GET, &path, None, "application/json").await;
    list["items"].as_array().cloned().unwrap_or_default()
}

fn addresses(slices: &[Value]) -> Vec<String> {
    let mut v: Vec<_> = slices
        .iter()
        .flat_map(|s| s["endpoints"].as_array().cloned().unwrap_or_default())
        .map(|e| e["addresses"][0].as_str().unwrap().to_owned())
        .collect();
    v.sort();
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_custom_endpoints_is_mirrored_updated_and_cleaned_up_on_delete() {
    let api = Apiserver::start("mirror-lifecycle").await;
    let admin = api.admin();
    create_service(&admin, "ext", None).await;
    create_endpoints(
        &admin,
        "ext",
        json!({"labels": {"team": "a"}, "annotations": {"note": "x"}}),
        &["10.9.0.1"],
    )
    .await;
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "kube-proxy would never see the custom endpoint: no slice was mirrored",
        Duration::from_secs(30),
        async || addresses(&slices_of(&admin, "ext").await) == ["10.9.0.1"],
    )
    .await;
    let slices = slices_of(&admin, "ext").await;
    assert_eq!(slices.len(), 1);
    let m = &slices[0]["metadata"];
    assert_eq!(
        m["labels"]["endpointslice.kubernetes.io/managed-by"],
        MANAGED_BY
    );
    assert_eq!(m["labels"]["team"], "a", "Endpoints labels are mirrored");
    assert_eq!(
        m["annotations"]["note"], "x",
        "Endpoints annotations are mirrored"
    );
    assert_eq!(m["ownerReferences"][0]["kind"], "Endpoints");
    assert_eq!(slices[0]["ports"][0]["port"], 8080);
    assert_eq!(slices[0]["endpoints"][0]["conditions"]["ready"], true);

    ok(
        &admin,
        Method::PUT,
        &format!("{ENDPOINTS}/ext"),
        Some(
            json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": "ext"},
            "subsets": [{"addresses": [{"ip": "10.9.0.1"}, {"ip": "10.9.0.2"}],
                         "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}]}),
        ),
        "application/json",
    )
    .await;
    eventually_true(
        "a changed Endpoints must reach its slice",
        Duration::from_secs(30),
        async || addresses(&slices_of(&admin, "ext").await) == ["10.9.0.1", "10.9.0.2"],
    )
    .await;
    let after = slices_of(&admin, "ext").await;
    assert_eq!(
        after.len(),
        1,
        "an update must reuse the slice, not add one"
    );
    assert_eq!(after[0]["metadata"]["name"], slices[0]["metadata"]["name"]);
    assert!(
        after[0]["metadata"].get("annotations").is_none(),
        "annotations removed from the Endpoints must leave the slice"
    );

    ok(
        &admin,
        Method::DELETE,
        &format!("{ENDPOINTS}/ext"),
        None,
        "application/json",
    )
    .await;
    eventually_true(
        "slices of a deleted Endpoints would route to dead addresses",
        Duration::from_secs(30),
        async || slices_of(&admin, "ext").await.is_empty(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skip_mirror_endpoints_and_services_with_selectors_get_no_slices() {
    let api = Apiserver::start("mirror-skip").await;
    let admin = api.admin();
    create_service(&admin, "skipped", None).await;
    create_endpoints(
        &admin,
        "skipped",
        json!({"labels": {"endpointslice.kubernetes.io/skip-mirror": "true"}}),
        &["10.9.0.3"],
    )
    .await;
    create_service(&admin, "selected", Some(json!({"app": "a"}))).await;
    create_endpoints(&admin, "selected", json!({}), &["10.9.0.4"]).await;
    create_service(&admin, "ext", None).await;
    create_endpoints(&admin, "ext", json!({}), &["10.9.0.5"]).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "the control Endpoints was never mirrored, so this test proves nothing",
        Duration::from_secs(30),
        async || addresses(&slices_of(&admin, "ext").await) == ["10.9.0.5"],
    )
    .await;
    assert!(
        slices_of(&admin, "skipped").await.is_empty(),
        "skip-mirror must be honoured"
    );
    assert!(
        slices_of(&admin, "selected").await.is_empty(),
        "selector Services belong to the endpoint controller"
    );
    let kubernetes = ok(
        &admin,
        Method::GET,
        &format!("{ENDPOINTS}/kubernetes"),
        None,
        "application/json",
    )
    .await;
    assert_eq!(
        kubernetes["metadata"]["labels"]["endpointslice.kubernetes.io/skip-mirror"], "true",
        "the apiserver's own Endpoints must opt out, as upstream's does"
    );
    let own: Vec<_> = slices_of(&admin, "kubernetes")
        .await
        .into_iter()
        .filter(|s| s["metadata"]["labels"]["endpointslice.kubernetes.io/managed-by"] == MANAGED_BY)
        .collect();
    assert!(own.is_empty(), "default/kubernetes must not be mirrored");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_gaining_a_selector_loses_its_mirrored_slices() {
    let api = Apiserver::start("mirror-selector").await;
    let admin = api.admin();
    create_service(&admin, "ext", None).await;
    create_endpoints(&admin, "ext", json!({}), &["10.9.0.6"]).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);
    eventually_true("never mirrored", Duration::from_secs(30), async || {
        slices_of(&admin, "ext").await.len() == 1
    })
    .await;

    ok(
        &admin,
        Method::PATCH,
        &format!("{SERVICES}/ext"),
        Some(json!({"spec": {"selector": {"app": "a"}}})),
        "application/merge-patch+json",
    )
    .await;
    eventually_true(
        "the endpoint controller would fight a stale mirrored slice for the same Service",
        Duration::from_secs(30),
        async || slices_of(&admin, "ext").await.is_empty(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_service_loses_its_mirrored_slices() {
    let api = Apiserver::start("mirror-svc-delete").await;
    let admin = api.admin();
    create_service(&admin, "ext", None).await;
    create_endpoints(&admin, "ext", json!({}), &["10.9.0.7"]).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);
    eventually_true("never mirrored", Duration::from_secs(30), async || {
        slices_of(&admin, "ext").await.len() == 1
    })
    .await;

    ok(
        &admin,
        Method::DELETE,
        &format!("{SERVICES}/ext"),
        None,
        "application/json",
    )
    .await;
    eventually_true(
        "slices outliving their Service stay routable",
        Duration::from_secs(30),
        async || slices_of(&admin, "ext").await.is_empty(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_endpoints_in_a_terminating_namespace_is_dropped_quietly_not_retried_forever() {
    let api = Apiserver::start("mirror-ns-terminating").await;
    let admin = api.admin();
    admin.create_namespace("doomed").await;
    ok(
        &admin,
        Method::POST,
        "/api/v1/namespaces/doomed/services",
        Some(
            json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "ext"},
            "spec": {"ports": [{"name": "http", "port": 80}]}}),
        ),
        "application/json",
    )
    .await;
    ok(
        &admin,
        Method::POST,
        "/api/v1/namespaces/doomed/endpoints",
        Some(
            json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": "ext"},
            "subsets": [{"addresses": [{"ip": "10.9.0.9"}],
                         "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}]}),
        ),
        "application/json",
    )
    .await;
    admin.terminate_namespace("doomed").await;
    create_service(&admin, "live", None).await;
    create_endpoints(&admin, "live", json!({}), &["10.9.0.1"]).await;
    let kcm = Kcm::start_logged(&api, CONTROLLERS);

    eventually_true(
        "the controller stopped serving other namespaces",
        Duration::from_secs(30),
        async || addresses(&slices_of(&admin, "live").await) == ["10.9.0.1"],
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_namespace_not_retried(&kcm.log(), "doomed");
    let doomed = ok(
        &admin,
        Method::GET,
        "/apis/discovery.k8s.io/v1/namespaces/doomed/endpointslices",
        None,
        "application/json",
    )
    .await;
    assert!(
        doomed["items"].as_array().unwrap().is_empty(),
        "nothing may be mirrored into a terminating namespace: {doomed}"
    );
}
