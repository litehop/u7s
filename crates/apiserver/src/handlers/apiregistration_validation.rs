//! Validation for APIService, mirroring upstream release-1.37 kube-aggregator
//! `apiregistration/validation` (`ValidateAPIService`; `ValidateAPIServiceUpdate` re-runs it).
//! Returns every error, like a `field.ErrorList`. An omitted `service.port` is 443, as v1
//! defaulting makes it upstream.

use super::networking_validation_format::{is_path_segment_name, is_valid_port_num};
use crate::cel_runtime::format::{is_dns1035_label, is_dns1123_subdomain};
use crate::field_manager::go_quote;
use crate::status::FieldError;
use base64::Engine as _;
use serde_json::Value;

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn ca_bundle_len(spec: &Value) -> usize {
    let encoded = text(&spec["caBundle"]);
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_or(encoded.len(), |b| b.len())
}

fn validate_api_service(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let (group, version) = (text(&spec["group"]), text(&spec["version"]));
    let required_name = format!("{version}.{group}");
    let name = text(&obj["metadata"]["name"]);
    let mut errs = Vec::new();

    let mut name_msgs = is_path_segment_name(name);
    if name_msgs.is_empty() && name != required_name {
        name_msgs.push(format!(
            "must be `spec.version+\".\"+spec.group`: {}",
            go_quote(&required_name)
        ));
    }
    errs.extend(
        name_msgs
            .into_iter()
            .map(|m| FieldError::invalid("metadata.name", go_quote(name), m)),
    );

    if group.is_empty() && version != "v1" {
        errs.push(FieldError::required(
            "spec.group",
            "only v1 may have an empty group and it better be legacy kube",
        ));
    }
    if !group.is_empty() {
        errs.extend(
            is_dns1123_subdomain(group)
                .into_iter()
                .map(|m| FieldError::invalid("spec.group", go_quote(group), m)),
        );
    }
    errs.extend(
        is_dns1035_label(version)
            .into_iter()
            .map(|m| FieldError::invalid("spec.version", go_quote(version), m)),
    );

    let group_priority = spec["groupPriorityMinimum"].as_i64().unwrap_or(0);
    if group_priority <= 0 || group_priority > 20000 {
        errs.push(FieldError::invalid(
            "spec.groupPriorityMinimum",
            group_priority,
            "must be positive and less than 20000",
        ));
    }
    let version_priority = spec["versionPriority"].as_i64().unwrap_or(0);
    if version_priority <= 0 || version_priority > 1000 {
        errs.push(FieldError::invalid(
            "spec.versionPriority",
            version_priority,
            "must be positive and less than 1000",
        ));
    }

    let ca_bytes = ca_bundle_len(spec);
    let insecure = spec["insecureSkipTLSVerify"] == true;
    let service = &spec["service"];
    if service.is_null() {
        if ca_bytes != 0 {
            errs.push(FieldError::invalid(
                "spec.caBundle",
                go_quote(&format!("{ca_bytes} bytes")),
                "local APIServices may not have a caBundle",
            ));
        }
        if insecure {
            errs.push(FieldError::invalid(
                "spec.insecureSkipTLSVerify",
                true,
                "local APIServices may not have insecureSkipTLSVerify",
            ));
        }
        return errs;
    }

    if text(&service["namespace"]).is_empty() {
        errs.push(FieldError::required("spec.service.namespace", ""));
    }
    if text(&service["name"]).is_empty() {
        errs.push(FieldError::required("spec.service.name", ""));
    }
    let port = service["port"].as_i64().unwrap_or(443);
    let port_errs = is_valid_port_num(port);
    if !port_errs.is_empty() {
        errs.push(FieldError::invalid(
            "spec.service.port",
            port,
            format!("port is not valid: {}", port_errs.join(", ")),
        ));
    }
    if insecure && ca_bytes > 0 {
        errs.push(FieldError::invalid(
            "spec.insecureSkipTLSVerify",
            true,
            "may not be true if caBundle is present",
        ));
    }
    errs
}

/// Field errors for the kinds validated here; `None` when `(group, plural)` is not one.
pub(crate) fn validate(
    group: &str,
    plural: &str,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    match (group, plural) {
        ("apiregistration.k8s.io", "apiservices") => {
            Some(("APIService", validate_api_service(obj)))
        }
        _ => None,
    }
}
