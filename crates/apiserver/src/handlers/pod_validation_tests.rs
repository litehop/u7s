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
                "Invalid value: null: `selector` does not match template `labels`",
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

struct Workload {
    base: &'static str,
    api_version: &'static str,
    kind: &'static str,
    /// Prefix of the pod spec inside the object.
    pod_spec: &'static [&'static str],
    spec: Value,
}

fn workloads() -> Vec<Workload> {
    let sel = json!({"matchLabels": {"a": "b"}});
    let tmpl = |restart: Option<&str>| {
        let mut t = labelled_template();
        if let Some(r) = restart {
            t["spec"]["restartPolicy"] = json!(r);
        }
        t
    };
    vec![
        Workload {
            base: "/apis/apps/v1/namespaces/ns/deployments",
            api_version: "apps/v1",
            kind: "Deployment",
            pod_spec: &["spec", "template", "spec"],
            spec: json!({"selector": sel, "template": tmpl(None)}),
        },
        Workload {
            base: "/apis/apps/v1/namespaces/ns/replicasets",
            api_version: "apps/v1",
            kind: "ReplicaSet",
            pod_spec: &["spec", "template", "spec"],
            spec: json!({"selector": sel, "template": tmpl(None)}),
        },
        Workload {
            base: "/apis/apps/v1/namespaces/ns/statefulsets",
            api_version: "apps/v1",
            kind: "StatefulSet",
            pod_spec: &["spec", "template", "spec"],
            spec: json!({"selector": sel, "serviceName": "svc", "template": tmpl(None)}),
        },
        Workload {
            base: "/apis/batch/v1/namespaces/ns/jobs",
            api_version: "batch/v1",
            kind: "Job",
            pod_spec: &["spec", "template", "spec"],
            spec: json!({"template": tmpl(Some("Never"))}),
        },
        Workload {
            base: "/apis/batch/v1/namespaces/ns/cronjobs",
            api_version: "batch/v1",
            kind: "CronJob",
            pod_spec: &["spec", "jobTemplate", "spec", "template", "spec"],
            spec: json!({"schedule": "* * * * *",
                "jobTemplate": {"spec": {"template": tmpl(Some("Never"))}}}),
        },
    ]
}

fn assert_cause(resp: &Value, field: &str, reason: &str, message: &str, what: &str) {
    let causes = resp["details"]["causes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        causes
            .iter()
            .any(|c| c["field"] == field && c["reason"] == reason && c["message"] == message),
        "{what}: missing `{field}: {message}` ({reason}) cause in {resp}"
    );
}

async fn workload_router() -> axum::Router {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let state = make_state_with_store(store);
    seed_namespace(&state, "ns").await;
    crate::build_router(state)
}

fn workload_body(w: &Workload, name: &str) -> Value {
    json!({"apiVersion": w.api_version, "kind": w.kind,
        "metadata": {"name": name}, "spec": w.spec})
}

/// A pod template whose container has no image yields a pod the kubelet cannot run; upstream
/// refuses it at the controller object, with the path prefixed by where the template sits.
#[tokio::test]
async fn workload_create_with_imageless_container_is_422_at_template_path() {
    for w in workloads() {
        let router = workload_router().await;
        let prefix = w.pod_spec.join(".");
        for (key, blank) in [("containers", "image"), ("initContainers", "image")] {
            let mut body = workload_body(&w, "bad");
            let mut spec = body
                .pointer_mut(&format!("/{}", w.pod_spec.join("/")))
                .unwrap()
                .take();
            spec[key] = json!([{"name": "c", "image": ""}]);
            spec["containers"] = if key == "containers" {
                spec["containers"].clone()
            } else {
                json!([{"name": "c", "image": "busybox"}])
            };
            *body
                .pointer_mut(&format!("/{}", w.pod_spec.join("/")))
                .unwrap() = spec;
            let (s, r) = call(&router, "POST", w.base, "application/json", &body).await;
            let what = format!("{} create, empty {key}[0].{blank}", w.kind);
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {r}");
            assert_cause(
                &r,
                &format!("{prefix}.{key}[0].{blank}"),
                "FieldValueRequired",
                "Required value",
                &what,
            );
        }
    }
}

/// An update that blanks a container image must be refused as on create, or a controller object
/// can be edited into a state creation forbids.
#[tokio::test]
async fn workload_put_blanking_image_is_422_and_leaves_stored_object() {
    for w in workloads() {
        let router = workload_router().await;
        let (s, created) = call(
            &router,
            "POST",
            w.base,
            "application/json",
            &workload_body(&w, "ok"),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{} valid create: {created}", w.kind);
        let mut body = created.clone();
        let ptr = format!("/{}/containers/0/image", w.pod_spec.join("/"));
        *body.pointer_mut(&ptr).unwrap() = json!("");
        let uri = format!("{}/ok", w.base);
        let (s, r) = call(&router, "PUT", &uri, "application/json", &body).await;
        let what = format!("{} PUT", w.kind);
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {r}");
        assert_cause(
            &r,
            &format!("{}.containers[0].image", w.pod_spec.join(".")),
            "FieldValueRequired",
            "Required value",
            &what,
        );
        let (_, after) = call(&router, "GET", &uri, "application/json", &Value::Null).await;
        assert_eq!(
            after["metadata"]["resourceVersion"], created["metadata"]["resourceVersion"],
            "{what}: a refused write must not change the stored object"
        );
    }
}

fn daemonset(selector: Value, labels: Value) -> Value {
    json!({"apiVersion": "apps/v1", "kind": "DaemonSet", "metadata": {"name": "ds"},
        "spec": {"selector": selector,
            "template": {"metadata": {"labels": labels},
                "spec": {"containers": [{"name": "c", "image": "busybox"}]}}}})
}

const DS: &str = "/apis/apps/v1/namespaces/ns/daemonsets";

/// A DaemonSet whose selector cannot select its own pods would orphan them every sync.
#[tokio::test]
async fn daemonset_selector_not_matching_template_labels_is_422() {
    let router = workload_router().await;
    let body = daemonset(json!({"matchLabels": {"a": "b"}}), json!({"a": "other"}));
    let (s, r) = call(&router, "POST", DS, "application/json", &body).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    assert_cause(
        &r,
        "spec.template.metadata.labels",
        "FieldValueInvalid",
        "Invalid value: {\"a\":\"other\"}: `selector` does not match template `labels`",
        "DaemonSet non-null mismatching selector",
    );
}

/// An empty selector would match every pod in the namespace.
#[tokio::test]
async fn daemonset_empty_selector_is_422() {
    let router = workload_router().await;
    for selector in [json!({}), json!({"matchLabels": {}})] {
        let body = daemonset(selector.clone(), json!({"a": "b"}));
        let (s, r) = call(&router, "POST", DS, "application/json", &body).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{selector}: {r}");
        let want = "Invalid value: {}: empty selector is invalid for daemonset";
        assert_cause(
            &r,
            "spec.selector",
            "FieldValueInvalid",
            want,
            "DaemonSet empty selector",
        );
    }
}

/// Dropping a container from a running pod would orphan its process; upstream says so with
/// `Forbidden`, not with the generic `Required` an emptied list gets.
#[tokio::test]
async fn pod_update_removing_container_is_forbidden_field_error() {
    let router = workload_router().await;
    let pods = "/api/v1/namespaces/ns/pods";
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
        "spec": {"containers": [{"name": "a", "image": "x"}, {"name": "b", "image": "x"}]}});
    let (s, created) = call(&router, "POST", pods, "application/json", &pod).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let uri = format!("{pods}/p");
    let mut put = created.clone();
    put["spec"]["containers"] = json!([{"name": "a", "image": "x"}]);
    let (s, r) = call(&router, "PUT", &uri, "application/json", &put).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    assert_cause(
        &r,
        "spec.containers",
        "FieldValueForbidden",
        "Forbidden: pod updates may not add or remove containers",
        "pod PUT removing a container",
    );
    let patch = json!({"spec": {"containers": [{"name": "a", "image": "x"}, {"name": "b", "image": "x"}, {"name": "c", "image": "x"}]}});
    let (s, r) = call(
        &router,
        "PATCH",
        &uri,
        "application/merge-patch+json",
        &patch,
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    assert_cause(
        &r,
        "spec.containers",
        "FieldValueForbidden",
        "Forbidden: pod updates may not add or remove containers",
        "pod merge-patch adding a container",
    );
}

/// Upstream's `ValidatePodUpdate` runs `ValidatePodSpec` on the new pod before
/// `ValidateContainerUpdates`, so an emptied `containers` list reports both `Required` and the
/// `Forbidden` (the stop only skips the later init-container and field-update checks).
#[tokio::test]
async fn pod_update_emptying_containers_reports_required_and_forbidden() {
    let router = workload_router().await;
    let pods = "/api/v1/namespaces/ns/pods";
    let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
        "spec": {"containers": [{"name": "a", "image": "x"}]}});
    let (s, created) = call(&router, "POST", pods, "application/json", &pod).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let mut put = created.clone();
    put["spec"]["containers"] = json!([]);
    let (s, r) = call(
        &router,
        "PUT",
        &format!("{pods}/p"),
        "application/json",
        &put,
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{r}");
    let what = "pod PUT emptying containers";
    assert_cause(
        &r,
        "spec.containers",
        "FieldValueRequired",
        "Required value",
        what,
    );
    assert_cause(
        &r,
        "spec.containers",
        "FieldValueForbidden",
        "Forbidden: pod updates may not add or remove containers",
        what,
    );
}

const LABEL_VALUE_FMT: &str = "a valid label must be an empty string or consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character (e.g. 'MyValue',  or 'my_value',  or '12345', regex used for validation is '(([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9])?')";

fn in_expr(value: &str) -> Value {
    json!({"matchExpressions": [{"key": "k", "operator": "In", "values": [value]}]})
}

/// A selector the label parser rejects can never match pods; refusing it at create time is what
/// keeps the DaemonSet controller from looping on an unparseable selector.
#[tokio::test]
async fn daemonset_create_rejects_invalid_selector_with_upstream_field_errors() {
    let router = workload_router().await;
    let bad_value = format!("Invalid value: \"bad value\": {LABEL_VALUE_FMT}");
    let cases = [
        (
            json!({"matchLabels": {"a": "bad value"}}),
            "spec.selector.matchLabels",
            "FieldValueInvalid",
            bad_value.clone(),
        ),
        (
            in_expr("bad value"),
            "spec.selector.matchExpressions[0].values[0]",
            "FieldValueInvalid",
            bad_value,
        ),
        (
            json!({"matchExpressions": [{"key": "k", "operator": "In", "values": []}]}),
            "spec.selector.matchExpressions[0].values",
            "FieldValueRequired",
            "Required value: must be specified when `operator` is 'In' or 'NotIn'".to_owned(),
        ),
        (
            json!({"matchExpressions": [{"key": "k", "operator": "Exists", "values": ["x"]}]}),
            "spec.selector.matchExpressions[0].values",
            "FieldValueForbidden",
            "Forbidden: may not be specified when `operator` is 'Exists' or 'DoesNotExist'"
                .to_owned(),
        ),
        (
            json!({"matchExpressions": [{"key": "k", "operator": "Bogus"}]}),
            "spec.selector.matchExpressions[0].operator",
            "FieldValueInvalid",
            "Invalid value: \"Bogus\": not a valid selector operator".to_owned(),
        ),
    ];
    for (selector, field, reason, message) in cases {
        let body = daemonset(selector.clone(), json!({"a": "b"}));
        let (s, r) = call(&router, "POST", DS, "application/json", &body).await;
        assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{selector}: {r}");
        assert_cause(&r, field, reason, &message, &selector.to_string());
    }
}

async fn store_legacy_daemonset(state: &crate::AppState, name: &str, selector: Value) {
    use u7s_store::Store as _;
    let mut ds = daemonset(selector, json!({}));
    ds["metadata"] = json!({"name": name, "namespace": "ns", "uid": format!("uid-{name}")});
    ds["spec"]["template"]["metadata"]["labels"] = json!({"k": "good"});
    state
        .store
        .put(
            &crate::keys::group_object_key("apps", "daemonsets", Some("ns"), name),
            bytes::Bytes::from(ds.to_string()),
            Some(0),
        )
        .await
        .unwrap();
}

/// Stored DaemonSets created before label-value validation hold selector values the parser now
/// rejects; refusing every later update would leave them unmanageable (no relabel, no delete
/// finalizers), so upstream ratchets on the stored selector. A new invalid value stays refused.
#[tokio::test]
async fn daemonset_update_keeps_stored_invalid_selector_value_but_rejects_new_ones() {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let state = make_state_with_store(store);
    seed_namespace(&state, "ns").await;
    let legacy = json!({"matchExpressions": [
        {"key": "k", "operator": "NotIn", "values": ["bad value"]}]});
    store_legacy_daemonset(&state, "legacy", legacy).await;
    store_legacy_daemonset(&state, "clean", in_expr("good")).await;
    let router = crate::build_router(state);

    let (s, r) = call(
        &router,
        "PATCH",
        &format!("{DS}/legacy"),
        "application/merge-patch+json",
        &json!({"metadata": {"labels": {"x": "y"}}}),
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "label-only update of legacy DaemonSet: {r}"
    );

    let mut clean = daemonset(in_expr("good"), json!({"k": "good"}));
    let mut dirty = clean.clone();
    dirty["spec"]["selector"] = json!({"matchExpressions": [
        {"key": "k", "operator": "NotIn", "values": ["bad value"]}]});
    let errs = |old: &Value, new: &Value| {
        super::pod_validation::validate_embedded_pod_spec("apps", "daemonsets", Some(old), new)
            .unwrap()
            .1
    };
    let want = format!("Invalid value: \"bad value\": {LABEL_VALUE_FMT}");
    let got = errs(&clean, &dirty);
    assert!(
        got.iter()
            .any(|e| e.to_string().contains("matchExpressions[0].values[0]")
                && e.to_string().contains(&want)),
        "a new invalid value over a clean stored selector must be refused: {got:?}"
    );
    clean["spec"]["selector"] = dirty["spec"]["selector"].clone();
    assert!(
        errs(&clean, &dirty).is_empty(),
        "an already-stored invalid value must be tolerated"
    );
}
