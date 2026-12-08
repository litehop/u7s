//! A LIST whose store scan ran past its budget must reach the client as upstream's 504
//! `Timeout`, never a 500: clients retry a Timeout but treat an InternalError as a server bug.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension,
};

use super::generic::CollectionQuery;
use super::json_patch::PatchQuery;
use super::test_support::MockStore;
use super::write_race_tests::{json_headers, state_of, user};

fn over_budget_state() -> crate::state::AppState<MockStore> {
    let mock = Arc::new(MockStore::new());
    mock.arm_list_scan_over_budget();
    state_of(&mock)
}

#[tokio::test]
async fn watch_initial_list_over_budget_is_504_timeout_not_500() {
    let state = over_budget_state();
    let err = super::watch::fetch_initial_events(&state, "/registry/pods/", true, "", "pods")
        .await
        .expect_err("a LIST over budget must fail the watch's initial list");
    assert_eq!(
        err.0,
        StatusCode::GATEWAY_TIMEOUT,
        "an informer retries a 504 Timeout but crash-loops on a 500 when its WATCH initial list is slow"
    );
    assert_eq!(err.1.reason, "Timeout");
}

#[tokio::test]
async fn patch_collection_list_over_budget_is_504_timeout_not_500() {
    let state = over_budget_state();
    let query: CollectionQuery = serde_json::from_str("{}").unwrap();
    let err = super::resource::patch_collection_namespaced_resource(
        State(state),
        Path((
            "coordination.k8s.io".into(),
            "v1".into(),
            "default".into(),
            "leases".into(),
        )),
        Query(query),
        Query(PatchQuery::default()),
        Extension(user()),
        json_headers(),
        bytes::Bytes::from_static(b"{}"),
    )
    .await
    .err()
    .expect("a LIST over budget must fail the collection PATCH");
    assert_eq!(
        err.0,
        StatusCode::GATEWAY_TIMEOUT,
        "a collection PATCH that cannot list its targets must be retryable (504), not a 500"
    );
    assert_eq!(err.1.reason, "Timeout");
}

fn query_of(json: &str) -> CollectionQuery {
    serde_json::from_str(json).unwrap()
}

#[tokio::test]
async fn pods_watch_initial_list_over_budget_is_504_timeout_not_500() {
    let err = super::pods::list_pods(
        State(over_budget_state()),
        Path(("default".to_string(),)),
        Query(query_of(r#"{"watch":"true","sendInitialEvents":true}"#)),
        axum::http::HeaderMap::new(),
        Extension(user()),
    )
    .await
    .expect_err("a LIST over budget must fail the pods WATCH initial list");
    assert_eq!(
        err.0,
        StatusCode::GATEWAY_TIMEOUT,
        "an informer retries a 504 Timeout but treats a 500 on its pod WATCH initial list as a server bug"
    );
    assert_eq!(err.1.reason, "Timeout");
}

#[tokio::test]
async fn delete_collection_pods_over_budget_is_504_timeout_not_500() {
    let err = super::pods::delete_collection_pods(
        State(over_budget_state()),
        Path(("default".to_string(),)),
        Extension(user()),
        Query(query_of("{}")),
        json_headers(),
        bytes::Bytes::new(),
    )
    .await
    .err()
    .expect("a LIST over budget must fail the pods delete-collection");
    assert_eq!(
        err.0,
        StatusCode::GATEWAY_TIMEOUT,
        "a namespace cleanup that cannot list its pods must be retryable (504), not a 500"
    );
    assert_eq!(err.1.reason, "Timeout");
}

#[tokio::test]
async fn find_crd_over_budget_is_504_timeout_not_500() {
    let state = over_budget_state();
    let err = super::cr::find_crd(&state, "example.com", "v1", "widgets")
        .await
        .err()
        .expect("a CRD LIST over budget must fail every custom-resource request");
    assert_eq!(
        err.0,
        StatusCode::GATEWAY_TIMEOUT,
        "every CR request starts with a CRD LIST; a slow scan must be retryable (504), not a 500"
    );
    assert_eq!(err.1.reason, "Timeout");
}
