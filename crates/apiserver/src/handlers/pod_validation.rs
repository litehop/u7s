//! Required-field validation for pods and the pod templates embedded in controllers, mirroring
//! upstream `pkg/apis/core/validation` (release-1.37): `ValidatePodSpec` -> `validateContainers` /
//! `validateInitContainers` (`validateContainerCommon`: `name` and `image` required),
//! `ValidateReplicationControllerSpec` and `ValidatePodTemplateSpecForRC`, and the DaemonSet
//! selector/template rules. Each returns every error, like a `field.ErrorList`.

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

/// `ValidateDaemonSetSpec`: with no selector `LabelSelectorAsSelector(nil)` matches nothing, so
/// the template labels never satisfy it.
fn validate_daemon_set(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    if spec["selector"].is_null() {
        let labels = if has_entries(&spec["template"]["metadata"]["labels"]) {
            spec["template"]["metadata"]["labels"].to_string()
        } else {
            "map[string]string(nil)".to_owned()
        };
        errs.push(FieldError::invalid(
            "spec.template.metadata.labels",
            labels,
            "`selector` does not match template `labels`",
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
        _ => return None,
    })
}

/// `ValidatePodCreate` / `ValidatePodUpdate`'s required-field errors as one 422.
pub(crate) fn validate_pod_or_invalid(pod: &Value) -> Result<(), crate::status::StatusError> {
    let errs = validate_pod(pod);
    if errs.is_empty() {
        return Ok(());
    }
    let name = pod["metadata"]["name"].as_str().unwrap_or_default();
    Err(crate::status::Status::invalid_fields(
        "", "Pod", name, &errs,
    ))
}
