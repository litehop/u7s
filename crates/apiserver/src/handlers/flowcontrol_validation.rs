//! Spec validation for FlowSchema and PriorityLevelConfiguration, mirroring upstream release-1.37
//! `pkg/apis/flowcontrol/validation` (`ValidateFlowSchema`, `ValidatePriorityLevelConfiguration`;
//! both update entry points re-run the full create validation). Each returns every error, like a
//! `field.ErrorList`. Status is cleared on create and checked on the status path, so it is not
//! validated here.
//!
//! Validation sees the object as upstream does after v1 defaulting, which this server does not
//! store: an omitted `matchingPrecedence` is 1000, an omitted queue size or share is its default.

use crate::cel_runtime::format::{is_dns1123_label, is_dns1123_subdomain};
use crate::field_manager::go_quote;
use crate::status::FieldError;
use serde_json::Value;

const MAX_MATCHING_PRECEDENCE: i64 = 10000;
const MAX_QUEUES: i64 = 10 * 1000 * 1000;
const MAX_HASH_BITS: f64 = 60.0;
const SUPPORTED_VERBS: [&str; 9] = [
    "create",
    "delete",
    "deletecollection",
    "get",
    "list",
    "patch",
    "proxy",
    "update",
    "watch",
];
const NS_ERR_INTRO: &str = "each member of this list must be '*' or a DNS-1123 label; ";
const PRESERVE_ZERO_SHARES_ANNOTATION: &str =
    "flowcontrol.apiserver.k8s.io/preserve-zero-concurrency-shares";

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn strings(v: &Value) -> Vec<&str> {
    items(v).iter().map(text).collect()
}

fn has_wildcard(v: &Value) -> bool {
    strings(v).contains(&"*")
}

/// `field.Error`'s rendering of a `[]string`: its JSON.
fn json_list(v: &Value) -> String {
    v.to_string()
}

fn invalid_each(errs: &mut Vec<FieldError>, path: &str, value: &str, msgs: Vec<String>) {
    errs.extend(
        msgs.into_iter()
            .map(|m| FieldError::invalid(path, go_quote(value), m)),
    );
}

fn with_default(spec: &mut Value, key: &str, default: i64) {
    if spec[key].is_null() {
        spec[key] = default.into();
    }
}

fn with_default_if_zero(spec: &mut Value, key: &str, default: i64) {
    if spec[key].as_i64().unwrap_or(0) == 0 {
        spec[key] = default.into();
    }
}

fn defaulted_flow_schema_spec(spec: &Value) -> Value {
    let mut spec = if spec.is_null() {
        Value::Object(Default::default())
    } else {
        spec.clone()
    };
    if spec.is_object() {
        with_default_if_zero(&mut spec, "matchingPrecedence", 1000);
    }
    spec
}

fn defaulted_priority_level_spec(spec: &Value) -> Value {
    let mut spec = spec.clone();
    if spec["limited"].is_object() {
        let limited = &mut spec["limited"];
        with_default(limited, "nominalConcurrencyShares", 30);
        with_default(limited, "lendablePercent", 0);
        if limited["limitResponse"]["queuing"].is_object() {
            let queuing = &mut limited["limitResponse"]["queuing"];
            with_default_if_zero(queuing, "handSize", 8);
            with_default_if_zero(queuing, "queues", 64);
            with_default_if_zero(queuing, "queueLengthLimit", 50);
        }
    }
    if spec["exempt"].is_object() {
        let exempt = &mut spec["exempt"];
        with_default(exempt, "nominalConcurrencyShares", 0);
        with_default(exempt, "lendablePercent", 0);
    }
    spec
}

fn validate_service_account_subject(sa: &Value, path: &str, errs: &mut Vec<FieldError>) {
    if sa.is_null() {
        errs.push(FieldError::required(
            path,
            "serviceAccount is required when subject kind is 'ServiceAccount'",
        ));
        return;
    }
    let name = text(&sa["name"]);
    if name.is_empty() {
        errs.push(FieldError::required(&format!("{path}.name"), ""));
    } else if name != "*" {
        invalid_each(
            errs,
            &format!("{path}.name"),
            name,
            is_dns1123_subdomain(name),
        );
    }
    let namespace = text(&sa["namespace"]);
    if namespace.is_empty() {
        errs.push(FieldError::required(
            &format!("{path}.namespace"),
            "must specify namespace for service account",
        ));
    } else {
        invalid_each(
            errs,
            &format!("{path}.namespace"),
            namespace,
            is_dns1123_label(namespace),
        );
    }
}

fn validate_named_subject(subject: &Value, key: &str, kind: &str, path: &str) -> Vec<FieldError> {
    if subject.is_null() {
        return vec![FieldError::required(
            path,
            &format!("{key} is required when subject kind is '{kind}'"),
        )];
    }
    if text(&subject["name"]).is_empty() {
        return vec![FieldError::required(&format!("{path}.name"), "")];
    }
    Vec::new()
}

fn validate_subject(subject: &Value, path: &str, errs: &mut Vec<FieldError>) {
    const KINDS: [(&str, &str); 3] = [
        ("ServiceAccount", "serviceAccount"),
        ("User", "user"),
        ("Group", "group"),
    ];
    let kind = text(&subject["kind"]);
    let Some((_, own)) = KINDS.iter().find(|(k, _)| *k == kind) else {
        errs.push(FieldError::not_supported(
            &format!("{path}.kind"),
            go_quote(kind),
            "\"Group\", \"ServiceAccount\", \"User\"",
        ));
        return;
    };
    let own_path = format!("{path}.{own}");
    match kind {
        "ServiceAccount" => validate_service_account_subject(&subject[*own], &own_path, errs),
        _ => errs.extend(validate_named_subject(&subject[*own], own, kind, &own_path)),
    }
    for (other_kind, other) in KINDS {
        if other_kind != kind && !subject[other].is_null() {
            errs.push(FieldError::forbidden(
                &format!("{path}.{other}"),
                &format!("{other} is forbidden when subject kind is not '{other_kind}'"),
            ));
        }
    }
}

fn validate_verbs(rule: &Value, path: &str, errs: &mut Vec<FieldError>) {
    let verbs = &rule["verbs"];
    let list = strings(verbs);
    let at = format!("{path}.verbs");
    if list.is_empty() {
        errs.push(FieldError::required(
            &at,
            "verbs must contain at least one value",
        ));
    } else if has_wildcard(verbs) {
        if list.len() > 1 {
            errs.push(FieldError::invalid(
                &at,
                json_list(verbs),
                "if '*' is present, must not specify other verbs",
            ));
        }
    } else if !list.iter().all(|v| SUPPORTED_VERBS.contains(v)) {
        let supported = SUPPORTED_VERBS.map(go_quote).join(", ");
        errs.push(FieldError::not_supported(&at, json_list(verbs), &supported));
    }
}

fn validate_non_resource_url_path(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("must not be empty");
    }
    if path == "/" {
        return None;
    }
    if !path.starts_with('/') {
        return Some("must start with slash");
    }
    if path.contains(' ') {
        return Some("must not contain white-space");
    }
    if path.contains("//") {
        return Some("must not contain double slash");
    }
    let wildcards = path.matches('*').count();
    if wildcards > 1 || (wildcards == 1 && !path.ends_with("/*")) {
        return Some("wildcard can only do suffix matching");
    }
    None
}

fn validate_non_resource_rule(rule: &Value, path: &str, errs: &mut Vec<FieldError>) {
    validate_verbs(rule, path, errs);
    let urls = &rule["nonResourceURLs"];
    let at = format!("{path}.nonResourceURLs");
    let list = strings(urls);
    if list.is_empty() {
        errs.push(FieldError::required(
            &at,
            "nonResourceURLs must contain at least one value",
        ));
    } else if has_wildcard(urls) {
        if list.len() > 1 {
            errs.push(FieldError::invalid(
                &at,
                json_list(urls),
                "if '*' is present, must not specify other non-resource URLs",
            ));
        }
    } else {
        for (i, url) in list.iter().enumerate() {
            if let Some(msg) = validate_non_resource_url_path(url) {
                errs.push(FieldError::invalid(
                    &format!("{at}[{i}]"),
                    go_quote(url),
                    msg,
                ));
            }
        }
    }
}

fn validate_resource_rule(rule: &Value, path: &str, errs: &mut Vec<FieldError>) {
    validate_verbs(rule, path, errs);
    for (key, none, other) in [
        (
            "apiGroups",
            "resource rules must supply at least one api group",
            "api groups",
        ),
        (
            "resources",
            "resource rules must supply at least one resource",
            "resources",
        ),
    ] {
        let list = &rule[key];
        let at = format!("{path}.{key}");
        if items(list).is_empty() {
            errs.push(FieldError::required(&at, none));
        } else if items(list).len() > 1 && has_wildcard(list) {
            errs.push(FieldError::invalid(
                &at,
                json_list(list),
                format!("if '*' is present, must not specify other {other}"),
            ));
        }
    }
    let namespaces = &rule["namespaces"];
    let at = format!("{path}.namespaces");
    if items(namespaces).is_empty() && rule["clusterScope"] != true {
        errs.push(FieldError::required(
            &at,
            "resource rules that are not cluster scoped must supply at least one namespace",
        ));
    } else if has_wildcard(namespaces) {
        if items(namespaces).len() > 1 {
            errs.push(FieldError::invalid(
                &at,
                json_list(namespaces),
                "if '*' is present, must not specify other namespaces",
            ));
        }
    } else {
        for (i, ns) in strings(namespaces).iter().enumerate() {
            errs.extend(is_dns1123_label(ns).into_iter().map(|m| {
                FieldError::invalid(
                    &format!("{at}[{i}]"),
                    go_quote(ns),
                    format!("{NS_ERR_INTRO}{m}"),
                )
            }));
        }
    }
}

fn validate_rule(rule: &Value, path: &str, errs: &mut Vec<FieldError>) {
    if items(&rule["subjects"]).is_empty() {
        errs.push(FieldError::required(
            &format!("{path}.subjects"),
            "subjects must contain at least one value",
        ));
    }
    for (i, subject) in items(&rule["subjects"]).iter().enumerate() {
        validate_subject(subject, &format!("{path}.subjects[{i}]"), errs);
    }
    if items(&rule["resourceRules"]).is_empty() && items(&rule["nonResourceRules"]).is_empty() {
        errs.push(FieldError::required(
            path,
            "at least one of resourceRules and nonResourceRules has to be non-empty",
        ));
    }
    for (i, r) in items(&rule["resourceRules"]).iter().enumerate() {
        validate_resource_rule(r, &format!("{path}.resourceRules[{i}]"), errs);
    }
    for (i, r) in items(&rule["nonResourceRules"]).iter().enumerate() {
        validate_non_resource_rule(r, &format!("{path}.nonResourceRules[{i}]"), errs);
    }
}

fn validate_flow_schema(obj: &Value) -> Vec<FieldError> {
    let name = text(&obj["metadata"]["name"]);
    let spec = defaulted_flow_schema_spec(&obj["spec"]);
    let mut errs = Vec::new();
    let precedence = spec["matchingPrecedence"].as_i64().unwrap_or(0);
    let at = "spec.matchingPrecedence";
    if precedence <= 0 {
        errs.push(FieldError::invalid(
            at,
            precedence,
            "must be a positive value",
        ));
    }
    if precedence > MAX_MATCHING_PRECEDENCE {
        errs.push(FieldError::invalid(
            at,
            precedence,
            format!("must not be greater than {MAX_MATCHING_PRECEDENCE}"),
        ));
    }
    if precedence == 1 && name != "exempt" {
        errs.push(FieldError::invalid(
            at,
            precedence,
            "only the schema named 'exempt' may have matchingPrecedence 1",
        ));
    }
    let method = &spec["distinguisherMethod"];
    if !method.is_null() && !matches!(text(&method["type"]), "ByNamespace" | "ByUser") {
        errs.push(FieldError::not_supported(
            "spec.distinguisherMethod.type",
            format!("{{\"Type\":{}}}", go_quote(text(&method["type"]))),
            "\"ByNamespace\", \"ByUser\"",
        ));
    }
    let level = text(&spec["priorityLevelConfiguration"]["name"]);
    let level_at = "spec.priorityLevelConfiguration.name";
    if level.is_empty() {
        errs.push(FieldError::required(
            level_at,
            "must reference a priority level",
        ));
    } else {
        invalid_each(&mut errs, level_at, level, is_dns1123_subdomain(level));
    }
    for (i, rule) in items(&spec["rules"]).iter().enumerate() {
        validate_rule(rule, &format!("spec.rules[{i}]"), &mut errs);
    }
    if let Some(mandatory) = mandatory_spec("flowschemas", name) {
        let mandatory = defaulted_flow_schema_spec(mandatory);
        if normalized(&spec) != normalized(&mandatory) {
            errs.push(FieldError::invalid(
                "spec",
                go_flow_schema_spec(&spec),
                format!("spec of '{name}' must equal the fixed value"),
            ));
        }
    }
    errs
}

fn validate_queuing(queuing: &Value, path: &str, errs: &mut Vec<FieldError>) {
    let positive = |key: &str| queuing[key].as_i64().unwrap_or(0);
    let limit = positive("queueLengthLimit");
    if limit <= 0 {
        errs.push(FieldError::invalid(
            &format!("{path}.queueLengthLimit"),
            limit,
            "must be positive",
        ));
    }
    let queues = positive("queues");
    let queues_at = format!("{path}.queues");
    if queues <= 0 {
        errs.push(FieldError::invalid(&queues_at, queues, "must be positive"));
    } else if queues > MAX_QUEUES {
        errs.push(FieldError::invalid(
            &queues_at,
            queues,
            format!("must not be greater than {MAX_QUEUES}"),
        ));
    }
    let hand = positive("handSize");
    let hand_at = format!("{path}.handSize");
    if hand <= 0 {
        errs.push(FieldError::invalid(&hand_at, hand, "must be positive"));
    } else if hand > queues {
        errs.push(FieldError::invalid(
            &hand_at,
            hand,
            format!("should not be greater than queues ({queues})"),
        ));
    } else if (queues as f64).log2() * hand as f64 > MAX_HASH_BITS {
        errs.push(FieldError::invalid(
            &hand_at,
            hand,
            format!(
                "required entropy bits of deckSize {queues} and handSize {hand} should not be greater than 60"
            ),
        ));
    }
}

fn validate_limit_response(lr: &Value, path: &str, errs: &mut Vec<FieldError>) {
    match text(&lr["type"]) {
        "Reject" => {
            if !lr["queuing"].is_null() {
                errs.push(FieldError::forbidden(
                    &format!("{path}.queuing"),
                    "must be nil if limited.limitResponse.type is not Limited",
                ));
            }
        }
        "Queue" => {
            if lr["queuing"].is_null() {
                errs.push(FieldError::required(
                    &format!("{path}.queuing"),
                    "must not be empty if limited.limitResponse.type is Limited",
                ));
            } else {
                validate_queuing(&lr["queuing"], &format!("{path}.queuing"), errs);
            }
        }
        "" => errs.push(FieldError::required(&format!("{path}.type"), "")),
        other => errs.push(FieldError::not_supported(
            &format!("{path}.type"),
            go_quote(other),
            "\"Queue\", \"Reject\"",
        )),
    }
}

fn validate_lendable(v: &Value, path: &str, errs: &mut Vec<FieldError>) {
    if let Some(p) = v.as_i64().filter(|p| !(0..=100).contains(p)) {
        errs.push(FieldError::invalid(
            &format!("{path}.lendablePercent"),
            p,
            "must be between 0 and 100, inclusive",
        ));
    }
}

fn validate_limited(limited: &Value, path: &str, errs: &mut Vec<FieldError>) {
    if let Some(n) = limited["nominalConcurrencyShares"]
        .as_i64()
        .filter(|n| *n < 0)
    {
        errs.push(FieldError::invalid(
            &format!("{path}.nominalConcurrencyShares"),
            n,
            "must be a non-negative integer",
        ));
    }
    validate_limit_response(
        &limited["limitResponse"],
        &format!("{path}.limitResponse"),
        errs,
    );
    validate_lendable(&limited["lendablePercent"], path, errs);
    if let Some(p) = limited["borrowingLimitPercent"].as_i64().filter(|p| *p < 0) {
        errs.push(FieldError::invalid(
            &format!("{path}.borrowingLimitPercent"),
            p,
            "if specified, must be a non-negative integer",
        ));
    }
}

fn validate_exempt(exempt: &Value, path: &str, errs: &mut Vec<FieldError>) {
    if let Some(n) = exempt["nominalConcurrencyShares"]
        .as_i64()
        .filter(|n| *n < 0)
    {
        errs.push(FieldError::invalid(
            &format!("{path}.nominalConcurrencyShares"),
            n,
            "must be a non-negative integer",
        ));
    }
    validate_lendable(&exempt["lendablePercent"], path, errs);
}

fn validate_priority_level_configuration(obj: &Value) -> Vec<FieldError> {
    let name = text(&obj["metadata"]["name"]);
    let spec = defaulted_priority_level_spec(&obj["spec"]);
    let mut errs = Vec::new();
    if obj["metadata"]["annotations"]
        .get(PRESERVE_ZERO_SHARES_ANNOTATION)
        .is_some()
    {
        errs.push(FieldError::forbidden(
            "metadata.annotations",
            &format!("annotation '{PRESERVE_ZERO_SHARES_ANNOTATION}' is forbidden"),
        ));
    }
    let ty = text(&spec["type"]);
    if (name == "exempt") != (ty == "Exempt") {
        errs.push(FieldError::invalid(
            "spec.type",
            go_quote(ty),
            "must be 'Exempt' if and only if `name` is 'exempt'",
        ));
    }
    match ty {
        "Exempt" => {
            if !spec["limited"].is_null() {
                errs.push(FieldError::forbidden(
                    "spec.limited",
                    "must be nil if the type is not Limited",
                ));
            }
            if !spec["exempt"].is_null() {
                validate_exempt(&spec["exempt"], "spec.exempt", &mut errs);
            }
        }
        "Limited" => {
            if !spec["exempt"].is_null() {
                errs.push(FieldError::forbidden(
                    "spec.exempt",
                    "must be nil if the type is Limited",
                ));
            }
            if spec["limited"].is_null() {
                errs.push(FieldError::required(
                    "spec.limited",
                    "must not be empty when type is Limited",
                ));
            } else {
                validate_limited(&spec["limited"], "spec.limited", &mut errs);
            }
        }
        "" => errs.push(FieldError::required("spec.type", "")),
        other => errs.push(FieldError::not_supported(
            "spec.type",
            go_quote(other),
            "\"Exempt\", \"Limited\"",
        )),
    }
    if let Some(mandatory) = mandatory_spec("prioritylevelconfigurations", name) {
        let want = defaulted_priority_level_spec(mandatory);
        let mut have = spec.clone();
        let exempt_name = name == "exempt";
        if exempt_name {
            have["exempt"] = want["exempt"].clone();
        }
        if normalized(&want) != normalized(&have) {
            let tail = if exempt_name {
                " except the 'spec.exempt' field"
            } else {
                ""
            };
            errs.push(FieldError::invalid(
                "spec",
                go_priority_level_spec(&spec),
                format!("spec of '{name}'{tail} must equal the fixed value"),
            ));
        }
    }
    errs
}

/// The spec of a mandatory object, which upstream refuses to let drift from its bootstrap value.
fn mandatory_spec(plural: &str, name: &str) -> Option<&'static Value> {
    if !matches!(name, "exempt" | "catch-all") {
        return None;
    }
    static MANDATORY: std::sync::OnceLock<Vec<(&'static str, String, Value)>> =
        std::sync::OnceLock::new();
    MANDATORY
        .get_or_init(crate::bootstrap_flowcontrol_objects)
        .iter()
        .find(|(p, n, _)| *p == plural && n == name)
        .map(|(_, _, body)| &body["spec"])
}

/// `apiequality.Semantic.DeepEqual` treats nil and empty alike, so drop zero values.
fn normalized(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| (k.clone(), normalized(v)))
                .filter(|(_, v)| !is_zero(v))
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(normalized).collect()),
        other => other.clone(),
    }
}

fn is_zero(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

/// Upstream prints a bad spec by JSON-marshalling the internal struct, which has no JSON tags:
/// Go field names, every field present, nil pointers and slices as `null`.
fn go_obj(v: &Value, f: impl FnOnce(&Value) -> String) -> String {
    if v.is_object() {
        f(v)
    } else {
        "null".into()
    }
}

fn go_list(v: &Value, f: impl Fn(&Value) -> String) -> String {
    match v.as_array() {
        Some(a) => format!("[{}]", a.iter().map(f).collect::<Vec<_>>().join(",")),
        None => "null".into(),
    }
}

fn go_str(v: &Value) -> String {
    serde_json::to_string(text(v)).unwrap_or_default()
}

fn go_int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn go_opt_int(v: &Value) -> String {
    v.as_i64().map_or("null".into(), |n| n.to_string())
}

fn go_name_only(v: &Value) -> String {
    go_obj(v, |v| format!("{{\"Name\":{}}}", go_str(&v["name"])))
}

fn go_subject(s: &Value) -> String {
    let sa = go_obj(&s["serviceAccount"], |v| {
        format!(
            "{{\"Namespace\":{},\"Name\":{}}}",
            go_str(&v["namespace"]),
            go_str(&v["name"])
        )
    });
    format!(
        "{{\"Kind\":{},\"User\":{},\"Group\":{},\"ServiceAccount\":{sa}}}",
        go_str(&s["kind"]),
        go_name_only(&s["user"]),
        go_name_only(&s["group"]),
    )
}

fn go_rule(r: &Value) -> String {
    let resource = go_list(&r["resourceRules"], |v| {
        format!(
            "{{\"Verbs\":{},\"APIGroups\":{},\"Resources\":{},\"ClusterScope\":{},\"Namespaces\":{}}}",
            go_strings(&v["verbs"]),
            go_strings(&v["apiGroups"]),
            go_strings(&v["resources"]),
            v["clusterScope"] == true,
            go_strings(&v["namespaces"]),
        )
    });
    let non_resource = go_list(&r["nonResourceRules"], |v| {
        format!(
            "{{\"Verbs\":{},\"NonResourceURLs\":{}}}",
            go_strings(&v["verbs"]),
            go_strings(&v["nonResourceURLs"]),
        )
    });
    format!(
        "{{\"Subjects\":{},\"ResourceRules\":{resource},\"NonResourceRules\":{non_resource}}}",
        go_list(&r["subjects"], go_subject),
    )
}

fn go_strings(v: &Value) -> String {
    if v.is_array() {
        v.to_string()
    } else {
        "null".into()
    }
}

fn go_flow_schema_spec(spec: &Value) -> String {
    let method = go_obj(&spec["distinguisherMethod"], |v| {
        format!("{{\"Type\":{}}}", go_str(&v["type"]))
    });
    format!(
        "{{\"PriorityLevelConfiguration\":{{\"Name\":{}}},\"MatchingPrecedence\":{},\"DistinguisherMethod\":{method},\"Rules\":{}}}",
        go_str(&spec["priorityLevelConfiguration"]["name"]),
        go_int(&spec["matchingPrecedence"]),
        go_list(&spec["rules"], go_rule),
    )
}

fn go_priority_level_spec(spec: &Value) -> String {
    let limited = go_obj(&spec["limited"], |l| {
        let queuing = go_obj(&l["limitResponse"]["queuing"], |q| {
            format!(
                "{{\"Queues\":{},\"HandSize\":{},\"QueueLengthLimit\":{}}}",
                go_int(&q["queues"]),
                go_int(&q["handSize"]),
                go_int(&q["queueLengthLimit"]),
            )
        });
        format!(
            "{{\"NominalConcurrencyShares\":{},\"LimitResponse\":{{\"Type\":{},\"Queuing\":{queuing}}},\"LendablePercent\":{},\"BorrowingLimitPercent\":{}}}",
            go_int(&l["nominalConcurrencyShares"]),
            go_str(&l["limitResponse"]["type"]),
            go_opt_int(&l["lendablePercent"]),
            go_opt_int(&l["borrowingLimitPercent"]),
        )
    });
    let exempt = go_obj(&spec["exempt"], |e| {
        format!(
            "{{\"NominalConcurrencyShares\":{},\"LendablePercent\":{}}}",
            go_opt_int(&e["nominalConcurrencyShares"]),
            go_opt_int(&e["lendablePercent"]),
        )
    });
    format!(
        "{{\"Type\":{},\"Limited\":{limited},\"Exempt\":{exempt}}}",
        go_str(&spec["type"]),
    )
}

/// Field errors for the kinds validated here; `None` when `(group, plural)` is not one.
pub(crate) fn validate(
    group: &str,
    plural: &str,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    if group != "flowcontrol.apiserver.k8s.io" {
        return None;
    }
    Some(match plural {
        "flowschemas" => ("FlowSchema", validate_flow_schema(obj)),
        "prioritylevelconfigurations" => (
            "PriorityLevelConfiguration",
            validate_priority_level_configuration(obj),
        ),
        _ => return None,
    })
}
