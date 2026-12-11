//! A Service, Ingress, IngressClass or IPAddress missing required spec fields must be refused
//! with upstream's 422 field errors on every write path. One test per kind x verb, so a verb that
//! stores the object unvalidated (a Service with no ports, an Ingress that routes nowhere, an
//! IPAddress with no owner) fails by name.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower_service::Service as _;

use super::test_support::{make_state_with_store, seed_namespace};

#[derive(Clone, Copy)]
enum Kind {
    Service,
    Ingress,
    IngressClass,
    IpAddress,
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
    valid_name: &'static str,
    bare_name: &'static str,
    valid: Value,
    /// Path whose removal from a stored valid object leaves the errors in `removed`.
    removal: &'static [&'static str],
    removed: &'static [Expected],
    /// Errors reported for a create with no spec at all.
    spec_less: &'static [Expected],
}

/// `(field, reason, message)` exactly as upstream's `field.Error` renders them.
type Expected = (&'static str, &'static str, &'static str);

const INGRESS_EMPTY: Expected = (
    "spec",
    "FieldValueInvalid",
    "Invalid value: []networking.IngressRule(nil): either `defaultBackend` or `rules` must be specified",
);

fn case(kind: Kind) -> Case {
    match kind {
        Kind::Service => Case {
            base: "/api/v1/namespaces/ns/services",
            api_version: "v1",
            kind: "Service",
            valid_name: "ok",
            bare_name: "bare",
            valid: json!({"spec": {"ports": [{"port": 80}]}}),
            removal: &["spec", "ports"],
            removed: &[("spec.ports", "FieldValueRequired", "Required value")],
            spec_less: &[("spec.ports", "FieldValueRequired", "Required value")],
        },
        Kind::Ingress => Case {
            base: "/apis/networking.k8s.io/v1/namespaces/ns/ingresses",
            api_version: "networking.k8s.io/v1",
            kind: "Ingress",
            valid_name: "ok",
            bare_name: "bare",
            valid: json!({"spec": {"defaultBackend":
                {"service": {"name": "s", "port": {"number": 80}}}}}),
            removal: &["spec", "defaultBackend"],
            removed: &[INGRESS_EMPTY],
            spec_less: &[INGRESS_EMPTY],
        },
        Kind::IngressClass => Case {
            base: "/apis/networking.k8s.io/v1/ingressclasses",
            api_version: "networking.k8s.io/v1",
            kind: "IngressClass",
            valid_name: "ok",
            bare_name: "bare",
            valid: json!({"spec": {"controller": "example.com/c"}}),
            removal: &["spec", "controller"],
            removed: &[("spec.controller", "FieldValueRequired", "Required value")],
            spec_less: &[("spec.controller", "FieldValueRequired", "Required value")],
        },
        Kind::IpAddress => Case {
            base: "/apis/networking.k8s.io/v1/ipaddresses",
            api_version: "networking.k8s.io/v1",
            kind: "IPAddress",
            valid_name: "10.0.0.5",
            bare_name: "10.0.0.6",
            valid: json!({"spec": {"parentRef":
                {"resource": "services", "name": "s", "namespace": "ns"}}}),
            removal: &["spec", "parentRef"],
            removed: &[("spec.parentRef", "FieldValueRequired", "Required value")],
            spec_less: &[("spec.parentRef", "FieldValueRequired", "Required value")],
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
    let spec_less = json!({"apiVersion": c.api_version, "kind": c.kind,
        "metadata": {"name": c.bare_name}});

    match verb {
        Verb::Post => {
            let (s, r) = call(&router, "POST", c.base, "application/json", &spec_less).await;
            assert_causes(s, &r, c.spec_less, &what);
        }
        Verb::Apply => {
            let uri = format!("{}/{}?fieldManager=t", c.base, c.bare_name);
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
            let mut valid = c.valid.clone();
            valid["apiVersion"] = json!(c.api_version);
            valid["kind"] = json!(c.kind);
            valid["metadata"] = json!({"name": c.valid_name});
            let (s, created) = call(&router, "POST", c.base, "application/json", &valid).await;
            assert_eq!(
                s,
                StatusCode::CREATED,
                "{what}: valid object must be accepted: {created}"
            );
            let uri = format!("{}/{}", c.base, c.valid_name);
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
    service_post_without_spec_is_422: Kind::Service, Verb::Post;
    service_put_dropping_ports_is_422: Kind::Service, Verb::Put;
    service_merge_patch_dropping_ports_is_422: Kind::Service, Verb::Merge;
    service_strategic_patch_dropping_ports_is_422: Kind::Service, Verb::Strategic;
    service_json_patch_dropping_ports_is_422: Kind::Service, Verb::Json;
    service_apply_create_without_spec_is_422: Kind::Service, Verb::Apply;
    ingress_post_without_spec_is_422: Kind::Ingress, Verb::Post;
    ingress_put_dropping_backend_is_422: Kind::Ingress, Verb::Put;
    ingress_merge_patch_dropping_backend_is_422: Kind::Ingress, Verb::Merge;
    ingress_strategic_patch_dropping_backend_is_422: Kind::Ingress, Verb::Strategic;
    ingress_json_patch_dropping_backend_is_422: Kind::Ingress, Verb::Json;
    ingress_apply_create_without_spec_is_422: Kind::Ingress, Verb::Apply;
    ingressclass_post_without_spec_is_422: Kind::IngressClass, Verb::Post;
    ingressclass_put_dropping_controller_is_422: Kind::IngressClass, Verb::Put;
    ingressclass_merge_patch_dropping_controller_is_422: Kind::IngressClass, Verb::Merge;
    ingressclass_strategic_patch_dropping_controller_is_422: Kind::IngressClass, Verb::Strategic;
    ingressclass_json_patch_dropping_controller_is_422: Kind::IngressClass, Verb::Json;
    ingressclass_apply_create_without_spec_is_422: Kind::IngressClass, Verb::Apply;
    ipaddress_post_without_spec_is_422: Kind::IpAddress, Verb::Post;
    ipaddress_put_dropping_parentref_is_422: Kind::IpAddress, Verb::Put;
    ipaddress_merge_patch_dropping_parentref_is_422: Kind::IpAddress, Verb::Merge;
    ipaddress_strategic_patch_dropping_parentref_is_422: Kind::IpAddress, Verb::Strategic;
    ipaddress_json_patch_dropping_parentref_is_422: Kind::IpAddress, Verb::Json;
    ipaddress_apply_create_without_spec_is_422: Kind::IpAddress, Verb::Apply;
}

/// A rejected Service must be refused before an address is taken: the sentinel is written the
/// moment an IP is picked, and only a best-effort background rollback would remove it.
#[tokio::test]
async fn rejected_service_never_takes_a_cluster_ip() {
    use u7s_store::Store as _;
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let mut state = make_state_with_store(store);
    state.service_ip_allocator = Some(std::sync::Arc::new(
        crate::state::ServiceIpAllocator::from_cidr("10.0.0.0/29").unwrap(),
    ));
    let mut spec_less = json!({"metadata": {"name": "bare"}});
    let res = super::resource::maybe_allocate_cluster_ip(
        &state,
        "ns",
        "bare",
        None,
        &mut spec_less,
        false,
    )
    .await;
    assert_eq!(
        res.err().map(|e| e.0),
        Some(StatusCode::UNPROCESSABLE_ENTITY),
        "a spec-less Service must be rejected, not allocated"
    );
    for host in 2..=6 {
        let key = format!("{}10.0.0.{host}", crate::state::SERVICE_IP_PREFIX);
        assert!(
            state.store.get(&key).await.unwrap().is_none(),
            "10.0.0.{host} was reserved for a Service that was then rejected"
        );
    }
}

#[test]
fn headless_and_external_name_services_need_no_ports() {
    let ok = |spec: Value| {
        super::networking_validation::validate("", "services", &json!({"spec": spec}))
            .unwrap()
            .1
            .is_empty()
    };
    assert!(ok(json!({"clusterIP": "None"})), "headless needs no ports");
    assert!(ok(json!({"clusterIPs": ["None"]})));
    assert!(ok(
        json!({"type": "ExternalName", "externalName": "a.example.com."})
    ));
    assert!(
        !ok(json!({"type": "ExternalName"})),
        "externalName required"
    );
}
