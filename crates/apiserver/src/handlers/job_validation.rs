//! Job validation mirroring upstream `pkg/apis/batch/validation` (release-1.37): `ValidateJobSpec`
//! (the rules over fields `SetDefaults_Job` fills in), `ValidateJobSpecUpdate` and
//! `ValidateJobStatusUpdate`, each returning every field error like a `field.ErrorList`.

use super::resource::strip_zero_value_fields;
use crate::admission::{label_selector_matches, LabelSelector};
use crate::cel_runtime::format::Format;
use crate::status::FieldError;
use serde_json::Value;

const MAX_POD_FAILURE_POLICY_RULES: usize = 20;
const MAX_POD_FAILURE_POLICY_ON_EXIT_CODES_VALUES: usize = 255;
const MAX_POD_FAILURE_POLICY_ON_POD_CONDITIONS_PATTERNS: usize = 20;
const MAX_MANAGED_BY_LENGTH: usize = 63;
const MAX_SUCCESS_POLICY_RULES: usize = 20;
const MAX_SUCCESS_POLICY_SUCCEEDED_INDEXES_LIMIT: usize = 64 * 1024;

const MAX_PARALLELISM_FOR_INDEXED_JOB: i64 = 100_000;
const MAX_FAILED_INDEXES_FOR_INDEXED_JOB: i64 = 100_000;
const COMPLETIONS_SOFT_LIMIT: i64 = 100_000;
const PARALLELISM_LIMIT_FOR_HIGH_COMPLETIONS: i64 = 10_000;
const MAX_FAILED_INDEXES_LIMIT_FOR_HIGH_COMPLETIONS: i64 = 10_000;

fn is_dns1123_label(s: &str) -> bool {
    let b = s.as_bytes();
    let alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty()
        && b.len() <= 63
        && alnum(b[0])
        && alnum(b[b.len() - 1])
        && b.iter().all(|c| alnum(*c) || *c == b'-')
}

/// Upstream `validateJobSpec` + `ValidateJobSpec` + `validateNameAllowsCompletions` for the
/// fields `SetDefaults_Job` fills in: non-negative counters, `completionMode` and its
/// Indexed-only companions, `podReplacementPolicy`, and the manual-selector requirement.
/// Runs after `default_job`, so `completionMode` is never absent here.
pub(crate) fn validate_job(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let int = |k: &str| spec[k].as_i64();
    let mut errs = Vec::new();

    for field in [
        "parallelism",
        "completions",
        "activeDeadlineSeconds",
        "backoffLimit",
        "ttlSecondsAfterFinished",
        "backoffLimitPerIndex",
        "maxFailedIndexes",
    ] {
        if let Some(v) = int(field).filter(|v| *v < 0) {
            errs.push(FieldError::invalid(
                &format!("spec.{field}"),
                v,
                "must be greater than or equal to 0",
            ));
        }
    }
    let (completions, parallelism) = (int("completions"), int("parallelism"));
    let (per_index, max_failed) = (int("backoffLimitPerIndex"), int("maxFailedIndexes"));
    if max_failed.is_some() && per_index.is_none() {
        errs.push(FieldError::required(
            "spec.backoffLimitPerIndex",
            "when maxFailedIndexes is specified",
        ));
    }

    let mode = spec["completionMode"].as_str().unwrap_or("NonIndexed");
    if !matches!(mode, "NonIndexed" | "Indexed") {
        errs.push(FieldError::not_supported(
            "spec.completionMode",
            format!("\"{mode}\""),
            "\"NonIndexed\", \"Indexed\"",
        ));
    }
    if mode == "Indexed" {
        if completions.is_none() {
            errs.push(FieldError::required(
                "spec.completions",
                "when completion mode is Indexed",
            ));
        }
        if let Some(p) = parallelism.filter(|p| *p > MAX_PARALLELISM_FOR_INDEXED_JOB) {
            errs.push(FieldError::invalid(
                "spec.parallelism",
                p,
                format!(
                    "must be less than or equal to {MAX_PARALLELISM_FOR_INDEXED_JOB} when completion mode is Indexed"
                ),
            ));
        }
        if let (Some(c), Some(m)) = (completions, max_failed) {
            if m > c {
                errs.push(FieldError::invalid(
                    "spec.maxFailedIndexes",
                    m,
                    "must be less than or equal to completions",
                ));
            }
        }
        if let Some(m) = max_failed.filter(|m| *m > MAX_FAILED_INDEXES_FOR_INDEXED_JOB) {
            errs.push(FieldError::invalid(
                "spec.maxFailedIndexes",
                m,
                format!("must be less than or equal to {MAX_FAILED_INDEXES_FOR_INDEXED_JOB}"),
            ));
        }
        if completions.is_some_and(|c| c > COMPLETIONS_SOFT_LIMIT) && per_index.is_some() {
            if max_failed.is_none() {
                errs.push(FieldError::required(
                    "spec.maxFailedIndexes",
                    &format!(
                        "must be specified when completions is above {COMPLETIONS_SOFT_LIMIT}"
                    ),
                ));
            }
            if let Some(p) = parallelism.filter(|p| *p > PARALLELISM_LIMIT_FOR_HIGH_COMPLETIONS) {
                errs.push(FieldError::invalid(
                    "spec.parallelism",
                    p,
                    format!(
                        "must be less than or equal to {PARALLELISM_LIMIT_FOR_HIGH_COMPLETIONS} when completions are above {COMPLETIONS_SOFT_LIMIT} and used with backoff limit per index"
                    ),
                ));
            }
            if let Some(m) =
                max_failed.filter(|m| *m > MAX_FAILED_INDEXES_LIMIT_FOR_HIGH_COMPLETIONS)
            {
                errs.push(FieldError::invalid(
                    "spec.maxFailedIndexes",
                    m,
                    format!(
                        "must be less than or equal to {MAX_FAILED_INDEXES_LIMIT_FOR_HIGH_COMPLETIONS} when completions are above {COMPLETIONS_SOFT_LIMIT} and used with backoff limit per index"
                    ),
                ));
            }
        }
    }
    if mode == "NonIndexed" {
        if let Some(v) = per_index {
            errs.push(FieldError::invalid(
                "spec.backoffLimitPerIndex",
                v,
                "requires indexed completion mode",
            ));
        }
        if let Some(v) = max_failed {
            errs.push(FieldError::invalid(
                "spec.maxFailedIndexes",
                v,
                "requires indexed completion mode",
            ));
        }
    }

    if let Some(policy) = spec["podReplacementPolicy"].as_str() {
        let (valid, supported): (bool, &str) = if spec["podFailurePolicy"].is_null() {
            (
                matches!(policy, "Failed" | "TerminatingOrFailed"),
                "\"Failed\", \"TerminatingOrFailed\"",
            )
        } else {
            (policy == "Failed", "\"Failed\"")
        };
        if !valid {
            errs.push(FieldError::not_supported(
                "spec.podReplacementPolicy",
                format!("\"{policy}\""),
                supported,
            ));
        }
    }

    if spec["manualSelector"].as_bool() == Some(true) && spec["selector"].is_null() {
        errs.push(FieldError::required("spec.selector", ""));
    }

    if mode == "Indexed" {
        if let (Some(name), Some(c)) = (
            obj["metadata"]["name"].as_str(),
            completions.filter(|c| *c > 0),
        ) {
            let hostname = format!("{name}-{}", c - 1);
            if !is_dns1123_label(&hostname) {
                errs.push(FieldError::invalid(
                    "metadata.name",
                    format!("\"{name}\""),
                    format!("will not able to create pod with invalid DNS label: {hostname}"),
                ));
            }
        }
    }

    if let Some(m) = spec["managedBy"].as_str() {
        validate_managed_by(&mut errs, m);
    }
    if !spec["podFailurePolicy"].is_null() {
        validate_pod_failure_policy(&mut errs, spec);
    }
    if !spec["successPolicy"].is_null() {
        if mode == "Indexed" {
            validate_success_policy(&mut errs, spec);
        } else {
            errs.push(FieldError::invalid(
                "spec.successPolicy",
                &spec["successPolicy"],
                "requires indexed completion mode",
            ));
        }
    }
    validate_gang_min_count(&mut errs, spec);
    validate_selector(&mut errs, spec);
    super::pod_validation::validate_pod_spec_required(
        &spec["template"]["spec"],
        "spec.template.spec",
        &mut errs,
    );
    validate_restart_policy(&mut errs, spec);
    errs
}

/// Upstream `ValidateJobTemplateSpec`: the Job spec rules under `spec.jobTemplate.spec`, minus
/// the selector rules (the selector is generated per Job), plus the template must not set
/// `selector` or `manualSelector`. The Job-name rule is skipped: the child name is not known.
pub(crate) fn validate_cronjob_job_template(obj: &Value) -> Vec<FieldError> {
    const FROM: &str = "spec.";
    const TO: &str = "spec.jobTemplate.spec.";
    let tmpl = &obj["spec"]["jobTemplate"]["spec"];
    let mut spec = tmpl.clone();
    if let Some(m) = spec.as_object_mut() {
        m.remove("selector");
        m.remove("manualSelector");
    }
    let mut errs: Vec<FieldError> = validate_job(&serde_json::json!({ "spec": spec }))
        .into_iter()
        .map(|mut e| {
            if let Some(rest) = e.field.strip_prefix(FROM) {
                e.field = format!("{TO}{rest}");
            }
            e
        })
        .collect();
    if !tmpl["selector"].is_null() {
        errs.push(FieldError::invalid(
            &format!("{TO}selector"),
            &tmpl["selector"],
            "`selector` will be auto-generated",
        ));
    }
    if tmpl["manualSelector"].as_bool() == Some(true) {
        errs.push(FieldError::not_supported(
            &format!("{TO}manualSelector"),
            "true",
            "\"nil\", \"false\"",
        ));
    }
    errs
}

fn quoted(s: &str) -> String {
    format!("\"{s}\"")
}

fn quoted_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| quoted(v))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `IsDomainPrefixedPath` plus the 63-byte cap.
fn validate_managed_by(errs: &mut Vec<FieldError>, managed_by: &str) {
    const FIELD: &str = "spec.managedBy";
    const HTTP_PATH_FMT: &str = r"[A-Za-z0-9/\-._~%!$&'()*+,;=:]+";
    match managed_by.split_once('/') {
        _ if managed_by.is_empty() => errs.push(FieldError::required(FIELD, "")),
        Some((host, path)) if !host.is_empty() && !path.is_empty() => {
            for msg in Format::Dns1123Subdomain.validate(host) {
                errs.push(FieldError::invalid(FIELD, quoted(host), msg));
            }
            if !path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/-._~%!$&'()*+,;=:".contains(c))
            {
                errs.push(FieldError::invalid(
                    FIELD,
                    quoted(path),
                    format!("Invalid path (regex used for validation is '{HTTP_PATH_FMT}')"),
                ));
            }
        }
        _ => errs.push(FieldError::invalid(
            FIELD,
            quoted(managed_by),
            "must be a domain-prefixed path (such as \"acme.io/foo\")",
        )),
    }
    if managed_by.len() > MAX_MANAGED_BY_LENGTH {
        errs.push(FieldError::too_long(FIELD, MAX_MANAGED_BY_LENGTH));
    }
}

fn validate_pod_failure_policy(errs: &mut Vec<FieldError>, spec: &Value) {
    const ACTIONS: [&str; 4] = ["Count", "FailIndex", "FailJob", "Ignore"];
    let rules = spec["podFailurePolicy"]["rules"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if rules.len() > MAX_POD_FAILURE_POLICY_RULES {
        errs.push(FieldError::too_many(
            "spec.podFailurePolicy.rules",
            rules.len(),
            MAX_POD_FAILURE_POLICY_RULES,
        ));
    }
    let container_names: Vec<&str> = ["containers", "initContainers"]
        .iter()
        .flat_map(|k| spec["template"]["spec"][k].as_array().into_iter().flatten())
        .filter_map(|c| c["name"].as_str())
        .collect();
    for (i, rule) in rules.iter().enumerate() {
        let path = format!("spec.podFailurePolicy.rules[{i}]");
        let action_path = format!("{path}.action");
        match rule["action"].as_str().unwrap_or_default() {
            "" => errs.push(FieldError::required(
                &action_path,
                &format!("valid values: [{}]", ACTIONS.map(quoted).join(" ")),
            )),
            "FailIndex" => {
                if spec["backoffLimitPerIndex"].is_null() {
                    errs.push(FieldError::invalid(
                        &action_path,
                        quoted("FailIndex"),
                        "requires the backoffLimitPerIndex to be set",
                    ));
                }
            }
            a if !ACTIONS.contains(&a) => errs.push(FieldError::not_supported(
                &action_path,
                quoted(a),
                &quoted_list(&ACTIONS),
            )),
            _ => {}
        }
        let on_exit_codes = &rule["onExitCodes"];
        let conditions = rule["onPodConditions"].as_array().map_or(0, Vec::len);
        if !on_exit_codes.is_null() {
            validate_on_exit_codes(
                errs,
                on_exit_codes,
                &format!("{path}.onExitCodes"),
                &container_names,
            );
        }
        if conditions > 0 {
            validate_on_pod_conditions(
                errs,
                &rule["onPodConditions"],
                &format!("{path}.onPodConditions"),
            );
        }
        if !on_exit_codes.is_null() && conditions > 0 {
            errs.push(FieldError::invalid_omit_value(
                &path,
                "specifying both OnExitCodes and OnPodConditions is not supported",
            ));
        }
        if on_exit_codes.is_null() && conditions == 0 {
            errs.push(FieldError::invalid_omit_value(
                &path,
                "specifying one of OnExitCodes and OnPodConditions is required",
            ));
        }
    }
}

fn validate_on_pod_conditions(errs: &mut Vec<FieldError>, patterns: &Value, path: &str) {
    const STATUSES: [&str; 3] = ["False", "True", "Unknown"];
    let patterns = patterns.as_array().map_or(&[][..], Vec::as_slice);
    if patterns.len() > MAX_POD_FAILURE_POLICY_ON_POD_CONDITIONS_PATTERNS {
        errs.push(FieldError::too_many(
            path,
            patterns.len(),
            MAX_POD_FAILURE_POLICY_ON_POD_CONDITIONS_PATTERNS,
        ));
    }
    for (j, pattern) in patterns.iter().enumerate() {
        let ty = pattern["type"].as_str().unwrap_or_default();
        for msg in Format::QualifiedName.validate(ty) {
            errs.push(FieldError::invalid(
                &format!("{path}[{j}].type"),
                quoted(ty),
                msg,
            ));
        }
        let status_path = format!("{path}[{j}].status");
        match pattern["status"].as_str().unwrap_or_default() {
            "" => errs.push(FieldError::required(
                &status_path,
                &format!("valid values: [{}]", STATUSES.map(quoted).join(" ")),
            )),
            s if !STATUSES.contains(&s) => errs.push(FieldError::not_supported(
                &status_path,
                quoted(s),
                &quoted_list(&STATUSES),
            )),
            _ => {}
        }
    }
}

fn validate_on_exit_codes(
    errs: &mut Vec<FieldError>,
    req: &Value,
    path: &str,
    container_names: &[&str],
) {
    const OPERATORS: [&str; 2] = ["In", "NotIn"];
    let operator = req["operator"].as_str().unwrap_or_default();
    let operator_path = format!("{path}.operator");
    match operator {
        "" => errs.push(FieldError::required(
            &operator_path,
            &format!("valid values: [{}]", OPERATORS.map(quoted).join(" ")),
        )),
        o if !OPERATORS.contains(&o) => errs.push(FieldError::not_supported(
            &operator_path,
            quoted(o),
            &quoted_list(&OPERATORS),
        )),
        _ => {}
    }
    if let Some(name) = req["containerName"]
        .as_str()
        .filter(|n| !container_names.contains(n))
    {
        errs.push(FieldError::invalid(
            &format!("{path}.containerName"),
            quoted(name),
            "must be one of the container or initContainer names in the pod template",
        ));
    }
    let values_path = format!("{path}.values");
    let values: Vec<i64> = req["values"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    if values.is_empty() {
        errs.push(FieldError::invalid(
            &values_path,
            "[]",
            "at least one value is required",
        ));
    } else if values.len() > MAX_POD_FAILURE_POLICY_ON_EXIT_CODES_VALUES {
        errs.push(FieldError::too_many(
            &values_path,
            values.len(),
            MAX_POD_FAILURE_POLICY_ON_EXIT_CODES_VALUES,
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (j, v) in values.iter().enumerate() {
        let value_path = format!("{values_path}[{j}]");
        if operator == "In" && *v == 0 {
            errs.push(FieldError::invalid(
                &value_path,
                v,
                "must not be 0 for the In operator",
            ));
        }
        if !seen.insert(*v) {
            errs.push(FieldError::duplicate(&value_path, v));
        }
    }
    if values.windows(2).any(|w| w[0] > w[1]) {
        errs.push(FieldError::invalid(
            &values_path,
            format!("{values:?}").replace(", ", " "),
            "must be ordered",
        ));
    }
}

/// Caller guarantees `completionMode: Indexed`.
fn validate_success_policy(errs: &mut Vec<FieldError>, spec: &Value) {
    let rules = spec["successPolicy"]["rules"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let rules_path = "spec.successPolicy.rules";
    if rules.is_empty() {
        errs.push(FieldError::required(
            rules_path,
            "at least one rules must be specified when the successPolicy is specified",
        ));
    }
    if rules.len() > MAX_SUCCESS_POLICY_RULES {
        errs.push(FieldError::too_many(
            rules_path,
            rules.len(),
            MAX_SUCCESS_POLICY_RULES,
        ));
    }
    // Upstream dereferences completions, which an Indexed Job without it has already been
    // rejected for.
    let completions = spec["completions"].as_i64();
    for (i, rule) in rules.iter().enumerate() {
        let path = format!("{rules_path}[{i}]");
        let (indexes, count) = (
            rule["succeededIndexes"].as_str(),
            rule["succeededCount"].as_i64(),
        );
        if indexes.is_none() && count.is_none() {
            errs.push(FieldError::required(
                &path,
                "at least one of succeededCount or succeededIndexes must be specified",
            ));
        }
        let mut total_indexes = 0;
        if let Some(s) = indexes {
            let field = format!("{path}.succeededIndexes");
            if s.len() > MAX_SUCCESS_POLICY_SUCCEEDED_INDEXES_LIMIT {
                errs.push(FieldError::too_long(
                    &field,
                    MAX_SUCCESS_POLICY_SUCCEEDED_INDEXES_LIMIT,
                ));
            }
            if let Some(c) = completions {
                match validate_indexes_format(s, c) {
                    Ok(t) => total_indexes = t,
                    Err(e) => errs.push(FieldError::invalid(
                        &field,
                        quoted(s),
                        format!("error parsing succeededIndexes: {e}"),
                    )),
                }
            }
        }
        if let Some(n) = count {
            let field = format!("{path}.succeededCount");
            if n < 0 {
                errs.push(FieldError::invalid(
                    &field,
                    n,
                    "must be greater than or equal to 0",
                ));
            }
            if let Some(c) = completions.filter(|c| n > *c) {
                errs.push(FieldError::invalid(
                    &field,
                    n,
                    format!(
                        "must be less than or equal to {c} (the number of specified completions)"
                    ),
                ));
            }
            if indexes.is_some() && n > total_indexes {
                errs.push(FieldError::invalid(
                    &field,
                    n,
                    format!("must be less than or equal to {total_indexes} (the number of indexes in the specified succeededIndexes field)"),
                ));
            }
        }
    }
}

/// `validateGangMinCount`: a gang cannot need more pods than the Job runs in parallel.
fn validate_gang_min_count(errs: &mut Vec<FieldError>, spec: &Value) {
    let min_count = &spec["scheduling"]["schedulingPolicy"]["gang"]["minCount"];
    let parallelism = spec["parallelism"].as_i64().unwrap_or(1);
    if let Some(m) = min_count.as_i64().filter(|m| *m > parallelism) {
        errs.push(FieldError::invalid(
            "spec.scheduling.schedulingPolicy.gang.minCount",
            m,
            format!("must not be greater than parallelism ({parallelism})"),
        ));
    }
}

/// `ValidateLabelSelector` plus the check that the selector matches the template's labels.
/// An absent selector is the manual-selector rule's error, not reported twice.
fn validate_selector(errs: &mut Vec<FieldError>, spec: &Value) {
    let selector = &spec["selector"];
    if selector.is_null() {
        return;
    }
    let before = errs.len();
    if let Some(labels) = selector["matchLabels"].as_object() {
        for (k, v) in labels {
            for msg in Format::QualifiedName.validate(k) {
                errs.push(FieldError::invalid(
                    "spec.selector.matchLabels",
                    quoted(k),
                    msg,
                ));
            }
            let v = v.as_str().unwrap_or_default();
            for msg in Format::LabelValue.validate(v) {
                errs.push(FieldError::invalid(
                    "spec.selector.matchLabels",
                    quoted(v),
                    msg,
                ));
            }
        }
    }
    for (i, expr) in selector["matchExpressions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let path = format!("spec.selector.matchExpressions[{i}]");
        let values = expr["values"].as_array().map_or(&[][..], Vec::as_slice);
        match expr["operator"].as_str().unwrap_or_default() {
            "In" | "NotIn" if values.is_empty() => errs.push(FieldError::required(
                &format!("{path}.values"),
                "must be specified when `operator` is 'In' or 'NotIn'",
            )),
            "Exists" | "DoesNotExist" if !values.is_empty() => errs.push(FieldError::forbidden(
                &format!("{path}.values"),
                "may not be specified when `operator` is 'Exists' or 'DoesNotExist'",
            )),
            "In" | "NotIn" | "Exists" | "DoesNotExist" => {}
            op => errs.push(FieldError::invalid(
                &format!("{path}.operator"),
                quoted(op),
                "not a valid selector operator",
            )),
        }
        let key = expr["key"].as_str().unwrap_or_default();
        for msg in Format::QualifiedName.validate(key) {
            errs.push(FieldError::invalid(
                &format!("{path}.key"),
                quoted(key),
                msg,
            ));
        }
        for (j, v) in values.iter().enumerate() {
            let v = v.as_str().unwrap_or_default();
            for msg in Format::LabelValue.validate(v) {
                errs.push(FieldError::invalid(
                    &format!("{path}.values[{j}]"),
                    quoted(v),
                    msg,
                ));
            }
        }
    }
    if errs.len() > before {
        return;
    }
    let template_labels: std::collections::BTreeMap<String, String> = spec["template"]["metadata"]
        ["labels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
        .collect();
    let Ok(parsed) = serde_json::from_value::<LabelSelector>(selector.clone()) else {
        return;
    };
    if !label_selector_matches(Some(&parsed), &template_labels) {
        errs.push(FieldError::invalid(
            "spec.template.metadata.labels",
            &spec["template"]["metadata"]["labels"],
            "`selector` does not match template `labels`",
        ));
    }
}

fn validate_restart_policy(errs: &mut Vec<FieldError>, spec: &Value) {
    const FIELD: &str = "spec.template.spec.restartPolicy";
    match spec["template"]["spec"]["restartPolicy"]
        .as_str()
        .unwrap_or_default()
    {
        "" | "Always" => errs.push(FieldError::required(
            FIELD,
            "valid values: \"OnFailure\", \"Never\"",
        )),
        "Never" => {}
        policy @ "OnFailure" => {
            if !spec["podFailurePolicy"].is_null() {
                errs.push(FieldError::invalid(
                    FIELD,
                    quoted(policy),
                    "only \"Never\" is supported when podFailurePolicy is specified",
                ));
            }
        }
        other => errs.push(FieldError::not_supported(
            FIELD,
            quoted(other),
            "\"OnFailure\", \"Never\"",
        )),
    }
}

/// Same nil-vs-set distinction as Go pointers, but a set value compares with Go zero values
/// equal to absent (see `strip_zero_value_fields`).
fn same(old: &Value, new: &Value) -> bool {
    match (old.is_null(), new.is_null()) {
        (true, true) => true,
        (false, false) => strip_zero_value_fields(old) == strip_zero_value_fields(new),
        _ => false,
    }
}

fn immutable(errs: &mut Vec<FieldError>, field: &str, old: &Value, new: &Value) {
    if !same(old, new) {
        errs.push(FieldError::invalid(field, new, "field is immutable"));
    }
}

fn is_condition(job: &Value, cond_type: &str, status: &str) -> bool {
    job["status"]["conditions"].as_array().is_some_and(|conds| {
        conds
            .iter()
            .any(|c| c["type"].as_str() == Some(cond_type) && c["status"].as_str() == Some(status))
    })
}

fn is_true(job: &Value, cond_type: &str) -> bool {
    is_condition(job, cond_type, "True")
}

fn is_finished(job: &Value) -> bool {
    is_true(job, "Complete") || is_true(job, "Failed")
}

/// Mirrors the strategy's `shouldAllowMutablePodTemplate`: a suspended Job with no active
/// pods that either never started or has the `Suspended` condition set. Both
/// `MutablePodResourcesForSuspendedJobs` and `MutableSchedulingDirectivesForSuspendedJobs`
/// are on by default in 1.37, so this single bool drives both options.
fn allows_mutable_pod_template(job: &Value) -> bool {
    job["spec"]["suspend"].as_bool() == Some(true)
        && (job["status"]["startTime"].is_null() || is_true(job, "Suspended"))
        && job["status"]["active"].as_i64().unwrap_or(0) == 0
}

/// Pod-template fields upstream types as Go pointers (or struct pointers): a set zero value
/// (`false`, `0`, `""`, `{}`) differs from absent under `apiequality.Semantic.DeepEqual`.
/// Every other field is a plain value where zero equals absent.
fn is_pointer_field(parent: &str, key: &str) -> bool {
    match key {
        "activeDeadlineSeconds"
        | "terminationGracePeriodSeconds"
        | "automountServiceAccountToken"
        | "shareProcessNamespace"
        | "setHostnameAsFQDN"
        | "enableServiceLinks"
        | "preemptionPolicy"
        | "runtimeClassName"
        | "hostUsers"
        | "hostnameOverride"
        | "priority"
        | "os"
        | "securityContext"
        | "affinity"
        | "dnsConfig"
        | "seLinuxOptions"
        | "windowsOptions"
        | "hostProcess"
        | "gmsaCredentialSpec"
        | "gmsaCredentialSpecName"
        | "runAsUserName"
        | "runAsUser"
        | "runAsGroup"
        | "runAsNonRoot"
        | "fsGroup"
        | "fsGroupChangePolicy"
        | "seccompProfile"
        | "appArmorProfile"
        | "supplementalGroupsPolicy"
        | "seLinuxChangePolicy"
        | "privileged"
        | "readOnlyRootFilesystem"
        | "allowPrivilegeEscalation"
        | "procMount"
        | "capabilities"
        | "lifecycle"
        | "livenessProbe"
        | "readinessProbe"
        | "startupProbe"
        | "postStart"
        | "preStop"
        | "stopSignal"
        | "exec"
        | "httpGet"
        | "tcpSocket"
        | "grpc"
        | "sleep"
        | "service"
        | "localhostProfile"
        | "valueFrom"
        | "fieldRef"
        | "resourceFieldRef"
        | "configMapKeyRef"
        | "secretKeyRef"
        | "configMapRef"
        | "secretRef"
        | "optional"
        | "defaultMode"
        | "mode"
        | "sizeLimit"
        | "tolerationSeconds"
        | "minDomains"
        | "nodeAffinityPolicy"
        | "nodeTaintsPolicy"
        | "labelSelector"
        | "namespaceSelector"
        | "nodeAffinity"
        | "podAffinity"
        | "podAntiAffinity"
        | "emptyDir"
        | "hostPath"
        | "secret"
        | "configMap"
        | "projected"
        | "downwardAPI"
        | "persistentVolumeClaim"
        | "csi"
        | "ephemeral" => true,
        "resources" => parent == "spec",
        "image" => parent == "volumes",
        "value" => parent == "options",
        "readOnly" => parent == "csi",
        "type" => parent == "hostPath",
        "restartPolicy" => matches!(
            parent,
            "containers" | "initContainers" | "ephemeralContainers"
        ),
        "name" => parent == "clusterTrustBundle",
        _ => false,
    }
}

/// `strip_zero_value_fields` for a pod template: plain zero values and empty collections
/// compare as absent, pointer-typed fields keep their set zero values so
/// `allowPrivilegeEscalation: false` -> unset (which defaults to true for new pods) is a change.
fn strip_template_zero_values(v: &Value) -> Value {
    fn walk(v: &Value, parent: &str) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter_map(|(k, val)| {
                        let val = walk(val, k);
                        let keep = if is_pointer_field(parent, k) {
                            !val.is_null()
                        } else {
                            !is_zero(&val)
                        };
                        keep.then(|| (k.clone(), val))
                    })
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.iter().map(|e| walk(e, parent)).collect()),
            other => other.clone(),
        }
    }
    fn is_zero(v: &Value) -> bool {
        match v {
            Value::Null => true,
            Value::Bool(b) => !b,
            Value::Number(n) => n.as_f64() == Some(0.0),
            Value::String(s) => s.is_empty(),
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
        }
    }
    walk(v, "")
}

fn copy_field(dst: &mut Value, src: &Value, key: &str) {
    if let Some(m) = dst.as_object_mut() {
        if src[key].is_null() {
            m.remove(key);
        } else {
            m.insert(key.to_owned(), src[key].clone());
        }
    }
}

/// `validatePodTemplateUpdate`'s normalisation: with mutable scheduling directives the old
/// template adopts the new node affinity, nodeSelector, tolerations, schedulingGates and
/// template labels/annotations, so only the rest is compared.
fn adopt_scheduling_directives(old_t: &mut Value, new_t: &Value) {
    let new_aff = &new_t["spec"]["affinity"];
    match (new_aff.is_null(), old_t["spec"]["affinity"].is_null()) {
        (true, false) => {
            if let Some(m) = old_t["spec"]["affinity"].as_object_mut() {
                m.remove("nodeAffinity");
            }
            if strip_template_zero_values(&old_t["spec"]["affinity"])
                .as_object()
                .is_some_and(|m| m.is_empty())
            {
                if let Some(m) = old_t["spec"].as_object_mut() {
                    m.remove("affinity");
                }
            }
        }
        (false, true) => {
            let mut aff = serde_json::json!({});
            copy_field(&mut aff, new_aff, "nodeAffinity");
            old_t["spec"]["affinity"] = aff;
        }
        (false, false) => copy_field(&mut old_t["spec"]["affinity"], new_aff, "nodeAffinity"),
        (true, true) => {}
    }
    for key in ["nodeSelector", "tolerations", "schedulingGates"] {
        copy_field(&mut old_t["spec"], &new_t["spec"], key);
    }
    for key in ["annotations", "labels"] {
        copy_field(&mut old_t["metadata"], &new_t["metadata"], key);
    }
}

/// `validatePodResourceUpdatesOnly`'s normalisation: matching-by-name containers adopt the
/// new `resources`.
fn adopt_container_resources(old_spec: &mut Value, new_spec: &Value) {
    for list in ["containers", "initContainers"] {
        let (Some(old_c), Some(new_c)) = (
            crate::util::array_mut(old_spec, list),
            new_spec[list].as_array(),
        ) else {
            continue;
        };
        if old_c.len() != new_c.len() {
            continue;
        }
        for (o, n) in old_c.iter_mut().zip(new_c) {
            if o["name"] == n["name"] {
                copy_field(o, n, "resources");
            }
        }
    }
}

fn validate_pod_template_update(errs: &mut Vec<FieldError>, old: &Value, new: &Value) {
    let new_t = &new["spec"]["template"];
    let mut old_t = old["spec"]["template"].clone();
    let allow = allows_mutable_pod_template(old);
    if allow {
        adopt_scheduling_directives(&mut old_t, new_t);
    }
    let suspended = old["spec"]["suspend"].as_bool() == Some(true);
    if !suspended || !allow {
        if strip_template_zero_values(new_t) != strip_template_zero_values(&old_t) {
            errs.push(FieldError::invalid(
                "spec.template",
                new_t,
                "field is immutable",
            ));
        }
    } else {
        adopt_container_resources(&mut old_t["spec"], &new_t["spec"]);
        if strip_template_zero_values(&new_t["spec"]) != strip_template_zero_values(&old_t["spec"])
        {
            errs.push(FieldError::invalid(
                "spec.template.spec",
                &new_t["spec"],
                "field is immutable",
            ));
        }
    }
}

/// `validateCompletions`: immutable, except an Indexed Job's `completions` may change in
/// tandem with `parallelism` (elastic indexed Jobs).
fn validate_completions(errs: &mut Vec<FieldError>, old: &Value, new: &Value) {
    let (old_c, new_c) = (&old["spec"]["completions"], &new["spec"]["completions"]);
    if new["spec"]["completionMode"].as_str() != Some("Indexed") {
        immutable(errs, "spec.completions", old_c, new_c);
        return;
    }
    if old_c == new_c || new_c.is_null() {
        return;
    }
    if *new_c != new["spec"]["parallelism"] {
        errs.push(FieldError::invalid(
            "spec.completions",
            new_c,
            "can only be modified in tandem with spec.parallelism",
        ));
    }
}

/// Upstream `ValidateJobUpdate`: create-time spec rules over the new object plus the
/// `ValidateJobSpecUpdate` immutability rules against the stored one. Both objects are
/// defaulted first, as upstream compares decoded-and-defaulted typed objects.
pub(crate) fn validate_job_update(old: &Value, new: &Value) -> Vec<FieldError> {
    let mut old = old.clone();
    super::defaults::apply_defaults("batch", "jobs", &mut old);
    let mut errs = validate_job(new);
    let (old_spec, new_spec) = (&old["spec"], &new["spec"]);

    validate_completions(&mut errs, &old, new);
    immutable(
        &mut errs,
        "spec.selector",
        &old_spec["selector"],
        &new_spec["selector"],
    );
    validate_pod_template_update(&mut errs, &old, new);
    for field in [
        "completionMode",
        "podFailurePolicy",
        "backoffLimitPerIndex",
        "managedBy",
        "successPolicy",
    ] {
        immutable(
            &mut errs,
            &format!("spec.{field}"),
            &old_spec[field],
            &new_spec[field],
        );
    }

    let (new_pol, old_pol) = (
        &new_spec["scheduling"]["schedulingPolicy"],
        &old_spec["scheduling"]["schedulingPolicy"],
    );
    if !new_pol.is_null()
        && !old_pol.is_null()
        && old_pol["basic"].is_null() != new_pol["basic"].is_null()
    {
        errs.push(FieldError::invalid(
            "spec.scheduling.schedulingPolicy",
            "null",
            "the basic/gang policy variant is immutable after creation; only schedulingPolicy.gang.minCount may be updated",
        ));
    }
    errs
}

fn parse_index_interval(s: &str, completions: i64) -> Result<(i64, i64), String> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() > 2 {
        return Err(format!(
            "the fragment {s:?} violates the requirement that an index interval can have at most two parts separated by '-'"
        ));
    }
    let atoi = |p: &str| {
        p.parse::<i64>()
            .map_err(|_| format!("cannot convert string to integer for index: {p:?}"))
    };
    let x = atoi(parts[0])?;
    if x >= completions {
        return Err(format!("too large index: {:?}", parts[0]));
    }
    let Some(y_str) = parts.get(1) else {
        return Ok((x, x));
    };
    let y = atoi(y_str)?;
    if y >= completions {
        return Err(format!("too large index: {y_str:?}"));
    }
    if x >= y {
        return Err(format!("non-increasing order, previous: {x}, current: {y}"));
    }
    Ok((x, y))
}

/// Number of indexes the string names, or why it is malformed.
fn validate_indexes_format(s: &str, completions: i64) -> Result<i64, String> {
    let mut last: Option<i64> = None;
    let mut total = 0;
    for interval in s.split(',').filter(|_| !s.is_empty()) {
        let (x, y) = parse_index_interval(interval, completions)?;
        if let Some(l) = last.filter(|l| *l >= x) {
            return Err(format!("non-increasing order, previous: {l}, current: {x}"));
        }
        total += y - x + 1;
        last = Some(y);
    }
    Ok(total)
}

fn validate_failed_not_overlap_completed(
    completed: &str,
    failed: &str,
    completions: i64,
) -> Result<(), String> {
    if completed.is_empty() || failed.is_empty() {
        return Ok(());
    }
    let c_all: Vec<_> = completed
        .split(',')
        .map(|s| parse_index_interval(s, completions))
        .collect();
    let f_all: Vec<_> = failed
        .split(',')
        .map(|s| parse_index_interval(s, completions))
        .collect();
    let (mut ci, mut fi) = (0, 0);
    while ci < c_all.len() && fi < f_all.len() {
        let Ok((cx, cy)) = c_all[ci] else {
            ci += 1;
            continue;
        };
        let Ok((fx, fy)) = f_all[fi] else {
            fi += 1;
            continue;
        };
        if cx <= fy && fx <= cy {
            return Err(format!(
                "failedIndexes and completedIndexes overlap at index: {}",
                cx.max(fx)
            ));
        }
        if cx <= fx {
            ci += 1;
        } else {
            fi += 1;
        }
    }
    Ok(())
}

/// `getStatusValidationOptions` with `JobManagedBy` GA (locked on in 1.37): a rule only
/// applies when the status field it guards changed, so a status write unrelated to a
/// legacy-invalid field never wedges the writer.
#[derive(Default)]
struct StatusOpts {
    decreasing_succeeded: bool,
    invalid_completed_indexes: bool,
    invalid_failed_indexes: bool,
    completed_indexes_for_non_indexed: bool,
    failed_indexes_without_backoff_limit_per_index: bool,
    failed_indexes_overlapping_completed: bool,
    failed_without_failure_target: bool,
    complete_without_success_criteria_met: bool,
    finished_with_active_pods: bool,
    finished_without_start_time: bool,
    finished_with_uncounted_terminated_pods: bool,
    start_time_update_for_unsuspended: bool,
    completion_time_before_start_time: bool,
    not_complete_with_completion_time: bool,
    complete_without_completion_time: bool,
    complete_with_failed: bool,
    complete_with_failure_target: bool,
    more_ready_than_active: bool,
    finished_with_terminating_pods: bool,
}

fn status_opts(new: &Value, old: &Value) -> StatusOpts {
    let (ns, os) = (&new["status"], &old["status"]);
    let changed = |k: &str| ns[k] != os[k];
    let indexed = new["spec"]["completionMode"].as_str() == Some("Indexed");
    let finished_changed = is_finished(old) != is_finished(new);
    let complete_changed = is_true(old, "Complete") != is_true(new, "Complete");
    let failed_changed = is_true(old, "Failed") != is_true(new, "Failed");
    let failure_target_changed = is_true(old, "FailureTarget") != is_true(new, "FailureTarget");
    let criteria_changed = is_true(old, "SuccessCriteriaMet") != is_true(new, "SuccessCriteriaMet");
    let completed_idx_changed = ns["completedIndexes"].as_str().unwrap_or("")
        != os["completedIndexes"].as_str().unwrap_or("");
    let failed_idx_changed = changed("failedIndexes");
    let active_changed = ns["active"].as_i64().unwrap_or(0) != os["active"].as_i64().unwrap_or(0);
    let start_changed = changed("startTime");
    let completion_changed = changed("completionTime");
    let uncounted_changed = strip_zero_value_fields(&ns["uncountedTerminatedPods"])
        != strip_zero_value_fields(&os["uncountedTerminatedPods"]);
    let suspended_zero_completions = new["spec"]["suspend"].as_bool() == Some(true)
        && new["spec"]["completions"].as_i64() == Some(0);
    let resuming = is_true(old, "Suspended") && is_condition(new, "Suspended", "False");

    StatusOpts {
        decreasing_succeeded: !indexed || new["spec"]["completions"] != new["spec"]["parallelism"],
        invalid_completed_indexes: completed_idx_changed,
        invalid_failed_indexes: failed_idx_changed,
        completed_indexes_for_non_indexed: completed_idx_changed,
        failed_indexes_without_backoff_limit_per_index: failed_idx_changed,
        failed_indexes_overlapping_completed: failed_idx_changed || completed_idx_changed,
        failed_without_failure_target: failed_changed || failed_idx_changed,
        complete_without_success_criteria_met: complete_changed || criteria_changed,
        finished_with_active_pods: finished_changed || active_changed,
        finished_without_start_time: (finished_changed || start_changed)
            && !suspended_zero_completions,
        finished_with_uncounted_terminated_pods: finished_changed || uncounted_changed,
        start_time_update_for_unsuspended: start_changed && !resuming,
        completion_time_before_start_time: start_changed || completion_changed,
        not_complete_with_completion_time: complete_changed || completion_changed,
        complete_without_completion_time: complete_changed || completion_changed,
        complete_with_failed: complete_changed || failed_changed,
        complete_with_failure_target: complete_changed || failure_target_changed,
        more_ready_than_active: changed("ready") || active_changed,
        finished_with_terminating_pods: finished_changed || changed("terminating"),
    }
}

fn parse_time(v: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()
}

fn validate_job_status(job: &Value, o: &StatusOpts) -> Vec<FieldError> {
    let st = &job["status"];
    let mut errs = Vec::new();
    let num = |k: &str| st[k].as_i64().unwrap_or(0);
    for k in ["active", "succeeded", "failed"] {
        if num(k) < 0 {
            errs.push(FieldError::invalid(
                &format!("status.{k}"),
                num(k),
                "must be greater than or equal to 0",
            ));
        }
    }
    for k in ["ready", "terminating"] {
        if let Some(v) = st[k].as_i64().filter(|v| *v < 0) {
            errs.push(FieldError::invalid(
                &format!("status.{k}"),
                v,
                "must be greater than or equal to 0",
            ));
        }
    }
    let mut seen = std::collections::HashSet::new();
    for list in ["succeeded", "failed"] {
        for (i, uid) in st["uncountedTerminatedPods"][list]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let field = format!("status.uncountedTerminatedPods.{list}[{i}]");
            match uid.as_str().unwrap_or("") {
                "" => errs.push(FieldError::invalid(&field, "\"\"", "must not be empty")),
                u if !seen.insert(u) => errs.push(FieldError::duplicate(&field, uid)),
                _ => {}
            }
        }
    }

    let complete = is_true(job, "Complete");
    let failed = is_true(job, "Failed");
    let failure_target = is_true(job, "FailureTarget");
    let criteria_met = is_true(job, "SuccessCriteriaMet");
    let finished = complete || failed;
    let conditions = "status.conditions";
    if o.complete_with_failed && complete && failed {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set Complete=True and Failed=true conditions",
        ));
    }
    if o.complete_with_failure_target && complete && failure_target {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set Complete=True and FailureTarget=true conditions",
        ));
    }
    if o.not_complete_with_completion_time && !st["completionTime"].is_null() && !complete {
        errs.push(FieldError::invalid(
            "status.completionTime",
            &st["completionTime"],
            "cannot set completionTime when there is no Complete=True condition",
        ));
    }
    if o.complete_without_completion_time && st["completionTime"].is_null() && complete {
        errs.push(FieldError::required(
            "status.completionTime",
            "completionTime is required for Complete jobs",
        ));
    }
    if o.completion_time_before_start_time {
        if let (Some(s), Some(c)) = (
            parse_time(&st["startTime"]),
            parse_time(&st["completionTime"]),
        ) {
            if c < s {
                errs.push(FieldError::invalid(
                    "status.completionTime",
                    &st["completionTime"],
                    "must be equal to or after `startTime`",
                ));
            }
        }
    }
    if o.failed_without_failure_target && failed && !failure_target {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set Failed=True condition without the FailureTarget=true condition",
        ));
    }
    if o.complete_without_success_criteria_met && complete && !criteria_met {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set Complete=True condition without the SuccessCriteriaMet=true condition",
        ));
    }
    if o.finished_with_active_pods && num("active") > 0 && finished {
        errs.push(FieldError::invalid(
            "status.active",
            num("active"),
            "active>0 is invalid for finished job",
        ));
    }
    if o.finished_without_start_time && st["startTime"].is_null() && finished {
        errs.push(FieldError::required(
            "status.startTime",
            "startTime is required for finished job",
        ));
    }
    let uncounted = ["succeeded", "failed"]
        .iter()
        .map(|l| {
            st["uncountedTerminatedPods"][*l]
                .as_array()
                .map_or(0, Vec::len)
        })
        .sum::<usize>();
    if o.finished_with_uncounted_terminated_pods && finished && uncounted > 0 {
        errs.push(FieldError::invalid(
            "status.uncountedTerminatedPods",
            &st["uncountedTerminatedPods"],
            "must be empty for finished job",
        ));
    }
    let completions = job["spec"]["completions"].as_i64();
    let completed = st["completedIndexes"].as_str().unwrap_or("");
    if o.invalid_completed_indexes {
        if let Some(c) = completions {
            if let Err(e) = validate_indexes_format(completed, c) {
                errs.push(FieldError::invalid(
                    "status.completedIndexes",
                    format!("{completed:?}"),
                    format!("error parsing completedIndexes: {e}"),
                ));
            }
        }
    }
    let per_index = !job["spec"]["backoffLimitPerIndex"].is_null();
    if o.invalid_failed_indexes {
        if let (Some(c), true, Some(f)) = (completions, per_index, st["failedIndexes"].as_str()) {
            if let Err(e) = validate_indexes_format(f, c) {
                errs.push(FieldError::invalid(
                    "status.failedIndexes",
                    format!("{f:?}"),
                    format!("error parsing failedIndexes: {e}"),
                ));
            }
        }
    }
    let indexed = job["spec"]["completionMode"].as_str() == Some("Indexed");
    if o.completed_indexes_for_non_indexed && !completed.is_empty() && !indexed {
        errs.push(FieldError::invalid(
            "status.completedIndexes",
            format!("{completed:?}"),
            "cannot set non-empty completedIndexes when non-indexed completion mode",
        ));
    }
    if o.failed_indexes_without_backoff_limit_per_index && !per_index {
        if let Some(f) = st["failedIndexes"].as_str() {
            errs.push(FieldError::invalid(
                "status.failedIndexes",
                format!("{f:?}"),
                "cannot set non-null failedIndexes when backoffLimitPerIndex is null",
            ));
        }
    }
    if o.failed_indexes_overlapping_completed {
        if let (Some(c), Some(f)) = (completions, st["failedIndexes"].as_str()) {
            if let Err(e) = validate_failed_not_overlap_completed(completed, f, c) {
                errs.push(FieldError::invalid(
                    "status.failedIndexes",
                    format!("{f:?}"),
                    e,
                ));
            }
        }
    }
    if o.finished_with_terminating_pods && finished && st["terminating"].as_i64().unwrap_or(0) > 0 {
        errs.push(FieldError::invalid(
            "status.terminating",
            &st["terminating"],
            "terminating>0 is invalid for finished job",
        ));
    }
    if o.more_ready_than_active {
        if let Some(r) = st["ready"].as_i64().filter(|r| *r > num("active")) {
            errs.push(FieldError::invalid(
                "status.ready",
                r,
                "cannot set more ready pods than active",
            ));
        }
    }
    if criteria_met && failed {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set SuccessCriteriaMet=True and Failed=true conditions",
        ));
    }
    if criteria_met && failure_target {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set SuccessCriteriaMet=True and FailureTarget=true conditions",
        ));
    }
    if !job["spec"]["successPolicy"].is_null() && !criteria_met && complete {
        errs.push(FieldError::invalid_omit_value(
            conditions,
            "cannot set Complete=True for Job with SuccessPolicy unless SuccessCriteriaMet=True",
        ));
    }
    errs
}

/// Upstream `ValidateJobUpdateStatus` for a `/status` write: only `status` is checked, never
/// `spec`, so a status write to a Job whose stored spec is no longer valid still lands.
pub(crate) fn validate_job_status_update(old: &Value, new: &Value) -> Vec<FieldError> {
    let opts = status_opts(new, old);
    let mut errs = validate_job_status(new, &opts);
    let (ns, os) = (&new["status"], &old["status"]);
    for t in ["Failed", "Complete", "FailureTarget"] {
        if is_true(old, t) && !is_true(new, t) {
            errs.push(FieldError::invalid_omit_value(
                "status.conditions",
                format!("cannot disable the terminal {t}=True condition"),
            ));
        }
    }
    let num = |s: &Value, k: &str| s[k].as_i64().unwrap_or(0);
    if num(ns, "failed") < num(os, "failed") {
        errs.push(FieldError::invalid(
            "status.failed",
            num(ns, "failed"),
            "cannot decrease the failed counter",
        ));
    }
    if opts.decreasing_succeeded && num(ns, "succeeded") < num(os, "succeeded") {
        errs.push(FieldError::invalid(
            "status.succeeded",
            num(ns, "succeeded"),
            "cannot decrease the succeeded counter",
        ));
    }
    if !ns["completionTime"].is_null()
        && !os["completionTime"].is_null()
        && ns["completionTime"] != os["completionTime"]
    {
        errs.push(FieldError::invalid(
            "status.completionTime",
            &ns["completionTime"],
            "field is immutable",
        ));
    }
    if opts.start_time_update_for_unsuspended
        && !os["startTime"].is_null()
        && ns["startTime"] != os["startTime"]
        && new["spec"]["suspend"].as_bool() != Some(true)
    {
        errs.push(FieldError::invalid(
            "status.startTime",
            &ns["startTime"],
            "field is immutable for unsuspended job once set",
        ));
    }
    if is_true(old, "SuccessCriteriaMet") && !is_true(new, "SuccessCriteriaMet") {
        errs.push(FieldError::invalid_omit_value(
            "status.conditions",
            "cannot disable the SuccessCriteriaMet=True condition",
        ));
    }
    if is_true(old, "Complete")
        && !is_true(old, "SuccessCriteriaMet")
        && is_true(new, "SuccessCriteriaMet")
    {
        errs.push(FieldError::invalid_omit_value(
            "status.conditions",
            "cannot set SuccessCriteriaMet=True for Job already has Complete=true conditions",
        ));
    }
    errs
}
