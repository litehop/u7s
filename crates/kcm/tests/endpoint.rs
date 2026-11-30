//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Without these Endpoints
//! clients that predate EndpointSlices, and `kubectl get endpoints`, see no backends.

mod common;

use common::*;
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::endpoint::NAME;

const PODS: &str = "/api/v1/namespaces/default/pods";
const SERVICES: &str = "/api/v1/namespaces/default/services";
const ENDPOINTS: &str = "/api/v1/namespaces/default/endpoints";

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

async fn create_node(admin: &Admin) {
    ok(
        admin,
        Method::POST,
        "/api/v1/nodes",
        Some(json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n1"}})),
        "application/json",
    )
    .await;
}

async fn create_service(admin: &Admin, name: &str, spec: Value) {
    ok(
        admin,
        Method::POST,
        SERVICES,
        Some(
            json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": name,
                    "labels": {"team": "x"}}, "spec": spec}),
        ),
        "application/json",
    )
    .await;
}

fn web_spec() -> Value {
    json!({"selector": {"app": "web"}, "ports": [{"name": "http", "port": 80, "targetPort": 8080}]})
}

async fn create_pod(admin: &Admin, name: &str, ip: &str, ready: bool, extra_meta: Value) {
    let mut meta = json!({"name": name, "labels": {"app": "web"}});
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

/// (ready IPs, not-ready IPs) of the first subset of Endpoints `name`, if it exists.
async fn addresses(admin: &Admin, name: &str) -> Option<(Vec<String>, Vec<String>)> {
    let (st, ep) = send(
        admin,
        Method::GET,
        &format!("{ENDPOINTS}/{name}"),
        None,
        "application/json",
    )
    .await;
    if st != StatusCode::OK {
        return None;
    }
    let ips = |k: &str| -> Vec<String> {
        let mut v: Vec<String> = ep["subsets"][0][k]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| a["ip"].as_str().unwrap().to_owned())
            .collect();
        v.sort();
        v
    };
    Some((ips("addresses"), ips("notReadyAddresses")))
}

async fn eventually(what: &str, mut ok: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ok().await {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ready_and_not_ready_pods_land_in_separate_lists_of_a_labelled_managed_endpoints() {
    let api = Apiserver::start("ep-basic").await;
    let admin = api.admin();
    create_node(&admin).await;
    create_service(&admin, "web", web_spec()).await;
    create_pod(&admin, "web-1", "10.1.0.1", true, json!({})).await;
    create_pod(&admin, "web-2", "10.1.0.2", false, json!({})).await;
    let _kcm = Kcm::start(&api);

    eventually(
        "Endpoints never listed ready and not-ready pods apart",
        async || {
            addresses(&admin, "web").await
                == Some((vec!["10.1.0.1".into()], vec!["10.1.0.2".into()]))
        },
    )
    .await;
    let ep = ok(
        &admin,
        Method::GET,
        &format!("{ENDPOINTS}/web"),
        None,
        "application/json",
    )
    .await;
    assert_eq!(
        ep["metadata"]["labels"]["endpoints.kubernetes.io/managed-by"],
        "endpoint-controller"
    );
    assert_eq!(
        ep["metadata"]["labels"]["team"], "x",
        "Endpoints inherit the Service labels"
    );
    assert_eq!(
        ep["subsets"][0]["ports"],
        json!([{"name": "http", "port": 8080, "protocol": "TCP"}])
    );
    assert_eq!(
        ep["subsets"][0]["addresses"][0]["targetRef"]["name"],
        "web-1"
    );
    assert_eq!(ep["subsets"][0]["addresses"][0]["nodeName"], "n1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminating_pod_leaves_the_endpoints_so_it_stops_receiving_new_connections() {
    let api = Apiserver::start("ep-terminating").await;
    let admin = api.admin();
    create_node(&admin).await;
    create_service(&admin, "web", web_spec()).await;
    create_pod(
        &admin,
        "web-1",
        "10.1.0.1",
        true,
        json!({"finalizers": ["example.com/hold"]}),
    )
    .await;
    create_pod(&admin, "web-2", "10.1.0.2", true, json!({})).await;
    let _kcm = Kcm::start(&api);
    eventually("both pods never became ready endpoints", async || {
        addresses(&admin, "web").await == Some((vec!["10.1.0.1".into(), "10.1.0.2".into()], vec![]))
    })
    .await;

    ok(
        &admin,
        Method::DELETE,
        &format!("{PODS}/web-1"),
        None,
        "application/json",
    )
    .await;
    eventually("a terminating pod stayed in the Endpoints", async || {
        addresses(&admin, "web").await == Some((vec!["10.1.0.2".into()], vec![]))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_service_deletes_its_endpoints_and_orphans_left_from_downtime_are_swept() {
    let api = Apiserver::start("ep-delete").await;
    let admin = api.admin();
    create_node(&admin).await;
    create_service(&admin, "web", web_spec()).await;
    create_pod(&admin, "web-1", "10.1.0.1", true, json!({})).await;
    ok(
        &admin,
        Method::POST,
        ENDPOINTS,
        Some(
            json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": "orphan"},
                    "subsets": [{"addresses": [{"ip": "10.9.9.9"}], "ports": [{"port": 1}]}]}),
        ),
        "application/json",
    )
    .await;
    ok(
        &admin,
        Method::POST,
        ENDPOINTS,
        Some(
            json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": "lock",
                    "annotations": {"control-plane.alpha.kubernetes.io/leader": "{}"}}}),
        ),
        "application/json",
    )
    .await;
    let _kcm = Kcm::start(&api);
    eventually("web Endpoints never created", async || {
        addresses(&admin, "web").await.is_some()
    })
    .await;
    eventually(
        "an Endpoints with no Service survived the startup sweep",
        async || addresses(&admin, "orphan").await.is_none(),
    )
    .await;
    assert_eq!(
        send(
            &admin,
            Method::GET,
            &format!("{ENDPOINTS}/lock"),
            None,
            "application/json"
        )
        .await
        .0,
        StatusCode::OK,
        "a leader-election lock lives in an Endpoints with no Service and must survive"
    );

    ok(
        &admin,
        Method::DELETE,
        &format!("{SERVICES}/web"),
        None,
        "application/json",
    )
    .await;
    eventually("the Endpoints outlived its Service", async || {
        addresses(&admin, "web").await.is_none()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_service_without_a_selector_keeps_its_hand_written_endpoints() {
    let api = Apiserver::start("ep-manual").await;
    let admin = api.admin();
    create_node(&admin).await;
    create_service(&admin, "manual", json!({"ports": [{"port": 80}]})).await;
    ok(
        &admin,
        Method::POST,
        ENDPOINTS,
        Some(
            json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": "manual"},
                    "subsets": [{"addresses": [{"ip": "192.0.2.1"}], "ports": [{"port": 80}]}]}),
        ),
        "application/json",
    )
    .await;
    create_service(&admin, "web", web_spec()).await;
    let _kcm = Kcm::start(&api);
    eventually(
        "controller never reached the selector Service",
        async || addresses(&admin, "web").await.is_some(),
    )
    .await;
    assert_eq!(
        addresses(&admin, "manual").await,
        Some((vec!["192.0.2.1".into()], vec![])),
        "user-managed backends must not be erased"
    );
}
