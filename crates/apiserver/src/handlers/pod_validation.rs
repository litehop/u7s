//! Required-field validation for pods and the pod templates embedded in controllers, mirroring
//! upstream `pkg/apis/core/validation` (release-1.37): `ValidatePodSpec` -> `validateContainers` /
//! `validateInitContainers` (`validateContainerCommon`: `name` and `image` required),
//! `ValidateReplicationControllerSpec` and `ValidatePodTemplateSpecForRC`, and the DaemonSet
//! selector/template rules. Each returns every error, like a `field.ErrorList`.

use crate::admission::{label_selector_matches, LabelSelector};
use crate::status::FieldError;
use serde_json::Value;

fn is_blank(v: &Value) -> bool {
    v.as_str().is_none_or(str::is_empty)
}

fn container_errors(spec: &Value, key: &str, path: &str, errs: &mut Vec<FieldError>) {
    let containers = spec[key].as_array().map_or(&[][..], Vec::as_slice);
    if key == "containers" && containers.is_empty() {
        errs.push(FieldError::required(&format!("{path}.containers"), ""));
    }
    for (i, c) in containers.iter().enumerate() {
        if is_blank(&c["name"]) {
            errs.push(FieldError::required(&format!("{path}.{key}[{i}].name"), ""));
        }
        if is_blank(&c["image"]) {
            errs.push(FieldError::required(
                &format!("{path}.{key}[{i}].image"),
                "",
            ));
        }
    }
}

/// The required parts of `ValidatePodSpec` for the pod spec at `path` (e.g. `spec`).
pub(crate) fn validate_pod_spec_required(spec: &Value, path: &str, errs: &mut Vec<FieldError>) {
    container_errors(spec, "containers", path, errs);
    container_errors(spec, "initContainers", path, errs);
}

pub(crate) fn validate_pod(pod: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    validate_pod_spec_required(&pod["spec"], "spec", &mut errs);
    errs
}

fn has_entries(v: &Value) -> bool {
    v.as_object().is_some_and(|m| !m.is_empty())
}

/// `ValidateReplicationControllerSpec`: a non-empty flat `selector` and a `template`.
fn validate_replication_controller(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    if !has_entries(&spec["selector"]) {
        errs.push(FieldError::required("spec.selector", ""));
    }
    if spec["template"].is_null() {
        errs.push(FieldError::required("spec.template", ""));
    } else {
        validate_pod_spec_required(&spec["template"]["spec"], "spec.template.spec", &mut errs);
    }
    errs
}

/// Go's `%#v` of a decoded `metav1.LabelSelector`, which `field.Invalid` prints for the
/// empty-selector error.
fn go_label_selector(sel: &Value) -> String {
    let go_empty =
        |key: &str, nil: &str, empty: &str| if sel[key].is_null() { nil } else { empty }.to_owned();
    format!(
        "v1.LabelSelector{{MatchLabels:{}, MatchExpressions:{}}}",
        go_empty(
            "matchLabels",
            "map[string]string(nil)",
            "map[string]string{}"
        ),
        go_empty(
            "matchExpressions",
            "[]v1.LabelSelectorRequirement(nil)",
            "[]v1.LabelSelectorRequirement{}"
        ),
    )
}

/// `ValidateDaemonSetSpec`: with no selector `LabelSelectorAsSelector(nil)` matches nothing, so
/// the template labels never satisfy it; a non-null selector must match the template labels and
/// must not be empty.
fn validate_daemon_set(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let selector = &spec["selector"];
    let mut errs = Vec::new();
    let template_labels = &spec["template"]["metadata"]["labels"];
    let matches = if selector.is_null() {
        false
    } else {
        let labels: std::collections::BTreeMap<String, String> = template_labels
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect();
        match serde_json::from_value::<LabelSelector>(selector.clone()) {
            Ok(parsed) => label_selector_matches(Some(&parsed), &labels),
            Err(_) => true,
        }
    };
    if !matches {
        let labels = if has_entries(template_labels) {
            template_labels.to_string()
        } else {
            "map[string]string(nil)".to_owned()
        };
        errs.push(FieldError::invalid(
            "spec.template.metadata.labels",
            labels,
            "`selector` does not match template `labels`",
        ));
    }
    let has_terms = |k: &str| {
        selector[k].as_array().is_some_and(|a| !a.is_empty())
            || selector[k].as_object().is_some_and(|m| !m.is_empty())
    };
    if selector.is_object() && !has_terms("matchLabels") && !has_terms("matchExpressions") {
        errs.push(FieldError::invalid(
            "spec.selector",
            go_label_selector(selector),
            "empty selector is invalid for daemonset",
        ));
    }
    validate_pod_spec_required(&spec["template"]["spec"], "spec.template.spec", &mut errs);
    errs
}

/// Field errors for the kinds that embed a pod spec; `None` when `(group, plural)` is not one.
pub(crate) fn validate_embedded_pod_spec(
    group: &str,
    plural: &str,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    Some(match (group, plural) {
        ("", "replicationcontrollers") => (
            "ReplicationController",
            validate_replication_controller(obj),
        ),
        ("", "podtemplates") => {
            let mut errs = Vec::new();
            validate_pod_spec_required(&obj["template"]["spec"], "template.spec", &mut errs);
            ("PodTemplate", errs)
        }
        ("apps", "daemonsets") => ("DaemonSet", validate_daemon_set(obj)),
        ("apps", "deployments" | "replicasets" | "statefulsets") => {
            let mut errs = Vec::new();
            validate_pod_spec_required(
                &obj["spec"]["template"]["spec"],
                "spec.template.spec",
                &mut errs,
            );
            (
                match plural {
                    "deployments" => "Deployment",
                    "replicasets" => "ReplicaSet",
                    _ => "StatefulSet",
                },
                errs,
            )
        }
        _ => return None,
    })
}

/// `ValidateContainerUpdates`: an update may not change how many containers (or init
/// containers) the pod has. Init containers are only compared once the containers match.
fn container_set_errors(old_spec: &Value, new_spec: &Value) -> Vec<FieldError> {
    for key in ["containers", "initContainers"] {
        let len = |s: &Value| s[key].as_array().map_or(0, Vec::len);
        if len(old_spec) != len(new_spec) {
            return vec![FieldError::forbidden(
                &format!("spec.{key}"),
                "pod updates may not add or remove containers",
            )];
        }
    }
    Vec::new()
}

/// `ValidatePodCreate` / `ValidatePodUpdate`'s required-field errors as one 422. On update,
/// `old_spec` is the stored spec, whose container set the new pod must keep.
pub(crate) fn validate_pod_or_invalid(
    old_spec: Option<&Value>,
    pod: &Value,
) -> Result<(), crate::status::StatusError> {
    let mut errs = validate_pod(pod);
    if let Some(old_spec) = old_spec {
        errs.extend(container_set_errors(old_spec, &pod["spec"]));
    }
    if errs.is_empty() {
        return Ok(());
    }
    let name = pod["metadata"]["name"].as_str().unwrap_or_default();
    Err(crate::status::Status::invalid_fields(
        "", "Pod", name, &errs,
    ))
}
