//! Every read path serves a stored HorizontalPodAutoscaler through the hub codec at the version
//! the request addressed. A row stored at autoscaling/v2 read at autoscaling/v1 must carry the CPU
//! fields and the round-trip annotations on GET, LIST, and every watch event shape; skipping any
//! one path hands v1 clients (kubectl, the v1 HPA client) a v2-shaped object they silently
//! misread.

use axum::extract::{Path, Query, State};
use axum::Extension;
use serde_json::{json, Value};
use std::sync::Arc;
use u7s_store::{SqliteStore, Store};

use super::generic::CollectionQuery;
use super::resource::{get_namespaced_resource, list_namespaced_resource};
use super::watch::{fetch_initial_events, watch_generic, WatchConfig};
use crate::state::AppState;

const PREFIX: &str = "/registry/autoscaling/horizontalpodautoscalers/default/";

fn v2_row(name: &str) -> Value {
    json!({
        "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"},
            "minReplicas": 1, "maxReplicas": 5,
            "metrics": [
                {"type": "Resource", "resource": {"name": "cpu",
                    "target": {"type": "Utilization", "averageUtilization": 60}}},
                {"type": "Pods", "pods": {"metric": {"name": "qps"},
                    "target": {"type": "AverageValue", "averageValue": "10"}}}
            ]
        },
        "status": {"currentReplicas": 1, "desiredReplicas": 1,
            "conditions": [{"type": "AbleToScale", "status": "True"}]}
    })
}

fn legacy_v1_row(name: &str) -> Value {
    json!({
        "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": name, "namespace": "default"},
        "spec": {"scaleTargetRef": {"kind": "Deployment", "name": "d"},
                 "maxReplicas": 5, "targetCPUUtilizationPercentage": 55}
    })
}

async fn state_with(rows: &[Value]) -> AppState<SqliteStore> {
    let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
    for row in rows {
        let name = row["metadata"]["name"].as_str().unwrap();
        store
            .put(
                &format!("{PREFIX}{name}"),
                bytes::Bytes::from(serde_json::to_vec(row).unwrap()),
                Some(0),
            )
            .await
            .unwrap();
    }
    AppState::new(
        store,
        None,
        std::collections::HashMap::new(),
        "https://localhost:6443".into(),
    )
}

fn assert_served_at_v1(obj: &Value, what: &str) {
    assert_eq!(obj["apiVersion"], "autoscaling/v1", "{what}: {obj}");
    assert_eq!(
        obj["spec"]["targetCPUUtilizationPercentage"], 60,
        "{what}: a v1 client reads the CPU target from this field; got {obj}"
    );
    assert!(
        obj["spec"].get("metrics").is_none(),
        "{what}: v1 has no spec.metrics; got {obj}"
    );
    for ann in ["metrics", "conditions"] {
        assert!(
            obj["metadata"]["annotations"][format!("autoscaling.alpha.kubernetes.io/{ann}")]
                .is_string(),
            "{what}: non-CPU state travels in the {ann} annotation; got {obj}"
        );
    }
}

fn query() -> CollectionQuery {
    CollectionQuery {
        watch: None,
        resource_version: None,
        label_selector: None,
        field_selector: None,
        limit: None,
        continue_token: None,
        send_initial_events: None,
        allow_watch_bookmarks: None,
        timeout_seconds: None,
    }
}

fn user() -> crate::auth::UserInfo {
    crate::auth::UserInfo {
        username: "test-user".into(),
        uid: String::new(),
        groups: vec![],
        extra: Default::default(),
    }
}

async fn body_json(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get_at(state: &AppState<SqliteStore>, version: &str, name: &str) -> Value {
    let resp = get_namespaced_resource(
        State(state.clone()),
        Path((
            "autoscaling".into(),
            version.into(),
            "default".into(),
            "horizontalpodautoscalers".into(),
            name.into(),
        )),
        axum::http::HeaderMap::new(),
    )
    .await
    .unwrap_or_else(|_| panic!("GET must succeed"));
    body_json(resp).await
}

async fn list_at(state: &AppState<SqliteStore>, version: &str) -> Value {
    let resp = list_namespaced_resource(
        State(state.clone()),
        Path((
            "autoscaling".into(),
            version.into(),
            "default".into(),
            "horizontalpodautoscalers".into(),
        )),
        Query(query()),
        axum::http::HeaderMap::new(),
        Extension(user()),
    )
    .await
    .unwrap_or_else(|_| panic!("LIST must succeed"));
    body_json(resp).await
}

#[tokio::test]
async fn get_serves_a_v2_row_at_v1() {
    let state = state_with(&[v2_row("h")]).await;
    assert_served_at_v1(&get_at(&state, "v1", "h").await, "GET v1");
    let at_v2 = get_at(&state, "v2", "h").await;
    assert_eq!(at_v2["apiVersion"], "autoscaling/v2");
    assert_eq!(at_v2["spec"]["metrics"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn list_serves_a_v2_row_at_v1() {
    let state = state_with(&[v2_row("h")]).await;
    let list = list_at(&state, "v1").await;
    assert_served_at_v1(&list["items"][0], "LIST v1");
}

#[tokio::test]
async fn legacy_v1_row_reads_correctly_at_both_versions() {
    let state = state_with(&[legacy_v1_row("old")]).await;
    let at_v1 = get_at(&state, "v1", "old").await;
    assert_eq!(at_v1["spec"]["targetCPUUtilizationPercentage"], 55);
    let at_v2 = get_at(&state, "v2", "old").await;
    assert_eq!(
        at_v2["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"], 55,
        "a v1-stamped row must decode by its own version, not be read as v2"
    );
    let list = list_at(&state, "v2").await;
    assert_eq!(
        list["items"][0]["spec"]["metrics"][0]["resource"]["name"], "cpu",
        "LIST must decode a legacy row by its stored version too"
    );
}

async fn watch_lines(
    state: AppState<SqliteStore>,
    version: &str,
    initial: bool,
    mutate: impl std::future::Future<Output = ()> + Send + 'static,
) -> Vec<Value> {
    let initial_items = fetch_initial_events(
        &state,
        PREFIX,
        initial,
        "autoscaling",
        "horizontalpodautoscalers",
    )
    .await
    .unwrap_or_else(|_| panic!("initial events must succeed"));
    let resp = watch_generic(
        state,
        WatchConfig {
            prefix: PREFIX.into(),
            api_version: format!("autoscaling/{version}"),
            kind: "HorizontalPodAutoscaler".into(),
            from_revision: 0,
            initial_items,
            explicit_no_initial_events: false,
            label_selector: None,
            field_selector: None,
            allow_watch_bookmarks: true,
            username: "test-user".into(),
            as_partial_object_metadata: false,
            group: "autoscaling".into(),
            plural: "horizontalpodautoscalers".into(),
            timeout_seconds: Some(2),
        },
    )
    .await
    .unwrap_or_else(|_| panic!("watch must open"));
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        mutate.await;
    });
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(6),
        axum::body::to_bytes(resp.into_body(), usize::MAX),
    )
    .await
    .expect("watch must close at timeoutSeconds")
    .unwrap();
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[tokio::test]
async fn watch_initial_events_serve_a_v2_row_at_v1() {
    let state = state_with(&[v2_row("h")]).await;
    let lines = watch_lines(state, "v1", true, async {}).await;
    let added = lines
        .iter()
        .find(|l| l["type"] == "ADDED")
        .unwrap_or_else(|| panic!("sendInitialEvents must emit ADDED; got {lines:?}"));
    assert_served_at_v1(&added["object"], "sendInitialEvents ADDED");
    assert!(
        lines.iter().any(|l| l["type"] == "BOOKMARK"),
        "initial-events-end bookmark must follow; got {lines:?}"
    );
}

#[tokio::test]
async fn watch_live_added_and_deleted_serve_a_v2_row_at_v1() {
    let state = state_with(&[]).await;
    let store = state.store.clone();
    let lines = watch_lines(state, "v1", false, async move {
        let row = v2_row("live");
        let key = format!("{PREFIX}live");
        store
            .put(
                &key,
                bytes::Bytes::from(serde_json::to_vec(&row).unwrap()),
                Some(0),
            )
            .await
            .unwrap();
        store.delete(key, None).await.unwrap();
    })
    .await;
    let added = lines
        .iter()
        .find(|l| l["type"] == "ADDED")
        .unwrap_or_else(|| panic!("live create must emit ADDED; got {lines:?}"));
    assert_served_at_v1(&added["object"], "live ADDED");
    let deleted = lines
        .iter()
        .find(|l| l["type"] == "DELETED")
        .unwrap_or_else(|| panic!("delete must emit DELETED; got {lines:?}"));
    assert_served_at_v1(&deleted["object"], "DELETED");
}
