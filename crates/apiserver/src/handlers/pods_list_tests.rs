//! Pod LIST through the router: pagination and resourceVersion query handling.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Extension, Router,
};
use bytes::Bytes;
use tower::ServiceExt;
use u7s_store::{SqliteStore, Store};

use crate::auth::UserInfo;
use crate::handlers::pods::list_pods;
use crate::state::AppState;

async fn app_with_pods(n: usize) -> (Router, Arc<SqliteStore>) {
    let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
    let state = AppState::new(
        store.clone(),
        None,
        std::collections::HashMap::new(),
        "https://localhost:6443".into(),
    );
    let ns = serde_json::json!({"kind": "Namespace", "metadata": {"name": "default"}});
    store
        .put(
            "/registry/namespaces/default",
            Bytes::from(serde_json::to_vec(&ns).unwrap()),
            None,
        )
        .await
        .unwrap();
    for i in 0..n {
        let name = format!("pod-{i}");
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": name, "namespace": "default"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        store
            .put(
                &format!("/registry/pods/default/{name}"),
                Bytes::from(serde_json::to_vec(&pod).unwrap()),
                None,
            )
            .await
            .unwrap();
    }
    let app = Router::new()
        .route("/api/v1/namespaces/{ns}/pods", get(list_pods))
        .layer(Extension(UserInfo {
            username: "admin".into(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        }))
        .with_state(state);
    (app, store)
}

async fn get_json(app: &Router, uri: &str) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// kubectl, informers and the chunking conformance test page pod lists with `?limit=`; a
/// server that ignores it returns every pod in one response, defeating the memory bound the
/// client asked for and failing "should return chunks of results for list calls".
#[tokio::test]
async fn namespaced_pod_list_honours_limit_and_continue_with_stable_resource_version() {
    let (app, store) = app_with_pods(3).await;

    let first = get_json(&app, "/api/v1/namespaces/default/pods?limit=2").await;
    assert_eq!(
        first["items"].as_array().unwrap().len(),
        2,
        "limit=2 over 3 pods must return exactly 2 items"
    );
    let token = first["metadata"]["continue"]
        .as_str()
        .filter(|t| !t.is_empty())
        .expect("a truncated page must carry metadata.continue");

    store
        .put(
            "/registry/leases/kube-node-lease/other",
            Bytes::from_static(b"{}"),
            None,
        )
        .await
        .unwrap();

    let second = get_json(
        &app,
        &format!("/api/v1/namespaces/default/pods?limit=2&continue={token}"),
    )
    .await;
    let rest: Vec<&str> = second["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["metadata"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        rest,
        ["pod-2"],
        "continuation must return the remaining pod"
    );
    assert!(
        second["metadata"]["continue"]
            .as_str()
            .unwrap_or("")
            .is_empty(),
        "the last page must not carry a continue token"
    );
    assert_eq!(
        first["metadata"]["resourceVersion"], second["metadata"]["resourceVersion"],
        "every page of one pagination pass must report the same resourceVersion"
    );
}

/// client-go sends `resourceVersion=` (empty) for an unset RV; it must list exactly like
/// `resourceVersion=0` rather than being rejected.
#[tokio::test]
async fn namespaced_pod_list_treats_empty_resource_version_like_zero() {
    let (app, _store) = app_with_pods(3).await;
    let empty = get_json(&app, "/api/v1/namespaces/default/pods?resourceVersion=").await;
    let zero = get_json(&app, "/api/v1/namespaces/default/pods?resourceVersion=0").await;
    assert_eq!(empty["items"].as_array().unwrap().len(), 3);
    assert_eq!(empty["items"], zero["items"]);
}
