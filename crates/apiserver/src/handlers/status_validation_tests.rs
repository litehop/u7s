//! Every `/status` write path (PUT, merge-patch, strategic-merge-patch, JSON Patch, apply) of
//! each handler family must refuse a status upstream's `ValidateUpdate` rejects, and persist
//! nothing when it does.

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    Extension,
};
use bytes::Bytes;
use serde_json::{json, Value};
use u7s_store::Store;

use super::pods::{patch_pod_status, replace_pod_status};
use super::status::{
    patch_namespaced_resource_status, patch_resource_status, put_namespaced_resource_status,
    put_resource_status,
};
use super::test_support::{make_state, seed_namespace};
use crate::{auth::UserInfo, state::AppState};

#[derive(Clone, Copy, Debug)]
enum WritePath {
    Put,
    Merge,
    Strategic,
    JsonPatch,
    Apply,
}

const PATHS: [WritePath; 5] = [
    WritePath::Put,
    WritePath::Merge,
    WritePath::Strategic,
    WritePath::JsonPatch,
    WritePath::Apply,
];

fn user() -> UserInfo {
    UserInfo {
        username: "controller".into(),
        uid: "u".into(),
        groups: vec!["system:authenticated".into()],
        extra: Default::default(),
    }
}

fn headers(path: WritePath) -> HeaderMap {
    let ct = match path {
        WritePath::Put => "application/json",
        WritePath::Merge => "application/merge-patch+json",
        WritePath::Strategic => "application/strategic-merge-patch+json",
        WritePath::JsonPatch => "application/json-patch+json",
        WritePath::Apply => "application/apply-patch+yaml",
    };
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert("x-u7s-field-manager", HeaderValue::from_static("ctl"));
    h
}

/// One invalid status expressed in each write path's own body format.
struct Case {
    put: Value,
    merge: Value,
    json_patch: Value,
    apply_yaml: &'static str,
    field: &'static str,
}

impl Case {
    fn body(&self, path: WritePath) -> Bytes {
        match path {
            WritePath::Put => Bytes::from(self.put.to_string()),
            WritePath::Merge | WritePath::Strategic => Bytes::from(self.merge.to_string()),
            WritePath::JsonPatch => Bytes::from(self.json_patch.to_string()),
            WritePath::Apply => Bytes::from(self.apply_yaml),
        }
    }
}

async fn outcome<T: IntoResponse>(
    r: Result<T, crate::status::StatusError>,
) -> (StatusCode, String) {
    match r {
        Ok(ok) => {
            let resp = ok.into_response();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
        Err(e) => (e.0, e.1.message),
    }
}

async fn seed(state: &AppState, key: &str, obj: &Value) {
    state
        .store
        .put(key, Bytes::from(obj.to_string()), None)
        .await
        .unwrap();
}

async fn assert_all_refused(
    state: &AppState,
    key: &str,
    case: &Case,
    send: impl AsyncFn(WritePath, HeaderMap, Bytes) -> (StatusCode, String),
) {
    let before = state.store.get(key).await.unwrap().unwrap().value;
    for path in PATHS {
        let (code, msg) = send(path, headers(path), case.body(path)).await;
        assert_eq!(
            code,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{path:?}: a status upstream rejects must be refused so controllers see the same \
             error as on a real cluster, got {msg}"
        );
        assert!(msg.contains(case.field), "{path:?}: {msg}");
        assert_eq!(
            state.store.get(key).await.unwrap().unwrap().value,
            before,
            "{path:?}: a refused status write must persist nothing"
        );
    }
}

#[tokio::test]
async fn namespaced_status_writes_refuse_a_deployment_with_more_ready_than_replicas() {
    let state = make_state();
    let key = "/registry/apps/deployments/default/web";
    seed(
        &state,
        key,
        &json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default", "resourceVersion": "1"},
            "spec": {"replicas": 1}, "status": {"replicas": 1}
        }),
    )
    .await;
    let case = Case {
        put: json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default"},
            "status": {"replicas": 1, "readyReplicas": 5}
        }),
        merge: json!({"status": {"readyReplicas": 5}}),
        json_patch: json!([{"op": "add", "path": "/status/readyReplicas", "value": 5}]),
        apply_yaml: "status:\n  readyReplicas: 5\n",
        field: "status.readyReplicas",
    };
    let route = |p: WritePath, h: HeaderMap, b: Bytes| {
        let st = state.clone();
        async move {
            let path = Path((
                "apps".to_string(),
                "v1".to_string(),
                "default".to_string(),
                "deployments".to_string(),
                "web".to_string(),
            ));
            match p {
                WritePath::Put => {
                    outcome(
                        put_namespaced_resource_status(
                            State(st),
                            path,
                            Some(Extension(user())),
                            h,
                            b,
                        )
                        .await,
                    )
                    .await
                }
                _ => {
                    outcome(
                        patch_namespaced_resource_status(
                            State(st),
                            path,
                            Some(Extension(user())),
                            h,
                            b,
                        )
                        .await,
                    )
                    .await
                }
            }
        }
    };
    assert_all_refused(&state, key, &case, route).await;
}

#[tokio::test]
async fn cluster_status_writes_refuse_a_node_with_negative_capacity() {
    let state = make_state();
    let key = "/registry/nodes/n1";
    seed(
        &state,
        key,
        &json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "1"},
            "spec": {}, "status": {"capacity": {"cpu": "4"}}
        }),
    )
    .await;
    let case = Case {
        put: json!({
            "apiVersion": "v1", "kind": "Node", "metadata": {"name": "n1"},
            "status": {"capacity": {"cpu": "-1"}}
        }),
        merge: json!({"status": {"capacity": {"cpu": "-1"}}}),
        json_patch: json!([{"op": "replace", "path": "/status/capacity/cpu", "value": "-1"}]),
        apply_yaml: "status:\n  capacity:\n    cpu: \"-1\"\n",
        field: "status.capacity.cpu",
    };
    let route = |p: WritePath, h: HeaderMap, b: Bytes| {
        let st = state.clone();
        async move {
            let path = Path((
                String::new(),
                "v1".to_string(),
                "nodes".to_string(),
                "n1".to_string(),
            ));
            match p {
                WritePath::Put => {
                    outcome(put_resource_status(State(st), path, Extension(user()), h, b).await)
                        .await
                }
                _ => {
                    outcome(patch_resource_status(State(st), path, Extension(user()), h, b).await)
                        .await
                }
            }
        }
    };
    assert_all_refused(&state, key, &case, route).await;
}

#[tokio::test]
async fn pod_status_writes_refuse_a_pod_ip_without_pod_ips() {
    let state = make_state();
    seed_namespace(&state, "default").await;
    let key = "/registry/pods/default/p";
    seed(
        &state,
        key,
        &json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "c", "image": "i"}]},
            "status": {"phase": "Pending"}
        }),
    )
    .await;
    let case = Case {
        put: json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default"},
            "status": {"phase": "Running", "podIP": "10.0.0.1"}
        }),
        merge: json!({"status": {"podIP": "10.0.0.1"}}),
        json_patch: json!([{"op": "add", "path": "/status/podIP", "value": "10.0.0.1"}]),
        apply_yaml: "status:\n  podIP: 10.0.0.1\n",
        field: "status.podIPs",
    };
    let route = |p: WritePath, h: HeaderMap, b: Bytes| {
        let st = state.clone();
        async move {
            let path = Path(("default".to_string(), "p".to_string()));
            match p {
                WritePath::Put => {
                    outcome(
                        replace_pod_status(State(st), path, Some(Extension(user())), h, b).await,
                    )
                    .await
                }
                _ => {
                    outcome(patch_pod_status(State(st), path, Some(Extension(user())), h, b).await)
                        .await
                }
            }
        }
    };
    assert_all_refused(&state, key, &case, route).await;
}

#[tokio::test]
async fn namespace_status_writes_refuse_terminating_on_a_live_namespace() {
    use super::namespaces::{patch_namespace_status, put_namespace_status};
    let state = make_state();
    seed_namespace(&state, "live").await;
    let key = "/registry/namespaces/live";
    let case = Case {
        put: json!({
            "apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "live"},
            "status": {"phase": "Terminating"}
        }),
        merge: json!({"status": {"phase": "Terminating"}}),
        json_patch: json!([{"op": "replace", "path": "/status/phase", "value": "Terminating"}]),
        apply_yaml: "status:\n  phase: Terminating\n",
        field: "status.Phase",
    };
    let route = |p: WritePath, h: HeaderMap, b: Bytes| {
        let st = state.clone();
        async move {
            let path = Path("live".to_string());
            match p {
                WritePath::Put => {
                    outcome(
                        put_namespace_status(State(st), path, Some(Extension(user())), h, b).await,
                    )
                    .await
                }
                _ => {
                    outcome(
                        patch_namespace_status(State(st), path, Some(Extension(user())), h, b)
                            .await,
                    )
                    .await
                }
            }
        }
    };
    assert_all_refused(&state, key, &case, route).await;
}

async fn deleting_deployment(state: &AppState) {
    seed(
        state,
        "/registry/apps/deployments/default/web",
        &json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default", "resourceVersion": "1",
                "finalizers": ["a"], "deletionTimestamp": "2024-01-01T00:00:00Z"},
            "spec": {"replicas": 1}, "status": {}
        }),
    )
    .await;
}

async fn deployment_write(state: &AppState, path: WritePath, body: Value) -> (StatusCode, String) {
    let route = Path((
        "apps".to_string(),
        "v1".to_string(),
        "default".to_string(),
        "deployments".to_string(),
        "web".to_string(),
    ));
    let (h, b) = (headers(path), Bytes::from(body.to_string()));
    let u = Some(Extension(user()));
    match path {
        WritePath::Put => {
            outcome(put_namespaced_resource_status(State(state.clone()), route, u, h, b).await)
                .await
        }
        _ => {
            outcome(patch_namespaced_resource_status(State(state.clone()), route, u, h, b).await)
                .await
        }
    }
}

/// Upstream's `ValidateNoNewFinalizers`: a controller that adds a finalizer to a terminating
/// object gets 422 instead of a silent drop, so it learns the object can no longer be held.
#[tokio::test]
async fn status_write_adding_a_finalizer_to_a_deleting_object_is_422_on_put_and_patch() {
    let state = make_state();
    deleting_deployment(&state).await;
    let put = json!({"apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "default", "finalizers": ["a", "b"]},
        "status": {}});
    let (code, msg) = deployment_write(&state, WritePath::Put, put).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "PUT: {msg}");
    assert!(msg.contains("metadata.finalizers"), "{msg}");
    let merge = json!({"metadata": {"finalizers": ["a", "b"]}});
    let (code, msg) = deployment_write(&state, WritePath::Merge, merge).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "PATCH: {msg}");
}

/// A status PUT that merely echoes the object it read (same finalizers) keeps working on a
/// terminating object, so controllers finishing a drain are not broken by the new check.
#[tokio::test]
async fn status_write_echoing_existing_finalizers_on_a_deleting_object_succeeds() {
    let state = make_state();
    deleting_deployment(&state).await;
    let put = json!({"apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "default", "finalizers": ["a"]},
        "status": {}});
    let (code, msg) = deployment_write(&state, WritePath::Put, put).await;
    assert_eq!(code, StatusCode::OK, "{msg}");
}

/// Upstream's `checkName` answers 400 when the PUT body names another object than the URL; the
/// write used to be applied to the URL's object with the body's name silently discarded.
#[tokio::test]
async fn status_put_naming_another_object_is_400_not_a_silent_write_to_the_url_object() {
    let state = make_state();
    deleting_deployment(&state).await;
    let put = json!({"apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": "other", "namespace": "default"}, "status": {}});
    let (code, msg) = deployment_write(&state, WritePath::Put, put).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "{msg}");
    assert!(msg.contains("does not match the name on the URL"), "{msg}");
}

async fn put_flowschema_status(state: &AppState, body: Value) -> (StatusCode, String) {
    let route = Path((
        "flowcontrol.apiserver.k8s.io".to_string(),
        "v1".to_string(),
        "flowschemas".to_string(),
        "fs".to_string(),
    ));
    outcome(
        put_resource_status(
            State(state.clone()),
            route,
            Extension(user()),
            headers(WritePath::Put),
            Bytes::from(body.to_string()),
        )
        .await,
    )
    .await
}

/// FlowSchema's status strategy resets all of `metadata`, so the URL-name check must read the
/// raw body: run after the reset it would 400 every correct PUT (the name is gone) and a
/// kubectl-replace of a FlowSchema status would never succeed, while a wrong name would still
/// have to be refused rather than silently written to the URL's object.
#[tokio::test]
async fn status_put_identity_is_checked_on_the_raw_body_for_kinds_whose_strategy_resets_metadata() {
    let state = make_state();
    seed(
        &state,
        "/registry/flowcontrol.apiserver.k8s.io/flowschemas/fs",
        &json!({"apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "FlowSchema",
            "metadata": {"name": "fs", "resourceVersion": "1"}, "spec": {}, "status": {}}),
    )
    .await;
    let named = |name: Option<&str>| {
        let mut b = json!({"apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "FlowSchema",
            "metadata": {}, "status": {}});
        if let Some(n) = name {
            b["metadata"]["name"] = n.into();
        }
        b
    };
    for wrong in [Some("other"), None] {
        let (code, msg) = put_flowschema_status(&state, named(wrong)).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{wrong:?}: {msg}");
        assert!(msg.contains("does not match the name on the URL"), "{msg}");
    }
    let (code, msg) = put_flowschema_status(&state, named(Some("fs"))).await;
    assert_eq!(code, StatusCode::OK, "{msg}");
}

async fn json_patch_cluster_status(
    state: &AppState,
    group: &str,
    plural: &str,
    name: &str,
    ops: Value,
) -> (StatusCode, String) {
    let route = Path((
        group.to_string(),
        "v1".to_string(),
        plural.to_string(),
        name.to_string(),
    ));
    outcome(
        patch_resource_status(
            State(state.clone()),
            route,
            Extension(user()),
            headers(WritePath::JsonPatch),
            Bytes::from(ops.to_string()),
        )
        .await,
    )
    .await
}

async fn stored_labels(state: &AppState, key: &str) -> Value {
    let stored = state.store.get(key).await.unwrap().unwrap();
    serde_json::from_slice::<Value>(&stored.value).unwrap()["metadata"]["labels"].clone()
}

/// Upstream applies a JSON Patch to the whole object and then the status strategy resets what
/// the subresource does not own, so a `/metadata/labels` op is accepted: ignored where the
/// strategy resets metadata (FlowSchema) or labels (Deployment), applied where labels stay
/// writable (Node, which kubelet relies on to publish its labels). A 422 here would break
/// clients that send a whole-object diff to `/status`.
#[tokio::test]
async fn status_json_patch_on_metadata_labels_is_accepted_and_follows_the_status_strategy() {
    let state = make_state();
    seed_namespace(&state, "default").await;
    let fs_key = "/registry/flowcontrol.apiserver.k8s.io/flowschemas/fs";
    let node_key = "/registry/nodes/n1";
    seed(
        &state,
        fs_key,
        &json!({"apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "FlowSchema",
            "metadata": {"name": "fs", "labels": {"a": "1"}}, "spec": {}, "status": {}}),
    )
    .await;
    seed(
        &state,
        node_key,
        &json!({"apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n1", "labels": {"a": "1", "gone": "x"}}}),
    )
    .await;
    let ops = json!([
        {"op": "add", "path": "/metadata/labels/b", "value": "2"},
        {"op": "remove", "path": "/metadata/labels/gone"},
        {"op": "add", "path": "/status/conditions", "value": []},
    ]);

    let (code, msg) = json_patch_cluster_status(
        &state,
        "flowcontrol.apiserver.k8s.io",
        "flowschemas",
        "fs",
        json!([
            {"op": "add", "path": "/metadata/labels/b", "value": "2"},
            {"op": "add", "path": "/status/conditions", "value": []},
        ]),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{msg}");
    assert_eq!(
        stored_labels(&state, fs_key).await,
        json!({"a": "1"}),
        "FlowSchema's status strategy resets metadata, so the op must be ignored"
    );

    let (code, msg) = json_patch_cluster_status(&state, "", "nodes", "n1", ops).await;
    assert_eq!(code, StatusCode::OK, "{msg}");
    assert_eq!(
        stored_labels(&state, node_key).await,
        json!({"a": "1", "b": "2"}),
        "Node's status strategy leaves labels writable: the add and the remove both apply"
    );

    let (code, msg) = json_patch_cluster_status(
        &state,
        "",
        "nodes",
        "n1",
        json!([{"op": "replace", "path": "/metadata/uid", "value": "forged"}]),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{msg}");

    let (code, msg) = json_patch_cluster_status(
        &state,
        "",
        "nodes",
        "n1",
        json!([{"op": "replace", "path": "/metadata/name", "value": "other"}]),
    )
    .await;
    assert_eq!(
        code,
        StatusCode::BAD_REQUEST,
        "a patch renaming the object must be upstream's checkName 400: {msg}"
    );

    let (code, msg) = json_patch_cluster_status(
        &state,
        "",
        "nodes",
        "n1",
        json!([{"op": "add", "path": "/spec/unschedulable", "value": true}]),
    )
    .await;
    assert_eq!(
        code,
        StatusCode::UNPROCESSABLE_ENTITY,
        "/spec stays refused: {msg}"
    );
}

/// csiNodeStatusStrategy resets all of metadata, so a whole-object diff sent to CSINode
/// /status that touches labels must succeed and be ignored; without the reset the label would
/// be persisted (or the write refused), diverging from upstream for CSI health reporters.
#[tokio::test]
async fn csinode_status_patch_adding_metadata_labels_is_accepted_and_ignored() {
    let state = make_state();
    let key = "/registry/storage.k8s.io/csinodes/n1";
    seed(
        &state,
        key,
        &json!({"apiVersion": "storage.k8s.io/v1", "kind": "CSINode",
            "metadata": {"name": "n1", "labels": {"a": "1"}}, "spec": {"drivers": []}}),
    )
    .await;

    let (code, msg) = json_patch_cluster_status(
        &state,
        "storage.k8s.io",
        "csinodes",
        "n1",
        json!([{"op": "add", "path": "/metadata/labels/b", "value": "2"}]),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{msg}");
    assert_eq!(stored_labels(&state, key).await, json!({"a": "1"}), "{msg}");

    let route = Path((
        "storage.k8s.io".to_string(),
        "v1".to_string(),
        "csinodes".to_string(),
        "n1".to_string(),
    ));
    let (code, msg) = outcome(
        patch_resource_status(
            State(state.clone()),
            route,
            Extension(user()),
            headers(WritePath::Merge),
            Bytes::from(json!({"metadata": {"labels": {"c": "3"}}}).to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{msg}");
    assert_eq!(stored_labels(&state, key).await, json!({"a": "1"}), "{msg}");
}

/// pods/status RESETS deletionTimestamp (strategy) rather than validating it: stamping one on a
/// live pod is dropped with a 200, not a 422.
#[tokio::test]
async fn pod_status_write_stamping_a_deletion_timestamp_is_reset_not_rejected() {
    let state = make_state();
    seed_namespace(&state, "default").await;
    let key = "/registry/pods/default/p";
    seed(
        &state,
        key,
        &json!({"apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "c", "image": "i"}]}, "status": {"phase": "Pending"}}),
    )
    .await;
    let body = json!({"apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": "p", "namespace": "default",
            "deletionTimestamp": "2024-01-01T00:00:00Z"},
        "status": {"phase": "Running"}});
    let (code, msg) = outcome(
        replace_pod_status(
            State(state.clone()),
            Path(("default".to_string(), "p".to_string())),
            Some(Extension(user())),
            headers(WritePath::Put),
            Bytes::from(body.to_string()),
        )
        .await,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{msg}");
    let stored: Value =
        serde_json::from_slice(&state.store.get(key).await.unwrap().unwrap().value).unwrap();
    assert!(
        stored["metadata"]["deletionTimestamp"].is_null(),
        "{stored}"
    );
}

/// A controller's own consistent status must still be accepted on every kind family, or the
/// validators would break Deployments, Nodes, Pods and Namespaces cluster-wide.
#[tokio::test]
async fn consistent_controller_statuses_are_still_accepted() {
    let state = make_state();
    seed_namespace(&state, "default").await;
    seed(
        &state,
        "/registry/apps/deployments/default/web",
        &json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "default", "resourceVersion": "1"},
            "spec": {"replicas": 2}, "status": {}
        }),
    )
    .await;
    let (code, msg) = outcome(
        patch_namespaced_resource_status(
            State(state.clone()),
            Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "web".into(),
            )),
            Some(Extension(user())),
            headers(WritePath::Merge),
            Bytes::from(
                json!({"status": {"replicas": 2, "readyReplicas": 2, "availableReplicas": 2,
                    "updatedReplicas": 2}})
                .to_string(),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{msg}");
}
