//! A pod or a pod-embedding controller whose required spec fields are missing must be refused
//! with upstream's 422 field errors on every write path. One test per kind x verb, so a verb that
//! stores the object unvalidated (a pod with no containers, an RC with no selector, which the
//! kubelet or the RC controller then chokes on) fails by name.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower_service::Service as _;

use super::test_support::{make_state_with_store, seed_namespace};

#[derive(Clone, Copy)]
enum Kind {
    Pod,
    Rc,
    PodTemplate,
    DaemonSet,
}

#[derive(Clone, Copy)]
enum Verb {
    Post,
    Put,
    Merge,
    Strategic,
    Json,
    Apply,
}

struct Case {
    base: &'static str,
    api_version: &'static str,
    kind: &'static str,
    valid: Value,
    /// Path whose removal from a stored valid object leaves the fields in `removed`.
    removal: &'static [&'static str],
    removed: &'static [&'static str],
    /// Fields reported for a create with no spec at all.
    spec_less: &'static [&'static str],
}

fn labelled_template() -> Value {
    json!({"metadata": {"labels": {"a": "b"}},
        "spec": {"containers": [{"name": "c", "image": "busybox"}]}})
}

fn case(kind: Kind) -> Case {
    match kind {
        Kind::Pod => Case {
            base: "/api/v1/namespaces/ns/pods",
            api_version: "v1",
            kind: "Pod",
            valid: json!({"spec": {"containers": [{"name": "c", "image": "busybox"}]}}),
            removal: &["spec", "containers"],
            removed: &["spec.containers"],
            spec_less: &["spec.containers"],
        },
        Kind::Rc => Case {
            base: "/api/v1/namespaces/ns/replicationcontrollers",
            api_version: "v1",
            kind: "ReplicationController",
            valid: json!({"spec": {"selector": {"a": "b"}, "template": labelled_template()}}),
            removal: &["spec", "template"],
            removed: &["spec.template"],
            spec_less: &["spec.selector", "spec.template"],
        },
        Kind::PodTemplate => Case {
            base: "/api/v1/namespaces/ns/podtemplates",
            api_version: "v1",
            kind: "PodTemplate",
            valid: json!({"template": labelled_template()}),
            removal: &["template", "spec", "containers"],
            removed: &["template.spec.containers"],
            spec_less: &["template.spec.containers"],
        },
        Kind::DaemonSet => Case {
            base: "/apis/apps/v1/namespaces/ns/daemonsets",
            api_version: "apps/v1",
            kind: "DaemonSet",
            valid: json!({"spec": {"selector": {"matchLabels": {"a": "b"}},
                "template": labelled_template()}}),
            removal: &["spec", "template", "spec", "containers"],
            removed: &["spec.template.spec.containers"],
            spec_less: &[
                "spec.template.metadata.labels",
                "spec.template.spec.containers",
            ],
        },
    }
}

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    ct: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", ct)
        .body(Body::from(body.to_string()))
        .unwrap();
    req.extensions_mut().insert(crate::auth::UserInfo {
        username: "admin".into(),
        uid: String::new(),
        groups: vec![],
        extra: Default::default(),
    });
    let resp = router.clone().call(req).await.expect("router");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn nested(path: &[&str], leaf: Value) -> Value {
    path.iter().rev().fold(leaf, |acc, k| json!({ *k: acc }))
}

fn remove_at(v: &mut Value, path: &[&str]) {
    let (last, parents) = path.split_last().unwrap();
    let mut cur = v;
    for k in parents {
        cur = &mut cur[*k];
    }
    cur.as_object_mut().unwrap().remove(*last);
}

fn assert_required(status: StatusCode, resp: &Value, expected: &[&str], what: &str) {
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{what}: upstream rejects with 422, got {status}: {resp}"
    );
    let causes = resp["details"]["causes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for field in expected {
        let (reason, message) = if field.ends_with("metadata.labels") {
            (
                "FieldValueInvalid",
                "Invalid value: map[string]string(nil): `selector` does not match template `labels`",
            )
        } else {
            ("FieldValueRequired", "Required value")
        };
        assert!(
            causes
                .iter()
                .any(|c| c["field"] == *field && c["reason"] == reason && c["message"] == message),
            "{what}: missing `{field}: {message}` cause in {resp}"
        );
    }
}

async fn run(kind: Kind, verb: Verb) {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let state = make_state_with_store(store);
    seed_namespace(&state, "ns").await;
    let router = crate::build_router(state);
    let c = case(kind);
    let what = format!(
        "{} {}",
        c.kind,
        match verb {
            Verb::Post => "POST",
            Verb::Put => "PUT",
            Verb::Merge => "merge-patch",
            Verb::Strategic => "strategic-merge-patch",
            Verb::Json => "json-patch",
            Verb::Apply => "apply",
        }
    );
    let spec_less =
        json!({"apiVersion": c.api_version, "kind": c.kind, "metadata": {"name": "bare"}});

    match verb {
        Verb::Post => {
            let (s, r) = call(&router, "POST", c.base, "application/json", &spec_less).await;
            assert_required(s, &r, c.spec_less, &what);
        }
        Verb::Apply => {
            let uri = format!("{}/bare?fieldManager=t", c.base);
            let (s, r) = call(
                &router,
                "PATCH",
                &uri,
                "application/apply-patch+yaml",
                &spec_less,
            )
            .await;
            assert_required(s, &r, c.spec_less, &what);
        }
        _ => {
            let mut valid = c.valid.clone();
            valid["apiVersion"] = json!(c.api_version);
            valid["kind"] = json!(c.kind);
            valid["metadata"] = json!({"name": "ok"});
            let (s, created) = call(&router, "POST", c.base, "application/json", &valid).await;
            assert_eq!(
                s,
                StatusCode::CREATED,
                "{what}: valid object must be accepted: {created}"
            );
            let uri = format!("{}/ok", c.base);
            let (s, r) = match verb {
                Verb::Put => {
                    let mut body = created.clone();
                    remove_at(&mut body, c.removal);
                    call(&router, "PUT", &uri, "application/json", &body).await
                }
                Verb::Merge | Verb::Strategic => {
                    let ct = if matches!(verb, Verb::Merge) {
                        "application/merge-patch+json"
                    } else {
                        "application/strategic-merge-patch+json"
                    };
                    call(&router, "PATCH", &uri, ct, &nested(c.removal, Value::Null)).await
                }
                _ => {
                    let ptr = format!("/{}", c.removal.join("/"));
                    let ops = json!([{"op": "remove", "path": ptr}]);
                    call(&router, "PATCH", &uri, "application/json-patch+json", &ops).await
                }
            };
            assert_required(s, &r, c.removed, &what);
            let (_, after) = call(&router, "GET", &uri, "application/json", &Value::Null).await;
            assert_eq!(
                after["metadata"]["resourceVersion"], created["metadata"]["resourceVersion"],
                "{what}: a refused write must not change the stored object"
            );
        }
    }
}

macro_rules! cells {
    ($($name:ident: $kind:expr, $verb:expr;)*) => {
        $(#[tokio::test] async fn $name() { run($kind, $verb).await }) *
    };
}

cells! {
    pod_post_without_spec_is_422: Kind::Pod, Verb::Post;
    pod_put_dropping_containers_is_422: Kind::Pod, Verb::Put;
    pod_merge_patch_dropping_containers_is_422: Kind::Pod, Verb::Merge;
    pod_strategic_patch_dropping_containers_is_422: Kind::Pod, Verb::Strategic;
    pod_json_patch_dropping_containers_is_422: Kind::Pod, Verb::Json;
    pod_apply_create_without_spec_is_422: Kind::Pod, Verb::Apply;
    rc_post_without_spec_is_422: Kind::Rc, Verb::Post;
    rc_put_dropping_template_is_422: Kind::Rc, Verb::Put;
    rc_merge_patch_dropping_template_is_422: Kind::Rc, Verb::Merge;
    rc_strategic_patch_dropping_template_is_422: Kind::Rc, Verb::Strategic;
    rc_json_patch_dropping_template_is_422: Kind::Rc, Verb::Json;
    rc_apply_create_without_spec_is_422: Kind::Rc, Verb::Apply;
    podtemplate_post_without_template_is_422: Kind::PodTemplate, Verb::Post;
    podtemplate_put_dropping_containers_is_422: Kind::PodTemplate, Verb::Put;
    podtemplate_merge_patch_dropping_containers_is_422: Kind::PodTemplate, Verb::Merge;
    podtemplate_strategic_patch_dropping_containers_is_422: Kind::PodTemplate, Verb::Strategic;
    podtemplate_json_patch_dropping_containers_is_422: Kind::PodTemplate, Verb::Json;
    podtemplate_apply_create_without_template_is_422: Kind::PodTemplate, Verb::Apply;
    daemonset_post_without_spec_is_422: Kind::DaemonSet, Verb::Post;
    daemonset_put_dropping_containers_is_422: Kind::DaemonSet, Verb::Put;
    daemonset_merge_patch_dropping_containers_is_422: Kind::DaemonSet, Verb::Merge;
    daemonset_strategic_patch_dropping_containers_is_422: Kind::DaemonSet, Verb::Strategic;
    daemonset_json_patch_dropping_containers_is_422: Kind::DaemonSet, Verb::Json;
    daemonset_apply_create_without_spec_is_422: Kind::DaemonSet, Verb::Apply;
}
