//! Every write path persists a HorizontalPodAutoscaler as ONE row at the storage version
//! (autoscaling/v2), whichever version the request used. A v1 write that lands a v1-shaped row
//! next to v2 rows splits the kind across two shapes: v2 readers then lose the CPU target and
//! every later patch merges onto the wrong shape.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::IntoResponse;
use axum::Extension;
use serde_json::{json, Value};
use std::sync::Arc;
use u7s_store::{SqliteStore, Store};

use super::json_patch::{CreateQuery, PatchQuery, ReplaceQuery};
use super::resource::{
    create_namespaced_resource, delete_namespaced_resource, patch_namespaced_resource,
    replace_namespaced_resource,
};
use super::status::{patch_namespaced_resource_status, put_namespaced_resource_status};
use crate::state::AppState;

const KEY: &str = "/registry/autoscaling/horizontalpodautoscalers/default/h";

fn v2_body() -> Value {
    json!({
        "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "h", "namespace": "default"},
        "spec": {
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"},
            "minReplicas": 1, "maxReplicas": 5,
            "behavior": {"scaleDown": {"stabilizationWindowSeconds": 30}},
            "metrics": [
                {"type": "Resource", "resource": {"name": "cpu",
                    "target": {"type": "Utilization", "averageUtilization": 60}}},
                {"type": "Pods", "pods": {"metric": {"name": "qps"},
                    "target": {"type": "AverageValue", "averageValue": "10"}}}
            ]
        }
    })
}

fn v1_body() -> Value {
    json!({
        "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "h", "namespace": "default"},
        "spec": {"scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"},
                 "minReplicas": 1, "maxReplicas": 5, "targetCPUUtilizationPercentage": 60}
    })
}

fn state() -> AppState<SqliteStore> {
    AppState::new(
        Arc::new(SqliteStore::new(":memory:").expect("in-memory store")),
        None,
        std::collections::HashMap::new(),
        "https://localhost:6443".into(),
    )
}

fn user() -> Extension<crate::auth::UserInfo> {
    Extension(crate::auth::UserInfo {
        username: "test-user".into(),
        uid: String::new(),
        groups: vec![],
        extra: Default::default(),
    })
}

fn headers(content_type: &'static str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h
}

fn path(version: &str) -> Path<(String, String, String, String)> {
    Path((
        "autoscaling".into(),
        version.into(),
        "default".into(),
        "horizontalpodautoscalers".into(),
    ))
}

fn named(version: &str) -> Path<(String, String, String, String, String)> {
    Path((
        "autoscaling".into(),
        version.into(),
        "default".into(),
        "horizontalpodautoscalers".into(),
        "h".into(),
    ))
}

fn raw(v: &Value) -> bytes::Bytes {
    bytes::Bytes::from(serde_json::to_vec(v).unwrap())
}

async fn json_of(resp: impl IntoResponse) -> Value {
    let bytes = axum::body::to_bytes(resp.into_response().into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn create(state: &AppState<SqliteStore>, version: &str, body: &Value) -> Value {
    let resp = create_namespaced_resource(
        State(state.clone()),
        path(version),
        Query(CreateQuery::default()),
        user(),
        headers("application/json"),
        raw(body),
    )
    .await
    .unwrap_or_else(|_| panic!("create must succeed"));
    json_of(resp).await
}

async fn replace(state: &AppState<SqliteStore>, version: &str, body: &Value) -> Value {
    let resp = replace_namespaced_resource(
        State(state.clone()),
        named(version),
        Query(ReplaceQuery::default()),
        user(),
        headers("application/json"),
        raw(body),
    )
    .await
    .unwrap_or_else(|_| panic!("replace must succeed"));
    json_of(resp).await
}

async fn patch(
    state: &AppState<SqliteStore>,
    version: &str,
    content_type: &'static str,
    body: &Value,
) -> Value {
    let resp = patch_namespaced_resource(
        State(state.clone()),
        named(version),
        Query(PatchQuery::default()),
        user(),
        headers(content_type),
        raw(body),
    )
    .await
    .unwrap_or_else(|_| panic!("patch must succeed"));
    json_of(resp).await
}

async fn stored(state: &AppState<SqliteStore>) -> Value {
    let row = state.store.get(KEY).await.unwrap().expect("row exists");
    serde_json::from_slice(&row.value).unwrap()
}

fn cpu_target(row: &Value) -> Value {
    row["spec"]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["resource"]["name"] == "cpu")
        .map(|m| m["resource"]["target"]["averageUtilization"].clone())
        .unwrap_or(Value::Null)
}

fn assert_one_v2_row(row: &Value, what: &str) {
    assert_eq!(
        row["apiVersion"], "autoscaling/v2",
        "{what}: the row must be stored at the storage version, got {row}"
    );
    assert!(
        row["spec"].get("targetCPUUtilizationPercentage").is_none(),
        "{what}: a v1-shaped field in the stored row is unreadable to v2 clients: {row}"
    );
    let leaked: Vec<&String> = row["metadata"]["annotations"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with("autoscaling.alpha.kubernetes.io/"))
        .collect();
    assert!(
        leaked.is_empty(),
        "{what}: round-trip annotations are a v1 view artefact and must not be persisted, found {leaked:?}: {row}"
    );
}

#[tokio::test]
async fn create_at_v1_stores_a_v2_row_and_responds_at_v1() {
    let state = state();
    let resp = create(&state, "v1", &v1_body()).await;
    assert_eq!(resp["apiVersion"], "autoscaling/v1");
    assert_eq!(resp["spec"]["targetCPUUtilizationPercentage"], 60);
    let row = stored(&state).await;
    assert_one_v2_row(&row, "POST v1");
    assert_eq!(
        cpu_target(&row),
        60,
        "the v1 CPU target becomes a v2 metric"
    );
}

#[tokio::test]
async fn create_at_v2_stores_a_v2_row() {
    let state = state();
    create(&state, "v2", &v2_body()).await;
    let row = stored(&state).await;
    assert_one_v2_row(&row, "POST v2");
    assert_eq!(row["spec"]["metrics"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn create_at_v1_ignores_a_body_that_claims_v2_defaults() {
    // The request version, not the body's apiVersion, selects defaults: a v1 request must not
    // gain v2's default CPU metric on top of its own target.
    let state = state();
    let mut body = v1_body();
    body["apiVersion"] = json!("autoscaling/v2");
    create(&state, "v1", &body).await;
    let row = stored(&state).await;
    assert_eq!(row["spec"]["metrics"].as_array().unwrap().len(), 1, "{row}");
    assert_eq!(cpu_target(&row), 60);
}

#[tokio::test]
async fn put_at_v1_preserves_non_cpu_metrics_carried_by_annotation() {
    let state = state();
    create(&state, "v2", &v2_body()).await;
    let mut at_v1 = json_of(
        crate::handlers::resource::get_namespaced_resource(
            State(state.clone()),
            named("v1"),
            HeaderMap::new(),
        )
        .await
        .unwrap_or_else(|_| panic!("get")),
    )
    .await;
    at_v1["spec"]["targetCPUUtilizationPercentage"] = json!(75);
    replace(&state, "v1", &at_v1).await;
    let row = stored(&state).await;
    assert_one_v2_row(&row, "PUT v1");
    assert_eq!(cpu_target(&row), 75);
    assert_eq!(
        row["spec"]["metrics"].as_array().unwrap().len(),
        2,
        "kubectl edit at v1 must not drop the Pods metric a v2 author set: {row}"
    );
}

#[tokio::test]
async fn put_at_v2_over_a_v2_row_stays_one_v2_row() {
    let state = state();
    create(&state, "v2", &v2_body()).await;
    let mut body = v2_body();
    body["spec"]["maxReplicas"] = json!(9);
    replace(&state, "v2", &body).await;
    let row = stored(&state).await;
    assert_one_v2_row(&row, "PUT v2");
    assert_eq!(row["spec"]["maxReplicas"], 9);
}

async fn patched_row(content_type: &'static str, body: Value) -> Value {
    let state = state();
    create(&state, "v2", &v2_body()).await;
    let resp = patch(&state, "v1", content_type, &body).await;
    assert_eq!(resp["apiVersion"], "autoscaling/v1");
    assert_eq!(resp["spec"]["targetCPUUtilizationPercentage"], 70, "{resp}");
    let row = stored(&state).await;
    assert_one_v2_row(&row, content_type);
    assert_eq!(
        row["spec"]["metrics"].as_array().unwrap().len(),
        2,
        "{content_type}: patching the CPU target must not drop the Pods metric: {row}"
    );
    row
}

#[tokio::test]
async fn merge_patch_written_against_v1_shape_applies_to_a_v2_row() {
    let row = patched_row(
        "application/merge-patch+json",
        json!({"spec": {"targetCPUUtilizationPercentage": 70}}),
    )
    .await;
    assert_eq!(cpu_target(&row), 70);
    assert_eq!(row["spec"]["metrics"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn strategic_merge_patch_written_against_v1_shape_applies_to_a_v2_row() {
    let row = patched_row(
        "application/strategic-merge-patch+json",
        json!({"spec": {"targetCPUUtilizationPercentage": 70}}),
    )
    .await;
    assert_eq!(cpu_target(&row), 70);
}

#[tokio::test]
async fn json_patch_path_written_against_v1_shape_applies_to_a_v2_row() {
    // `replace` on a path that only exists in the v1 view fails unless the base is the v1 view.
    let row = patched_row(
        "application/json-patch+json",
        json!([{"op": "replace", "path": "/spec/targetCPUUtilizationPercentage", "value": 70}]),
    )
    .await;
    assert_eq!(cpu_target(&row), 70);
    assert_eq!(row["spec"]["metrics"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn patch_at_v2_over_a_legacy_v1_row_rewrites_it_at_v2() {
    let state = state();
    state
        .store
        .put(KEY, raw(&v1_body()), Some(0))
        .await
        .unwrap();
    patch(
        &state,
        "v2",
        "application/merge-patch+json",
        &json!({"spec": {"maxReplicas": 8}}),
    )
    .await;
    let row = stored(&state).await;
    assert_one_v2_row(&row, "PATCH v2 over legacy v1 row");
    assert_eq!(cpu_target(&row), 60, "the legacy v1 CPU target survives");
    assert_eq!(row["spec"]["maxReplicas"], 8);
}

#[tokio::test]
async fn status_put_at_v1_replaces_only_status_and_keeps_the_v2_spec() {
    let state = state();
    create(&state, "v2", &v2_body()).await;
    let body = json!({
        "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": "h", "namespace": "default"},
        "spec": {"maxReplicas": 99},
        "status": {"currentReplicas": 3, "desiredReplicas": 4,
                   "currentCPUUtilizationPercentage": 50}
    });
    let resp = put_namespaced_resource_status(
        State(state.clone()),
        named("v1"),
        Some(user()),
        headers("application/json"),
        raw(&body),
    )
    .await
    .unwrap_or_else(|_| panic!("status put"));
    assert_eq!(json_of(resp).await["apiVersion"], "autoscaling/v1");
    let row = stored(&state).await;
    assert_one_v2_row(&row, "PUT /status v1");
    assert_eq!(row["status"]["currentReplicas"], 3);
    assert_eq!(
        row["status"]["currentMetrics"][0]["resource"]["current"]["averageUtilization"], 50,
        "{row}"
    );
    assert_eq!(
        row["spec"]["maxReplicas"], 5,
        "status writes never touch spec"
    );
    assert_eq!(row["spec"]["metrics"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn status_merge_patch_at_v1_stores_a_v2_row() {
    let state = state();
    create(&state, "v2", &v2_body()).await;
    let resp = patch_namespaced_resource_status(
        State(state.clone()),
        named("v1"),
        Some(user()),
        headers("application/merge-patch+json"),
        raw(&json!({"status": {"currentReplicas": 2, "desiredReplicas": 2}})),
    )
    .await
    .unwrap_or_else(|_| panic!("status patch"));
    assert_eq!(json_of(resp).await["apiVersion"], "autoscaling/v1");
    let row = stored(&state).await;
    assert_one_v2_row(&row, "PATCH /status v1");
    assert_eq!(row["status"]["currentReplicas"], 2);
    assert_eq!(row["spec"]["metrics"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn soft_delete_at_v1_responds_at_v1_and_keeps_the_row_at_v2() {
    let state = state();
    let mut body = v2_body();
    body["metadata"]["finalizers"] = json!(["example.com/hold"]);
    create(&state, "v2", &body).await;
    let resp = delete_namespaced_resource(
        State(state.clone()),
        named("v1"),
        user(),
        HeaderMap::new(),
        bytes::Bytes::new(),
    )
    .await
    .unwrap_or_else(|_| panic!("delete"));
    let resp = json_of(resp).await;
    assert_eq!(
        resp["apiVersion"], "autoscaling/v1",
        "a v1 client must not receive a raw hub-shaped body: {resp}"
    );
    assert_eq!(resp["spec"]["targetCPUUtilizationPercentage"], 60);
    let row = stored(&state).await;
    assert_one_v2_row(&row, "soft DELETE v1");
    assert!(row["metadata"]["deletionTimestamp"].is_string());
}

#[tokio::test]
async fn delete_collection_with_finalizers_rewrites_a_legacy_v1_row_at_v2() {
    // A row stored at v1 before the hub codec must not survive a soft delete as v1: v2 readers
    // would lose its CPU target.
    let state = state();
    let mut legacy = v1_body();
    legacy["metadata"]["finalizers"] = json!(["example.com/hold"]);
    legacy["metadata"]["uid"] = json!("u-1");
    state.store.put(KEY, raw(&legacy), Some(0)).await.unwrap();
    super::resource::delete_collection_namespaced_resource(
        State(state.clone()),
        Path((
            "autoscaling".into(),
            "v2".into(),
            "default".into(),
            "horizontalpodautoscalers".into(),
        )),
        Query(serde_json::from_value(json!({})).unwrap()),
        user(),
        HeaderMap::new(),
        bytes::Bytes::new(),
    )
    .await
    .unwrap_or_else(|_| panic!("delete collection"));
    let row = stored(&state).await;
    assert_one_v2_row(&row, "DeleteCollection over legacy v1 row");
    assert!(row["metadata"]["deletionTimestamp"].is_string(), "{row}");
    assert_eq!(cpu_target(&row), 60, "the legacy CPU target survives");
}

#[test]
fn a_stored_row_that_cannot_be_decoded_is_a_500_for_every_kind() {
    // Upstream returns the decode error (500) for a stored object it cannot decode. An absent
    // result would let a PUT or PATCH replace the corrupt row as if it did not exist, so an
    // unparseable row must fail exactly like a row at an unknown apiVersion.
    use super::resource::stored_value_at_request_version as decode;
    let garbage = bytes::Bytes::from_static(b"{not json");
    for (group, plural) in [
        ("autoscaling", "horizontalpodautoscalers"),
        ("", "configmaps"),
    ] {
        let err = decode(&garbage, group, "v1", plural).expect_err("unparseable row");
        assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    }
    let unknown = raw(&json!({"apiVersion": "autoscaling/v9", "kind": "HorizontalPodAutoscaler"}));
    let err = decode(&unknown, "autoscaling", "v1", "horizontalpodautoscalers")
        .expect_err("unknown apiVersion");
    assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
}
