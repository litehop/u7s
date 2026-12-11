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
            valid: json!({"spec": {"attacher": "example.com", "nodeName": "n",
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
    super::storage_validation::validate(group, plural, None, &json!({"spec": spec}))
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

const SUBDOMAIN_FMT: &str = "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character (e.g. 'example.com', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*')";
const LABEL_VALUE_FMT: &str = "a valid label must be an empty string or consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character (e.g. 'MyValue',  or 'my_value',  or '12345', regex used for validation is '(([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9])?')";
const DNS_LABEL_FMT: &str = "a lowercase RFC 1123 label must consist of lower case alphanumeric characters or '-', and must start and end with an alphanumeric character (e.g. 'my-name',  or '123-abc', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?')";

/// Applies `patch` over `base`; a null in `patch` removes the key.
fn patched(mut base: Value, patch: Value) -> Value {
    for (k, v) in patch.as_object().unwrap() {
        if v.is_null() {
            base.as_object_mut().unwrap().remove(k);
        } else {
            base[k] = v.clone();
        }
    }
    base
}

fn pv_spec(patch: Value) -> Value {
    patched(
        json!({"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"],
            "hostPath": {"path": "/tmp"}}),
        patch,
    )
}

fn pvc_spec(patch: Value) -> Value {
    patched(
        json!({"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}),
        patch,
    )
}

fn va_spec(patch: Value) -> Value {
    patched(
        json!({"attacher": "example.com", "nodeName": "n",
            "source": {"persistentVolumeName": "pv"}}),
        patch,
    )
}

fn errors(plural: &str, group: &str, obj: Value) -> Vec<(String, String)> {
    super::storage_validation::validate(group, plural, None, &obj)
        .unwrap()
        .1
        .into_iter()
        .map(|e| (e.field, e.message))
        .collect()
}

fn pv_errors(spec: Value) -> Vec<(String, String)> {
    errors(
        "persistentvolumes",
        "",
        json!({"metadata": {"name": "pv"}, "spec": spec}),
    )
}

fn pvc_errors(spec: Value) -> Vec<(String, String)> {
    errors(
        "persistentvolumeclaims",
        "",
        json!({"metadata": {"name": "pvc"}, "spec": spec}),
    )
}

fn va_errors(spec: Value, status: Value) -> Vec<(String, String)> {
    errors(
        "volumeattachments",
        "storage.k8s.io",
        json!({"metadata": {"name": "va"}, "spec": spec, "status": status}),
    )
}

#[track_caller]
fn assert_reports(errs: &[(String, String)], field: &str, message: &str) {
    assert!(
        errs.iter().any(|(f, m)| f == field && m == message),
        "expected `{field}: {message}` in {errs:#?}"
    );
}

#[track_caller]
fn assert_clean(errs: &[(String, String)], what: &str) {
    assert!(
        errs.is_empty(),
        "{what}: upstream accepts this, got {errs:#?}"
    );
}

fn invalid(value: &str, msg: &str) -> String {
    format!("Invalid value: {value}: {msg}")
}

const ACCESS_MODES_MSG: &str =
    "\"ReadOnlyMany\", \"ReadWriteMany\", \"ReadWriteOnce\", \"ReadWriteOncePod\"";

mod names {
    use super::*;

    /// `a.-b` passes the generic charset check but is not an RFC 1123 subdomain: a name no
    /// client or kubelet lookup could round-trip would be stored.
    #[test]
    fn pv_name_must_be_dns_subdomain() {
        let errs = errors(
            "persistentvolumes",
            "",
            json!({"metadata": {"name": "a.-b"}, "spec": pv_spec(json!({}))}),
        );
        assert_reports(&errs, "metadata.name", &invalid("\"a.-b\"", SUBDOMAIN_FMT));
    }

    #[test]
    fn pvc_name_must_be_dns_subdomain() {
        let errs = errors(
            "persistentvolumeclaims",
            "",
            json!({"metadata": {"name": "a.-b"}, "spec": pvc_spec(json!({}))}),
        );
        assert_reports(&errs, "metadata.name", &invalid("\"a.-b\"", SUBDOMAIN_FMT));
    }

    #[test]
    fn volume_attachment_name_must_be_dns_subdomain() {
        let errs = errors(
            "volumeattachments",
            "storage.k8s.io",
            json!({"metadata": {"name": "a.-b"}, "spec": va_spec(json!({}))}),
        );
        assert_reports(&errs, "metadata.name", &invalid("\"a.-b\"", SUBDOMAIN_FMT));
    }
}

mod access_modes {
    use super::*;

    fn unsupported(mode: &str) -> String {
        format!("Unsupported value: \"{mode}\": supported values: {ACCESS_MODES_MSG}")
    }

    /// A typo like ReadWriteOnec would bind to nothing and leave the claim Pending forever.
    #[test]
    fn pv_unknown_mode_is_not_supported() {
        let errs = pv_errors(pv_spec(json!({"accessModes": ["ReadWriteOnec"]})));
        assert_reports(&errs, "spec.accessModes", &unsupported("ReadWriteOnec"));
    }

    #[test]
    fn pvc_unknown_mode_is_not_supported() {
        let errs = pvc_errors(pvc_spec(json!({"accessModes": ["ReadWriteOnec"]})));
        assert_reports(&errs, "spec.accessModes", &unsupported("ReadWriteOnec"));
    }

    /// ReadWriteOncePod promises single-pod exclusivity; another mode in the list voids it.
    #[test]
    fn pv_read_write_once_pod_cannot_mix() {
        let errs = pv_errors(pv_spec(
            json!({"accessModes": ["ReadWriteOncePod", "ReadOnlyMany"]}),
        ));
        assert_reports(
            &errs,
            "spec.accessModes",
            "Forbidden: may not use ReadWriteOncePod with other access modes",
        );
    }

    #[test]
    fn pvc_read_write_once_pod_cannot_mix() {
        let errs = pvc_errors(pvc_spec(
            json!({"accessModes": ["ReadWriteOncePod", "ReadOnlyMany"]}),
        ));
        assert_reports(
            &errs,
            "spec.accessModes",
            "Forbidden: may not use ReadWriteOncePod with other access modes",
        );
    }

    #[test]
    fn read_write_once_pod_alone_is_valid() {
        assert_clean(
            &pv_errors(pv_spec(json!({"accessModes": ["ReadWriteOncePod"]}))),
            "pv",
        );
        assert_clean(
            &pvc_errors(pvc_spec(json!({"accessModes": ["ReadWriteOncePod"]}))),
            "pvc",
        );
    }
}

mod capacity {
    use super::*;

    const CPU_ONLY: &str = "Unsupported value: core.ResourceList{\"cpu\":resource.Quantity{i:resource.int64Amount{value:1, scale:0}, d:resource.infDecAmount{Dec:(*inf.Dec)(nil)}, s:\"1\", Format:\"DecimalSI\"}}: supported values: \"storage\"";

    /// A PV advertising only cpu would never satisfy any claim's storage request.
    #[test]
    fn cpu_only_capacity_is_not_supported() {
        let errs = pv_errors(pv_spec(json!({"capacity": {"cpu": "1"}})));
        assert_reports(&errs, "spec.capacity", CPU_ONLY);
    }

    /// Extra keys beside storage are refused too, and the dump lists every key sorted.
    #[test]
    fn storage_plus_other_key_is_not_supported() {
        let errs = pv_errors(pv_spec(
            json!({"capacity": {"storage": "1Gi", "cpu": "100m"}}),
        ));
        let want = "Unsupported value: core.ResourceList{\"cpu\":resource.Quantity{i:resource.int64Amount{value:100, scale:-3}, d:resource.infDecAmount{Dec:(*inf.Dec)(nil)}, s:\"100m\", Format:\"DecimalSI\"}, \"storage\":resource.Quantity{i:resource.int64Amount{value:1073741824, scale:0}, d:resource.infDecAmount{Dec:(*inf.Dec)(nil)}, s:\"1Gi\", Format:\"BinarySI\"}}: supported values: \"storage\"";
        assert_reports(&errs, "spec.capacity", want);
    }

    #[test]
    fn zero_storage_must_be_positive() {
        let errs = pv_errors(pv_spec(json!({"capacity": {"storage": "0"}})));
        assert_reports(
            &errs,
            "spec.capacity[storage]",
            &invalid("\"0\"", "must be greater than zero"),
        );
    }

    #[test]
    fn negative_storage_is_not_a_valid_quantity() {
        let errs = pv_errors(pv_spec(json!({"capacity": {"storage": "-1"}})));
        assert_reports(
            &errs,
            "spec.capacity[storage]",
            &invalid("-1", "must be a valid resource quantity"),
        );
        assert_reports(
            &errs,
            "spec.capacity[storage]",
            &invalid("\"-1\"", "must be greater than zero"),
        );
    }

    #[test]
    fn pvc_zero_storage_request_must_be_positive() {
        let errs = pvc_errors(pvc_spec(
            json!({"resources": {"requests": {"storage": "0"}}}),
        ));
        assert_reports(
            &errs,
            "spec.resources[storage]",
            &invalid("\"0\"", "must be greater than zero"),
        );
    }
}

mod enums {
    use super::*;

    #[test]
    fn pv_reclaim_policy_enum() {
        let errs = pv_errors(pv_spec(json!({"persistentVolumeReclaimPolicy": "Purge"})));
        assert_reports(
            &errs,
            "spec.persistentVolumeReclaimPolicy",
            "Unsupported value: \"Purge\": supported values: \"Delete\", \"Recycle\", \"Retain\"",
        );
    }

    /// Recycle would `rm -rf` the node's root filesystem.
    #[test]
    fn recycle_is_forbidden_for_root_host_path() {
        let errs = pv_errors(pv_spec(json!({"persistentVolumeReclaimPolicy": "Recycle",
            "hostPath": {"path": "/a/.."}})));
        assert_reports(
            &errs,
            "spec.persistentVolumeReclaimPolicy",
            "Forbidden: may not be 'recycle' for a hostPath mount of '/'",
        );
    }

    #[test]
    fn pv_volume_mode_enum() {
        let errs = pv_errors(pv_spec(json!({"volumeMode": "Raw"})));
        assert_reports(
            &errs,
            "spec.volumeMode",
            "Unsupported value: \"Raw\": supported values: \"Block\", \"Filesystem\"",
        );
    }

    #[test]
    fn pvc_volume_mode_enum() {
        let errs = pvc_errors(pvc_spec(json!({"volumeMode": "Raw"})));
        assert_reports(
            &errs,
            "spec.volumeMode",
            "Unsupported value: \"Raw\": supported values: \"Block\", \"Filesystem\"",
        );
    }

    #[test]
    fn pv_storage_class_name_format() {
        let errs = pv_errors(pv_spec(json!({"storageClassName": "Fast_SSD"})));
        assert_reports(
            &errs,
            "spec.storageClassName",
            &invalid("\"Fast_SSD\"", SUBDOMAIN_FMT),
        );
    }

    #[test]
    fn pvc_storage_class_name_format() {
        let errs = pvc_errors(pvc_spec(json!({"storageClassName": "Fast_SSD"})));
        assert_reports(
            &errs,
            "spec.storageClassName",
            &invalid("\"Fast_SSD\"", SUBDOMAIN_FMT),
        );
    }

    #[test]
    fn pv_volume_attributes_class_name_rules() {
        let errs = pv_errors(pv_spec(json!({"volumeAttributesClassName": ""})));
        assert_reports(
            &errs,
            "spec.volumeAttributesClassName",
            "Required value: an empty string is disallowed",
        );
        assert_reports(
            &errs,
            "spec.csi",
            "Required value: has to be specified when using volumeAttributesClassName",
        );
        let errs = pv_errors(pv_spec(json!({"volumeAttributesClassName": "Gold_1",
            "hostPath": null, "csi": {"driver": "d.example.com", "volumeHandle": "h"}})));
        assert_reports(
            &errs,
            "spec.volumeAttributesClassName",
            &invalid("\"Gold_1\"", SUBDOMAIN_FMT),
        );
    }

    #[test]
    fn pvc_volume_attributes_class_name_format() {
        let errs = pvc_errors(pvc_spec(json!({"volumeAttributesClassName": "Gold_1"})));
        assert_reports(
            &errs,
            "spec.volumeAttributesClassName",
            &invalid("\"Gold_1\"", SUBDOMAIN_FMT),
        );
    }
}

mod sources {
    use super::*;

    fn with_source(key: &str, source: Value) -> Vec<(String, String)> {
        let mut patch = json!({"hostPath": null});
        patch[key] = source;
        pv_errors(pv_spec(patch))
    }

    macro_rules! source_cases {
        ($($name:ident: $key:expr, $src:expr => $field:expr, $msg:expr;)*) => {
            $(
                #[test]
                fn $name() {
                    let errs = with_source($key, $src);
                    assert_reports(&errs, $field, &$msg);
                }
            )*
        };
    }

    source_cases! {
        host_path_requires_path: "hostPath", json!({}) => "spec.hostPath.path", "Required value".to_string();
        host_path_rejects_backsteps: "hostPath", json!({"path": "/a/../b"}) => "spec.hostPath.path", invalid("\"/a/../b\"", "must not contain '..'");
        host_path_type_enum: "hostPath", json!({"path": "/a", "type": "Dir"}) => "spec.hostPath.type",
            "Unsupported value: \"Dir\": supported values: \"\", \"BlockDevice\", \"CharDevice\", \"Directory\", \"DirectoryOrCreate\", \"File\", \"FileOrCreate\", \"Socket\"".to_string();
        gce_requires_pd_name_under_upstream_path: "gcePersistentDisk", json!({}) => "spec.persistentDisk.pdName", "Required value".to_string();
        gce_partition_range: "gcePersistentDisk", json!({"pdName": "d", "partition": 256}) => "spec.persistentDisk.partition", invalid("256", "must be between 1 and 255, inclusive");
        aws_requires_volume_id: "awsElasticBlockStore", json!({}) => "spec.awsElasticBlockStore.volumeID", "Required value".to_string();
        aws_partition_range: "awsElasticBlockStore", json!({"volumeID": "v", "partition": -1}) => "spec.awsElasticBlockStore.partition", invalid("-1", "must be between 1 and 255, inclusive");
        glusterfs_requires_endpoints: "glusterfs", json!({"path": "p"}) => "spec.glusterfs.endpoints", "Required value".to_string();
        glusterfs_endpoints_namespace_must_be_a_label: "glusterfs", json!({"endpoints": "e", "path": "p", "endpointsNamespace": "A.b"}) => "spec.glusterfs.endpointsNamespace", invalid("\"A.b\"", DNS_LABEL_FMT);
        glusterfs_empty_endpoints_namespace: "glusterfs", json!({"endpoints": "e", "path": "p", "endpointsNamespace": ""}) => "spec.glusterfs.endpointsNamespace", invalid("\"\"", "if the endpointnamespace is set, it must be a valid namespace name");
        flocker_requires_a_dataset: "flocker", json!({}) => "spec.flocker", "Required value: one of datasetName and datasetUUID is required".to_string();
        flocker_dataset_name_without_slash: "flocker", json!({"datasetName": "a/b"}) => "spec.flocker.datasetName", invalid("\"a/b\"", "must not contain '/'");
        nfs_requires_absolute_path: "nfs", json!({"server": "s", "path": "rel"}) => "spec.nfs.path", invalid("\"rel\"", "must be an absolute path");
        nfs_requires_server: "nfs", json!({"path": "/p"}) => "spec.nfs.server", "Required value".to_string();
        rbd_requires_monitors: "rbd", json!({"image": "i"}) => "spec.rbd.monitors", "Required value".to_string();
        quobyte_registry_host_port: "quobyte", json!({"registry": "nohost", "volume": "v"}) => "spec.quobyte.registry", invalid("\"nohost\"", "must be a host:port pair or multiple pairs separated by commas");
        cephfs_requires_monitors: "cephfs", json!({}) => "spec.cephfs.monitors", "Required value".to_string();
        iscsi_iqn_format: "iscsi", json!({"targetPortal": "p", "iqn": "bogus", "lun": 0}) => "spec.iscsi.iqn", invalid("\"bogus\"", "must be valid format");
        iscsi_lun_range: "iscsi", json!({"targetPortal": "p", "iqn": "iqn.2001-04.com.example:s", "lun": 256}) => "spec.iscsi.lun", invalid("256", "must be between 0 and 255, inclusive");
        iscsi_chap_requires_secret_ref: "iscsi", json!({"targetPortal": "p", "iqn": "iqn.2001-04.com.example:s", "chapAuthSession": true}) => "spec.iscsi.secretRef", "Required value".to_string();
        cinder_secret_ref_requires_namespace: "cinder", json!({"volumeID": "v", "secretRef": {"name": "n"}}) => "spec.cinder.secretRef.namespace", "Required value".to_string();
        fc_requires_wwns_or_wwids: "fc", json!({}) => "spec.fc.targetWWNs", "Required value: must specify either targetWWNs or wwids, but not both".to_string();
        fc_wwns_and_wwids_are_exclusive: "fc", json!({"targetWWNs": ["a"], "wwids": ["b"], "lun": 0}) => "spec.fc.targetWWNs", invalid("[]string{\"a\"}", "targetWWNs and wwids can not be specified simultaneously");
        fc_wwns_require_lun: "fc", json!({"targetWWNs": ["a"]}) => "spec.fc.lun", "Required value: lun is required if targetWWNs is specified".to_string();
        flex_volume_requires_driver: "flexVolume", json!({}) => "spec.flexVolume.driver", "Required value".to_string();
        flex_volume_reserves_kubernetes_option_namespaces: "flexVolume", json!({"driver": "d", "options": {"x.k8s.io/o": "v"}}) => "spec.flexVolume.options[x.k8s.io/o]", invalid("\"x.k8s.io/o\"", "kubernetes.io and k8s.io namespaces are reserved");
        azure_file_requires_share_name: "azureFile", json!({"secretName": "s"}) => "spec.azureFile.shareName", "Required value".to_string();
        vsphere_requires_volume_path: "vsphereVolume", json!({}) => "spec.vsphereVolume.volumePath", "Required value".to_string();
        photon_requires_pd_id: "photonPersistentDisk", json!({}) => "spec.photonPersistentDisk.pdID", "Required value".to_string();
        portworx_requires_volume_id: "portworxVolume", json!({}) => "spec.portworxVolume.volumeID", "Required value".to_string();
        azure_disk_caching_mode_enum: "azureDisk", json!({"diskName": "d", "diskURI": "https://x", "cachingMode": "Fast"}) => "spec.azureDisk.cachingMode", "Unsupported value: \"Fast\": supported values: \"None\", \"ReadOnly\", \"ReadWrite\"".to_string();
        azure_disk_managed_uri_prefix: "azureDisk", json!({"diskName": "d", "diskURI": "https://x", "kind": "Managed"}) => "spec.azureDisk.diskURI", "Unsupported value: \"https://x\": supported values: \"/subscriptions/{sub-id}/resourcegroups/{group-name}/providers/microsoft.compute/disks/{disk-id}\"".to_string();
        azure_disk_defaulted_kind_requires_https_uri: "azureDisk", json!({"diskName": "d", "diskURI": "/subscriptions/x"}) => "spec.azureDisk.diskURI", "Unsupported value: \"/subscriptions/x\": supported values: \"https://{account-name}.blob.core.windows.net/{container-name}/{disk-name}.vhd\"".to_string();
        scale_io_requires_gateway: "scaleIO", json!({"system": "s", "volumeName": "v"}) => "spec.scaleIO.gateway", "Required value".to_string();
        local_requires_path: "local", json!({}) => "spec.local.path", "Required value".to_string();
        storageos_volume_name_is_dns_label: "storageos", json!({"volumeName": "A_b"}) => "spec.storageos.volumeName", invalid("\"A_b\"", DNS_LABEL_FMT);
        storageos_secret_ref_requires_namespace: "storageos", json!({"volumeName": "v", "secretRef": {"name": "n"}}) => "spec.storageos.secretRef.namespace", "Required value".to_string();
        csi_requires_volume_handle: "csi", json!({"driver": "d.example.com"}) => "spec.csi.volumeHandle", "Required value".to_string();
        csi_driver_name_is_dns_subdomain: "csi", json!({"driver": "bad_driver", "volumeHandle": "h"}) => "spec.csi.driver", invalid("\"bad_driver\"", SUBDOMAIN_FMT);
        csi_secret_ref_name_is_dns_subdomain: "csi", json!({"driver": "d.example.com", "volumeHandle": "h", "nodePublishSecretRef": {"name": "Bad_Name", "namespace": "ns"}}) => "spec.csi.nodePublishSecretRef.name", invalid("\"Bad_Name\"", SUBDOMAIN_FMT);
    }

    #[test]
    fn quobyte_tenant_over_64_bytes() {
        let errs = with_source(
            "quobyte",
            json!({"registry": "h:1", "volume": "v", "tenant": "t".repeat(65)}),
        );
        assert_reports(
            &errs,
            "spec.quobyte.tenant",
            "Required value: must be a UUID and may not exceed a length of 64 characters",
        );
    }

    #[test]
    fn valid_sources_stay_accepted() {
        for (k, v) in [
            ("hostPath", json!({"path": "/tmp", "type": "Directory"})),
            ("nfs", json!({"server": "s", "path": "/p"})),
            ("quobyte", json!({"registry": "h:1,[::1]:2", "volume": "v"})),
            (
                "csi",
                json!({"driver": "Ex.example.com", "volumeHandle": "h"}),
            ),
            (
                "iscsi",
                json!({"targetPortal": "p", "iqn": "iqn.2001-04.com.example:s", "lun": 1}),
            ),
        ] {
            assert_clean(&with_source(k, v), k);
        }
    }
}

mod node_affinity {
    use super::*;

    fn terms(t: Value) -> Vec<(String, String)> {
        pv_errors(pv_spec(
            json!({"nodeAffinity": {"required": {"nodeSelectorTerms": t}}}),
        ))
    }

    const P: &str = "spec.nodeAffinity.required.nodeSelectorTerms";

    #[test]
    fn requires_at_least_one_term() {
        assert_reports(
            &terms(json!([])),
            P,
            "Required value: must have at least one node selector term",
        );
    }

    /// A requirement with an unknown operator can never match, hiding the PV from every node.
    #[test]
    fn operator_must_be_known() {
        let errs = terms(
            json!([{"matchExpressions": [{"key": "k", "operator": "Equals", "values": ["v"]}]}]),
        );
        assert_reports(
            &errs,
            &format!("{P}[0].matchExpressions[0].operator"),
            &invalid("\"Equals\"", "not a valid selector operator"),
        );
    }

    #[test]
    fn in_requires_values() {
        let errs = terms(json!([{"matchExpressions": [{"key": "k", "operator": "In"}]}]));
        assert_reports(
            &errs,
            &format!("{P}[0].matchExpressions[0].values"),
            "Required value: must be specified when `operator` is 'In' or 'NotIn'",
        );
    }

    #[test]
    fn exists_forbids_values() {
        let errs = terms(
            json!([{"matchExpressions": [{"key": "k", "operator": "Exists", "values": ["v"]}]}]),
        );
        assert_reports(
            &errs,
            &format!("{P}[0].matchExpressions[0].values"),
            "Forbidden: may not be specified when `operator` is 'Exists' or 'DoesNotExist'",
        );
    }

    #[test]
    fn gt_requires_single_value() {
        let errs = terms(
            json!([{"matchExpressions": [{"key": "k", "operator": "Gt", "values": ["1", "2"]}]}]),
        );
        assert_reports(
            &errs,
            &format!("{P}[0].matchExpressions[0].values"),
            "Required value: must be specified single value when `operator` is 'Lt' or 'Gt'",
        );
    }

    #[test]
    fn key_must_be_a_qualified_name() {
        let errs = terms(json!([{"matchExpressions": [{"key": "-bad", "operator": "Exists"}]}]));
        assert!(
            errs.iter()
                .any(|(f, _)| f == &format!("{P}[0].matchExpressions[0].key")),
            "{errs:#?}"
        );
    }

    #[test]
    fn values_must_be_label_values() {
        let errs = terms(
            json!([{"matchExpressions": [{"key": "k", "operator": "In", "values": ["bad value"]}]}]),
        );
        assert_reports(
            &errs,
            &format!("{P}[0].matchExpressions[0].values[0]"),
            &invalid("\"bad value\"", LABEL_VALUE_FMT),
        );
    }

    #[test]
    fn match_fields_key_must_be_metadata_name() {
        let errs = terms(
            json!([{"matchFields": [{"key": "metadata.uid", "operator": "In", "values": ["x"]}]}]),
        );
        assert_reports(
            &errs,
            &format!("{P}[0].matchFields[0].key"),
            &invalid("\"metadata.uid\"", "not a valid field selector key"),
        );
    }

    #[test]
    fn match_fields_in_requires_exactly_one_value() {
        let errs = terms(
            json!([{"matchFields": [{"key": "metadata.name", "operator": "In", "values": ["a", "b"]}]}]),
        );
        assert_reports(
            &errs,
            &format!("{P}[0].matchFields[0].values"),
            "Required value: must be only one value when `operator` is 'In' or 'NotIn' for node field selector",
        );
    }
}

mod claim {
    use super::*;

    #[test]
    fn data_source_requires_name_and_kind() {
        let errs = pvc_errors(pvc_spec(json!({"dataSource": {}})));
        assert_reports(&errs, "spec.dataSource.name", "Required value");
        assert_reports(&errs, "spec.dataSource.kind", "Required value");
    }

    /// Without an apiGroup only PersistentVolumeClaim (a clone) can be resolved.
    #[test]
    fn data_source_without_group_must_be_a_claim() {
        let errs = pvc_errors(pvc_spec(
            json!({"dataSource": {"name": "n", "kind": "VolumeSnapshot"}}),
        ));
        assert_reports(
            &errs,
            "spec.dataSource",
            &invalid(
                "\"VolumeSnapshot\"",
                "must be 'PersistentVolumeClaim' when referencing the default apiGroup",
            ),
        );
    }

    #[test]
    fn data_source_api_group_format() {
        let errs = pvc_errors(pvc_spec(
            json!({"dataSource": {"name": "n", "kind": "K", "apiGroup": "Bad_Group"}}),
        ));
        assert_reports(
            &errs,
            "spec.dataSource.apiGroup",
            &invalid("\"Bad_Group\"", SUBDOMAIN_FMT),
        );
    }

    #[test]
    fn data_source_ref_api_group_and_namespace_format() {
        let errs = pvc_errors(pvc_spec(json!({"dataSourceRef":
            {"name": "n", "kind": "K", "apiGroup": "Bad_Group", "namespace": "Bad.NS"}})));
        assert_reports(
            &errs,
            "spec.dataSourceRef.apiGroup",
            &invalid("\"Bad_Group\"", SUBDOMAIN_FMT),
        );
        assert_reports(
            &errs,
            "spec.dataSourceRef.namespace",
            &invalid("\"Bad.NS\"", DNS_LABEL_FMT),
        );
    }

    #[test]
    fn data_source_must_match_data_source_ref() {
        let errs = pvc_errors(pvc_spec(json!({
            "dataSource": {"name": "a", "kind": "PersistentVolumeClaim"},
            "dataSourceRef": {"name": "b", "kind": "PersistentVolumeClaim"}})));
        assert_reports(
            &errs,
            "spec",
            &invalid("spec.dataSource", "must match dataSourceRef"),
        );
    }

    #[test]
    fn data_source_conflicts_with_cross_namespace_ref() {
        let errs = pvc_errors(pvc_spec(json!({
            "dataSource": {"name": "a", "kind": "PersistentVolumeClaim"},
            "dataSourceRef": {"name": "a", "kind": "PersistentVolumeClaim", "namespace": "other"}})));
        assert_reports(
            &errs,
            "spec",
            &invalid(
                "spec.dataSource",
                "may not be specified when dataSourceRef.namespace is specified",
            ),
        );
    }

    #[test]
    fn selector_operator_and_values() {
        let errs = pvc_errors(pvc_spec(json!({"selector": {"matchExpressions": [
            {"key": "k", "operator": "Gt", "values": ["1"]},
            {"key": "k", "operator": "In"},
            {"key": "k", "operator": "Exists", "values": ["v"]}]}})));
        assert_reports(
            &errs,
            "spec.selector.matchExpressions[0].operator",
            &invalid("\"Gt\"", "not a valid selector operator"),
        );
        assert_reports(
            &errs,
            "spec.selector.matchExpressions[1].values",
            "Required value: must be specified when `operator` is 'In' or 'NotIn'",
        );
        assert_reports(
            &errs,
            "spec.selector.matchExpressions[2].values",
            "Forbidden: may not be specified when `operator` is 'Exists' or 'DoesNotExist'",
        );
    }

    #[test]
    fn selector_match_labels_values_are_label_values() {
        let errs = pvc_errors(pvc_spec(
            json!({"selector": {"matchLabels": {"k": "bad value"}}}),
        ));
        assert_reports(
            &errs,
            "spec.selector.matchLabels",
            &invalid("\"bad value\"", LABEL_VALUE_FMT),
        );
    }
}

mod volume_attachment {
    use super::*;

    #[test]
    fn attacher_required() {
        let errs = va_errors(va_spec(json!({"attacher": ""})), json!({}));
        assert_reports(&errs, "spec.attacher", "Required value");
    }

    #[test]
    fn attacher_over_63_bytes_is_too_long() {
        let errs = va_errors(
            va_spec(json!({"attacher": format!("{}.io", "a".repeat(62))})),
            json!({}),
        );
        assert_reports(
            &errs,
            "spec.attacher",
            "Too long: may not be more than 63 bytes",
        );
    }

    /// Driver names are compared case-insensitively, so upper case is fine but `_` is not.
    #[test]
    fn attacher_is_a_dns_subdomain_ignoring_case() {
        assert_clean(
            &va_errors(va_spec(json!({"attacher": "Ex.Example.COM"})), json!({})),
            "mixed case",
        );
        let errs = va_errors(va_spec(json!({"attacher": "bad_driver"})), json!({}));
        assert_reports(
            &errs,
            "spec.attacher",
            &invalid("\"bad_driver\"", SUBDOMAIN_FMT),
        );
    }

    #[test]
    fn node_name_must_be_dns_subdomain() {
        let errs = va_errors(va_spec(json!({"nodeName": "Node_1"})), json!({}));
        assert_reports(
            &errs,
            "spec.nodeName",
            &invalid("\"Node_1\"", SUBDOMAIN_FMT),
        );
    }

    #[test]
    fn persistent_volume_name_must_be_dns_subdomain() {
        let errs = va_errors(
            va_spec(json!({"source": {"persistentVolumeName": "PV_1"}})),
            json!({}),
        );
        assert_reports(
            &errs,
            "spec.source.persistentVolumeName",
            &invalid("\"PV_1\"", SUBDOMAIN_FMT),
        );
    }

    fn inline(spec: Value) -> Vec<(String, String)> {
        va_errors(
            va_spec(json!({"source": {"inlineVolumeSpec": spec}})),
            json!({}),
        )
    }

    const I: &str = "spec.source.inlineVolumeSpec";
    const CTX: &str = "in the context of inline volumes";

    fn inline_csi(patch: Value) -> Value {
        patched(
            json!({"accessModes": ["ReadWriteOnce"], "csi": {"driver": "d.example.com", "volumeHandle": "h"}}),
            patch,
        )
    }

    #[test]
    fn inline_spec_valid_csi_is_accepted() {
        assert_clean(&inline(inline_csi(json!({}))), "inline csi");
    }

    #[test]
    fn inline_spec_requires_csi() {
        let errs =
            inline(json!({"accessModes": ["ReadWriteOnce"], "nfs": {"server": "s", "path": "/p"}}));
        assert_reports(
            &errs,
            &format!("{I}.csi"),
            &format!("Required value: has to be specified {CTX}"),
        );
    }

    #[test]
    fn inline_spec_forbids_claim_ref_capacity_and_node_affinity() {
        let errs = inline(inline_csi(json!({"claimRef": {"name": "c"},
            "capacity": {"storage": "1Gi"},
            "nodeAffinity": {"required": {"nodeSelectorTerms": [{}]}},
            "storageClassName": "sc"})));
        for key in ["claimRef", "capacity", "nodeAffinity", "storageClassName"] {
            assert_reports(
                &errs,
                &format!("{I}.{key}"),
                &format!("Forbidden: may not be specified {CTX}"),
            );
        }
    }

    #[test]
    fn inline_spec_reclaim_policy_may_only_be_retain() {
        let errs = inline(inline_csi(
            json!({"persistentVolumeReclaimPolicy": "Delete"}),
        ));
        assert_reports(
            &errs,
            &format!("{I}.persistentVolumeReclaimPolicy"),
            &format!("Forbidden: may only be Retain {CTX}"),
        );
    }

    #[test]
    fn inline_spec_volume_mode_may_only_be_filesystem() {
        let errs = inline(inline_csi(json!({"volumeMode": "Block"})));
        assert_reports(
            &errs,
            &format!("{I}.volumeMode"),
            &format!("Forbidden: may not specify volumeMode other than Filesystem {CTX}"),
        );
    }

    #[test]
    fn inline_spec_runs_access_mode_rules() {
        let errs = inline(inline_csi(json!({"accessModes": ["Bogus"]})));
        assert_reports(
            &errs,
            &format!("{I}.accessModes"),
            &format!("Unsupported value: \"Bogus\": supported values: {ACCESS_MODES_MSG}"),
        );
    }

    #[test]
    fn attachment_metadata_is_capped() {
        let errs = va_errors(
            va_spec(json!({})),
            json!({"attachmentMetadata": {"k": "v".repeat(256 * 1024)}}),
        );
        assert_reports(
            &errs,
            "status.attachmentMetadata",
            "Too long: may not be more than 262144 bytes",
        );
    }

    #[test]
    fn volume_error_message_is_capped_and_code_non_negative() {
        let status = json!({
            "attachError": {"message": "m".repeat(1025), "errorCode": -1},
            "detachError": {"message": "ok"}});
        let errs = va_errors(va_spec(json!({})), status);
        assert_reports(
            &errs,
            "status.attachError.message",
            "Too long: may not be more than 1024 bytes",
        );
        assert_reports(
            &errs,
            "status.attachError.errorCode",
            &invalid("-1", "must be between 0 and 2147483647, inclusive"),
        );
        assert!(
            !errs
                .iter()
                .any(|(f, _)| f.starts_with("status.detachError")),
            "{errs:#?}"
        );
    }
}

/// Upstream grandfathers values a stored object already holds, so a label-only write (what
/// kubectl label, the binder and operators do) never starts failing on legacy data. Each
/// test stores the object directly (bypassing create validation, as an older release or a
/// relaxed rule would have) and then writes through the real router.
mod ratchet {
    use super::*;
    use crate::keys::{cluster_object_key, object_key};

    async fn store_raw(state: &crate::AppState, key: String, obj: &Value) {
        use u7s_store::Store as _;
        state
            .store
            .put(&key, bytes::Bytes::from(obj.to_string()), Some(0))
            .await
            .unwrap();
    }

    fn stored_pv(name: &str, spec: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "PersistentVolume",
            "metadata": {"name": name, "uid": format!("uid-{name}")}, "spec": spec})
    }

    fn stored_pvc(name: &str, spec: Value) -> Value {
        json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
            "metadata": {"name": name, "namespace": "ns", "uid": format!("uid-{name}")}, "spec": spec})
    }

    async fn relabel(router: &axum::Router, uri: &str) -> (StatusCode, Value) {
        call(
            router,
            "PATCH",
            uri,
            "application/merge-patch+json",
            &json!({"metadata": {"labels": {"touched": "yes"}}}),
        )
        .await
    }

    fn legacy_affinity(value: &str) -> Value {
        pv_spec(json!({"nodeAffinity": {"required": {"nodeSelectorTerms": [
            {"matchExpressions": [{"key": "k", "operator": "In", "values": [value]}]}]}}}))
    }

    /// Upstream sets AllowInvalidLabelValueInRequiredNodeAffinity from the stored PV.
    #[tokio::test]
    async fn pv_keeps_stored_invalid_node_affinity_label_value() {
        let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
        let state = make_state_with_store(store);
        store_raw(
            &state,
            cluster_object_key("persistentvolumes", "legacy"),
            &stored_pv("legacy", legacy_affinity("bad value")),
        )
        .await;
        store_raw(
            &state,
            cluster_object_key("persistentvolumes", "clean"),
            &stored_pv("clean", pv_spec(json!({}))),
        )
        .await;
        let router = crate::build_router(state);

        let (s, r) = relabel(&router, "/api/v1/persistentvolumes/legacy").await;
        assert_eq!(
            s,
            StatusCode::OK,
            "label-only patch on grandfathered PV: {r}"
        );

        let (s, r) = call(
            &router,
            "PATCH",
            "/api/v1/persistentvolumes/clean",
            "application/merge-patch+json",
            &json!({"spec": legacy_affinity("bad value")}),
        )
        .await;
        assert_causes(
            s,
            &r,
            &[(
                "spec.nodeAffinity.required.nodeSelectorTerms[0].matchExpressions[0].values[0]",
                "FieldValueInvalid",
                Box::leak(invalid("\"bad value\"", LABEL_VALUE_FMT).into_boxed_str()),
            )],
            "introducing an invalid label value into a clean PV",
        );

        let (s, r) = call(
            &router,
            "POST",
            "/api/v1/persistentvolumes",
            "application/json",
            &named(
                &case(Kind::Pv),
                "new",
                Some(&json!({"spec": legacy_affinity("bad value")})),
            ),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "create stays strict: {r}"
        );
    }

    #[tokio::test]
    async fn pvc_keeps_stored_invalid_selector_value_and_api_group() {
        let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
        let state = make_state_with_store(store);
        seed_namespace(&state, "ns").await;
        let bad_selector =
            json!({"matchExpressions": [{"key": "k", "operator": "In", "values": ["bad value"]}]});
        let bad_group = json!({"name": "n", "kind": "K", "apiGroup": "Bad_Group"});
        store_raw(
            &state,
            object_key("persistentvolumeclaims", "ns", "sel"),
            &stored_pvc("sel", pvc_spec(json!({"selector": bad_selector}))),
        )
        .await;
        store_raw(
            &state,
            object_key("persistentvolumeclaims", "ns", "grp"),
            &stored_pvc(
                "grp",
                pvc_spec(json!({"dataSource": bad_group, "dataSourceRef": bad_group})),
            ),
        )
        .await;
        store_raw(
            &state,
            object_key("persistentvolumeclaims", "ns", "clean"),
            &stored_pvc("clean", pvc_spec(json!({}))),
        )
        .await;
        let router = crate::build_router(state);
        let base = "/api/v1/namespaces/ns/persistentvolumeclaims";

        for name in ["sel", "grp"] {
            let (s, r) = relabel(&router, &format!("{base}/{name}")).await;
            assert_eq!(
                s,
                StatusCode::OK,
                "label-only patch on grandfathered PVC {name}: {r}"
            );
        }

        let (s, r) = call(
            &router,
            "PATCH",
            &format!("{base}/clean"),
            "application/merge-patch+json",
            &json!({"spec": {"selector": bad_selector}}),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "clean PVC gaining a bad selector: {r}"
        );

        let (s, r) = call(
            &router,
            "POST",
            base,
            "application/json",
            &json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim",
                "metadata": {"name": "new"}, "spec": pvc_spec(json!({"selector": bad_selector}))}),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::UNPROCESSABLE_ENTITY,
            "create stays strict: {r}"
        );
    }

    /// The ratchet is per stored value: an old legacy apiGroup does not excuse a spec that
    /// the stored object never held the selector for.
    #[test]
    fn ratchet_inputs_are_taken_from_the_stored_object() {
        let bad = json!({"metadata": {"name": "p"}, "spec": pvc_spec(json!({"selector":
            {"matchExpressions": [{"key": "k", "operator": "In", "values": ["bad value"]}]}}))});
        let clean = json!({"metadata": {"name": "p"}, "spec": pvc_spec(json!({}))});
        let run = |old: &Value| {
            super::super::storage_validation::validate(
                "",
                "persistentvolumeclaims",
                Some(old),
                &bad,
            )
            .unwrap()
            .1
        };
        assert!(run(&bad).is_empty(), "stored bad selector is grandfathered");
        assert!(
            !run(&clean).is_empty(),
            "clean stored object grandfathers nothing"
        );
    }
}
