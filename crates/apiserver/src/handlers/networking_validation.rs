//! Field validation for Service, Ingress, IngressClass, IPAddress and the address fields of
//! Endpoints and EndpointSlice, mirroring upstream
//! release-1.37 `pkg/apis/core/validation` (`validateService`) and
//! `pkg/apis/networking/validation` (`ValidateIngressSpec`, `validateIngressClassSpec`,
//! `ValidateIPAddress`). Each returns every error, like a `field.ErrorList`. On update, values
//! upstream grandfathers (Service externalIPs and source ranges, Ingress tls secretName and
//! wildcard-host rule values) stay allowed when the stored object already held an invalid one.

use super::networking_validation_format::{
    domain_prefixed_path_errors, endpoint_ip_errors, is_path_segment_name, is_valid_port_name,
    is_valid_port_num, is_wildcard_dns1123_subdomain, legacy_cidr_errors, legacy_ip_errors,
    parse_ip_sloppy,
};
use crate::cel_runtime::format::{is_dns1123_label, is_dns1123_subdomain, is_qualified_name};
use crate::field_manager::go_quote;
use crate::status::FieldError;
use serde_json::Value;

const MAX_INGRESS_CLASS_CONTROLLER: usize = 250;
const INVALID_PATH_SEQUENCES: [&str; 5] = ["//", "/./", "/../", "%2f", "%2F"];
const INVALID_PATH_SUFFIXES: [&str; 2] = ["/..", "/."];
pub(super) const LB_SOURCE_RANGES_ANNOTATION: &str =
    "service.beta.kubernetes.io/load-balancer-source-ranges";

fn invalid_each(errs: &mut Vec<FieldError>, path: &str, value: &str, msgs: Vec<String>) {
    errs.extend(
        msgs.into_iter()
            .map(|m| FieldError::invalid(path, go_quote(value), m)),
    );
}

fn is_blank(v: &Value) -> bool {
    v.as_str().is_none_or(str::is_empty)
}

fn len(v: &Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

/// Runs before defaulting and ClusterIP allocation, so a missing `type` is ClusterIP and the
/// headless marker may sit in either `clusterIP` or `clusterIPs`.
fn validate_service(obj: &Value, old: Option<&Value>) -> Vec<FieldError> {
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
            let external_name = spec["externalName"].as_str().unwrap_or_default();
            let cname = external_name.strip_suffix('.').unwrap_or(external_name);
            if cname.is_empty() {
                errs.push(FieldError::required("spec.externalName", ""));
            } else {
                invalid_each(
                    &mut errs,
                    "spec.externalName",
                    cname,
                    is_dns1123_subdomain(cname),
                );
            }
        }
        _ => {}
    }
    let ports = spec["ports"].as_array().map_or(&[][..], Vec::as_slice);
    let mut seen_names = std::collections::HashSet::new();
    for (i, port) in ports.iter().enumerate() {
        let at = format!("spec.ports[{i}]");
        let name = port["name"].as_str().unwrap_or_default();
        if ports.len() > 1 && name.is_empty() {
            errs.push(FieldError::required(&format!("{at}.name"), ""));
        } else if !name.is_empty() {
            invalid_each(
                &mut errs,
                &format!("{at}.name"),
                name,
                is_dns1123_label(name),
            );
            if !seen_names.insert(name) {
                errs.push(FieldError::duplicate(&format!("{at}.name"), go_quote(name)));
            }
        }
        let number = port["port"].as_i64().unwrap_or(0);
        for msg in is_valid_port_num(number) {
            errs.push(FieldError::invalid(&format!("{at}.port"), number, msg));
        }
        let protocol = port["protocol"].as_str().filter(|p| !p.is_empty());
        if let Some(p) = protocol.filter(|p| !matches!(*p, "TCP" | "UDP" | "SCTP")) {
            errs.push(FieldError::not_supported(
                &format!("{at}.protocol"),
                go_quote(p),
                "\"SCTP\", \"TCP\", \"UDP\"",
            ));
        }
        let target = format!("{at}.targetPort");
        match &port["targetPort"] {
            Value::String(s) if !s.is_empty() => {
                invalid_each(&mut errs, &target, s, is_valid_port_name(s));
            }
            Value::Number(n) if n.as_i64() != Some(0) => {
                let n = n.as_i64().unwrap_or(0);
                for msg in is_valid_port_num(n) {
                    errs.push(FieldError::invalid(&target, n, msg));
                }
            }
            _ => {
                for msg in is_valid_port_num(number) {
                    errs.push(FieldError::invalid(&target, number, msg));
                }
            }
        }
    }
    if let Some(affinity) = spec["sessionAffinity"].as_str().filter(|a| !a.is_empty()) {
        if !matches!(affinity, "ClientIP" | "None") {
            errs.push(FieldError::not_supported(
                "spec.sessionAffinity",
                go_quote(affinity),
                "\"ClientIP\", \"None\"",
            ));
        }
    }
    if ty == "ClusterIP" {
        for (i, port) in ports.iter().enumerate() {
            if port["nodePort"].as_i64().unwrap_or(0) != 0 {
                errs.push(FieldError::forbidden(
                    &format!("spec.ports[{i}].nodePort"),
                    "may not be used when `type` is 'ClusterIP'",
                ));
            }
        }
    }
    if !spec["allocateLoadBalancerNodePorts"].is_null() && ty != "LoadBalancer" {
        errs.push(FieldError::forbidden(
            "spec.allocateLoadBalancerNodePorts",
            "may only be used when `type` is 'LoadBalancer'",
        ));
    }
    let load_balancer_class = &spec["loadBalancerClass"];
    if ty != "LoadBalancer" {
        if !load_balancer_class.is_null() {
            errs.push(FieldError::forbidden(
                "spec.loadBalancerClass",
                "may only be used when `type` is 'LoadBalancer'",
            ));
        }
    } else if old.is_some_and(|o| {
        o["spec"]["type"].as_str() == Some("LoadBalancer")
            && o["spec"]["loadBalancerClass"] != *load_balancer_class
    }) {
        errs.push(FieldError::invalid(
            "spec.loadBalancerClass",
            load_balancer_class.as_str().map_or("null".into(), go_quote),
            "may not change once set",
        ));
    }
    if ty == "LoadBalancer" {
        if let Some(class) = load_balancer_class.as_str() {
            errs.extend(
                is_qualified_name(class)
                    .into_iter()
                    .map(|m| FieldError::invalid("spec.loadBalancerClass", go_quote(class), m)),
            );
        }
    }
    let externally_accessible = matches!(ty, "LoadBalancer" | "NodePort")
        || (ty == "ClusterIP" && len(&spec["externalIPs"]) > 0);
    let traffic_policy = spec["externalTrafficPolicy"].as_str().unwrap_or("");
    if !externally_accessible {
        if !traffic_policy.is_empty() {
            errs.push(FieldError::invalid(
                "spec.externalTrafficPolicy",
                go_quote(traffic_policy),
                "may only be set for externally-accessible services",
            ));
        }
    } else if !matches!(traffic_policy, "" | "Cluster" | "Local") {
        errs.push(FieldError::not_supported(
            "spec.externalTrafficPolicy",
            go_quote(traffic_policy),
            "\"Cluster\", \"Local\"",
        ));
    }
    let health_check_port = spec["healthCheckNodePort"].as_i64().unwrap_or(0);
    if ty == "LoadBalancer" && traffic_policy == "Local" {
        if health_check_port != 0 {
            for msg in is_valid_port_num(health_check_port) {
                errs.push(FieldError::invalid(
                    "spec.healthCheckNodePort",
                    health_check_port,
                    msg,
                ));
            }
        }
    } else if health_check_port != 0 {
        errs.push(FieldError::invalid(
            "spec.healthCheckNodePort",
            health_check_port,
            "may only be set when `type` is 'LoadBalancer' and `externalTrafficPolicy` is 'Local'",
        ));
    }
    let old_strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .map(|s| s.as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let old_spec = old.map(|o| &o["spec"]);
    let existing_ips = old_spec.map_or_else(Vec::new, |s| old_strings(&s["externalIPs"]));
    let existing_ips: Vec<&str> = existing_ips.iter().map(String::as_str).collect();
    for (i, ip) in spec["externalIPs"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .enumerate()
    {
        let at = format!("spec.externalIPs[{i}]");
        let ip = ip.as_str().unwrap_or_default();
        let legacy = legacy_ip_errors(&at, ip, &existing_ips);
        errs.extend(if legacy.is_empty() {
            endpoint_ip_errors(&at, ip)
        } else {
            legacy
        });
    }
    let ranges = spec["loadBalancerSourceRanges"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let annotation = obj["metadata"]["annotations"][LB_SOURCE_RANGES_ANNOTATION].as_str();
    if !ranges.is_empty() {
        if ty != "LoadBalancer" {
            errs.push(FieldError::forbidden(
                "spec.LoadBalancerSourceRanges",
                "may only be used when `type` is 'LoadBalancer'",
            ));
        }
        let existing =
            old_spec.map_or_else(Vec::new, |s| old_strings(&s["loadBalancerSourceRanges"]));
        let existing: Vec<&str> = existing.iter().map(|s| s.trim()).collect();
        for (i, range) in ranges.iter().enumerate() {
            let range = range.as_str().unwrap_or_default().trim();
            errs.extend(legacy_cidr_errors(
                &format!("spec.LoadBalancerSourceRanges[{i}]"),
                range,
                &existing,
            ));
        }
    } else if let Some(val) = annotation {
        let at = format!("metadata.annotations[{LB_SOURCE_RANGES_ANNOTATION}]");
        if ty != "LoadBalancer" {
            errs.push(FieldError::forbidden(
                &at,
                "may only be used when `type` is 'LoadBalancer'",
            ));
        }
        let unchanged = old.is_some_and(|o| {
            o["metadata"]["annotations"][LB_SOURCE_RANGES_ANNOTATION].as_str() == Some(val)
        });
        let val = val.trim();
        if !unchanged && !val.is_empty() {
            for cidr in val.split(',') {
                errs.extend(legacy_cidr_errors(&at, cidr.trim(), &[]));
            }
        }
    }
    errs
}

/// Upstream's `dropTypeDependentFields`: fields a type change makes meaningless are wiped when
/// the same request did not also change them (a changed one stays and validation rejects it).
/// Runs before validation and allocation, so the dropped clusterIPs, nodePorts and
/// healthCheckNodePort are released by the allocation step.
pub(crate) fn drop_type_dependent_fields(old_spec: &Value, spec: &mut Value) {
    let ty = |s: &Value| {
        s["type"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or("ClusterIP")
            .to_owned()
    };
    let (old_ty, new_ty) = (ty(old_spec), ty(spec));
    if old_ty != "ExternalName" && new_ty == "ExternalName" {
        let unchanged: Vec<&str> = ["clusterIP", "clusterIPs", "ipFamilies", "ipFamilyPolicy"]
            .into_iter()
            .filter(|k| old_spec[*k] == spec[*k])
            .collect();
        let drop_ips = unchanged.contains(&"clusterIP") && unchanged.contains(&"clusterIPs");
        for key in ["clusterIP", "clusterIPs"] {
            if drop_ips {
                clear(spec, key);
            }
        }
        for key in ["ipFamilies", "ipFamilyPolicy"] {
            if unchanged.contains(&key) {
                clear(spec, key);
            }
        }
    }

    let needs_node_port = |t: &str| matches!(t, "NodePort" | "LoadBalancer");
    if needs_node_port(&old_ty) && !needs_node_port(&new_ty) {
        let node_ports = |s: &Value| -> std::collections::BTreeSet<i64> {
            s["ports"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["nodePort"].as_i64().filter(|&n| n != 0))
                .collect()
        };
        if node_ports(spec).is_subset(&node_ports(old_spec)) {
            for p in crate::util::array_mut(spec, "ports").into_iter().flatten() {
                if let Some(o) = p.as_object_mut() {
                    o.remove("nodePort");
                }
            }
        }
    }

    let needs_health_check = |s: &Value, t: &str| {
        t == "LoadBalancer" && s["externalTrafficPolicy"].as_str() == Some("Local")
    };
    let health_check_port = |s: &Value| s["healthCheckNodePort"].as_i64().unwrap_or(0);
    if needs_health_check(old_spec, &old_ty)
        && !needs_health_check(spec, &new_ty)
        && health_check_port(old_spec) == health_check_port(spec)
    {
        clear(spec, "healthCheckNodePort");
    }

    if old_ty == "LoadBalancer"
        && new_ty != "LoadBalancer"
        && !spec["allocateLoadBalancerNodePorts"].is_null()
        && old_spec["allocateLoadBalancerNodePorts"] == spec["allocateLoadBalancerNodePorts"]
    {
        clear(spec, "allocateLoadBalancerNodePorts");
    }

    if old_ty == "LoadBalancer"
        && new_ty != "LoadBalancer"
        && old_spec["loadBalancerClass"] == spec["loadBalancerClass"]
    {
        clear(spec, "loadBalancerClass");
    }

    let externally_accessible = |s: &Value, t: &str| {
        matches!(t, "LoadBalancer" | "NodePort") || (t == "ClusterIP" && len(&s["externalIPs"]) > 0)
    };
    let traffic_policy = |s: &Value| s["externalTrafficPolicy"].as_str().unwrap_or("").to_owned();
    if externally_accessible(old_spec, &old_ty)
        && !externally_accessible(spec, &new_ty)
        && traffic_policy(old_spec) == traffic_policy(spec)
    {
        clear(spec, "externalTrafficPolicy");
    }
}

fn clear(spec: &mut Value, key: &str) {
    if let Some(o) = spec.as_object_mut() {
        o.remove(key);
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
            let at = format!("{path}.resource");
            if let Some(group) = resource["apiGroup"].as_str() {
                invalid_each(
                    errs,
                    &format!("{at}.apiGroup"),
                    group,
                    is_dns1123_subdomain(group),
                );
            }
            path_segment_or_required(errs, &format!("{at}.kind"), &resource["kind"]);
            path_segment_or_required(errs, &format!("{at}.name"), &resource["name"]);
        }
        (true, false) => {
            let name = service["name"].as_str().unwrap_or_default();
            if name.is_empty() {
                errs.push(FieldError::required(&format!("{path}.service.name"), ""));
            } else {
                invalid_each(
                    errs,
                    &format!("{path}.service.name"),
                    name,
                    is_dns1123_label(name),
                );
            }
            let port = &service["port"];
            let port_name = port["name"].as_str().unwrap_or_default();
            let number = port["number"].as_i64().unwrap_or(0);
            if !port_name.is_empty() && number != 0 {
                errs.push(FieldError::invalid(
                    path,
                    "\"\"",
                    "cannot set both port name & port number",
                ));
            } else if !port_name.is_empty() {
                let at = format!("{path}.service.port.name");
                invalid_each(errs, &at, port_name, is_valid_port_name(port_name));
            } else if number != 0 {
                for msg in is_valid_port_num(number) {
                    errs.push(FieldError::invalid(
                        &format!("{path}.service.port.number"),
                        number,
                        msg,
                    ));
                }
            } else {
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

fn path_segment_or_required(errs: &mut Vec<FieldError>, path: &str, v: &Value) {
    match v.as_str().unwrap_or_default() {
        "" => errs.push(FieldError::required(path, "")),
        s => invalid_each(errs, path, s, is_path_segment_name(s)),
    }
}

/// `validateIngressRuleValue`.
fn ingress_rule_value_errors(rule: &Value, i: usize, errs: &mut Vec<FieldError>) {
    let http = &rule["http"];
    if http.is_null() {
        return;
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
            Some("Exact" | "Prefix") => {
                let at = format!("{p_path}.path");
                if !path.starts_with('/') {
                    errs.push(FieldError::invalid(
                        &at,
                        go_quote(path),
                        "must be an absolute path",
                    ));
                }
                for seq in INVALID_PATH_SEQUENCES.iter().filter(|s| path.contains(**s)) {
                    errs.push(FieldError::invalid(
                        &at,
                        go_quote(path),
                        format!("must not contain '{seq}'"),
                    ));
                }
                for suffix in INVALID_PATH_SUFFIXES.iter().filter(|s| path.ends_with(**s)) {
                    errs.push(FieldError::invalid(
                        &at,
                        go_quote(path),
                        format!("cannot end with '{suffix}'"),
                    ));
                }
            }
            Some("ImplementationSpecific") if !path.is_empty() && !path.starts_with('/') => {
                errs.push(FieldError::invalid(
                    &format!("{p_path}.path"),
                    go_quote(path),
                    "must be an absolute path",
                ));
            }
            Some("ImplementationSpecific") => {}
            Some(other) => errs.push(FieldError::not_supported(
                &format!("{p_path}.pathType"),
                go_quote(other),
                "\"Exact\", \"ImplementationSpecific\", \"Prefix\"",
            )),
        }
        ingress_backend_errors(&p["backend"], &format!("{p_path}.backend"), errs);
    }
}

/// `ValidateIngressSpec`.
fn validate_ingress(obj: &Value, old: Option<&Value>) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    let old_spec = old.map(|o| &o["spec"]);
    let allow_invalid_secret_name = old_spec.is_some_and(|s| {
        s["tls"].as_array().into_iter().flatten().any(|t| {
            t["secretName"]
                .as_str()
                .is_some_and(|n| !n.is_empty() && !is_dns1123_subdomain(n).is_empty())
        })
    });
    let allow_invalid_wildcard_host_rule = old_spec.is_some_and(|s| {
        s["rules"].as_array().into_iter().flatten().any(|r| {
            r["host"].as_str().is_some_and(|h| h.contains('*')) && {
                let mut e = Vec::new();
                ingress_rule_value_errors(r, 0, &mut e);
                !e.is_empty()
            }
        })
    });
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
        if let Some(host) = rule["host"].as_str().filter(|h| !h.is_empty()) {
            let at = format!("spec.rules[{i}].host");
            if parse_ip_sloppy(host).is_some() {
                errs.push(FieldError::invalid(
                    &at,
                    go_quote(host),
                    "must be a DNS name, not an IP address",
                ));
            }
            invalid_each(&mut errs, &at, host, host_errors(host));
        }
        let wildcard_host = rule["host"].as_str().is_some_and(|h| h.contains('*'));
        if !(wildcard_host && allow_invalid_wildcard_host_rule) {
            ingress_rule_value_errors(rule, i, &mut errs);
        }
    }
    for (i, tls) in spec["tls"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .enumerate()
    {
        for (j, host) in tls["hosts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .enumerate()
        {
            let host = host.as_str().unwrap_or_default();
            invalid_each(
                &mut errs,
                &format!("spec.tls[{i}].hosts[{j}]"),
                host,
                host_errors(host),
            );
        }
        if let Some(secret) = tls["secretName"]
            .as_str()
            .filter(|s| !allow_invalid_secret_name && !s.is_empty())
        {
            invalid_each(
                &mut errs,
                &format!("spec.tls[{i}].secretName"),
                secret,
                is_dns1123_subdomain(secret),
            );
        }
    }
    if let Some(class) = spec["ingressClassName"].as_str() {
        invalid_each(
            &mut errs,
            "spec.ingressClassName",
            class,
            is_dns1123_subdomain(class),
        );
    }
    errs
}

/// Wildcard hosts (`*.example.com`) take the wildcard rule, everything else the subdomain rule.
fn host_errors(host: &str) -> Vec<String> {
    if host.contains('*') {
        is_wildcard_dns1123_subdomain(host)
    } else {
        is_dns1123_subdomain(host)
    }
}

/// `validateIngressClassSpec`.
fn validate_ingress_class(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    let controller = spec["controller"].as_str().unwrap_or_default();
    if controller.len() > MAX_INGRESS_CLASS_CONTROLLER {
        errs.push(FieldError::too_long(
            "spec.controller",
            MAX_INGRESS_CLASS_CONTROLLER,
        ));
    }
    errs.extend(domain_prefixed_path_errors("spec.controller", controller));
    let params = &spec["parameters"];
    if !params.is_null() {
        if let Some(group) = params["apiGroup"].as_str() {
            invalid_each(
                &mut errs,
                "spec.parameters.apiGroup",
                group,
                is_dns1123_subdomain(group),
            );
        }
        path_segment_or_required(&mut errs, "spec.parameters.kind", &params["kind"]);
        path_segment_or_required(&mut errs, "spec.parameters.name", &params["name"]);
        let namespace = &params["namespace"];
        match params["scope"].as_str().unwrap_or("Cluster") {
            "Namespace" => match namespace.as_str() {
                None => errs.push(FieldError::required(
                    "spec.parameters.namespace",
                    "`parameters.scope` is set to 'Namespace'",
                )),
                Some(ns) => invalid_each(
                    &mut errs,
                    "spec.parameters.namespace",
                    ns,
                    is_dns1123_label(ns),
                ),
            },
            "Cluster" => {
                if !namespace.is_null() {
                    errs.push(FieldError::forbidden(
                        "spec.parameters.namespace",
                        "`parameters.scope` is set to 'Cluster'",
                    ));
                }
            }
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
    if let Some(group) = parent["group"].as_str().filter(|g| !g.is_empty()) {
        invalid_each(
            &mut errs,
            "spec.parentRef.group",
            group,
            is_dns1123_subdomain(group),
        );
    }
    path_segment_or_required(&mut errs, "spec.parentRef.resource", &parent["resource"]);
    path_segment_or_required(&mut errs, "spec.parentRef.name", &parent["name"]);
    if let Some(ns) = parent["namespace"].as_str().filter(|n| !n.is_empty()) {
        invalid_each(
            &mut errs,
            "spec.parentRef.namespace",
            ns,
            is_path_segment_name(ns),
        );
    }
    errs
}

/// `validateEndpointSubsets` address checks: `validateEndpointAddress` runs the legacy IP check
/// and `ValidateEndpointIP` unconditionally.
fn validate_endpoints(obj: &Value, old: Option<&Value>) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let subsets = obj["subsets"].as_array().map_or(&[][..], Vec::as_slice);
    for (i, subset) in subsets.iter().enumerate() {
        for list in ["addresses", "notReadyAddresses"] {
            let addrs = subset[list].as_array().map_or(&[][..], Vec::as_slice);
            for (j, addr) in addrs.iter().enumerate() {
                let at = format!("subsets[{i}].{list}[{j}].ip");
                let ip = addr["ip"].as_str().unwrap_or_default();
                errs.extend(legacy_ip_errors(&at, ip, &[]));
                errs.extend(endpoint_ip_errors(&at, ip));
            }
        }
    }
    if old.is_some_and(|o| o["subsets"] == obj["subsets"]) {
        errs.clear();
    }
    errs
}

/// `validateEndpoints` address checks; FQDN and unknown address types are not IP-checked.
fn validate_endpoint_slice(obj: &Value, old: Option<&Value>) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let want_v4 = match obj["addressType"].as_str() {
        Some("IPv4") => true,
        Some("IPv6") => false,
        _ => return errs,
    };
    let endpoints = obj["endpoints"].as_array().map_or(&[][..], Vec::as_slice);
    for (i, endpoint) in endpoints.iter().enumerate() {
        let list_path = format!("endpoints[{i}].addresses");
        let addrs = endpoint["addresses"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        for (j, addr) in addrs.iter().enumerate() {
            let at = format!("{list_path}[{j}]");
            let addr = addr.as_str().unwrap_or_default();
            let legacy = legacy_ip_errors(&at, addr, &[]);
            if !legacy.is_empty() {
                errs.extend(legacy);
                continue;
            }
            let is_v4 = parse_ip_sloppy(addr).is_some_and(|ip| ip.is_ipv4());
            if is_v4 != want_v4 {
                let family = if want_v4 { "IPv4" } else { "IPv6" };
                errs.push(FieldError::invalid(
                    &list_path,
                    go_quote(addr),
                    format!("must be an {family} address"),
                ));
            }
            errs.extend(endpoint_ip_errors(&at, addr));
        }
    }
    if old.is_some_and(|o| o["endpoints"] == obj["endpoints"]) {
        errs.clear();
    }
    errs
}

/// Field errors for the kinds validated here; `None` when `(group, plural)` is not one.
pub(crate) fn validate(
    group: &str,
    plural: &str,
    old: Option<&Value>,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    Some(match (group, plural) {
        ("", "services") => ("Service", validate_service(obj, old)),
        ("networking.k8s.io", "ingresses") => ("Ingress", validate_ingress(obj, old)),
        ("networking.k8s.io", "ingressclasses") => ("IngressClass", validate_ingress_class(obj)),
        ("networking.k8s.io", "ipaddresses") => ("IPAddress", validate_ip_address(obj)),
        ("", "endpoints") => ("Endpoints", validate_endpoints(obj, old)),
        ("discovery.k8s.io", "endpointslices") => {
            ("EndpointSlice", validate_endpoint_slice(obj, old))
        }
        _ => return None,
    })
}
