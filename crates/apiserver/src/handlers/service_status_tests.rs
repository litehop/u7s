//! Service has a status subresource: main-resource writes preserve `status`, `/status` writes
//! change only `status`. A load-balancer controller publishes ingress through `services/status`;
//! if `kubectl replace`/`apply` could rewrite it, the published address would vanish.

use axum::body::Body;
use axum::http::{header::CONTENT_TYPE, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt as _;

use super::test_support::{make_state, seed_namespace};
use crate::state::AppState;

const SVC: &str = "/api/v1/namespaces/default/services";

async fn send(
    state: &AppState,
    method: &str,
    uri: &str,
    content_type: &str,
    body: Value,
) -> (StatusCode, Value) {
    let app = crate::build_router(state.clone()).layer(axum::Extension(crate::auth::UserInfo {
        username: "carol".into(),
        ..Default::default()
    }));
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, content_type)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

fn lb_status(ip: &str) -> Value {
    json!({"loadBalancer": {"ingress": [{"ip": ip}]}})
}

fn svc_body(svc_type: &str, status: Option<Value>) -> Value {
    let mut b = json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {"name": "web", "namespace": "default"},
        "spec": {"type": svc_type, "ports": [{"port": 80}]}
    });
    if let Some(s) = status {
        b["status"] = s;
    }
    b
}

/// A LoadBalancer Service whose controller already published `203.0.113.7` via `/status`.
async fn provisioned(svc_type: &str) -> AppState {
    let state = make_state();
    seed_namespace(&state, "default").await;
    let (code, _) = send(
        &state,
        "POST",
        SVC,
        "application/json",
        svc_body(svc_type, None),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED);
    let mut cur = live(&state).await;
    cur["status"] = lb_status("203.0.113.7");
    let (code, body) = send(
        &state,
        "PUT",
        &format!("{SVC}/web/status"),
        "application/json",
        cur,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    state
}

async fn live(state: &AppState) -> Value {
    let (code, v) = send(
        state,
        "GET",
        &format!("{SVC}/web"),
        "application/json",
        json!({}),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    v
}

const PUBLISHED: &str = "203.0.113.7";

fn assert_published(v: &Value, what: &str) {
    assert_eq!(
        v["status"]["loadBalancer"]["ingress"][0]["ip"], PUBLISHED,
        "{what} must not touch status; a replaced Service would lose the address its load \
         balancer controller published: {v}"
    );
}

#[tokio::test]
async fn put_ignores_client_status_and_keeps_stored_status() {
    let state = provisioned("LoadBalancer").await;
    let mut body = live(&state).await;
    body["status"] = lb_status("198.51.100.1");
    let (code, v) = send(
        &state,
        "PUT",
        &format!("{SVC}/web"),
        "application/json",
        body,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_published(&v, "PUT response");
    assert_published(&live(&state).await, "PUT");

    let mut body = live(&state).await;
    body.as_object_mut().unwrap().remove("status");
    let (code, v) = send(
        &state,
        "PUT",
        &format!("{SVC}/web"),
        "application/json",
        body,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    assert_published(
        &live(&state).await,
        "a PUT that omits status (kubectl replace of a manifest)",
    );
}

#[tokio::test]
async fn merge_patch_ignores_status_and_keeps_stored_status() {
    let state = provisioned("LoadBalancer").await;
    let patch =
        json!({"metadata": {"labels": {"a": "b"}}, "status": {"loadBalancer": {"ingress": null}}});
    let (code, v) = send(
        &state,
        "PATCH",
        &format!("{SVC}/web"),
        "application/merge-patch+json",
        patch,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let cur = live(&state).await;
    assert_eq!(cur["metadata"]["labels"]["a"], "b");
    assert_published(&cur, "merge-patch");
}

#[tokio::test]
async fn server_side_apply_ignores_status_and_keeps_stored_status() {
    let state = provisioned("LoadBalancer").await;
    let mut applied = svc_body("LoadBalancer", Some(lb_status("198.51.100.9")));
    applied["metadata"]["labels"] = json!({"a": "b"});
    let (code, v) = send(
        &state,
        "PATCH",
        &format!("{SVC}/web?fieldManager=kubectl&force=true"),
        "application/apply-patch+yaml",
        applied,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let cur = live(&state).await;
    assert_eq!(cur["metadata"]["labels"]["a"], "b");
    assert_published(&cur, "server-side apply");
}

#[tokio::test]
async fn status_subresource_write_changes_only_status() {
    let state = provisioned("LoadBalancer").await;
    let mut body = live(&state).await;
    let spec_before = body["spec"].clone();
    body["status"] = lb_status("198.51.100.2");
    body["spec"]["ports"][0]["port"] = json!(8080);
    let (code, v) = send(
        &state,
        "PUT",
        &format!("{SVC}/web/status"),
        "application/json",
        body,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let cur = live(&state).await;
    assert_eq!(
        cur["status"]["loadBalancer"]["ingress"][0]["ip"],
        "198.51.100.2"
    );
    assert_eq!(
        cur["spec"], spec_before,
        "a status write must not change spec: {cur}"
    );
}

#[tokio::test]
async fn create_drops_client_supplied_status() {
    let state = make_state();
    seed_namespace(&state, "default").await;
    let (code, v) = send(
        &state,
        "POST",
        SVC,
        "application/json",
        svc_body("LoadBalancer", Some(lb_status("198.51.100.3"))),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{v}");
    assert!(
        live(&state).await["status"]["loadBalancer"]["ingress"].is_null(),
        "a client must not be able to forge a load balancer address on create"
    );
}

#[tokio::test]
async fn leaving_load_balancer_clears_status_on_put_even_though_status_is_preserved() {
    let state = provisioned("LoadBalancer").await;
    let mut body = live(&state).await;
    body["spec"]["type"] = json!("ClusterIP");
    let (code, v) = send(
        &state,
        "PUT",
        &format!("{SVC}/web"),
        "application/json",
        body,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let cur = live(&state).await;
    assert!(
        cur["status"]["loadBalancer"].is_null(),
        "a ClusterIP Service must not advertise a load balancer ingress: {cur}"
    );
}

#[tokio::test]
async fn status_json_patch_changes_status_and_refuses_spec_paths() {
    let state = provisioned("LoadBalancer").await;
    let spec_before = live(&state).await["spec"].clone();
    let uri = format!("{SVC}/web/status");
    let ct = "application/json-patch+json";
    let (code, v) = send(
        &state,
        "PATCH",
        &uri,
        ct,
        json!([{"op": "replace", "path": "/status/loadBalancer/ingress/0/ip", "value": "198.51.100.4"}]),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{v}");
    let cur = live(&state).await;
    assert_eq!(
        cur["status"]["loadBalancer"]["ingress"][0]["ip"], "198.51.100.4",
        "a load balancer controller patching services/status must be able to publish: {cur}"
    );

    let (code, v) = send(
        &state,
        "PATCH",
        &uri,
        ct,
        json!([{"op": "replace", "path": "/spec/ports/0/port", "value": 8080}]),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{v}");
    assert_eq!(
        live(&state).await["spec"],
        spec_before,
        "a status patch must not change spec"
    );
}
