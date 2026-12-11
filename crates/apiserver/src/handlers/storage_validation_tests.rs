//! A PersistentVolume, PersistentVolumeClaim or VolumeAttachment missing required spec fields
//! must be refused with upstream's 422 field errors on every write path. One test per kind x
//! verb, so a verb that stores the object unvalidated (a PV with no capacity, a PVC that asks
//! for no storage, a VolumeAttachment for no node) fails by name.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower_service::Service as _;

use super::test_support::{make_state_with_store, seed_namespace};

#[derive(Clone, Copy)]
enum Kind {
    Pv,
    Pvc,
    VolumeAttachment,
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
    /// Path whose removal from a stored valid object leaves the errors in `removed`.
    removal: &'static [&'static str],
    removed: &'static [Expected],
    /// Errors reported for a create with no spec at all.
    spec_less: &'static [Expected],
}

/// `(field, reason, message)` exactly as upstream's `field.Error` renders them.
type Expected = (&'static str, &'static str, &'static str);

const REQUIRED: &str = "FieldValueRequired";
const PV_CAPACITY: [Expected; 2] = [
    ("spec.capacity", REQUIRED, "Required value"),
    (
        "spec.capacity",
        "FieldValueNotSupported",
        "Unsupported value: core.ResourceList(nil): supported values: \"storage\"",
    ),
];
const PVC_ACCESS_MODES: Expected = (
    "spec.accessModes",
    REQUIRED,
    "Required value: at least 1 access mode is required",
);
const PVC_STORAGE: Expected = ("spec.resources[storage]", REQUIRED, "Required value");
const NODE_NAME: Expected = (
    "spec.nodeName",
    "FieldValueInvalid",
    "Invalid value: \"\": a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character (e.g. 'example.com', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*')",
);

fn case(kind: Kind) -> Case {
    match kind {
        Kind::Pv => Case {
            base: "/api/v1/persistentvolumes",
            api_version: "v1",
            kind: "PersistentVolume",
            valid: json!({"spec": {"capacity": {"storage": "1Gi"},
                "accessModes": ["ReadWriteOnce"], "hostPath": {"path": "/tmp"}}}),
            removal: &["spec", "capacity"],
            removed: &PV_CAPACITY,
            spec_less: &[
                PV_CAPACITY[0],
                PV_CAPACITY[1],
                ("spec.accessModes", REQUIRED, "Required value"),
                ("spec", REQUIRED, "Required value: must specify a volume type"),
            ],
        },
        Kind::Pvc => Case {
            base: "/api/v1/namespaces/ns/persistentvolumeclaims",
            api_version: "v1",
            kind: "PersistentVolumeClaim",
            valid: json!({"spec": {"accessModes": ["ReadWriteOnce"],
                "resources": {"requests": {"storage": "1Gi"}}}}),
            removal: &["spec", "resources", "requests", "storage"],
            removed: &[PVC_STORAGE],
            spec_less: &[
                PVC_ACCESS_MODES,
                PVC_STORAGE,
            ],
        },
        Kind::VolumeAttachment => Case {
            base: "/apis/storage.k8s.io/v1/volumeattachments",
            api_version: "storage.k8s.io/v1",
            kind: "VolumeAttachment",
            valid: json!({"spec": {"attacher": "example.com/a", "nodeName": "n",
                "source": {"persistentVolumeName": "pv"}}}),
            removal: &["spec", "nodeName"],
            removed: &[NODE_NAME],
            spec_less: &[
                ("spec.attacher", REQUIRED, "Required value"),
                (
                    "spec.source",
                    REQUIRED,
                    "Required value: must specify exactly one of inlineVolumeSpec and persistentVolumeName",
                ),
                NODE_NAME,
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

fn assert_causes(status: StatusCode, resp: &Value, expected: &[Expected], what: &str) {
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{what}: upstream rejects with 422, got {status}: {resp}"
    );
    let causes = resp["details"]["causes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for (field, reason, message) in expected {
        assert!(
            causes.iter().any(|c| c["field"] == *field
                && c["reason"] == *reason
                && c["message"] == *message),
            "{what}: missing `{field}: {message}` cause in {resp}"
        );
    }
}

fn router() -> axum::Router {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    crate::build_router(make_state_with_store(store))
}

async fn router_with_ns() -> axum::Router {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let state = make_state_with_store(store);
    seed_namespace(&state, "ns").await;
    crate::build_router(state)
}

fn named(c: &Case, name: &str, spec: Option<&Value>) -> Value {
    let mut obj = json!({"apiVersion": c.api_version, "kind": c.kind,
        "metadata": {"name": name}});
    if let Some(s) = spec {
        obj["spec"] = s["spec"].clone();
    }
    obj
}

async fn run(kind: Kind, verb: Verb) {
    let router = router_with_ns().await;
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
    let spec_less = named(&c, "bare", None);

    match verb {
        Verb::Post => {
            let (s, r) = call(&router, "POST", c.base, "application/json", &spec_less).await;
            assert_causes(s, &r, c.spec_less, &what);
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
            assert_causes(s, &r, c.spec_less, &what);
        }
        _ => {
            let valid = named(&c, "ok", Some(&c.valid));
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
            assert_causes(s, &r, c.removed, &what);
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
    pv_post_without_spec_is_422: Kind::Pv, Verb::Post;
    pv_put_dropping_capacity_is_422: Kind::Pv, Verb::Put;
    pv_merge_patch_dropping_capacity_is_422: Kind::Pv, Verb::Merge;
    pv_strategic_patch_dropping_capacity_is_422: Kind::Pv, Verb::Strategic;
    pv_json_patch_dropping_capacity_is_422: Kind::Pv, Verb::Json;
    pv_apply_create_without_spec_is_422: Kind::Pv, Verb::Apply;
    pvc_post_without_spec_is_422: Kind::Pvc, Verb::Post;
    pvc_put_dropping_storage_request_is_422: Kind::Pvc, Verb::Put;
    pvc_merge_patch_dropping_storage_request_is_422: Kind::Pvc, Verb::Merge;
    pvc_strategic_patch_dropping_storage_request_is_422: Kind::Pvc, Verb::Strategic;
    pvc_json_patch_dropping_storage_request_is_422: Kind::Pvc, Verb::Json;
    pvc_apply_create_without_spec_is_422: Kind::Pvc, Verb::Apply;
    volumeattachment_post_without_spec_is_422: Kind::VolumeAttachment, Verb::Post;
    volumeattachment_put_dropping_node_name_is_422: Kind::VolumeAttachment, Verb::Put;
    volumeattachment_merge_patch_dropping_node_name_is_422: Kind::VolumeAttachment, Verb::Merge;
    volumeattachment_strategic_patch_dropping_node_name_is_422: Kind::VolumeAttachment, Verb::Strategic;
    volumeattachment_json_patch_dropping_node_name_is_422: Kind::VolumeAttachment, Verb::Json;
    volumeattachment_apply_create_without_spec_is_422: Kind::VolumeAttachment, Verb::Apply;
}

/// Upstream defaults attachRequired/podInfoOnMount/storageCapacity before validation, so a
/// spec-less CSIDriver is valid there; rejecting it would break drivers that omit the spec.
#[tokio::test]
async fn spec_less_csidriver_is_accepted_after_defaulting() {
    let obj = json!({"apiVersion": "storage.k8s.io/v1", "kind": "CSIDriver",
        "metadata": {"name": "d.example.com"}});
    let (s, r) = call(
        &router(),
        "POST",
        "/apis/storage.k8s.io/v1/csidrivers",
        "application/json",
        &obj,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{r}");
    assert_eq!(
        r["spec"]["attachRequired"], true,
        "defaulting must have run"
    );
}

/// The PV/PVC controllers write phase and binding through /status with whatever spec they read.
/// A status write must not run main-resource spec validation, or binding stalls on any object
/// whose spec a later release tightens.
#[tokio::test]
async fn status_writes_skip_spec_validation() {
    let router = router_with_ns().await;
    for (kind, base) in [
        (Kind::Pv, "/api/v1/persistentvolumes"),
        (Kind::Pvc, "/api/v1/namespaces/ns/persistentvolumeclaims"),
    ] {
        let c = case(kind);
        let valid = named(&c, "ok", Some(&c.valid));
        let (s, mut created) = call(&router, "POST", base, "application/json", &valid).await;
        assert_eq!(s, StatusCode::CREATED, "{created}");
        remove_at(&mut created, c.removal);
        created["status"] = json!({"phase": "Bound"});
        let uri = format!("{base}/ok/status");
        let (s, r) = call(&router, "PUT", &uri, "application/json", &created).await;
        assert_eq!(s, StatusCode::OK, "{} PUT /status: {r}", c.kind);
        let (s, r) = call(
            &router,
            "PATCH",
            &uri,
            "application/merge-patch+json",
            &json!({"status": {"phase": "Available"}}),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{} PATCH /status: {r}", c.kind);
    }
}

fn spec_errors(plural: &str, group: &str, spec: Value) -> Vec<(String, String)> {
    super::storage_validation::validate(group, plural, &json!({"spec": spec}))
        .unwrap()
        .1
        .into_iter()
        .map(|e| (e.field, e.message))
        .collect()
}

/// A second volume source would let kubelet and the binder disagree about what backs the PV.
#[test]
fn pv_with_two_volume_sources_forbids_the_second() {
    let errs = spec_errors(
        "persistentvolumes",
        "",
        json!({"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"],
            "hostPath": {"path": "/a"}, "nfs": {"server": "s", "path": "/p"}}),
    );
    assert_eq!(
        errs,
        [(
            "spec.nfs".to_string(),
            "Forbidden: may not specify more than 1 volume type".to_string()
        )]
    );
}

/// Upstream reports the ceph path as `cephFS` although the JSON key is `cephfs`.
#[test]
fn pv_second_cephfs_source_reports_upstream_path_casing() {
    let errs = spec_errors(
        "persistentvolumes",
        "",
        json!({"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"],
            "hostPath": {"path": "/a"}, "cephfs": {"monitors": ["m"]}}),
    );
    assert_eq!(errs[0].0, "spec.cephFS");
}

/// A local PV without node affinity is unschedulable: pods could land on a node lacking the path.
#[test]
fn local_pv_requires_node_affinity() {
    let errs = spec_errors(
        "persistentvolumes",
        "",
        json!({"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"],
            "local": {"path": "/mnt"}}),
    );
    assert_eq!(
        errs,
        [(
            "spec.nodeAffinity".to_string(),
            "Required value: Local volume requires node affinity".to_string()
        )]
    );
}

/// persistentVolumeName and inlineVolumeSpec together are ambiguous about what to attach.
#[test]
fn volume_attachment_with_both_sources_is_forbidden() {
    let errs = spec_errors(
        "volumeattachments",
        "storage.k8s.io",
        json!({"attacher": "a", "nodeName": "n",
            "source": {"persistentVolumeName": "pv", "inlineVolumeSpec": {"csi": {}}}}),
    );
    assert_eq!(
        errs,
        [(
            "spec.source".to_string(),
            "Forbidden: must specify exactly one of inlineVolumeSpec and persistentVolumeName"
                .to_string()
        )]
    );
}
