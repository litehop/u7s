//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Without these slices
//! kube-proxy has no endpoints for a Service and nothing routes to its pods.

mod common;

use common::*;
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::{collections::BTreeSet, time::Duration};
use u7s_kcm::controllers::endpointslice::NAME;

const CONTROLLERS: &[&str] = &[NAME];

const PODS: &str = "/api/v1/namespaces/default/pods";
const SERVICES: &str = "/api/v1/namespaces/default/services";
const SLICES: &str = "/apis/discovery.k8s.io/v1/namespaces/default/endpointslices";
const MANAGED_BY: &str = "endpointslice-controller.k8s.io";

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

async fn create_node(admin: &Admin, name: &str) {
    ok(
        admin,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": name}})),
        "application/json",
    )
    .await;
}

async fn create_service(admin: &Admin, name: &str, selector: Value, extra_spec: Value) {
    let mut spec = json!({
        "selector": selector,
        "ports": [{"name": "http", "port": 80, "targetPort": 8080}],
    });
    spec.as_object_mut()
        .unwrap()
        .extend(extra_spec.as_object().unwrap().clone());
    ok(
        admin,
        Method::POST,
        SERVICES,
        Some(json!({"apiVersion": "v1", "kind": "Service",
                    "metadata": {"name": name}, "spec": spec})),
        "application/json",
    )
    .await;
}

/// A scheduled pod that the (absent) kubelet has made Running with `ip`.
async fn create_pod(admin: &Admin, name: &str, labels: Value, ip: &str, ready: bool) {
    create_pod_with(admin, name, labels, json!({})).await;
    set_status(admin, name, ip, ready).await;
}

async fn create_pod_with(admin: &Admin, name: &str, labels: Value, extra_meta: Value) {
    let mut meta = json!({"name": name, "labels": labels});
    meta.as_object_mut()
        .unwrap()
        .extend(extra_meta.as_object().unwrap().clone());
    ok(
        admin,
        Method::POST,
        PODS,
        Some(json!({"apiVersion": "v1", "kind": "Pod", "metadata": meta,
                    "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "busybox"}]}})),
        "application/json",
    )
    .await;
}

async fn set_status(admin: &Admin, name: &str, ip: &str, ready: bool) {
    ok(
        admin,
        Method::PATCH,
        &format!("{PODS}/{name}/status"),
        Some(json!({"status": {
            "phase": "Running", "podIP": ip, "podIPs": [{"ip": ip}],
            "conditions": [{"type": "Ready", "status": if ready {"True"} else {"False"}}],
        }})),
        "application/merge-patch+json",
    )
    .await;
}

async fn slices_of(admin: &Admin, service: &str) -> Vec<Value> {
    let path = format!("{SLICES}?labelSelector=kubernetes.io/service-name={service}");
    let list = ok(admin, Method::GET, &path, None, "application/json").await;
    list["items"].as_array().cloned().unwrap_or_default()
}

/// pod name -> (ready, serving, terminating) across all of the Service's slices.
async fn endpoints_of(admin: &Admin, service: &str) -> Vec<(String, Value)> {
    let mut out: Vec<_> = slices_of(admin, service)
        .await
        .iter()
        .flat_map(|s| s["endpoints"].as_array().cloned().unwrap_or_default())
        .map(|e| {
            (
                e["targetRef"]["name"].as_str().unwrap().to_owned(),
                e["conditions"].clone(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn names(eps: &[(String, Value)]) -> Vec<&str> {
    eps.iter().map(|(n, _)| n.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_and_its_pods_get_slices_listing_exactly_the_matching_pods() {
    let api = Apiserver::start("eps-basic").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "web", json!({"app": "web"}), json!({})).await;
    create_pod(&admin, "web-1", json!({"app": "web"}), "10.1.0.1", true).await;
    create_pod(&admin, "web-2", json!({"app": "web"}), "10.1.0.2", true).await;
    create_pod(&admin, "other", json!({"app": "other"}), "10.1.0.3", true).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "kube-proxy would have no endpoints: the slice never listed both matching pods",
        Duration::from_secs(30),
        async || names(&endpoints_of(&admin, "web").await) == ["web-1", "web-2"],
    )
    .await;
    let slices = slices_of(&admin, "web").await;
    assert_eq!(slices.len(), 1);
    let s = &slices[0];
    assert_eq!(s["addressType"], "IPv4");
    assert_eq!(
        s["metadata"]["labels"]["endpointslice.kubernetes.io/managed-by"],
        MANAGED_BY
    );
    assert_eq!(s["metadata"]["ownerReferences"][0]["kind"], "Service");
    assert_eq!(
        s["metadata"]["ownerReferences"][0]["controller"], true,
        "garbage collection of the slice follows the Service through this owner"
    );
    assert_eq!(
        s["ports"][0]["port"], 8080,
        "named service port resolves to the pod target port"
    );
    assert_eq!(s["ports"][0]["name"], "http");
    let addrs: BTreeSet<_> = s["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["addresses"][0].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        addrs,
        BTreeSet::from(["10.1.0.1".to_owned(), "10.1.0.2".to_owned()])
    );
    assert_eq!(s["endpoints"][0]["nodeName"], "n1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_turning_not_ready_flips_its_endpoint_instead_of_keeping_it_in_rotation() {
    let api = Apiserver::start("eps-ready").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "web", json!({"app": "web"}), json!({})).await;
    create_pod(&admin, "web-1", json!({"app": "web"}), "10.1.0.1", true).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "endpoint never became ready",
        Duration::from_secs(30),
        async || {
            endpoints_of(&admin, "web")
                .await
                .first()
                .map(|e| e.1["ready"].clone())
                == Some(json!(true))
        },
    )
    .await;
    set_status(&admin, "web-1", "10.1.0.1", false).await;
    eventually_true(
        "a failing pod stayed ready in its slice, so traffic kept going to it",
        Duration::from_secs(30),
        async || {
            let eps = endpoints_of(&admin, "web").await;
            eps.first()
                .map(|e| (e.1["ready"].clone(), e.1["serving"].clone()))
                == Some((json!(false), json!(false)))
        },
    )
    .await;
    assert_eq!(
        names(&endpoints_of(&admin, "web").await),
        ["web-1"],
        "a not-ready pod stays listed (not ready), it is not dropped"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminating_pod_stays_listed_as_serving_and_terminating_but_not_ready() {
    let api = Apiserver::start("eps-terminating").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "web", json!({"app": "web"}), json!({})).await;
    create_pod_with(
        &admin,
        "web-1",
        json!({"app": "web"}),
        json!({"finalizers": ["example.com/hold"]}),
    )
    .await;
    set_status(&admin, "web-1", "10.1.0.1", true).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);
    eventually_true(
        "endpoint never became ready",
        Duration::from_secs(30),
        async || {
            endpoints_of(&admin, "web")
                .await
                .first()
                .map(|e| e.1["ready"].clone())
                == Some(json!(true))
        },
    )
    .await;

    ok(
        &admin,
        Method::DELETE,
        &format!("{PODS}/web-1"),
        None,
        "application/json",
    )
    .await;
    eventually_true(
        "a terminating pod must be marked terminating so proxies can drain it",
        Duration::from_secs(30),
        async || {
            endpoints_of(&admin, "web")
                .await
                .first()
                .map(|e| e.1.clone())
                == Some(json!({"ready": false, "serving": true, "terminating": true}))
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relabelling_a_pod_moves_it_out_of_the_old_service_and_into_the_new_one() {
    let api = Apiserver::start("eps-relabel").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "blue", json!({"color": "blue"}), json!({})).await;
    create_service(&admin, "green", json!({"color": "green"}), json!({})).await;
    create_pod(&admin, "p", json!({"color": "blue"}), "10.1.0.1", true).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);
    eventually_true(
        "pod never listed under blue",
        Duration::from_secs(30),
        async || names(&endpoints_of(&admin, "blue").await) == ["p"],
    )
    .await;

    ok(
        &admin,
        Method::PATCH,
        &format!("{PODS}/p"),
        Some(json!({"metadata": {"labels": {"color": "green"}}})),
        "application/merge-patch+json",
    )
    .await;
    eventually_true(
        "the pod must leave the Service its old labels matched, not only join the new one",
        Duration::from_secs(30),
        async || {
            names(&endpoints_of(&admin, "green").await) == ["p"]
                && endpoints_of(&admin, "blue").await.is_empty()
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_with_more_than_100_endpoints_splits_into_slices_of_at_most_100() {
    let api = Apiserver::start("eps-split").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "big", json!({"app": "big"}), json!({})).await;
    for i in 0..101 {
        let ip = format!("10.1.{}.{}", i / 250, i % 250 + 1);
        create_pod(
            &admin,
            &format!("big-{i:03}"),
            json!({"app": "big"}),
            &ip,
            true,
        )
        .await;
    }
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "101 endpoints never fully listed",
        Duration::from_secs(60),
        async || endpoints_of(&admin, "big").await.len() == 101,
    )
    .await;
    let mut sizes: Vec<_> = slices_of(&admin, "big")
        .await
        .iter()
        .map(|s| s["endpoints"].as_array().unwrap().len())
        .collect();
    sizes.sort();
    assert_eq!(
        sizes,
        [1, 100],
        "slices above 100 endpoints are rejected by the API and blow up kube-proxy's memory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarting_the_controller_adopts_existing_slices_without_writing_or_duplicating() {
    let api = Apiserver::start("eps-restart").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "web", json!({"app": "web"}), json!({})).await;
    create_pod(&admin, "web-1", json!({"app": "web"}), "10.1.0.1", true).await;
    let kcm = Kcm::start(&api, CONTROLLERS);
    eventually_true("slice never created", Duration::from_secs(30), async || {
        names(&endpoints_of(&admin, "web").await) == ["web-1"]
    })
    .await;
    let before = slices_of(&admin, "web").await;
    assert_eq!(before.len(), 1);
    drop(kcm);

    let _kcm = Kcm::start(&api, CONTROLLERS);
    tokio::time::sleep(Duration::from_secs(8)).await;
    let after = slices_of(&admin, "web").await;
    assert_eq!(
        after.len(),
        1,
        "a restart with a cold cache and empty tracker must not create a second slice"
    );
    assert_eq!(
        after[0]["metadata"]["resourceVersion"], before[0]["metadata"]["resourceVersion"],
        "an idle restart must not rewrite slices (each write wakes every kube-proxy)"
    );
    assert_eq!(after[0]["metadata"]["name"], before[0]["metadata"]["name"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publish_not_ready_addresses_keeps_unready_pods_ready_and_a_selectorless_service_gets_nothing(
) {
    let api = Apiserver::start("eps-publish").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(
        &admin,
        "sts",
        json!({"app": "sts"}),
        json!({"publishNotReadyAddresses": true}),
    )
    .await;
    ok(
        &admin,
        Method::POST,
        SERVICES,
        Some(
            json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "manual"},
                    "spec": {"ports": [{"port": 80}]}}),
        ),
        "application/json",
    )
    .await;
    create_pod(&admin, "sts-0", json!({"app": "sts"}), "10.1.0.1", false).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "peers must be discoverable before they are ready (StatefulSet bootstrapping)",
        Duration::from_secs(30),
        async || {
            endpoints_of(&admin, "sts")
                .await
                .first()
                .map(|e| e.1["ready"].clone())
                == Some(json!(true))
        },
    )
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        slices_of(&admin, "manual").await.is_empty(),
        "selector-less Services belong to the user or the mirroring controller"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn updating_a_slice_keeps_the_finalizers_and_annotations_other_writers_put_on_it() {
    let api = Apiserver::start("eps-clobber").await;
    let admin = api.admin();
    create_node(&admin, "n1").await;
    create_service(&admin, "web", json!({"app": "web"}), json!({})).await;
    create_pod(&admin, "web-1", json!({"app": "web"}), "10.1.0.1", true).await;
    let _kcm = Kcm::start(&api, CONTROLLERS);

    eventually_true(
        "slice never listed the pod",
        Duration::from_secs(30),
        async || !endpoints_of(&admin, "web").await.is_empty(),
    )
    .await;
    let name = slices_of(&admin, "web").await[0]["metadata"]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    ok(
        &admin,
        Method::PATCH,
        &format!("{SLICES}/{name}"),
        Some(json!({"metadata": {
            "finalizers": ["example.com/hold"],
            "annotations": {"example.com/note": "keep"},
        }})),
        "application/merge-patch+json",
    )
    .await;

    set_status(&admin, "web-1", "10.1.0.1", false).await;
    eventually_true(
        "the controller never rewrote the slice for the readiness change",
        Duration::from_secs(30),
        async || endpoints_of(&admin, "web").await[0].1["ready"] == json!(false),
    )
    .await;
    let s = &slices_of(&admin, "web").await[0];
    assert_eq!(
        s["metadata"]["finalizers"],
        json!(["example.com/hold"]),
        "an update that rewrote the whole object would drop another controller's finalizer"
    );
    assert_eq!(s["metadata"]["annotations"]["example.com/note"], "keep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_in_a_terminating_namespace_is_dropped_quietly_not_retried_forever() {
    let api = Apiserver::start("eps-ns-terminating").await;
    let admin = api.admin();
    admin.create_namespace("doomed").await;
    ok(
        &admin,
        Method::POST,
        "/api/v1/namespaces/doomed/services",
        Some(
            json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "web"},
            "spec": {"selector": {"app": "web"}, "ports": [{"name": "http", "port": 80}]}}),
        ),
        "application/json",
    )
    .await;
    admin.terminate_namespace("doomed").await;
    create_service(&admin, "live", json!({"app": "web"}), json!({})).await;
    let kcm = Kcm::start_logged(&api, CONTROLLERS);

    eventually_true(
        "the controller stopped serving other namespaces",
        Duration::from_secs(30),
        async || !slices_of(&admin, "live").await.is_empty(),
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
        "nothing may be created in a terminating namespace: {doomed}"
    );
}
