//! FlowSchema and PriorityLevelConfiguration validation. A FlowSchema that names no priority
//! level, or a PLC with an impossible queue shape, is accepted today and then misclassifies or
//! stalls every request it governs; upstream refuses each of these with a 422 field error.

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower_service::Service as _;

use super::test_support::make_state_with_store;

const FS: &str = "/apis/flowcontrol.apiserver.k8s.io/v1/flowschemas";
const PLC: &str = "/apis/flowcontrol.apiserver.k8s.io/v1/prioritylevelconfigurations";
const REQUIRED: &str = "FieldValueRequired";
const INVALID: &str = "FieldValueInvalid";
const FORBIDDEN: &str = "FieldValueForbidden";
const UNSUPPORTED: &str = "FieldValueNotSupported";

fn valid_rule() -> Value {
    json!({"subjects": [{"kind": "User", "user": {"name": "u"}}],
        "resourceRules": [{"verbs": ["get"], "apiGroups": [""], "resources": ["pods"],
            "namespaces": ["*"]}]})
}

fn flow_schema(name: &str, spec: Value) -> Value {
    json!({"apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "FlowSchema",
        "metadata": {"name": name}, "spec": spec})
}

fn valid_flow_schema(name: &str) -> Value {
    flow_schema(
        name,
        json!({"matchingPrecedence": 500, "priorityLevelConfiguration": {"name": "global-default"},
            "rules": [valid_rule()]}),
    )
}

fn plc(name: &str, spec: Value) -> Value {
    json!({"apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "PriorityLevelConfiguration",
        "metadata": {"name": name}, "spec": spec})
}

fn limited(limited: Value) -> Value {
    json!({"type": "Limited", "limited": limited})
}

fn valid_plc(name: &str) -> Value {
    plc(
        name,
        limited(
            json!({"nominalConcurrencyShares": 10, "limitResponse": {"type": "Queue",
            "queuing": {"queues": 16, "handSize": 4, "queueLengthLimit": 50}}}),
        ),
    )
}

type Err3 = (String, &'static str, String);

fn errs(plural: &str, obj: &Value) -> Vec<Err3> {
    let mut obj = obj.clone();
    super::defaults::apply_defaults("flowcontrol.apiserver.k8s.io", plural, &mut obj);
    super::flowcontrol_validation::validate("flowcontrol.apiserver.k8s.io", plural, &obj)
        .unwrap()
        .1
        .into_iter()
        .map(|e| (e.field, e.reason, e.message))
        .collect()
}

fn assert_has(got: &[Err3], field: &str, reason: &str, message: &str) {
    assert!(
        got.iter()
            .any(|(f, r, m)| f == field && *r == reason && m == message),
        "missing {field} {reason} `{message}` in {got:#?}"
    );
}

fn fs_spec_errs(spec: Value) -> Vec<Err3> {
    errs("flowschemas", &flow_schema("fs", spec))
}

fn fs_with_rule(rule: Value) -> Vec<Err3> {
    fs_spec_errs(
        json!({"matchingPrecedence": 500, "priorityLevelConfiguration": {"name": "pl"},
            "rules": [rule]}),
    )
}

fn plc_errs(name: &str, spec: Value) -> Vec<Err3> {
    errs("prioritylevelconfigurations", &plc(name, spec))
}

#[test]
fn valid_flow_schema_and_plc_have_no_errors() {
    assert_eq!(errs("flowschemas", &valid_flow_schema("ok")), vec![]);
    assert_eq!(
        errs("prioritylevelconfigurations", &valid_plc("ok")),
        vec![]
    );
}

/// v1 defaulting makes an omitted matchingPrecedence 1000; rejecting it would refuse every
/// manifest that leaves the field out.
#[test]
fn omitted_matching_precedence_is_defaulted_not_rejected() {
    let spec = json!({"priorityLevelConfiguration": {"name": "pl"}, "rules": []});
    assert_eq!(fs_spec_errs(spec), vec![]);
}

#[test]
fn negative_matching_precedence_is_rejected() {
    let got = fs_spec_errs(json!({"matchingPrecedence": -1,
        "priorityLevelConfiguration": {"name": "pl"}}));
    assert_has(
        &got,
        "spec.matchingPrecedence",
        INVALID,
        "Invalid value: -1: must be a positive value",
    );
}

#[test]
fn matching_precedence_above_max_is_rejected() {
    let got = fs_spec_errs(json!({"matchingPrecedence": 10001,
        "priorityLevelConfiguration": {"name": "pl"}}));
    assert_has(
        &got,
        "spec.matchingPrecedence",
        INVALID,
        "Invalid value: 10001: must not be greater than 10000",
    );
}

/// Precedence 1 is reserved so no user schema can outrank the exempt one.
#[test]
fn matching_precedence_one_is_reserved_for_exempt() {
    let got = fs_spec_errs(json!({"matchingPrecedence": 1,
        "priorityLevelConfiguration": {"name": "pl"}}));
    assert_has(
        &got,
        "spec.matchingPrecedence",
        INVALID,
        "Invalid value: 1: only the schema named 'exempt' may have matchingPrecedence 1",
    );
}

#[test]
fn unsupported_distinguisher_method_is_rejected() {
    let got = fs_spec_errs(json!({"matchingPrecedence": 500,
        "distinguisherMethod": {"type": "ByCluster"},
        "priorityLevelConfiguration": {"name": "pl"}}));
    assert_has(
        &got,
        "spec.distinguisherMethod.type",
        UNSUPPORTED,
        "Unsupported value: {\"Type\":\"ByCluster\"}: supported values: \"ByNamespace\", \"ByUser\"",
    );
}

/// A FlowSchema with no priority level can never be bound to a queue.
#[test]
fn missing_priority_level_name_is_required() {
    let got = fs_spec_errs(json!({"matchingPrecedence": 500}));
    assert_has(
        &got,
        "spec.priorityLevelConfiguration.name",
        REQUIRED,
        "Required value: must reference a priority level",
    );
}

#[test]
fn malformed_priority_level_name_is_invalid() {
    let got = fs_spec_errs(json!({"matchingPrecedence": 500,
        "priorityLevelConfiguration": {"name": "Bad_Name"}}));
    assert!(
        got.iter()
            .any(|(f, r, m)| f == "spec.priorityLevelConfiguration.name"
                && *r == INVALID
                && m.starts_with("Invalid value: \"Bad_Name\": a lowercase RFC 1123 subdomain")),
        "{got:#?}"
    );
}

#[test]
fn rule_without_subjects_or_rules_is_rejected() {
    let got = fs_with_rule(json!({}));
    assert_has(
        &got,
        "spec.rules[0].subjects",
        REQUIRED,
        "Required value: subjects must contain at least one value",
    );
    assert_has(
        &got,
        "spec.rules[0]",
        REQUIRED,
        "Required value: at least one of resourceRules and nonResourceRules has to be non-empty",
    );
}

#[test]
fn unsupported_subject_kind_is_rejected() {
    let got = fs_with_rule(json!({"subjects": [{"kind": "Robot"}],
        "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}]}));
    assert_has(
        &got,
        "spec.rules[0].subjects[0].kind",
        UNSUPPORTED,
        "Unsupported value: \"Robot\": supported values: \"Group\", \"ServiceAccount\", \"User\"",
    );
}

#[test]
fn subject_missing_its_kind_payload_is_required() {
    let got = fs_with_rule(
        json!({"subjects": [{"kind": "ServiceAccount"}, {"kind": "User"},
        {"kind": "Group"}],
        "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}]}),
    );
    assert_has(
        &got,
        "spec.rules[0].subjects[0].serviceAccount",
        REQUIRED,
        "Required value: serviceAccount is required when subject kind is 'ServiceAccount'",
    );
    assert_has(
        &got,
        "spec.rules[0].subjects[1].user",
        REQUIRED,
        "Required value: user is required when subject kind is 'User'",
    );
    assert_has(
        &got,
        "spec.rules[0].subjects[2].group",
        REQUIRED,
        "Required value: group is required when subject kind is 'Group'",
    );
}

/// A subject carrying a payload for another kind is ambiguous about whom it matches.
#[test]
fn subject_with_foreign_payload_is_forbidden() {
    let got = fs_with_rule(json!({"subjects": [{"kind": "User", "user": {"name": "u"},
        "group": {"name": "g"}}],
        "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}]}));
    assert_has(
        &got,
        "spec.rules[0].subjects[0].group",
        FORBIDDEN,
        "Forbidden: group is forbidden when subject kind is not 'Group'",
    );
}

#[test]
fn service_account_subject_needs_name_and_namespace() {
    let got = fs_with_rule(json!({"subjects": [{"kind": "ServiceAccount",
        "serviceAccount": {}}],
        "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}]}));
    assert_has(
        &got,
        "spec.rules[0].subjects[0].serviceAccount.name",
        REQUIRED,
        "Required value",
    );
    assert_has(
        &got,
        "spec.rules[0].subjects[0].serviceAccount.namespace",
        REQUIRED,
        "Required value: must specify namespace for service account",
    );
}

#[test]
fn user_subject_needs_a_name() {
    let got = fs_with_rule(json!({"subjects": [{"kind": "User", "user": {}}],
        "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}]}));
    assert_has(
        &got,
        "spec.rules[0].subjects[0].user.name",
        REQUIRED,
        "Required value",
    );
}

fn resource_rule_errs(rule: Value) -> Vec<Err3> {
    fs_with_rule(
        json!({"subjects": [{"kind": "User", "user": {"name": "u"}}],
        "resourceRules": [rule]}),
    )
}

#[test]
fn resource_rule_without_verbs_groups_resources_namespaces_is_required() {
    let got = resource_rule_errs(json!({}));
    let base = "spec.rules[0].resourceRules[0]";
    assert_has(
        &got,
        &format!("{base}.verbs"),
        REQUIRED,
        "Required value: verbs must contain at least one value",
    );
    assert_has(
        &got,
        &format!("{base}.apiGroups"),
        REQUIRED,
        "Required value: resource rules must supply at least one api group",
    );
    assert_has(
        &got,
        &format!("{base}.resources"),
        REQUIRED,
        "Required value: resource rules must supply at least one resource",
    );
    assert_has(
        &got,
        &format!("{base}.namespaces"),
        REQUIRED,
        "Required value: resource rules that are not cluster scoped must supply at least one namespace",
    );
}

/// A cluster-scoped rule matches no namespace, so it may omit the namespace list.
#[test]
fn cluster_scoped_resource_rule_may_omit_namespaces() {
    let got = resource_rule_errs(
        json!({"verbs": ["get"], "apiGroups": ["*"], "resources": ["*"], "clusterScope": true}),
    );
    assert_eq!(got, vec![]);
}

#[test]
fn wildcard_mixed_with_other_values_is_invalid() {
    let got = resource_rule_errs(json!({"verbs": ["*", "get"], "apiGroups": ["*", "apps"],
        "resources": ["*", "pods"], "namespaces": ["*", "x"]}));
    let base = "spec.rules[0].resourceRules[0]";
    assert_has(
        &got,
        &format!("{base}.verbs"),
        INVALID,
        "Invalid value: [\"*\",\"get\"]: if '*' is present, must not specify other verbs",
    );
    assert_has(
        &got,
        &format!("{base}.apiGroups"),
        INVALID,
        "Invalid value: [\"*\",\"apps\"]: if '*' is present, must not specify other api groups",
    );
    assert_has(
        &got,
        &format!("{base}.resources"),
        INVALID,
        "Invalid value: [\"*\",\"pods\"]: if '*' is present, must not specify other resources",
    );
    assert_has(
        &got,
        &format!("{base}.namespaces"),
        INVALID,
        "Invalid value: [\"*\",\"x\"]: if '*' is present, must not specify other namespaces",
    );
}

#[test]
fn unsupported_verb_lists_the_supported_set() {
    let got = resource_rule_errs(
        json!({"verbs": ["explode"], "apiGroups": ["*"], "resources": ["*"], "namespaces": ["*"]}),
    );
    assert_has(
        &got,
        "spec.rules[0].resourceRules[0].verbs",
        UNSUPPORTED,
        "Unsupported value: [\"explode\"]: supported values: \"create\", \"delete\", \"deletecollection\", \"get\", \"list\", \"patch\", \"proxy\", \"update\", \"watch\"",
    );
}

#[test]
fn namespace_must_be_a_dns_label() {
    let got = resource_rule_errs(
        json!({"verbs": ["get"], "apiGroups": ["*"], "resources": ["*"], "namespaces": ["Bad"]}),
    );
    assert!(
        got.iter()
            .any(|(f, r, m)| f == "spec.rules[0].resourceRules[0].namespaces[0]"
                && *r == INVALID
                && m.starts_with("Invalid value: \"Bad\": each member of this list must be '*' or a DNS-1123 label; ")),
        "{got:#?}"
    );
}

fn non_resource_errs(rule: Value) -> Vec<Err3> {
    fs_with_rule(
        json!({"subjects": [{"kind": "User", "user": {"name": "u"}}],
        "nonResourceRules": [rule]}),
    )
}

#[test]
fn non_resource_rule_requires_verbs_and_urls() {
    let got = non_resource_errs(json!({}));
    let base = "spec.rules[0].nonResourceRules[0]";
    assert_has(
        &got,
        &format!("{base}.verbs"),
        REQUIRED,
        "Required value: verbs must contain at least one value",
    );
    assert_has(
        &got,
        &format!("{base}.nonResourceURLs"),
        REQUIRED,
        "Required value: nonResourceURLs must contain at least one value",
    );
}

#[test]
fn non_resource_url_paths_follow_upstream_rules() {
    for (url, msg) in [
        ("healthz", "must start with slash"),
        ("/a b", "must not contain white-space"),
        ("/a//b", "must not contain double slash"),
        ("/a*b", "wildcard can only do suffix matching"),
        ("/a/*/*", "wildcard can only do suffix matching"),
    ] {
        let got = non_resource_errs(json!({"verbs": ["get"], "nonResourceURLs": [url]}));
        assert_has(
            &got,
            "spec.rules[0].nonResourceRules[0].nonResourceURLs[0]",
            INVALID,
            &format!("Invalid value: \"{url}\": {msg}"),
        );
    }
    let ok = non_resource_errs(json!({"verbs": ["get"], "nonResourceURLs": ["/", "/healthz/*"]}));
    assert_eq!(ok, vec![], "root and trailing-wildcard paths are valid");
}

/// The mandatory exempt/catch-all schemas are what keeps the server reachable; their spec is
/// frozen upstream.
#[test]
fn mandatory_flow_schema_spec_must_equal_the_fixed_value() {
    let (_, _, body) = crate::bootstrap_flowcontrol_objects()
        .into_iter()
        .find(|(p, n, _)| *p == "flowschemas" && n == "catch-all")
        .unwrap();
    let mut tampered = body.clone();
    tampered["spec"]["matchingPrecedence"] = json!(9000);
    let got = errs("flowschemas", &tampered);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert_eq!(got[0].0, "spec");
    assert!(
        got[0].2.starts_with(
            "Invalid value: {\"PriorityLevelConfiguration\":{\"Name\":\"catch-all\"},\"MatchingPrecedence\":9000,"
        ) && got[0]
            .2
            .ends_with(": spec of 'catch-all' must equal the fixed value"),
        "{}",
        got[0].2
    );
    assert_eq!(errs("flowschemas", &body), vec![]);
}

#[test]
fn plc_type_must_match_exempt_name() {
    let got = plc_errs(
        "exempt",
        limited(json!({"limitResponse": {"type": "Reject"}})),
    );
    assert_has(
        &got,
        "spec.type",
        INVALID,
        "Invalid value: \"Limited\": must be 'Exempt' if and only if `name` is 'exempt'",
    );
    let got = plc_errs("other", json!({"type": "Exempt"}));
    assert_has(
        &got,
        "spec.type",
        INVALID,
        "Invalid value: \"Exempt\": must be 'Exempt' if and only if `name` is 'exempt'",
    );
}

#[test]
fn plc_type_is_required_and_enumerated() {
    assert_has(
        &plc_errs("p", json!({})),
        "spec.type",
        REQUIRED,
        "Required value",
    );
    assert_has(
        &plc_errs("p", json!({"type": "Bogus"})),
        "spec.type",
        UNSUPPORTED,
        "Unsupported value: \"Bogus\": supported values: \"Exempt\", \"Limited\"",
    );
}

#[test]
fn limited_plc_requires_limited_and_forbids_exempt() {
    let got = plc_errs("p", json!({"type": "Limited", "exempt": {}}));
    assert_has(
        &got,
        "spec.exempt",
        FORBIDDEN,
        "Forbidden: must be nil if the type is Limited",
    );
    assert_has(
        &got,
        "spec.limited",
        REQUIRED,
        "Required value: must not be empty when type is Limited",
    );
}

#[test]
fn exempt_plc_forbids_limited() {
    let got = plc_errs("exempt", json!({"type": "Exempt", "limited": {}}));
    assert_has(
        &got,
        "spec.limited",
        FORBIDDEN,
        "Forbidden: must be nil if the type is not Limited",
    );
}

#[test]
fn limit_response_type_rules() {
    let reject = plc_errs(
        "p",
        limited(json!({"limitResponse": {"type": "Reject", "queuing": {}}})),
    );
    assert_has(
        &reject,
        "spec.limited.limitResponse.queuing",
        FORBIDDEN,
        "Forbidden: must be nil if limited.limitResponse.type is not Limited",
    );
    let queue = plc_errs("p", limited(json!({"limitResponse": {"type": "Queue"}})));
    assert_has(
        &queue,
        "spec.limited.limitResponse.queuing",
        REQUIRED,
        "Required value: must not be empty if limited.limitResponse.type is Limited",
    );
    let none = plc_errs("p", limited(json!({"limitResponse": {}})));
    assert_has(
        &none,
        "spec.limited.limitResponse.type",
        REQUIRED,
        "Required value",
    );
    let bad = plc_errs("p", limited(json!({"limitResponse": {"type": "Drop"}})));
    assert_has(
        &bad,
        "spec.limited.limitResponse.type",
        UNSUPPORTED,
        "Unsupported value: \"Drop\": supported values: \"Queue\", \"Reject\"",
    );
}

fn queuing(queues: i64, hand: i64, len: i64) -> Vec<Err3> {
    plc_errs(
        "p",
        limited(json!({"limitResponse": {"type": "Queue",
            "queuing": {"queues": queues, "handSize": hand, "queueLengthLimit": len}}})),
    )
}

#[test]
fn queuing_values_must_be_positive_and_bounded() {
    let q = "spec.limited.limitResponse.queuing";
    assert_has(
        &queuing(-1, 4, -5),
        &format!("{q}.queues"),
        INVALID,
        "Invalid value: -1: must be positive",
    );
    assert_has(
        &queuing(-1, 4, -5),
        &format!("{q}.queueLengthLimit"),
        INVALID,
        "Invalid value: -5: must be positive",
    );
    assert_has(
        &queuing(10_000_001, 4, 5),
        &format!("{q}.queues"),
        INVALID,
        "Invalid value: 10000001: must not be greater than 10000000",
    );
}

/// A hand larger than the deck cannot be dealt.
#[test]
fn hand_size_may_not_exceed_queues() {
    assert_has(
        &queuing(4, 8, 5),
        "spec.limited.limitResponse.queuing.handSize",
        INVALID,
        "Invalid value: 8: should not be greater than queues (4)",
    );
}

#[test]
fn hand_size_entropy_is_bounded() {
    assert_has(
        &queuing(128, 10, 5),
        "spec.limited.limitResponse.queuing.handSize",
        INVALID,
        "Invalid value: 10: required entropy bits of deckSize 128 and handSize 10 should not be greater than 60",
    );
}

#[test]
fn omitted_queuing_sizes_take_their_defaults() {
    let got = plc_errs(
        "p",
        limited(json!({"limitResponse": {"type": "Queue", "queuing": {}}})),
    );
    assert_eq!(got, vec![]);
}

#[test]
fn limited_percentages_and_shares_are_bounded() {
    let got = plc_errs(
        "p",
        limited(
            json!({"nominalConcurrencyShares": -1, "lendablePercent": 101,
            "borrowingLimitPercent": -2, "limitResponse": {"type": "Reject"}}),
        ),
    );
    assert_has(
        &got,
        "spec.limited.nominalConcurrencyShares",
        INVALID,
        "Invalid value: -1: must be a non-negative integer",
    );
    assert_has(
        &got,
        "spec.limited.lendablePercent",
        INVALID,
        "Invalid value: 101: must be between 0 and 100, inclusive",
    );
    assert_has(
        &got,
        "spec.limited.borrowingLimitPercent",
        INVALID,
        "Invalid value: -2: if specified, must be a non-negative integer",
    );
}

#[test]
fn exempt_values_are_bounded() {
    let got = plc_errs(
        "exempt",
        json!({"type": "Exempt", "exempt": {"nominalConcurrencyShares": -3, "lendablePercent": 200}}),
    );
    assert_has(
        &got,
        "spec.exempt.nominalConcurrencyShares",
        INVALID,
        "Invalid value: -3: must be a non-negative integer",
    );
    assert_has(
        &got,
        "spec.exempt.lendablePercent",
        INVALID,
        "Invalid value: 200: must be between 0 and 100, inclusive",
    );
}

#[test]
fn preserve_zero_shares_annotation_is_forbidden() {
    let mut obj = valid_plc("p");
    obj["metadata"]["annotations"] =
        json!({"flowcontrol.apiserver.k8s.io/preserve-zero-concurrency-shares": "true"});
    assert_has(
        &errs("prioritylevelconfigurations", &obj),
        "metadata.annotations",
        FORBIDDEN,
        "Forbidden: annotation 'flowcontrol.apiserver.k8s.io/preserve-zero-concurrency-shares' is forbidden",
    );
}

fn bootstrap(plural: &str, name: &str) -> Value {
    crate::bootstrap_flowcontrol_objects()
        .into_iter()
        .find(|(p, n, _)| *p == plural && n == name)
        .unwrap()
        .2
}

/// Only `spec.exempt` of the exempt level may be tuned; any other change is refused.
#[test]
fn mandatory_exempt_plc_allows_tuning_only_the_exempt_block() {
    let mut obj = bootstrap("prioritylevelconfigurations", "exempt");
    obj["spec"]["exempt"]["nominalConcurrencyShares"] = json!(7);
    assert_eq!(errs("prioritylevelconfigurations", &obj), vec![]);
    obj["spec"]["limited"] = json!({"limitResponse": {"type": "Reject"}});
    let got = errs("prioritylevelconfigurations", &obj);
    assert!(
        got.iter().any(|(f, _, m)| f == "spec"
            && m.ends_with(
                ": spec of 'exempt' except the 'spec.exempt' field must equal the fixed value"
            )),
        "{got:#?}"
    );
}

#[test]
fn mandatory_catch_all_plc_spec_must_equal_the_fixed_value() {
    let mut obj = bootstrap("prioritylevelconfigurations", "catch-all");
    obj["spec"]["limited"]["nominalConcurrencyShares"] = json!(6);
    let got = errs("prioritylevelconfigurations", &obj);
    assert_eq!(got.len(), 1, "{got:#?}");
    assert!(
        got[0].2.starts_with("Invalid value: {\"Type\":\"Limited\",\"Limited\":{\"NominalConcurrencyShares\":6,\"LimitResponse\":{\"Type\":\"Reject\",\"Queuing\":null},\"LendablePercent\":0,\"BorrowingLimitPercent\":null},\"Exempt\":null}")
            && got[0].2.ends_with(": spec of 'catch-all' must equal the fixed value"),
        "{}",
        got[0].2
    );
}

/// Every object the server seeds at startup must pass its own validation, or an upgrade that
/// re-applies them would fail and APF would classify nothing.
#[test]
fn every_seeded_bootstrap_object_validates() {
    let objects = crate::bootstrap_flowcontrol_objects();
    assert!(objects.len() >= 10, "bootstrap set unexpectedly small");
    for (plural, name, body) in objects {
        let got = errs(plural, &body);
        assert_eq!(got, vec![], "bootstrap {plural}/{name} must validate");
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

#[derive(Clone, Copy)]
enum Verb {
    Post,
    Put,
    Merge,
    Strategic,
    Json,
    Apply,
}

/// `(base path, valid object, removal path, expected field, expected message)`.
struct Cell {
    base: &'static str,
    valid: Value,
    removal: &'static [&'static str],
    field: &'static str,
    message: &'static str,
}

fn fs_cell() -> Cell {
    Cell {
        base: FS,
        valid: valid_flow_schema("ok"),
        removal: &["spec", "priorityLevelConfiguration", "name"],
        field: "spec.priorityLevelConfiguration.name",
        message: "Required value: must reference a priority level",
    }
}

fn plc_cell() -> Cell {
    Cell {
        base: PLC,
        valid: valid_plc("ok"),
        removal: &["spec", "limited", "limitResponse", "queuing"],
        field: "spec.limited.limitResponse.queuing",
        message: "Required value: must not be empty if limited.limitResponse.type is Limited",
    }
}

fn nested(path: &[&str], leaf: Value) -> Value {
    path.iter().rev().fold(leaf, |acc, k| json!({ *k: acc }))
}

async fn run(cell: Cell, verb: Verb) {
    let router = router();
    let what = cell.base;
    if matches!(verb, Verb::Post | Verb::Apply) {
        let mut broken = cell.valid.clone();
        let (last, parents) = cell.removal.split_last().unwrap();
        let mut cur = &mut broken;
        for k in parents {
            cur = &mut cur[*k];
        }
        cur.as_object_mut().unwrap().remove(*last);
        let (s, r) = if matches!(verb, Verb::Post) {
            call(&router, "POST", cell.base, "application/json", &broken).await
        } else {
            let uri = format!("{}/ok?fieldManager=t", cell.base);
            call(
                &router,
                "PATCH",
                &uri,
                "application/apply-patch+yaml",
                &broken,
            )
            .await
        };
        assert_cause(s, &r, cell.field, cell.message, what);
        return;
    }
    let (s, created) = call(&router, "POST", cell.base, "application/json", &cell.valid).await;
    assert_eq!(
        s,
        StatusCode::CREATED,
        "{what}: valid object must be accepted: {created}"
    );
    let uri = format!("{}/ok", cell.base);
    let (s, r) = match verb {
        Verb::Put => {
            let mut body = created.clone();
            let (last, parents) = cell.removal.split_last().unwrap();
            let mut cur = &mut body;
            for k in parents {
                cur = &mut cur[*k];
            }
            cur.as_object_mut().unwrap().remove(*last);
            call(&router, "PUT", &uri, "application/json", &body).await
        }
        Verb::Merge | Verb::Strategic => {
            let ct = if matches!(verb, Verb::Merge) {
                "application/merge-patch+json"
            } else {
                "application/strategic-merge-patch+json"
            };
            call(
                &router,
                "PATCH",
                &uri,
                ct,
                &nested(cell.removal, Value::Null),
            )
            .await
        }
        _ => {
            let ptr = format!("/{}", cell.removal.join("/"));
            let ops = json!([{"op": "remove", "path": ptr}]);
            call(&router, "PATCH", &uri, "application/json-patch+json", &ops).await
        }
    };
    assert_cause(s, &r, cell.field, cell.message, what);
    let (_, after) = call(&router, "GET", &uri, "application/json", &Value::Null).await;
    assert_eq!(
        after["metadata"]["resourceVersion"], created["metadata"]["resourceVersion"],
        "{what}: a refused write must not change the stored object"
    );
}

macro_rules! cells {
    ($($name:ident: $cell:expr, $verb:expr;)*) => {
        $(#[tokio::test] async fn $name() { run($cell, $verb).await }) *
    };
}

cells! {
    flowschema_post_without_priority_level_is_422: fs_cell(), Verb::Post;
    flowschema_put_dropping_priority_level_is_422: fs_cell(), Verb::Put;
    flowschema_merge_patch_dropping_priority_level_is_422: fs_cell(), Verb::Merge;
    flowschema_strategic_patch_dropping_priority_level_is_422: fs_cell(), Verb::Strategic;
    flowschema_json_patch_dropping_priority_level_is_422: fs_cell(), Verb::Json;
    flowschema_apply_create_without_priority_level_is_422: fs_cell(), Verb::Apply;
    plc_post_without_queuing_is_422: plc_cell(), Verb::Post;
    plc_put_dropping_queuing_is_422: plc_cell(), Verb::Put;
    plc_merge_patch_dropping_queuing_is_422: plc_cell(), Verb::Merge;
    plc_strategic_patch_dropping_queuing_is_422: plc_cell(), Verb::Strategic;
    plc_json_patch_dropping_queuing_is_422: plc_cell(), Verb::Json;
    plc_apply_create_without_queuing_is_422: plc_cell(), Verb::Apply;
}

/// Upstream's update strategy re-runs full validation and grandfathers nothing, so even a
/// label-only PUT of a stored object that no longer validates (here: written before this
/// validation existed) is refused, while a label-only PUT of a valid object succeeds.
#[tokio::test]
async fn label_only_put_revalidates_the_whole_flow_schema() {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let router = crate::build_router(make_state_with_store(store.clone()));
    let (s, mut created) = call(
        &router,
        "POST",
        FS,
        "application/json",
        &valid_flow_schema("ok"),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    created["metadata"]["labels"] = json!({"a": "b"});
    let (s, r) = call(
        &router,
        "PUT",
        &format!("{FS}/ok"),
        "application/json",
        &created,
    )
    .await;
    assert_eq!(
        s,
        StatusCode::OK,
        "label-only update of a valid object: {r}"
    );

    use bytes::Bytes;
    use u7s_store::Store as _;
    let mut legacy = valid_flow_schema("legacy");
    legacy["spec"]["matchingPrecedence"] = json!(-5);
    legacy["metadata"]["uid"] = json!("00000000-0000-0000-0000-00000000aaaa");
    legacy["metadata"]["resourceVersion"] = json!("1");
    let key = crate::keys::group_object_key(
        "flowcontrol.apiserver.k8s.io",
        "flowschemas",
        None,
        "legacy",
    );
    store
        .put(&key, Bytes::from(legacy.to_string()), None)
        .await
        .unwrap();
    let (_, mut stored) = call(
        &router,
        "GET",
        &format!("{FS}/legacy"),
        "application/json",
        &Value::Null,
    )
    .await;
    stored["metadata"]["labels"] = json!({"a": "b"});
    let (s, r) = call(
        &router,
        "PUT",
        &format!("{FS}/legacy"),
        "application/json",
        &stored,
    )
    .await;
    assert_cause(
        s,
        &r,
        "spec.matchingPrecedence",
        "Invalid value: -5: must be a positive value",
        "label-only PUT of an invalid stored FlowSchema",
    );
}

/// Status writes are validated for condition shape, with the upstream-quoted duplicate value.
#[tokio::test]
async fn flow_schema_status_write_rejects_duplicate_condition_types() {
    let router = router();
    let (s, mut created) = call(
        &router,
        "POST",
        FS,
        "application/json",
        &valid_flow_schema("ok"),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{created}");
    created["status"] = json!({"conditions": [{"type": "Dangling", "status": "False"},
        {"type": "Dangling", "status": "True"}]});
    let (s, r) = call(
        &router,
        "PUT",
        &format!("{FS}/ok/status"),
        "application/json",
        &created,
    )
    .await;
    assert_cause(
        s,
        &r,
        "status.conditions[1].type",
        "Duplicate value: \"Dangling\"",
        "duplicate status condition type",
    );
}

/// A FlowSchema with no spec decodes to a zero-value spec upstream, which v1 defaulting gives
/// precedence 1000; only the missing priority level may be reported, not a spurious precedence 0.
#[test]
fn spec_less_flow_schema_reports_only_the_missing_priority_level() {
    let obj = json!({"apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "FlowSchema",
        "metadata": {"name": "bare"}});
    assert_eq!(
        errs("flowschemas", &obj),
        vec![(
            "spec.priorityLevelConfiguration.name".to_string(),
            REQUIRED,
            "Required value: must reference a priority level".to_string()
        )]
    );
}

async fn create_and_read(router: &axum::Router, base: &str, name: &str, body: &Value) -> Value {
    let (s, created) = call(router, "POST", base, "application/json", body).await;
    assert_eq!(s, StatusCode::CREATED, "create {name}: {created}");
    let (s, got) = call(
        router,
        "GET",
        &format!("{base}/{name}"),
        "application/json",
        &Value::Null,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "get {name}: {got}");
    got
}

/// A client reading back a FlowSchema it created without `matchingPrecedence` must see 1000,
/// as it does against upstream, or a PUT of the read-back object diverges from what was stored.
#[tokio::test]
async fn flow_schema_read_back_carries_upstream_default_precedence() {
    let got = create_and_read(
        &router(),
        FS,
        "fs",
        &flow_schema("fs", json!({"priorityLevelConfiguration": {"name": "pl"}})),
    )
    .await;
    assert_eq!(got["spec"]["matchingPrecedence"], 1000, "{got}");
}

/// Upstream persists queue shape and share defaults on a Limited level, with an explicit 0
/// share kept (pointer field), so a client reading it back sees the effective configuration.
#[tokio::test]
async fn limited_plc_read_back_carries_upstream_queue_and_share_defaults() {
    let router = router();
    let got = create_and_read(
        &router,
        PLC,
        "lim",
        &plc(
            "lim",
            limited(json!({"limitResponse": {"type": "Queue", "queuing": {}}})),
        ),
    )
    .await;
    assert_eq!(
        got["spec"]["limited"],
        json!({"nominalConcurrencyShares": 30, "lendablePercent": 0,
            "limitResponse": {"type": "Queue",
                "queuing": {"queues": 64, "handSize": 8, "queueLengthLimit": 50}}}),
        "{got}"
    );
    let zero = create_and_read(
        &router,
        PLC,
        "zero",
        &plc(
            "zero",
            limited(json!({"nominalConcurrencyShares": 0, "limitResponse": {"type": "Reject"}})),
        ),
    )
    .await;
    assert_eq!(
        zero["spec"]["limited"]["nominalConcurrencyShares"], 0,
        "an explicit 0 share is persisted as 0 in v1: {zero}"
    );
}

/// The exempt level's share and lendable fields default to 0 (not the limited level's 30).
#[test]
fn exempt_plc_defaults_shares_to_zero_not_thirty() {
    let mut obj = plc("exempt", json!({"type": "Exempt", "exempt": {}}));
    super::defaults::apply_defaults(
        "flowcontrol.apiserver.k8s.io",
        "prioritylevelconfigurations",
        &mut obj,
    );
    assert_eq!(
        obj["spec"]["exempt"],
        json!({"nominalConcurrencyShares": 0, "lendablePercent": 0})
    );
}

/// Upstream's typed decode rejects an int32 field above 2^31-1 with 400; accepting it would
/// store a precedence that a protobuf client reads back as a different number.
#[tokio::test]
async fn flow_schema_with_out_of_range_int32_is_a_400() {
    let (s, resp) = call(
        &router(),
        "POST",
        FS,
        "application/json",
        &flow_schema(
            "fs",
            json!({"matchingPrecedence": 4294967297u64,
                "priorityLevelConfiguration": {"name": "pl"}}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{resp}");
}
