//! APIService validation. An APIService with a bad priority, a name that is not
//! `version.group`, or a local service carrying TLS settings is accepted today and then
//! mis-ordered in discovery or proxied insecurely; upstream refuses each with a 422.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower_service::Service as _;

use super::test_support::make_state_with_store;

const BASE: &str = "/apis/apiregistration.k8s.io/v1/apiservices";
const REQUIRED: &str = "FieldValueRequired";
const INVALID: &str = "FieldValueInvalid";

fn api_service(spec: Value) -> Value {
    let name = format!(
        "{}.{}",
        spec["version"].as_str().unwrap_or(""),
        spec["group"].as_str().unwrap_or("")
    );
    api_service_named(&name, spec)
}

fn api_service_named(name: &str, spec: Value) -> Value {
    json!({"apiVersion": "apiregistration.k8s.io/v1", "kind": "APIService",
        "metadata": {"name": name}, "spec": spec})
}

fn valid_spec() -> Value {
    json!({"group": "wardle.example.com", "version": "v1alpha1", "groupPriorityMinimum": 2000,
        "versionPriority": 200, "service": {"name": "api", "namespace": "ns", "port": 443},
        "caBundle": "Zm9v"})
}

fn errs(obj: &Value) -> Vec<(String, &'static str, String)> {
    let mut obj = obj.clone();
    super::defaults::apply_defaults("apiregistration.k8s.io", "apiservices", &mut obj);
    super::apiregistration_validation::validate("apiregistration.k8s.io", "apiservices", &obj)
        .unwrap()
        .1
        .into_iter()
        .map(|e| (e.field, e.reason, e.message))
        .collect()
}

fn spec_errs(patch: Value) -> Vec<(String, &'static str, String)> {
    let mut spec = valid_spec();
    for (k, v) in patch.as_object().unwrap() {
        if v.is_null() {
            spec.as_object_mut().unwrap().remove(k);
        } else {
            spec[k] = v.clone();
        }
    }
    errs(&api_service(spec))
}

fn assert_has(got: &[(String, &'static str, String)], field: &str, reason: &str, message: &str) {
    assert!(
        got.iter()
            .any(|(f, r, m)| f == field && *r == reason && m == message),
        "missing {field} {reason} `{message}` in {got:#?}"
    );
}

#[test]
fn valid_api_service_has_no_errors() {
    assert_eq!(errs(&api_service(valid_spec())), vec![]);
}

/// The shipped metrics-server manifest's APIService (applied by the conformance rig) must keep
/// validating: TLS skip is allowed once a service is named, and the port is defaulted to 443.
#[test]
fn metrics_server_api_service_validates() {
    let manifest = include_str!("../../../../scripts/conformance/manifests/metrics-server.yaml");
    let doc = crate::bootstrap_apply::split_yaml_documents(manifest)
        .into_iter()
        .find(|d| d.contains("kind: APIService"))
        .expect("manifest ships an APIService");
    let obj = super::json_patch::ssa_body_to_json(doc.as_bytes()).expect("parse APIService");
    assert_eq!(errs(&obj), vec![]);
}

#[test]
fn legacy_v1_api_service_may_have_an_empty_group() {
    let obj = api_service(json!({"version": "v1", "groupPriorityMinimum": 18000,
        "versionPriority": 1}));
    assert_eq!(errs(&obj), vec![]);
}

/// Discovery resolves an APIService by `version.group`; any other name is unreachable.
#[test]
fn name_must_be_version_dot_group() {
    let got = errs(&api_service_named("wrong", valid_spec()));
    assert_has(
        &got,
        "metadata.name",
        INVALID,
        "Invalid value: \"wrong\": must be `spec.version+\".\"+spec.group`: \"v1alpha1.wardle.example.com\"",
    );
}

#[test]
fn empty_group_is_only_for_v1() {
    let got = spec_errs(json!({"group": null, "version": "v2"}));
    assert_has(
        &got,
        "spec.group",
        REQUIRED,
        "Required value: only v1 may have an empty group and it better be legacy kube",
    );
}

#[test]
fn group_must_be_a_dns_subdomain() {
    let got = spec_errs(json!({"group": "Bad_Group"}));
    assert!(
        got.iter().any(|(f, r, m)| f == "spec.group"
            && *r == INVALID
            && m.starts_with("Invalid value: \"Bad_Group\": a lowercase RFC 1123 subdomain")),
        "{got:#?}"
    );
}

#[test]
fn version_must_be_a_dns1035_label() {
    let got = spec_errs(json!({"version": "1alpha"}));
    assert!(
        got.iter().any(|(f, r, m)| f == "spec.version"
            && *r == INVALID
            && m.starts_with("Invalid value: \"1alpha\": a DNS-1035 label must consist of")),
        "{got:#?}"
    );
}

/// The priorities order the group in discovery; zero (omitted) leaves the order undefined.
#[test]
fn group_priority_minimum_must_be_in_range() {
    for value in [json!(null), json!(0), json!(20001)] {
        let shown = value.as_i64().unwrap_or(0);
        let got = spec_errs(json!({"groupPriorityMinimum": value}));
        assert_has(
            &got,
            "spec.groupPriorityMinimum",
            INVALID,
            &format!("Invalid value: {shown}: must be positive and less than 20000"),
        );
    }
}

#[test]
fn version_priority_must_be_in_range() {
    for value in [json!(null), json!(-1), json!(1001)] {
        let shown = value.as_i64().unwrap_or(0);
        let got = spec_errs(json!({"versionPriority": value}));
        assert_has(
            &got,
            "spec.versionPriority",
            INVALID,
            &format!("Invalid value: {shown}: must be positive and less than 1000"),
        );
    }
}

/// A local APIService is served in-process, so a CA bundle or TLS skip has nothing to apply to.
#[test]
fn local_api_service_rejects_ca_bundle_and_insecure_skip() {
    let got = spec_errs(json!({"service": null, "insecureSkipTLSVerify": true}));
    assert_has(
        &got,
        "spec.caBundle",
        INVALID,
        "Invalid value: \"3 bytes\": local APIServices may not have a caBundle",
    );
    assert_has(
        &got,
        "spec.insecureSkipTLSVerify",
        INVALID,
        "Invalid value: true: local APIServices may not have insecureSkipTLSVerify",
    );
}

#[test]
fn service_reference_needs_namespace_and_name() {
    let got = spec_errs(json!({"service": {"port": 443}}));
    assert_has(&got, "spec.service.namespace", REQUIRED, "Required value");
    assert_has(&got, "spec.service.name", REQUIRED, "Required value");
}

#[test]
fn service_port_must_be_a_valid_port() {
    let got = spec_errs(json!({"service": {"name": "a", "namespace": "n", "port": 70000}}));
    assert_has(
        &got,
        "spec.service.port",
        INVALID,
        "Invalid value: 70000: port is not valid: must be between 1 and 65535, inclusive",
    );
}

/// Skipping verification while also pinning a CA is contradictory; the aggregator would ignore
/// one of them silently.
#[test]
fn insecure_skip_conflicts_with_ca_bundle() {
    let got = spec_errs(json!({"insecureSkipTLSVerify": true}));
    assert_has(
        &got,
        "spec.insecureSkipTLSVerify",
        INVALID,
        "Invalid value: true: may not be true if caBundle is present",
    );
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

fn router() -> axum::Router {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    crate::build_router(make_state_with_store(store))
}

fn assert_cause(status: StatusCode, resp: &Value, field: &str, message: &str, what: &str) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{what}: {resp}");
    let causes = resp["details"]["causes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        causes
            .iter()
            .any(|c| c["field"] == field && c["message"] == message),
        "{what}: missing `{field}: {message}` in {resp}"
    );
}

const MISSING_PRIORITY: &str = "Invalid value: 0: must be positive and less than 20000";

fn without_priority() -> Value {
    let mut spec = valid_spec();
    spec.as_object_mut().unwrap().remove("groupPriorityMinimum");
    api_service(spec)
}

fn uri() -> String {
    format!("{BASE}/v1alpha1.wardle.example.com")
}

#[tokio::test]
async fn post_without_group_priority_minimum_is_422() {
    let (s, r) = call(
        &router(),
        "POST",
        BASE,
        "application/json",
        &without_priority(),
    )
    .await;
    assert_cause(s, &r, "spec.groupPriorityMinimum", MISSING_PRIORITY, "POST");
}

#[tokio::test]
async fn apply_create_without_group_priority_minimum_is_422() {
    let (s, r) = call(
        &router(),
        "PATCH",
        &format!("{}?fieldManager=t", uri()),
        "application/apply-patch+yaml",
        &without_priority(),
    )
    .await;
    assert_cause(
        s,
        &r,
        "spec.groupPriorityMinimum",
        MISSING_PRIORITY,
        "apply",
    );
}

async fn created() -> (axum::Router, Value) {
    let router = router();
    let (s, created) = call(
        &router,
        "POST",
        BASE,
        "application/json",
        &api_service(valid_spec()),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "valid APIService: {created}");
    (router, created)
}

async fn assert_unchanged(router: &axum::Router, created: &Value, what: &str) {
    let (_, after) = call(router, "GET", &uri(), "application/json", &Value::Null).await;
    assert_eq!(
        after["metadata"]["resourceVersion"], created["metadata"]["resourceVersion"],
        "{what}: a refused write must not change the stored object"
    );
}

#[tokio::test]
async fn put_dropping_group_priority_minimum_is_422() {
    let (router, created) = created().await;
    let mut body = created.clone();
    body["spec"]
        .as_object_mut()
        .unwrap()
        .remove("groupPriorityMinimum");
    let (s, r) = call(&router, "PUT", &uri(), "application/json", &body).await;
    assert_cause(s, &r, "spec.groupPriorityMinimum", MISSING_PRIORITY, "PUT");
    assert_unchanged(&router, &created, "PUT").await;
}

#[tokio::test]
async fn merge_patch_nulling_group_priority_minimum_is_422() {
    let (router, created) = created().await;
    let patch = json!({"spec": {"groupPriorityMinimum": null}});
    let (s, r) = call(
        &router,
        "PATCH",
        &uri(),
        "application/merge-patch+json",
        &patch,
    )
    .await;
    assert_cause(
        s,
        &r,
        "spec.groupPriorityMinimum",
        MISSING_PRIORITY,
        "merge",
    );
    assert_unchanged(&router, &created, "merge").await;
}

#[tokio::test]
async fn strategic_patch_nulling_group_priority_minimum_is_422() {
    let (router, created) = created().await;
    let patch = json!({"spec": {"groupPriorityMinimum": null}});
    let (s, r) = call(
        &router,
        "PATCH",
        &uri(),
        "application/strategic-merge-patch+json",
        &patch,
    )
    .await;
    assert_cause(
        s,
        &r,
        "spec.groupPriorityMinimum",
        MISSING_PRIORITY,
        "strategic",
    );
    assert_unchanged(&router, &created, "strategic").await;
}

#[tokio::test]
async fn json_patch_removing_group_priority_minimum_is_422() {
    let (router, created) = created().await;
    let ops = json!([{"op": "remove", "path": "/spec/groupPriorityMinimum"}]);
    let (s, r) = call(
        &router,
        "PATCH",
        &uri(),
        "application/json-patch+json",
        &ops,
    )
    .await;
    assert_cause(s, &r, "spec.groupPriorityMinimum", MISSING_PRIORITY, "json");
    assert_unchanged(&router, &created, "json").await;
}

/// A label-only update of a valid APIService must keep working: the aggregator and
/// metrics-server relabel theirs.
#[tokio::test]
async fn label_only_put_of_valid_api_service_succeeds() {
    let (router, created) = created().await;
    let mut body = created.clone();
    body["metadata"]["labels"] = json!({"a": "b"});
    let (s, r) = call(&router, "PUT", &uri(), "application/json", &body).await;
    assert_eq!(s, StatusCode::OK, "{r}");
}

/// Upstream re-runs full validation on update and grandfathers nothing, so a label-only PUT of a
/// stored APIService that was invalid is refused.
#[tokio::test]
async fn label_only_put_revalidates_a_stored_invalid_api_service() {
    use bytes::Bytes;
    use u7s_store::Store as _;
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let router = crate::build_router(make_state_with_store(store.clone()));
    let mut legacy = api_service(valid_spec());
    legacy["spec"]["versionPriority"] = json!(5000);
    legacy["metadata"]["uid"] = json!("00000000-0000-0000-0000-00000000bbbb");
    legacy["metadata"]["resourceVersion"] = json!("1");
    let key = crate::keys::group_object_key(
        "apiregistration.k8s.io",
        "apiservices",
        None,
        "v1alpha1.wardle.example.com",
    );
    store
        .put(&key, Bytes::from(legacy.to_string()), None)
        .await
        .unwrap();
    let (_, mut stored) = call(&router, "GET", &uri(), "application/json", &Value::Null).await;
    stored["metadata"]["labels"] = json!({"a": "b"});
    let (s, r) = call(&router, "PUT", &uri(), "application/json", &stored).await;
    assert_cause(
        s,
        &r,
        "spec.versionPriority",
        "Invalid value: 5000: must be positive and less than 1000",
        "label-only PUT of an invalid stored APIService",
    );
}

/// Upstream `ValidateAPIServiceStatus`: a condition status outside True/False/Unknown is refused.
#[tokio::test]
async fn status_condition_status_is_enumerated() {
    let (router, created) = created().await;
    let mut body = created.clone();
    body["status"] = json!({"conditions": [{"type": "Available", "status": "Maybe"}]});
    let (s, r) = call(
        &router,
        "PUT",
        &format!("{}/status", uri()),
        "application/json",
        &body,
    )
    .await;
    assert_cause(
        s,
        &r,
        "status.conditions[0].status",
        "Unsupported value: \"Maybe\": supported values: \"True\", \"False\", \"Unknown\"",
        "status PUT",
    );
}

/// A client reading back an APIService created without `service.port` must see 443, as upstream
/// persists it.
#[tokio::test]
async fn api_service_read_back_carries_upstream_default_port() {
    let router = router();
    let mut spec = valid_spec();
    spec["service"].as_object_mut().unwrap().remove("port");
    let obj = api_service(spec);
    let (s, created) = call(&router, "POST", BASE, "application/json", &obj).await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    let (_, got) = call(&router, "GET", &uri(), "application/json", &Value::Null).await;
    assert_eq!(got["spec"]["service"]["port"], 443, "{got}");
}

/// Upstream's typed decode rejects an int32 field above 2^31-1 with 400.
#[tokio::test]
async fn api_service_with_out_of_range_int32_is_a_400() {
    let mut spec = valid_spec();
    spec["groupPriorityMinimum"] = json!(4294967297u64);
    let (s, resp) = call(
        &router(),
        "POST",
        BASE,
        "application/json",
        &api_service(spec),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{resp}");
}
