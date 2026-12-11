//! Required-field validation for Service, Ingress, IngressClass and IPAddress, mirroring
//! upstream release-1.37 `pkg/apis/core/validation` (`validateService`) and
//! `pkg/apis/networking/validation` (`ValidateIngressSpec`, `validateIngressClassSpec`,
//! `ValidateIPAddress`). Each returns every error, like a `field.ErrorList`. Format checks
//! (DNS names, path syntax, port names) are not ported.

use crate::field_manager::go_quote;
use crate::status::FieldError;
use serde_json::Value;

fn is_blank(v: &Value) -> bool {
    v.as_str().is_none_or(str::is_empty)
}

fn len(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

/// Runs before defaulting and ClusterIP allocation, so a missing `type` is ClusterIP and the
/// headless marker may sit in either `clusterIP` or `clusterIPs`.
fn validate_service(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    let ty = spec["type"].as_str().filter(|t| !t.is_empty());
    let ty = ty.unwrap_or("ClusterIP");
    let cluster_ips = &spec["clusterIPs"];
    let headless = if len(cluster_ips) > 0 {
        len(cluster_ips) == 1 && cluster_ips[0] == "None"
    } else {
        spec["clusterIP"] == "None"
    };
    if len(&spec["ports"]) == 0 && !headless && ty != "ExternalName" {
        errs.push(FieldError::required("spec.ports", ""));
    }
    match ty {
        "LoadBalancer" | "NodePort" if headless => errs.push(FieldError::invalid(
            "spec.clusterIPs[0]",
            "\"None\"",
            format!("may not be set to 'None' for {ty} services"),
        )),
        "ExternalName" => {
            if len(cluster_ips) > 0 || !is_blank(&spec["clusterIP"]) {
                errs.push(FieldError::forbidden(
                    "spec.clusterIPs",
                    "may not be set for ExternalName services",
                ));
            }
            if len(&spec["ipFamilies"]) > 0 {
                errs.push(FieldError::forbidden(
                    "spec.ipFamilies",
                    "may not be set for ExternalName services",
                ));
            }
            if !spec["ipFamilyPolicy"].is_null() {
                errs.push(FieldError::forbidden(
                    "spec.ipFamilyPolicy",
                    "may not be set for ExternalName services",
                ));
            }
            if spec["externalName"]
                .as_str()
                .is_none_or(|n| n.trim_end_matches('.').is_empty())
            {
                errs.push(FieldError::required("spec.externalName", ""));
            }
        }
        _ => {}
    }
    let ports = spec["ports"].as_array().map_or(&[][..], Vec::as_slice);
    for (i, port) in ports.iter().enumerate() {
        let at = format!("spec.ports[{i}]");
        if ports.len() > 1 && is_blank(&port["name"]) {
            errs.push(FieldError::required(&format!("{at}.name"), ""));
        }
        let number = port["port"].as_i64().unwrap_or(0);
        if !(1..=65535).contains(&number) {
            errs.push(FieldError::invalid(
                &format!("{at}.port"),
                number,
                "must be between 1 and 65535, inclusive",
            ));
        }
    }
    errs
}

/// Upstream's `dropTypeDependentFields`, for the part that must run before validation: a
/// Service moved to ExternalName loses the ClusterIP-family fields it was allocated, unless the
/// same request also changed them (which validation then rejects).
pub(crate) fn drop_external_name_ip_fields(old_spec: &Value, spec: &mut Value) {
    let ty = |s: &Value| {
        s["type"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or("ClusterIP")
            .to_owned()
    };
    if ty(spec) != "ExternalName" || ty(old_spec) == "ExternalName" {
        return;
    }
    let unchanged: Vec<&str> = ["clusterIP", "clusterIPs", "ipFamilies", "ipFamilyPolicy"]
        .into_iter()
        .filter(|k| old_spec[*k] == spec[*k])
        .collect();
    let drop_ips = unchanged.contains(&"clusterIP") && unchanged.contains(&"clusterIPs");
    for key in ["clusterIP", "clusterIPs"] {
        if drop_ips {
            spec[key] = Value::Null;
        }
    }
    for key in ["ipFamilies", "ipFamilyPolicy"] {
        if unchanged.contains(&key) {
            spec[key] = Value::Null;
        }
    }
}

/// `validateIngressBackend`.
fn ingress_backend_errors(backend: &Value, path: &str, errs: &mut Vec<FieldError>) {
    let resource = &backend["resource"];
    let service = &backend["service"];
    match (resource.is_null(), service.is_null()) {
        (false, false) => errs.push(FieldError::invalid(
            path,
            "\"\"",
            "cannot set both resource and service backends",
        )),
        (false, true) => {
            if is_blank(&resource["kind"]) {
                errs.push(FieldError::required(&format!("{path}.resource.kind"), ""));
            }
            if is_blank(&resource["name"]) {
                errs.push(FieldError::required(&format!("{path}.resource.name"), ""));
            }
        }
        (true, false) => {
            if is_blank(&service["name"]) {
                errs.push(FieldError::required(&format!("{path}.service.name"), ""));
            }
            let port = &service["port"];
            let has_name = !is_blank(&port["name"]);
            let number = port["number"].as_i64().unwrap_or(0);
            if has_name && number != 0 {
                errs.push(FieldError::invalid(
                    path,
                    "\"\"",
                    "cannot set both port name & port number",
                ));
            } else if !has_name && number != 0 {
                if !(1..=65535).contains(&number) {
                    errs.push(FieldError::invalid(
                        &format!("{path}.service.port.number"),
                        number,
                        "must be between 1 and 65535, inclusive",
                    ));
                }
            } else if !has_name {
                errs.push(FieldError::required(
                    path,
                    "port name or number is required",
                ));
            }
        }
        (true, true) => errs.push(FieldError::invalid(
            path,
            "\"\"",
            "resource or service backend is required",
        )),
    }
}

/// `ValidateIngressSpec`.
fn validate_ingress(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    let rules = spec["rules"].as_array().map_or(&[][..], Vec::as_slice);
    if rules.is_empty() && spec["defaultBackend"].is_null() {
        let shown = if spec["rules"].is_array() {
            "[]networking.IngressRule{}"
        } else {
            "[]networking.IngressRule(nil)"
        };
        errs.push(FieldError::invalid(
            "spec",
            shown,
            "either `defaultBackend` or `rules` must be specified",
        ));
    }
    if !spec["defaultBackend"].is_null() {
        ingress_backend_errors(&spec["defaultBackend"], "spec.defaultBackend", &mut errs);
    }
    for (i, rule) in rules.iter().enumerate() {
        let http = &rule["http"];
        if http.is_null() {
            continue;
        }
        let http_path = format!("spec.rules[{i}].http");
        let paths = http["paths"].as_array().map_or(&[][..], Vec::as_slice);
        if paths.is_empty() {
            errs.push(FieldError::required(&format!("{http_path}.paths"), ""));
        }
        for (j, p) in paths.iter().enumerate() {
            let p_path = format!("{http_path}.paths[{j}]");
            let path = p["path"].as_str().unwrap_or_default();
            match p["pathType"].as_str() {
                None => {
                    errs.push(FieldError::required(
                        &format!("{p_path}.pathType"),
                        "pathType must be specified",
                    ));
                    continue;
                }
                Some("Exact" | "Prefix") if !path.starts_with('/') => {
                    errs.push(FieldError::invalid(
                        &format!("{p_path}.path"),
                        go_quote(path),
                        "must be an absolute path",
                    ));
                }
                Some("ImplementationSpecific") if !path.is_empty() && !path.starts_with('/') => {
                    errs.push(FieldError::invalid(
                        &format!("{p_path}.path"),
                        go_quote(path),
                        "must be an absolute path",
                    ));
                }
                Some("Exact" | "Prefix" | "ImplementationSpecific") => {}
                Some(other) => errs.push(FieldError::not_supported(
                    &format!("{p_path}.pathType"),
                    go_quote(other),
                    "\"Exact\", \"ImplementationSpecific\", \"Prefix\"",
                )),
            }
            ingress_backend_errors(&p["backend"], &format!("{p_path}.backend"), &mut errs);
        }
    }
    errs
}

/// `validateIngressClassSpec`: `IsDomainPrefixedPath` requires a non-empty `controller`.
fn validate_ingress_class(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    if is_blank(&spec["controller"]) {
        errs.push(FieldError::required("spec.controller", ""));
    }
    let params = &spec["parameters"];
    if !params.is_null() {
        if is_blank(&params["kind"]) {
            errs.push(FieldError::required("spec.parameters.kind", ""));
        }
        if is_blank(&params["name"]) {
            errs.push(FieldError::required("spec.parameters.name", ""));
        }
        let namespace = &params["namespace"];
        match params["scope"].as_str().unwrap_or("Cluster") {
            "Namespace" if namespace.is_null() => errs.push(FieldError::required(
                "spec.parameters.namespace",
                "`parameters.scope` is set to 'Namespace'",
            )),
            "Cluster" if !namespace.is_null() => errs.push(FieldError::forbidden(
                "spec.parameters.namespace",
                "`parameters.scope` is set to 'Cluster'",
            )),
            "Namespace" | "Cluster" => {}
            other => errs.push(FieldError::not_supported(
                "spec.parameters.scope",
                go_quote(other),
                "\"Cluster\", \"Namespace\"",
            )),
        }
    }
    errs
}

/// `validateIPAddressParentReference`.
fn validate_ip_address(obj: &Value) -> Vec<FieldError> {
    let parent = &obj["spec"]["parentRef"];
    let mut errs = Vec::new();
    if parent.is_null() {
        errs.push(FieldError::required("spec.parentRef", ""));
        return errs;
    }
    if is_blank(&parent["resource"]) {
        errs.push(FieldError::required("spec.parentRef.resource", ""));
    }
    if is_blank(&parent["name"]) {
        errs.push(FieldError::required("spec.parentRef.name", ""));
    }
    errs
}

/// Field errors for the kinds validated here; `None` when `(group, plural)` is not one.
pub(crate) fn validate(
    group: &str,
    plural: &str,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    Some(match (group, plural) {
        ("", "services") => ("Service", validate_service(obj)),
        ("networking.k8s.io", "ingresses") => ("Ingress", validate_ingress(obj)),
        ("networking.k8s.io", "ingressclasses") => ("IngressClass", validate_ingress_class(obj)),
        ("networking.k8s.io", "ipaddresses") => ("IPAddress", validate_ip_address(obj)),
        _ => return None,
    })
}
