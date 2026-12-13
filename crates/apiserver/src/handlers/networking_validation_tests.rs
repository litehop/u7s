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
        super::networking_validation::validate("", "services", None, &json!({"spec": spec}))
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

fn field_errors(group: &str, plural: &str, obj: Value) -> Vec<(String, &'static str, String)> {
    super::networking_validation::validate(group, plural, None, &obj)
        .unwrap()
        .1
        .into_iter()
        .map(|e| (e.field, e.reason, e.message))
        .collect()
}

fn assert_reports(errs: &[(String, &'static str, String)], want: (&str, &str, &str), why: &str) {
    assert!(
        errs.iter()
            .any(|(f, r, m)| (f.as_str(), *r, m.as_str()) == want),
        "{why}: expected {want:?} among {errs:#?}"
    );
}

fn svc(spec: Value) -> Vec<(String, &'static str, String)> {
    field_errors("", "services", json!({"spec": spec}))
}

fn ing(spec: Value) -> Vec<(String, &'static str, String)> {
    field_errors("networking.k8s.io", "ingresses", json!({"spec": spec}))
}

fn ing_path(path: Value) -> Vec<(String, &'static str, String)> {
    let mut entry = json!({"backend": {"service": {"name": "s", "port": {"number": 80}}}});
    entry
        .as_object_mut()
        .unwrap()
        .extend(path.as_object().unwrap().clone());
    ing(json!({"rules": [{"http": {"paths": [entry]}}]}))
}

const REQUIRED: &str = "FieldValueRequired";
const INVALID: &str = "FieldValueInvalid";

#[test]
fn service_with_several_ports_must_name_each_of_them() {
    let errs = svc(json!({"ports": [{"port": 80, "name": "a"}, {"port": 81}]}));
    assert_reports(
        &errs,
        ("spec.ports[1].name", REQUIRED, "Required value"),
        "an unnamed port among several cannot be addressed by Endpoints/EndpointSlice port names",
    );
    assert!(
        !errs.iter().any(|e| e.0 == "spec.ports[0].name"),
        "the named port must pass"
    );
    assert!(
        svc(json!({"ports": [{"port": 80}]})).is_empty(),
        "a single port needs no name"
    );
}

#[test]
fn service_port_number_must_be_in_range_and_missing_counts_as_zero() {
    let msg = "Invalid value: 0: must be between 1 and 65535, inclusive";
    assert_reports(
        &svc(json!({"ports": [{"name": "a"}]})),
        ("spec.ports[0].port", INVALID, msg),
        "a port-less entry would otherwise be stored and break kube-proxy",
    );
    assert_reports(
        &svc(json!({"ports": [{"port": 65536}]})),
        (
            "spec.ports[0].port",
            INVALID,
            "Invalid value: 65536: must be between 1 and 65535, inclusive",
        ),
        "upper bound",
    );
}

#[test]
fn external_name_service_may_not_carry_cluster_ip_fields() {
    let forbidden = |f: &'static str| -> Expected {
        (
            f,
            "FieldValueForbidden",
            "Forbidden: may not be set for ExternalName services",
        )
    };
    let base = |extra: Value| {
        let mut s = json!({"type": "ExternalName", "externalName": "a.example.com"});
        s.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        svc(s)
    };
    assert_reports(
        &base(json!({"clusterIPs": ["10.0.0.1"]})),
        forbidden("spec.clusterIPs"),
        "clusterIPs",
    );
    assert_reports(
        &base(json!({"clusterIP": "10.0.0.1"})),
        forbidden("spec.clusterIPs"),
        "clusterIP is normalized into clusterIPs upstream",
    );
    assert_reports(
        &base(json!({"ipFamilies": ["IPv4"]})),
        forbidden("spec.ipFamilies"),
        "ipFamilies",
    );
    assert_reports(
        &base(json!({"ipFamilyPolicy": "SingleStack"})),
        forbidden("spec.ipFamilyPolicy"),
        "ipFamilyPolicy",
    );
    assert!(base(json!({})).is_empty(), "plain ExternalName is valid");
}

#[test]
fn node_port_and_load_balancer_services_cannot_be_headless() {
    for ty in ["NodePort", "LoadBalancer"] {
        for headless in [
            json!({"clusterIP": "None"}),
            json!({"clusterIPs": ["None"]}),
        ] {
            let mut spec = json!({"type": ty, "ports": [{"port": 80}]});
            spec.as_object_mut()
                .unwrap()
                .extend(headless.as_object().unwrap().clone());
            assert_reports(
                &svc(spec),
                (
                    "spec.clusterIPs[0]",
                    INVALID,
                    &format!("Invalid value: \"None\": may not be set to 'None' for {ty} services"),
                ),
                "a headless NodePort/LoadBalancer has no VIP to expose",
            );
        }
    }
}

#[test]
fn ingress_exact_and_prefix_paths_must_be_absolute() {
    for ty in ["Exact", "Prefix"] {
        for (path, shown) in [
            (json!({"pathType": ty}), "\"\""),
            (json!({"pathType": ty, "path": "foo"}), "\"foo\""),
        ] {
            assert_reports(
                &ing_path(path),
                (
                    "spec.rules[0].http.paths[0].path",
                    INVALID,
                    &format!("Invalid value: {shown}: must be an absolute path"),
                ),
                "controllers match these types on the leading '/'",
            );
        }
    }
    assert!(
        !ing_path(json!({"pathType": "ImplementationSpecific"}))
            .iter()
            .any(|e| e.0.ends_with(".path")),
        "ImplementationSpecific may omit the path"
    );
    assert_reports(
        &ing_path(json!({"pathType": "ImplementationSpecific", "path": "x"})),
        (
            "spec.rules[0].http.paths[0].path",
            INVALID,
            "Invalid value: \"x\": must be an absolute path",
        ),
        "a given ImplementationSpecific path is still absolute",
    );
}

#[test]
fn empty_string_path_type_is_unsupported_not_required() {
    assert_reports(
        &ing_path(json!({"pathType": ""})),
        (
            "spec.rules[0].http.paths[0].pathType",
            "FieldValueNotSupported",
            "Unsupported value: \"\": supported values: \"Exact\", \"ImplementationSpecific\", \"Prefix\"",
        ),
        "only a nil pathType is Required upstream; \"\" is a non-nil unknown value",
    );
    assert!(
        !ing_path(json!({"pathType": ""}))
            .iter()
            .any(|e| e.1 == REQUIRED),
        "no Required cause for an empty pathType"
    );
}

#[test]
fn ingress_with_empty_rules_list_reports_a_non_nil_slice() {
    assert_reports(
        &ing(json!({"rules": []})),
        (
            "spec",
            INVALID,
            "Invalid value: []networking.IngressRule{}: either `defaultBackend` or `rules` must be specified",
        ),
        "Go renders an empty non-nil slice as {} and a nil one as (nil)",
    );
}

#[test]
fn ingress_class_parameters_namespace_must_agree_with_scope() {
    let class = |params: Value| {
        field_errors(
            "networking.k8s.io",
            "ingressclasses",
            json!({"spec": {"controller": "example.com/c", "parameters": params}}),
        )
    };
    let base = json!({"kind": "K", "name": "n"});
    let with = |extra: Value| {
        let mut p = base.clone();
        p.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        p
    };
    assert_reports(
        &class(with(json!({"scope": "Namespace"}))),
        (
            "spec.parameters.namespace",
            REQUIRED,
            "Required value: `parameters.scope` is set to 'Namespace'",
        ),
        "a namespaced reference without a namespace cannot be resolved",
    );
    let forbidden: Expected = (
        "spec.parameters.namespace",
        "FieldValueForbidden",
        "Forbidden: `parameters.scope` is set to 'Cluster'",
    );
    assert_reports(
        &class(with(json!({"scope": "Cluster", "namespace": "ns"}))),
        forbidden,
        "cluster scope",
    );
    assert_reports(
        &class(with(json!({"namespace": "ns"}))),
        forbidden,
        "v1 defaulting makes an absent scope Cluster",
    );
    assert!(class(with(json!({"scope": "Namespace", "namespace": "ns"}))).is_empty());
    assert_reports(
        &class(with(json!({"scope": "Galaxy"}))),
        (
            "spec.parameters.scope",
            "FieldValueNotSupported",
            "Unsupported value: \"Galaxy\": supported values: \"Cluster\", \"Namespace\"",
        ),
        "unknown scope",
    );
}

#[tokio::test]
async fn service_moved_to_external_name_keeps_its_allocated_ip_fields_out_of_validation() {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let mut state = make_state_with_store(store);
    state.service_ip_allocator = Some(std::sync::Arc::new(
        crate::state::ServiceIpAllocator::from_cidr("10.0.0.0/24").unwrap(),
    ));
    seed_namespace(&state, "ns").await;
    let router = crate::build_router(state);
    let base = "/api/v1/namespaces/ns/services";
    let body = json!({"apiVersion": "v1", "kind": "Service", "metadata": {"name": "s"},
        "spec": {"ports": [{"port": 80}]}});
    let (s, created) = call(&router, "POST", base, "application/json", &body).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    assert!(
        created["spec"]["clusterIPs"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "setup: the Service must hold an allocated clusterIPs"
    );
    let patch = json!({"spec": {"type": "ExternalName", "externalName": "a.example.com"}});
    let (s, r) = call(
        &router,
        "PATCH",
        &format!("{base}/s"),
        "application/merge-patch+json",
        &patch,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "ClusterIP -> ExternalName is a supported conversion; the old IP fields are dropped, not rejected: {r}"
    );
}

// Upstream RegexError emits "', "' then " or ", so two spaces precede "or".
const LABEL_MSG: &str = "a lowercase RFC 1123 label must consist of lower case alphanumeric characters or '-', and must start and end with an alphanumeric character (e.g. 'my-name',  or '123-abc', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?')";
const SUBDOMAIN_MSG: &str = "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character (e.g. 'example.com', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*')";
const WILDCARD_MSG: &str = "a wildcard DNS-1123 subdomain must start with '*.', followed by a valid DNS subdomain, which must consist of lower case alphanumeric characters, '-' or '.' and end with an alphanumeric character (e.g. '*.example.com', regex used for validation is '\\*\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*')";

fn inv(value: &str, msg: &str) -> String {
    format!("Invalid value: \"{value}\": {msg}")
}

fn assert_clean(errs: &[(String, &'static str, String)], why: &str) {
    assert!(errs.is_empty(), "{why}: unexpected errors {errs:#?}");
}

#[test]
fn service_port_names_must_be_dns_labels_and_unique() {
    let errs = svc(
        json!({"ports": [{"port": 80, "name": "Bad_Name"}, {"port": 81, "name": "ok"}, {"port": 82, "name": "ok"}]}),
    );
    assert_reports(
        &errs,
        ("spec.ports[0].name", INVALID, &inv("Bad_Name", LABEL_MSG)),
        "an invalid port name cannot be used as a DNS SRV label",
    );
    assert_reports(
        &errs,
        (
            "spec.ports[2].name",
            "FieldValueDuplicate",
            "Duplicate value: \"ok\"",
        ),
        "duplicate names make named targetPort lookups ambiguous",
    );
    assert_reports(
        &svc(json!({"ports": [{"port": 80, "name": "a.b"}, {"port": 81, "name": "c"}]})),
        (
            "spec.ports[0].name",
            INVALID,
            &inv("a.b", "must not contain dots"),
        ),
        "a dotted name is a subdomain, not a label",
    );
}

#[test]
fn external_name_must_be_a_dns_subdomain_with_at_most_one_trailing_dot() {
    let name = |n: &str| svc(json!({"type": "ExternalName", "externalName": n}));
    assert_reports(
        &name("Not_Valid"),
        (
            "spec.externalName",
            INVALID,
            &inv("Not_Valid", SUBDOMAIN_MSG),
        ),
        "a CNAME target must be resolvable DNS",
    );
    assert_clean(
        &name("a.example.com."),
        "one trailing dot marks a fully qualified name",
    );
    assert_reports(
        &name("a.example.com.."),
        (
            "spec.externalName",
            INVALID,
            &inv("a.example.com.", SUBDOMAIN_MSG),
        ),
        "only one trailing dot is stripped",
    );
}

#[test]
fn service_port_protocol_and_target_port_follow_upstream_formats() {
    let port = |p: Value| svc(json!({"ports": [p]}));
    assert_reports(
        &port(json!({"port": 80, "protocol": "ICMP"})),
        (
            "spec.ports[0].protocol",
            "FieldValueNotSupported",
            "Unsupported value: \"ICMP\": supported values: \"SCTP\", \"TCP\", \"UDP\"",
        ),
        "only TCP, UDP and SCTP are routable",
    );
    assert_clean(
        &port(json!({"port": 80, "protocol": ""})),
        "empty protocol defaults to TCP",
    );
    assert_reports(
        &port(json!({"port": 80, "targetPort": 70000})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            "Invalid value: 70000: must be between 1 and 65535, inclusive",
        ),
        "numeric targetPort range",
    );
    assert_reports(
        &port(json!({"port": 80, "targetPort": "Web_Port"})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            &inv(
                "Web_Port",
                "must contain only alpha-numeric characters (a-z, 0-9), and hyphens (-)",
            ),
        ),
        "named targetPort must be an IANA service name",
    );
    assert_reports(
        &port(json!({"port": 80, "targetPort": "a--b-"})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            &inv("a--b-", "must not contain consecutive hyphens"),
        ),
        "consecutive hyphens",
    );
    assert_reports(
        &port(json!({"port": 80, "targetPort": "a--b-"})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            &inv("a--b-", "must not begin or end with a hyphen"),
        ),
        "trailing hyphen",
    );
    assert_reports(
        &port(json!({"port": 80, "targetPort": "1234"})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            &inv("1234", "must contain at least one letter (a-z)"),
        ),
        "all-digit name",
    );
    assert_reports(
        &port(json!({"port": 80, "targetPort": "abcdefghijklmnop"})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            &inv("abcdefghijklmnop", "must be no more than 15 characters"),
        ),
        "length",
    );
    assert_clean(
        &port(json!({"port": 80, "targetPort": "http-alt"})),
        "valid named targetPort",
    );
    assert_reports(
        &port(json!({})),
        (
            "spec.ports[0].targetPort",
            INVALID,
            "Invalid value: 0: must be between 1 and 65535, inclusive",
        ),
        "an absent targetPort defaults to the (invalid) port",
    );
}

#[test]
fn service_session_affinity_must_be_a_known_value() {
    assert_reports(
        &svc(json!({"ports": [{"port": 80}], "sessionAffinity": "Sticky"})),
        (
            "spec.sessionAffinity",
            "FieldValueNotSupported",
            "Unsupported value: \"Sticky\": supported values: \"ClientIP\", \"None\"",
        ),
        "kube-proxy only implements ClientIP and None",
    );
    assert_clean(
        &svc(json!({"ports": [{"port": 80}], "sessionAffinity": "ClientIP"})),
        "ClientIP",
    );
}

#[test]
fn service_external_ips_reject_malformed_and_special_addresses() {
    let ip = |v: &str| svc(json!({"ports": [{"port": 80}], "externalIPs": [v]}));
    let at = "spec.externalIPs[0]";
    let cases: [(&str, &str); 8] = [
        (
            "999.1.1.1",
            "must be a valid IP address, (e.g. 10.9.8.7 or 2001:db8::ffff)",
        ),
        ("010.0.0.1", "must not have leading 0s"),
        ("::ffff:1.2.3.4", "must not be an IPv4-mapped IPv6 address"),
        ("0.0.0.0", "may not be unspecified (0.0.0.0)"),
        (
            "127.0.0.1",
            "may not be in the loopback range (127.0.0.0/8, ::1/128)",
        ),
        (
            "::1",
            "may not be in the loopback range (127.0.0.0/8, ::1/128)",
        ),
        (
            "169.254.1.1",
            "may not be in the link-local range (169.254.0.0/16, fe80::/10)",
        ),
        (
            "224.0.0.5",
            "may not be in the link-local multicast range (224.0.0.0/24, ff02::/10)",
        ),
    ];
    for (value, msg) in cases {
        assert_reports(
            &ip(value),
            (at, INVALID, &inv(value, msg)),
            "an external IP that cannot be routed to a node must be refused",
        );
    }
    assert_clean(&ip("1.2.3.4"), "public IPv4");
    assert_clean(&ip("2001:db8::1"), "public IPv6");
}

#[test]
fn service_load_balancer_source_ranges_must_be_canonical_cidrs_on_load_balancers() {
    let ranges = |ty: &str, r: Value| {
        svc(json!({"type": ty, "ports": [{"port": 80}], "loadBalancerSourceRanges": r}))
    };
    let at = "spec.LoadBalancerSourceRanges[0]";
    let cases: [(&str, &str); 4] = [
        (
            "foo",
            "must be a valid CIDR value, (e.g. 10.9.8.0/24 or 2001:db8::/64)",
        ),
        (
            "10.0.0.1/24",
            "must not have bits set beyond the prefix length",
        ),
        (
            "10.0.0.0/08",
            "must not have leading 0s in IP or prefix length",
        ),
        (
            "::ffff:10.0.0.0/104",
            "must not have an IPv4-mapped IPv6 address",
        ),
    ];
    for (value, msg) in cases {
        assert_reports(
            &ranges("LoadBalancer", json!([value])),
            (at, INVALID, &inv(value, msg)),
            "an ambiguous source range would silently widen or drop the allow-list",
        );
    }
    assert_clean(
        &ranges("LoadBalancer", json!([" 10.0.0.0/24 ", "2001:db8::/64"])),
        "padded and v6 CIDRs",
    );
    assert_reports(
        &ranges("NodePort", json!(["10.0.0.0/24"])),
        (
            "spec.LoadBalancerSourceRanges",
            "FieldValueForbidden",
            "Forbidden: may only be used when `type` is 'LoadBalancer'",
        ),
        "source ranges only apply to LoadBalancer",
    );
    let annotated = field_errors(
        "",
        "services",
        json!({"metadata": {"annotations": {"service.beta.kubernetes.io/load-balancer-source-ranges": "10.0.0.0/24, bad"}},
               "spec": {"type": "LoadBalancer", "ports": [{"port": 80}]}}),
    );
    assert_reports(
        &annotated,
        (
            "metadata.annotations[service.beta.kubernetes.io/load-balancer-source-ranges]",
            INVALID,
            &inv(
                "bad",
                "must be a valid CIDR value, (e.g. 10.9.8.0/24 or 2001:db8::/64)",
            ),
        ),
        "the legacy annotation carries the same list",
    );
}

#[test]
fn ingress_hosts_must_be_dns_names_not_ips() {
    let host = |h: &str| ing(json!({"rules": [{"host": h}]}));
    let at = "spec.rules[0].host";
    assert_reports(
        &host("10.0.0.1"),
        (
            at,
            INVALID,
            &inv("10.0.0.1", "must be a DNS name, not an IP address"),
        ),
        "routing is by Host header, an IP never matches",
    );
    assert_reports(
        &host("Bad_Host"),
        (at, INVALID, &inv("Bad_Host", SUBDOMAIN_MSG)),
        "subdomain",
    );
    assert_reports(
        &host("*foo.com"),
        (at, INVALID, &inv("*foo.com", WILDCARD_MSG)),
        "wildcard",
    );
    assert_clean(&host("*.example.com"), "a leading wildcard label is valid");
    assert_clean(&host("example.com"), "plain host");
}

#[test]
fn ingress_tls_hosts_secret_and_class_name_are_validated() {
    let errs = ing(json!({
        "defaultBackend": {"service": {"name": "s", "port": {"number": 80}}},
        "ingressClassName": "Bad_Class",
        "tls": [{"hosts": ["Bad_Host", "*foo.com", "*.ok.com"], "secretName": "Bad_Secret"}],
    }));
    assert_reports(
        &errs,
        (
            "spec.tls[0].hosts[0]",
            INVALID,
            &inv("Bad_Host", SUBDOMAIN_MSG),
        ),
        "tls host",
    );
    assert_reports(
        &errs,
        (
            "spec.tls[0].hosts[1]",
            INVALID,
            &inv("*foo.com", WILDCARD_MSG),
        ),
        "tls wildcard",
    );
    assert!(
        !errs.iter().any(|e| e.0 == "spec.tls[0].hosts[2]"),
        "valid wildcard passes"
    );
    assert_reports(
        &errs,
        (
            "spec.tls[0].secretName",
            INVALID,
            &inv("Bad_Secret", SUBDOMAIN_MSG),
        ),
        "secret",
    );
    assert_reports(
        &errs,
        (
            "spec.ingressClassName",
            INVALID,
            &inv("Bad_Class", SUBDOMAIN_MSG),
        ),
        "class name",
    );
}

#[test]
fn ingress_path_must_not_contain_traversal_sequences_or_end_in_dot_segments() {
    let cases: [(&str, &str); 6] = [
        ("/a//b", "must not contain '//'"),
        ("/a/./b", "must not contain '/./'"),
        ("/a/../b", "must not contain '/../'"),
        ("/a%2fb", "must not contain '%2f'"),
        ("/a%2Fb", "must not contain '%2F'"),
        ("/a/..", "cannot end with '/..'"),
    ];
    for (path, msg) in cases {
        for ty in ["Exact", "Prefix"] {
            assert_reports(
                &ing_path(json!({"pathType": ty, "path": path})),
                ("spec.rules[0].http.paths[0].path", INVALID, &inv(path, msg)),
                "path normalisation differences between controllers enable bypasses",
            );
        }
    }
    assert_reports(
        &ing_path(json!({"pathType": "Prefix", "path": "/a/."})),
        (
            "spec.rules[0].http.paths[0].path",
            INVALID,
            &inv("/a/.", "cannot end with '/.'"),
        ),
        "dot suffix",
    );
    assert_clean(
        &ing_path(json!({"pathType": "ImplementationSpecific", "path": "/a//b"})),
        "ImplementationSpecific paths are controller-defined and skip the sequence rules",
    );
}

#[test]
fn ingress_backend_names_and_port_names_are_validated() {
    let backend = |b: Value| ing(json!({"defaultBackend": b}));
    let at = "spec.defaultBackend";
    assert_reports(
        &backend(json!({"service": {"name": "a.b", "port": {"number": 80}}})),
        (
            "spec.defaultBackend.service.name",
            INVALID,
            &inv("a.b", "must not contain dots"),
        ),
        "service names are DNS labels",
    );
    assert_reports(
        &backend(json!({"service": {"name": "Bad", "port": {"number": 80}}})),
        (
            "spec.defaultBackend.service.name",
            INVALID,
            &inv("Bad", LABEL_MSG),
        ),
        "uppercase",
    );
    assert_reports(
        &backend(json!({"service": {"name": "s", "port": {"name": "Bad_Port"}}})),
        (
            "spec.defaultBackend.service.port.name",
            INVALID,
            &inv(
                "Bad_Port",
                "must contain only alpha-numeric characters (a-z, 0-9), and hyphens (-)",
            ),
        ),
        "port name",
    );
    assert_reports(
        &backend(json!({"resource": {"apiGroup": "Bad_Group", "kind": "a/b", "name": ".."}})),
        (
            "spec.defaultBackend.resource.apiGroup",
            INVALID,
            &inv("Bad_Group", SUBDOMAIN_MSG),
        ),
        "resource group",
    );
    let errs = backend(json!({"resource": {"kind": "a/b", "name": ".."}}));
    assert_reports(
        &errs,
        (
            "spec.defaultBackend.resource.kind",
            INVALID,
            &inv("a/b", "may not contain '/'"),
        ),
        "kind",
    );
    assert_reports(
        &errs,
        (
            "spec.defaultBackend.resource.name",
            INVALID,
            &inv("..", "may not be '..'"),
        ),
        "name",
    );
    let _ = at;
}

#[test]
fn ingress_class_controller_must_be_a_domain_prefixed_path_of_bounded_length() {
    let controller = |c: &str| {
        field_errors(
            "networking.k8s.io",
            "ingressclasses",
            json!({"spec": {"controller": c}}),
        )
    };
    let at = "spec.controller";
    assert_reports(
        &controller("noslash"),
        (
            at,
            INVALID,
            &inv(
                "noslash",
                "must be a domain-prefixed path (such as \"acme.io/foo\")",
            ),
        ),
        "controllers are namespaced by domain",
    );
    assert_reports(
        &controller("example.com/"),
        (
            at,
            INVALID,
            &inv(
                "example.com/",
                "must be a domain-prefixed path (such as \"acme.io/foo\")",
            ),
        ),
        "empty path part",
    );
    assert_reports(
        &controller("Bad_Host/x"),
        (at, INVALID, &inv("Bad_Host", SUBDOMAIN_MSG)),
        "host part",
    );
    assert_reports(
        &controller("example.com/a b"),
        (
            at,
            INVALID,
            &inv(
                "a b",
                "Invalid path (regex used for validation is '[A-Za-z0-9/\\-._~%!$&'()*+,;=:]+')",
            ),
        ),
        "path characters",
    );
    let long = format!("example.com/{}", "a".repeat(240));
    assert_reports(
        &controller(&long),
        (
            at,
            "FieldValueTooLong",
            "Too long: may not be more than 250 bytes",
        ),
        "controller length limit",
    );
    assert_clean(
        &controller("example.com/ingress-controller"),
        "valid controller",
    );
}

#[test]
fn ingress_class_parameters_names_and_namespace_are_validated() {
    let params = |p: Value| {
        field_errors(
            "networking.k8s.io",
            "ingressclasses",
            json!({"spec": {"controller": "example.com/c", "parameters": p}}),
        )
    };
    let errs = params(
        json!({"apiGroup": "Bad_Group", "kind": "a/b", "name": "..", "scope": "Namespace", "namespace": "Bad_Ns"}),
    );
    assert_reports(
        &errs,
        (
            "spec.parameters.apiGroup",
            INVALID,
            &inv("Bad_Group", SUBDOMAIN_MSG),
        ),
        "group",
    );
    assert_reports(
        &errs,
        (
            "spec.parameters.kind",
            INVALID,
            &inv("a/b", "may not contain '/'"),
        ),
        "kind",
    );
    assert_reports(
        &errs,
        (
            "spec.parameters.name",
            INVALID,
            &inv("..", "may not be '..'"),
        ),
        "name",
    );
    assert_reports(
        &errs,
        (
            "spec.parameters.namespace",
            INVALID,
            &inv("Bad_Ns", LABEL_MSG),
        ),
        "namespace is a DNS label",
    );
}

#[test]
fn ip_address_parent_reference_names_must_be_safe_path_segments() {
    let parent = |p: Value| {
        field_errors(
            "networking.k8s.io",
            "ipaddresses",
            json!({"spec": {"parentRef": p}}),
        )
    };
    let errs =
        parent(json!({"group": "Bad_Group", "resource": "..", "name": "a/b", "namespace": "n%s"}));
    let at = "spec.parentRef";
    assert_reports(
        &errs,
        (
            &format!("{at}.group"),
            INVALID,
            &inv("Bad_Group", SUBDOMAIN_MSG),
        ),
        "group",
    );
    assert_reports(
        &errs,
        (
            &format!("{at}.resource"),
            INVALID,
            &inv("..", "may not be '..'"),
        ),
        "resource",
    );
    assert_reports(
        &errs,
        (
            &format!("{at}.name"),
            INVALID,
            &inv("a/b", "may not contain '/'"),
        ),
        "name",
    );
    assert_reports(
        &errs,
        (
            &format!("{at}.namespace"),
            INVALID,
            &inv("n%s", "may not contain '%'"),
        ),
        "namespace",
    );
    assert_clean(
        &parent(json!({"resource": "services", "name": "s", "namespace": "ns"})),
        "core-group parent",
    );
}

mod ratchet {
    use super::super::defaults::{
        validate_resource_or_invalid as create, validate_resource_update_or_invalid as update,
    };
    use super::super::networking_validation::LB_SOURCE_RANGES_ANNOTATION;
    use serde_json::{json, Value};

    const NET: &str = "networking.k8s.io";

    fn svc(spec: Value, annotations: Value) -> Value {
        let mut s = json!({"ports": [{"port": 80, "targetPort": 80}]});
        for (k, v) in spec.as_object().unwrap() {
            s[k] = v.clone();
        }
        json!({"metadata": {"name": "s", "annotations": annotations}, "spec": s})
    }

    fn ing(spec: Value) -> Value {
        json!({"metadata": {"name": "i"}, "spec": spec})
    }

    fn relabel(mut obj: Value) -> Value {
        obj["metadata"]["labels"] = json!({"touched": "yes"});
        obj
    }

    /// The three ratchet properties for one grandfathered value: create stays strict, a label
    /// patch on a stored object holding it passes, and a write whose stored object did not
    /// hold it (`clean_old`) still 422s when it introduces it.
    fn check(group: &str, plural: &str, bad: &Value, clean_old: &Value, why: &str) {
        assert!(
            create(group, plural, bad).is_err(),
            "{why}: create must stay strict"
        );
        assert!(
            update(group, plural, Some(bad), &relabel(bad.clone())).is_ok(),
            "{why}: a label patch on a stored object must not 422 on grandfathered data"
        );
        assert!(
            update(group, plural, Some(clean_old), &relabel(bad.clone())).is_err(),
            "{why}: introducing the invalid value on update must still be refused"
        );
    }

    #[test]
    fn service_external_ips_keeps_stored_invalid_ip() {
        let bad = svc(json!({"externalIPs": ["1.2.3.04"]}), json!({}));
        check(
            "",
            "services",
            &bad,
            &svc(json!({}), json!({})),
            "externalIPs",
        );
        let other = svc(json!({"externalIPs": ["1.2.3.05"]}), json!({}));
        assert!(
            update("", "services", Some(&bad), &other).is_err(),
            "a different invalid IP is not the grandfathered one"
        );
    }

    #[test]
    fn service_source_ranges_keeps_stored_invalid_cidr() {
        let mk = |c: &str| {
            svc(
                json!({"type": "LoadBalancer", "loadBalancerSourceRanges": [c]}),
                json!({}),
            )
        };
        let clean = mk("10.0.0.0/24");
        check("", "services", &mk("10.0.0.1/24"), &clean, "source ranges");
        assert!(
            update("", "services", Some(&mk("10.0.0.1/24")), &mk("10.0.0.2/24")).is_err(),
            "a different invalid CIDR is not the grandfathered one"
        );
    }

    #[test]
    fn service_source_ranges_annotation_keeps_stored_invalid_value() {
        let mk = |c: &str| {
            svc(
                json!({"type": "LoadBalancer"}),
                json!({LB_SOURCE_RANGES_ANNOTATION: c}),
            )
        };
        check(
            "",
            "services",
            &mk("10.0.0.1/24"),
            &mk("10.0.0.0/24"),
            "annotation",
        );
    }

    #[test]
    fn ingress_tls_secret_name_keeps_stored_invalid_name() {
        let mk = |n: &str| {
            ing(json!({
                "defaultBackend": {"service": {"name": "b", "port": {"number": 80}}},
                "tls": [{"secretName": n}]
            }))
        };
        check(
            NET,
            "ingresses",
            &mk("Bad_Name"),
            &mk("good-name"),
            "tls secretName",
        );
    }

    #[test]
    fn ingress_wildcard_host_rule_keeps_stored_invalid_rule_value() {
        let mk = |paths: Value| {
            ing(json!({"rules": [{"host": "*.example.com", "http": {"paths": paths}}]}))
        };
        let good = json!([{"path": "/", "pathType": "Prefix",
            "backend": {"service": {"name": "b", "port": {"number": 80}}}}]);
        check(
            NET,
            "ingresses",
            &mk(json!([])),
            &mk(good),
            "wildcard host rule",
        );
        let plain = ing(json!({"rules": [
            {"host": "*.example.com", "http": {"paths": []}},
            {"host": "plain.example.com", "http": {"paths": []}},
        ]}));
        assert!(
            update(NET, "ingresses", Some(&mk(json!([]))), &plain).is_err(),
            "only wildcard-host rules are grandfathered, not a new non-wildcard one"
        );
    }
}

mod grandfathered_through_the_router {
    use super::{call, make_state_with_store, seed_namespace};
    use axum::http::StatusCode;
    use serde_json::{json, Value};

    async fn router_with(key: String, stored: Value) -> axum::Router {
        let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
        let state = make_state_with_store(store);
        seed_namespace(&state, "ns").await;
        u7s_store::Store::put(
            &*state.store,
            &key,
            bytes::Bytes::from(stored.to_string()),
            Some(0),
        )
        .await
        .unwrap();
        crate::build_router(state)
    }

    fn stored_service() -> Value {
        json!({"apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "s", "namespace": "ns", "uid": "u-1",
                "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"type": "LoadBalancer", "externalTrafficPolicy": "Cluster",
                "allocateLoadBalancerNodePorts": false,
                "ports": [{"port": 80, "targetPort": 80, "protocol": "TCP"}],
                "externalIPs": ["1.2.3.04"],
                "loadBalancerSourceRanges": ["10.0.0.1/24"]}})
    }

    fn stored_ingress() -> Value {
        json!({"apiVersion": "networking.k8s.io/v1", "kind": "Ingress",
            "metadata": {"name": "i", "namespace": "ns", "uid": "u-2",
                "creationTimestamp": "2020-01-01T00:00:00Z"},
            "spec": {"defaultBackend": {"service": {"name": "b", "port": {"number": 80}}},
                "tls": [{"secretName": "Bad_Name"}]}})
    }

    async fn label_patch_and_put_succeed(router: &axum::Router, uri: &str, what: &str) {
        let (s, r) = call(
            router,
            "PATCH",
            uri,
            "application/merge-patch+json",
            &json!({"metadata": {"labels": {"touched": "patch"}}}),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::OK,
            "{what}: a label-only PATCH must pass on grandfathered values, or any edit of a pre-existing object is bricked: {r}"
        );
        let (s, mut cur) = call(router, "GET", uri, "application/json", &json!({})).await;
        assert_eq!(s, StatusCode::OK, "{cur}");
        cur["metadata"]["labels"]["touched"] = json!("put");
        let (s, r) = call(router, "PUT", uri, "application/json", &cur).await;
        assert_eq!(
            s,
            StatusCode::OK,
            "{what}: a label-only PUT must pass on grandfathered values: {r}"
        );
    }

    #[tokio::test]
    async fn service_with_grandfathered_values_accepts_label_only_patch_and_put() {
        let router = router_with(
            crate::keys::object_key("services", "ns", "s"),
            stored_service(),
        )
        .await;
        label_patch_and_put_succeed(&router, "/api/v1/namespaces/ns/services/s", "Service").await;
    }

    #[tokio::test]
    async fn ingress_with_grandfathered_values_accepts_label_only_patch_and_put() {
        let router = router_with(
            crate::keys::group_object_key("networking.k8s.io", "ingresses", Some("ns"), "i"),
            stored_ingress(),
        )
        .await;
        label_patch_and_put_succeed(
            &router,
            "/apis/networking.k8s.io/v1/namespaces/ns/ingresses/i",
            "Ingress",
        )
        .await;
    }
}

#[test]
fn load_balancer_class_must_be_a_qualified_name_only_for_load_balancer_services() {
    let lb = |class: &str| svc(json!({"type": "LoadBalancer", "loadBalancerClass": class}));
    let msgs = |errs: Vec<(String, &'static str, String)>| {
        errs.into_iter()
            .filter(|(f, r, _)| f == "spec.loadBalancerClass" && *r == INVALID)
            .map(|(_, _, m)| m)
            .collect::<Vec<_>>()
    };

    let bad = msgs(lb("not valid!"));
    assert_eq!(bad.len(), 1, "one malformed name part: {bad:#?}");
    assert!(
        bad[0].starts_with("Invalid value: \"not valid!\": name part must consist of alphanumeric"),
        "message must carry upstream's qualified-name text: {}",
        bad[0]
    );
    assert!(
        msgs(lb("a/b/c"))[0].contains("a qualified name"),
        "three segments is not a qualified name"
    );
    assert!(
        msgs(lb(""))
            .iter()
            .any(|m| m.contains("name part must be non-empty")),
        "an empty class is a non-nil pointer upstream, so it is validated"
    );
    assert!(
        msgs(lb("example.com/internal-vip")).is_empty(),
        "a prefixed qualified name is what controllers advertise and must stay accepted"
    );

    let on_cluster_ip = svc(json!({"type": "ClusterIP", "loadBalancerClass": "not valid!"}));
    assert!(
        msgs(on_cluster_ip.clone()).is_empty(),
        "non-LoadBalancer Services get only the Forbidden error: {on_cluster_ip:#?}"
    );
}

const ENDPOINT_IP_MSGS: [(&str, &str); 6] = [
    ("0.0.0.0", "may not be unspecified (0.0.0.0)"),
    (
        "127.0.0.1",
        "may not be in the loopback range (127.0.0.0/8, ::1/128)",
    ),
    (
        "169.254.169.254",
        "may not be in the link-local range (169.254.0.0/16, fe80::/10)",
    ),
    (
        "224.0.0.1",
        "may not be in the link-local multicast range (224.0.0.0/24, ff02::/10)",
    ),
    (
        "fe80::1",
        "may not be in the link-local range (169.254.0.0/16, fe80::/10)",
    ),
    (
        "ff02::1",
        "may not be in the link-local multicast range (224.0.0.0/24, ff02::/10)",
    ),
];

#[test]
fn endpoints_refuse_node_local_addresses_in_ready_and_not_ready_lists() {
    for (ip, msg) in ENDPOINT_IP_MSGS {
        let errs = field_errors(
            "",
            "endpoints",
            json!({"subsets": [
                {"addresses": [{"ip": "10.0.0.1"}]},
                {"addresses": [{"ip": "10.0.0.2"}], "notReadyAddresses": [{"ip": "10.0.0.3"}, {"ip": ip}]},
                {"addresses": [{"ip": ip}]},
            ]}),
        );
        assert_reports(
            &errs,
            (
                "subsets[1].notReadyAddresses[1].ip",
                INVALID,
                &format!("Invalid value: \"{ip}\": {msg}"),
            ),
            "an Endpoints notReadyAddresses entry pointing at a node-local address must be refused",
        );
        assert_reports(
            &errs,
            (
                "subsets[2].addresses[0].ip",
                INVALID,
                &format!("Invalid value: \"{ip}\": {msg}"),
            ),
            "an Endpoints address pointing at a node-local address must be refused",
        );
        assert_eq!(
            errs.len(),
            2,
            "{ip}: pod IPs in the same Endpoints are fine: {errs:#?}"
        );
    }
}

#[test]
fn endpoint_slice_refuses_node_metadata_and_other_node_local_addresses() {
    for (ip, msg) in ENDPOINT_IP_MSGS {
        let ty = if ip.contains(':') { "IPv6" } else { "IPv4" };
        let pod = if ty == "IPv4" { "10.0.0.1" } else { "fd00::1" };
        let errs = field_errors(
            "discovery.k8s.io",
            "endpointslices",
            json!({"addressType": ty, "endpoints": [{"addresses": [pod]}, {"addresses": [ip]}]}),
        );
        assert_reports(
            &errs,
            (
                "endpoints[1].addresses[0]",
                INVALID,
                &format!("Invalid value: \"{ip}\": {msg}"),
            ),
            "a slice pointing at node-local addresses (e.g. cloud metadata) must be refused",
        );
        assert!(
            errs.iter().all(|e| e.0.starts_with("endpoints[1]")),
            "{ip}: pod IP at endpoints[0] must pass: {errs:#?}"
        );
    }
}

#[test]
fn endpoint_slice_accepts_pod_ips_and_leaves_fqdn_unchecked() {
    let ok = |ty: &str, addr: &str| {
        field_errors(
            "discovery.k8s.io",
            "endpointslices",
            json!({"addressType": ty, "endpoints": [{"addresses": [addr]}]}),
        )
        .is_empty()
    };
    assert!(ok("IPv4", "10.244.1.5"));
    assert!(ok("IPv6", "fd00:244::5"));
    assert!(
        ok("FQDN", "127.0.0.1"),
        "FQDN slices are not IP-checked upstream"
    );
    assert!(
        !ok("IPv4", "fd00::1"),
        "an IPv6 address in an IPv4 slice is invalid"
    );
}

#[test]
fn ipv6_link_local_multicast_covers_every_ff0x02_scope_like_go() {
    use super::networking_validation_format::endpoint_ip_errors;
    for ip in ["ff02::1", "ff12::1", "ff32::1", "ff0f::"] {
        let hit = endpoint_ip_errors("p", ip)
            .iter()
            .any(|e| e.message.contains("link-local multicast"));
        assert_eq!(
            hit,
            ip != "ff0f::",
            "{ip}: Go matches ff and second-byte low nibble 2"
        );
    }
    assert!(
        endpoint_ip_errors("p", "ff05::1").is_empty(),
        "site-local multicast is allowed upstream"
    );
}

#[test]
fn endpoint_ip_rule_applies_on_create_and_update_alike() {
    use super::defaults::{
        validate_resource_or_invalid as create, validate_resource_update_or_invalid as update,
    };
    let bad =
        json!({"metadata": {"name": "e"}, "subsets": [{"addresses": [{"ip": "169.254.169.254"}]}]});
    let good = json!({"metadata": {"name": "e"}, "subsets": [{"addresses": [{"ip": "10.0.0.1"}]}]});
    assert!(create("", "endpoints", &bad).is_err());
    assert!(
        update("", "endpoints", Some(&good), &bad).is_err(),
        "an update (also what merge/json/apply patches funnel through) must not smuggle the address in"
    );
    assert!(update("", "endpoints", Some(&good), &good).is_ok());
}

#[test]
fn endpoints_ratchet_keeps_unchanged_stored_loopback_updatable() {
    use super::defaults::{
        validate_resource_or_invalid as create, validate_resource_update_or_invalid as update,
    };
    let ep = |labels: Value, ip: &str, port: i64| {
        json!({"metadata": {"name": "kubernetes", "labels": labels},
            "subsets": [{"addresses": [{"ip": ip}], "ports": [{"port": port}]}]})
    };
    let stored = ep(json!({}), "127.0.0.1", 6443);
    assert!(
        update("", "endpoints", Some(&stored), &ep(json!({"a": "b"}), "127.0.0.1", 6443)).is_ok(),
        "a metadata-only update of a stored loopback Endpoints must pass: upstream ignores subset errors when Subsets is unchanged"
    );
    assert!(
        update(
            "",
            "endpoints",
            Some(&stored),
            &ep(json!({}), "169.254.169.254", 6443)
        )
        .is_err(),
        "changing the address to another node-local IP must still be refused"
    );
    assert!(
        update("", "endpoints", Some(&stored), &ep(json!({}), "127.0.0.1", 6444)).is_err(),
        "upstream deep-equals the whole Subsets, so any subset change re-validates the loopback address"
    );
    assert!(
        create("", "endpoints", &stored).is_err(),
        "create never ratchets"
    );
}

#[test]
fn endpoint_slice_ratchet_keeps_unchanged_stored_loopback_updatable() {
    use super::defaults::{
        validate_resource_or_invalid as create, validate_resource_update_or_invalid as update,
    };
    let es = |labels: Value, ip: &str, port: i64| {
        json!({"metadata": {"name": "kubernetes", "labels": labels}, "addressType": "IPv4",
            "endpoints": [{"addresses": [ip]}], "ports": [{"port": port}]})
    };
    let stored = es(json!({}), "127.0.0.1", 6443);
    let gr = ("discovery.k8s.io", "endpointslices");
    assert!(
        update(gr.0, gr.1, Some(&stored), &es(json!({"a": "b"}), "127.0.0.1", 6443)).is_ok(),
        "a metadata-only update of a stored loopback EndpointSlice must pass: upstream ignores endpoints errors when Endpoints is unchanged"
    );
    assert!(
        update(
            gr.0,
            gr.1,
            Some(&stored),
            &es(json!({}), "169.254.169.254", 6443)
        )
        .is_err(),
        "changing the address to another node-local IP must still be refused"
    );
    assert!(
        update(gr.0, gr.1, Some(&stored), &es(json!({}), "127.0.0.1", 6444)).is_ok(),
        "upstream compares only Endpoints for slices, so a ports change keeps the ratchet"
    );
    assert!(
        create(gr.0, gr.1, &stored).is_err(),
        "create never ratchets"
    );
}
