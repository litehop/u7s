//! Upstream's per-kind `/status` `ValidateUpdate` (`pkg/registry/<group>/<kind>/strategy.go`,
//! release-1.37), run on the object a status write would persist: stored spec, new status.
//!
//! Each validator ports the status checks of the matching `Validate<Kind>StatusUpdate`; the
//! `ValidateObjectMetaUpdate` part is `super::status::merge_incoming_metadata`. Checks that
//! depend on feature gates or deep spec cross-references (container state transitions, DRA
//! device status) are not ported, so this is never stricter than upstream.

use super::certificates::is_dns1123_subdomain;
use crate::status::FieldError;
use serde_json::Value;
use std::net::IpAddr;

/// Field errors upstream's status `ValidateUpdate` returns for `new` (the object to persist)
/// against `old`, apart from the ObjectMeta update checks.
pub(crate) fn validate_status_update(
    group: &str,
    kind: &str,
    old: &Value,
    new: &Value,
) -> Vec<FieldError> {
    let (os, ns) = (&old["status"], &new["status"]);
    match (group, kind) {
        ("", "Pod") => pod(old, new),
        ("", "Node") => node(ns),
        ("", "Namespace") => namespace(new),
        ("", "PersistentVolumeClaim") => pvc(new),
        ("", "Service") => service(old, new),
        ("", "ResourceQuota") => resource_quota(ns),
        ("apps", "Deployment") => deployment(os, ns),
        ("apps", "ReplicaSet") => replica_set(ns),
        ("apps", "StatefulSet") => stateful_set(os, ns),
        ("apps", "DaemonSet") => daemon_set(os, ns),
        ("autoscaling", "HorizontalPodAutoscaler") => hpa(ns),
        ("networking.k8s.io", "Ingress") => load_balancer_ingress(
            "status.loadBalancer.ingress",
            &os["loadBalancer"]["ingress"],
            &ns["loadBalancer"]["ingress"],
            false,
        ),
        ("policy", "PodDisruptionBudget") => pdb(ns),
        ("flowcontrol.apiserver.k8s.io", _) => flowcontrol_conditions(ns),
        ("apiregistration.k8s.io", "APIService") => api_service_conditions(ns),
        ("admissionregistration.k8s.io", "ValidatingAdmissionPolicy") => {
            let mut errs = Vec::new();
            for (i, w) in items(&ns["typeChecking"]["expressionWarnings"])
                .iter()
                .enumerate()
            {
                let at = format!("status.typeChecking.expressionWarnings[{i}]");
                if str_of(&w["warning"]).is_empty() {
                    errs.push(FieldError::required(&format!("{at}.warning"), ""));
                }
                if str_of(&w["fieldRef"]).trim().is_empty() {
                    errs.push(FieldError::required(&format!("{at}.fieldRef"), ""));
                }
            }
            errs.extend(metav1_conditions("status.conditions", &ns["conditions"]));
            errs
        }
        ("resource.k8s.io", "ResourceClaim") => resource_claim(old, new),
        _ => Vec::new(),
    }
}

fn items(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn str_of(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn quoted(s: &str) -> String {
    format!("\"{s}\"")
}

fn nonneg(errs: &mut Vec<FieldError>, status: &Value, key: &str, path: &str) {
    if let Some(n) = status[key].as_i64().filter(|n| *n < 0) {
        errs.push(FieldError::invalid(
            &format!("{path}.{key}"),
            n,
            "must be greater than or equal to 0",
        ));
    }
}

fn not_greater(
    errs: &mut Vec<FieldError>,
    status: &Value,
    key: &str,
    limit_key: &str,
    detail: &str,
) {
    if int(&status[key]) > int(&status[limit_key]) {
        errs.push(FieldError::invalid(
            &format!("status.{key}"),
            int(&status[key]),
            detail,
        ));
    }
}

fn not_decremented(errs: &mut Vec<FieldError>, os: &Value, ns: &Value) {
    if let Some(old) = os["collisionCount"].as_i64() {
        if int(&ns["collisionCount"]) < old {
            errs.push(FieldError::invalid(
                "status.collisionCount",
                int(&ns["collisionCount"]),
                "cannot be decremented",
            ));
        }
    }
}

fn deployment(os: &Value, ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    for k in [
        "observedGeneration",
        "replicas",
        "updatedReplicas",
        "readyReplicas",
        "availableReplicas",
        "unavailableReplicas",
        "terminatingReplicas",
        "collisionCount",
    ] {
        nonneg(&mut errs, ns, k, "status");
    }
    let msg = "cannot be greater than status.replicas";
    not_greater(&mut errs, ns, "updatedReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "readyReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "availableReplicas", "replicas", msg);
    not_greater(
        &mut errs,
        ns,
        "availableReplicas",
        "readyReplicas",
        "cannot be greater than readyReplicas",
    );
    not_decremented(&mut errs, os, ns);
    errs
}

fn replica_set(ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    for k in [
        "replicas",
        "fullyLabeledReplicas",
        "readyReplicas",
        "availableReplicas",
        "observedGeneration",
        "terminatingReplicas",
    ] {
        nonneg(&mut errs, ns, k, "status");
    }
    let msg = "cannot be greater than status.replicas";
    not_greater(&mut errs, ns, "fullyLabeledReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "readyReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "availableReplicas", "replicas", msg);
    not_greater(
        &mut errs,
        ns,
        "availableReplicas",
        "readyReplicas",
        "cannot be greater than readyReplicas",
    );
    errs
}

fn stateful_set(os: &Value, ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    for k in [
        "replicas",
        "readyReplicas",
        "currentReplicas",
        "updatedReplicas",
        "availableReplicas",
        "observedGeneration",
        "collisionCount",
    ] {
        nonneg(&mut errs, ns, k, "status");
    }
    let msg = "cannot be greater than status.replicas";
    not_greater(&mut errs, ns, "readyReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "currentReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "updatedReplicas", "replicas", msg);
    not_greater(&mut errs, ns, "availableReplicas", "replicas", msg);
    not_greater(
        &mut errs,
        ns,
        "availableReplicas",
        "readyReplicas",
        "cannot be greater than status.readyReplicas",
    );
    not_decremented(&mut errs, os, ns);
    errs
}

fn daemon_set(os: &Value, ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    for k in [
        "currentNumberScheduled",
        "numberMisscheduled",
        "desiredNumberScheduled",
        "numberReady",
        "observedGeneration",
        "updatedNumberScheduled",
        "numberAvailable",
        "numberUnavailable",
        "collisionCount",
    ] {
        nonneg(&mut errs, ns, k, "status");
    }
    not_decremented(&mut errs, os, ns);
    errs
}

fn hpa(ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    for (i, c) in items(&ns["conditions"]).iter().enumerate() {
        nonneg(
            &mut errs,
            c,
            "observedGeneration",
            &format!("status.conditions[{i}]"),
        );
    }
    nonneg(&mut errs, ns, "currentReplicas", "status");
    nonneg(&mut errs, ns, "desiredReplicas", "status");
    errs
}

fn pdb(ns: &Value) -> Vec<FieldError> {
    let mut errs = metav1_conditions("status.conditions", &ns["conditions"]);
    for k in [
        "disruptionsAllowed",
        "currentHealthy",
        "desiredHealthy",
        "expectedPods",
    ] {
        nonneg(&mut errs, ns, k, "status");
    }
    errs
}

fn api_service_conditions(ns: &Value) -> Vec<FieldError> {
    items(&ns["conditions"])
        .iter()
        .enumerate()
        .filter(|(_, c)| !matches!(str_of(&c["status"]), "True" | "False" | "Unknown"))
        .map(|(i, c)| {
            FieldError::not_supported(
                &format!("status.conditions[{i}].status"),
                quoted(str_of(&c["status"])),
                "\"True\", \"False\", \"Unknown\"",
            )
        })
        .collect()
}

fn flowcontrol_conditions(ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for (i, c) in items(&ns["conditions"]).iter().enumerate() {
        let ty = str_of(&c["type"]);
        if seen.contains(&ty) {
            errs.push(FieldError::duplicate(
                &format!("status.conditions[{i}].type"),
                quoted(ty),
            ));
        }
        seen.push(ty);
        if ty.is_empty() {
            errs.push(FieldError::required(
                &format!("status.conditions[{i}].type"),
                "",
            ));
        }
    }
    errs
}

/// `metav1validation.ValidateConditions`.
fn metav1_conditions(path: &str, conditions: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for (i, c) in items(conditions).iter().enumerate() {
        let at = format!("{path}[{i}]");
        let ty = str_of(&c["type"]);
        if seen.contains(&ty) {
            errs.push(FieldError::duplicate(&at, ty));
        }
        seen.push(ty);
        if ty.is_empty() {
            errs.push(FieldError::required(&format!("{at}.type"), "is required"));
        } else if let Some(msg) = qualified_name_error(ty) {
            errs.push(FieldError::invalid(&format!("{at}.type"), quoted(ty), msg));
        }
        match str_of(&c["status"]) {
            "" => errs.push(FieldError::required(&format!("{at}.status"), "")),
            "True" | "False" | "Unknown" => {}
            other => errs.push(FieldError::not_supported(
                &format!("{at}.status"),
                quoted(other),
                "\"False\", \"True\", \"Unknown\"",
            )),
        }
        nonneg_condition_generation(&mut errs, c, &at);
        if str_of(&c["lastTransitionTime"]).is_empty() {
            errs.push(FieldError::required(
                &format!("{at}.lastTransitionTime"),
                "",
            ));
        }
        let reason = str_of(&c["reason"]);
        if reason.is_empty() {
            errs.push(FieldError::required(&format!("{at}.reason"), ""));
        } else {
            if !valid_condition_reason(reason) {
                errs.push(FieldError::invalid(
                    &format!("{at}.reason"),
                    quoted(reason),
                    "a condition reason must start with a letter, contain only letters, \
                     digits, '_', ',' or ':', and end with a letter, digit or '_'",
                ));
            }
            if reason.len() > 1024 {
                errs.push(FieldError::too_long(&format!("{at}.reason"), 1024));
            }
        }
        if str_of(&c["message"]).len() > 32768 {
            errs.push(FieldError::too_long(&format!("{at}.message"), 32768));
        }
    }
    errs
}

fn nonneg_condition_generation(errs: &mut Vec<FieldError>, c: &Value, at: &str) {
    if let Some(n) = c["observedGeneration"].as_i64().filter(|n| *n < 0) {
        errs.push(FieldError::invalid(
            &format!("{at}.observedGeneration"),
            n,
            "must be greater than or equal to zero",
        ));
    }
}

fn valid_condition_reason(s: &str) -> bool {
    let b = s.as_bytes();
    b[0].is_ascii_alphabetic()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b',' | b':'))
        && (b[b.len() - 1].is_ascii_alphanumeric() || b[b.len() - 1] == b'_')
}

/// `IsQualifiedName`: optional DNS-subdomain prefix and `/`, then a name part of at most 63
/// characters from `[A-Za-z0-9_.-]` that starts and ends alphanumeric.
fn qualified_name_error(s: &str) -> Option<&'static str> {
    let (prefix, name) = match s.split_once('/') {
        Some((p, n)) if !n.contains('/') => (Some(p), n),
        Some(_) => return Some("a qualified name must have at most one '/'"),
        None => (None, s),
    };
    if let Some(p) = prefix {
        if !is_dns1123_subdomain(p) {
            return Some("prefix part must be a lowercase RFC 1123 subdomain");
        }
    }
    let b = name.as_bytes();
    let name_ok = !b.is_empty()
        && b.len() <= 63
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'));
    (!name_ok).then_some("name part must consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character")
}

fn namespace(new: &Value) -> Vec<FieldError> {
    let phase = str_of(&new["status"]["phase"]);
    let deleting = !new["metadata"]["deletionTimestamp"].is_null();
    let (want, detail) = if deleting {
        (
            "Terminating",
            "may only be 'Terminating' if `deletionTimestamp` is not empty",
        )
    } else {
        (
            "Active",
            "may only be 'Active' if `deletionTimestamp` is empty",
        )
    };
    if phase == want {
        return Vec::new();
    }
    vec![FieldError::invalid("status.Phase", quoted(phase), detail)]
}

fn quantity_nonneg(errs: &mut Vec<FieldError>, path: &str, q: &Value) {
    let text = match q {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return,
    };
    if u7s_quota::quantity::parse_quantity_milli(&text).is_some_and(|m| m < 0) {
        errs.push(FieldError::invalid(
            path,
            quoted(&text),
            "must be greater than or equal to 0",
        ));
    }
}

fn quantities_nonneg(errs: &mut Vec<FieldError>, path: &str, map: &Value) {
    for (k, v) in map.as_object().into_iter().flatten() {
        quantity_nonneg(errs, &format!("{path}[{k}]"), v);
    }
}

fn node(ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    for map in ["capacity", "allocatable"] {
        for (k, v) in ns[map].as_object().into_iter().flatten() {
            quantity_nonneg(&mut errs, &format!("status.{map}.{k}"), v);
        }
    }
    let mut seen: Vec<(&str, &str)> = Vec::new();
    for (i, a) in items(&ns["addresses"]).iter().enumerate() {
        let key = (str_of(&a["type"]), str_of(&a["address"]));
        if seen.contains(&key) {
            errs.push(FieldError::duplicate(
                &format!("status.addresses[{i}]"),
                format!("core.NodeAddress{{Type:{:?}, Address:{:?}}}", key.0, key.1),
            ));
        }
        seen.push(key);
    }
    errs
}

fn pvc(new: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    if items(&new["spec"]["accessModes"]).is_empty() {
        errs.push(FieldError::required("Spec.accessModes", ""));
    }
    quantities_nonneg(&mut errs, "status.capacity", &new["status"]["capacity"]);
    errs
}

fn resource_quota(ns: &Value) -> Vec<FieldError> {
    let mut errs = Vec::new();
    quantities_nonneg(&mut errs, "status.hard", &ns["hard"]);
    quantities_nonneg(&mut errs, "status.used", &ns["used"]);
    errs
}

/// `IsValidIPForLegacyField`: an IP that already sits in the stored object stays acceptable.
fn ip_error(path: &str, ip: &str, existing: &[&str]) -> Option<FieldError> {
    (ip.parse::<IpAddr>().is_err() && !existing.contains(&ip)).then(|| {
        FieldError::invalid(
            path,
            quoted(ip),
            "must be a valid IP address, (e.g. 10.9.8.7 or 2001:db8::ffff)",
        )
    })
}

fn dual_stack_error(path: &str, ips: &[&str], value: &Value) -> Option<FieldError> {
    if ips.len() < 2 {
        return None;
    }
    let parsed: Vec<Option<IpAddr>> = ips.iter().map(|i| i.parse().ok()).collect();
    let dual = ips.len() == 2
        && matches!(
            (parsed[0], parsed[1]),
            (Some(a), Some(b)) if a.is_ipv4() != b.is_ipv4()
        );
    (!dual).then(|| {
        FieldError::invalid(
            path,
            value,
            "may specify no more than one IP for each IP family",
        )
    })
}

fn pod(old: &Value, new: &Value) -> Vec<FieldError> {
    let (os, ns) = (&old["status"], &new["status"]);
    let mut errs = Vec::new();
    for (i, c) in items(&ns["conditions"]).iter().enumerate() {
        let at = format!("status.conditions[{i}]");
        if let Some(n) = c["observedGeneration"].as_i64().filter(|n| *n < 0) {
            errs.push(FieldError::invalid(
                &format!("{at}.observedGeneration"),
                n,
                "must be a non-negative integer",
            ));
        }
        let ty = str_of(&c["type"]);
        if !matches!(ty, "PodScheduled" | "Ready" | "Initialized") {
            if let Some(msg) = qualified_name_error(ty) {
                errs.push(FieldError::invalid(&format!("{at}.Type"), quoted(ty), msg));
            }
        }
    }
    if let Some(n) = ns["observedGeneration"].as_i64().filter(|n| *n < 0) {
        errs.push(FieldError::invalid(
            "status.observedGeneration",
            n,
            "must be a non-negative integer",
        ));
    }
    let nominated = str_of(&ns["nominatedNodeName"]);
    if !nominated.is_empty()
        && nominated != str_of(&os["nominatedNodeName"])
        && !is_dns1123_subdomain(nominated)
    {
        errs.push(FieldError::invalid(
            "status.nominatedNodeName",
            quoted(nominated),
            "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character",
        ));
    }
    let (old_qos, new_qos) = (str_of(&os["qosClass"]), str_of(&ns["qosClass"]));
    if !old_qos.is_empty() && !new_qos.is_empty() && old_qos != new_qos {
        errs.push(FieldError::invalid(
            "status.qosClass",
            quoted(new_qos),
            "field is immutable",
        ));
    }

    let pod_ips = items(&ns["podIPs"]);
    let existing: Vec<&str> = items(&os["podIPs"])
        .iter()
        .map(|p| str_of(&p["ip"]))
        .collect();
    let ips: Vec<&str> = pod_ips.iter().map(|p| str_of(&p["ip"])).collect();
    for (i, ip) in ips.iter().enumerate() {
        errs.extend(ip_error(&format!("status.podIPs[{i}]"), ip, &existing));
    }
    errs.extend(dual_stack_error("status.podIPs", &ips, &ns["podIPs"]));
    let has_ip = !str_of(&ns["podIP"]).is_empty();
    if has_ip != !pod_ips.is_empty() {
        errs.push(FieldError::invalid(
            "status.podIPs",
            &ns["podIPs"],
            "podIP and podIPs must either both be set or both be unset",
        ));
    } else if has_ip && str_of(&ns["podIP"]) != ips[0] {
        errs.push(FieldError::invalid(
            "status.podIPs[0].ip",
            quoted(ips[0]),
            "must be equal to `podIP`",
        ));
    }

    let host_ips: Vec<&str> = items(&ns["hostIPs"])
        .iter()
        .map(|p| str_of(&p["ip"]))
        .collect();
    if !host_ips.is_empty() {
        if str_of(&ns["hostIP"]) != host_ips[0] {
            errs.push(FieldError::invalid(
                "status.hostIPs[0].ip",
                quoted(host_ips[0]),
                "must be equal to `hostIP`",
            ));
        }
        let existing: Vec<&str> = items(&os["hostIPs"])
            .iter()
            .map(|p| str_of(&p["ip"]))
            .collect();
        for (i, ip) in host_ips.iter().enumerate() {
            errs.extend(ip_error(&format!("status.hostIPs[{i}]"), ip, &existing));
        }
        errs.extend(dual_stack_error(
            "status.hostIPs",
            &host_ips,
            &ns["hostIPs"],
        ));
    }
    errs
}

fn load_balancer_hostname(errs: &mut Vec<FieldError>, at: &str, hostname: &str) {
    if hostname.is_empty() {
        return;
    }
    if !is_dns1123_subdomain(hostname) {
        errs.push(FieldError::invalid(
            &format!("{at}.hostname"),
            quoted(hostname),
            "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character",
        ));
    }
    if hostname.parse::<IpAddr>().is_ok() {
        errs.push(FieldError::invalid(
            &format!("{at}.hostname"),
            quoted(hostname),
            "must be a DNS name, not an IP address",
        ));
    }
}

/// `ValidateLoadBalancerStatus` / `ValidateIngressLoadBalancerStatus`; `ip_mode` is the
/// Service-only `ipMode` check (the `Required` half is left out because it depends on API
/// defaulting).
fn load_balancer_ingress(path: &str, old: &Value, new: &Value, ip_mode: bool) -> Vec<FieldError> {
    let existing: Vec<&str> = items(old)
        .iter()
        .map(|i| str_of(&i["ip"]))
        .filter(|ip| !ip.is_empty())
        .collect();
    let mut errs = Vec::new();
    for (i, ing) in items(new).iter().enumerate() {
        let at = format!("{path}[{i}]");
        let ip = str_of(&ing["ip"]);
        if !ip.is_empty() {
            errs.extend(ip_error(&format!("{at}.ip"), ip, &existing));
        }
        if ip_mode && !ing["ipMode"].is_null() {
            let mode = str_of(&ing["ipMode"]);
            if ip.is_empty() {
                errs.push(FieldError::forbidden(
                    &format!("{at}.ipMode"),
                    "may not be specified when `ip` is not set",
                ));
            } else if !matches!(mode, "VIP" | "Proxy") {
                errs.push(FieldError::not_supported(
                    &format!("{at}.ipMode"),
                    quoted(mode),
                    "\"Proxy\", \"VIP\"",
                ));
            }
        }
        load_balancer_hostname(&mut errs, &at, str_of(&ing["hostname"]));
    }
    errs
}

fn service(old: &Value, new: &Value) -> Vec<FieldError> {
    let ingress = &new["status"]["loadBalancer"]["ingress"];
    if str_of(&new["spec"]["type"]) != "LoadBalancer" && !items(ingress).is_empty() {
        return vec![FieldError::forbidden(
            "status.loadBalancer.ingress",
            "may only be used when `spec.type` is 'LoadBalancer'",
        )];
    }
    load_balancer_ingress(
        "status.loadBalancer.ingress",
        &old["status"]["loadBalancer"]["ingress"],
        ingress,
        true,
    )
}

fn resource_claim(old: &Value, new: &Value) -> Vec<FieldError> {
    let (os, ns) = (&old["status"], &new["status"]);
    let mut errs = Vec::new();
    let reserved = items(&ns["reservedFor"]);
    if reserved.len() > 256 {
        errs.push(FieldError::too_many(
            "status.reservedFor",
            reserved.len(),
            256,
        ));
    }
    let mut uids: Vec<&str> = Vec::new();
    for (i, r) in reserved.iter().enumerate() {
        let at = format!("status.reservedFor[{i}]");
        for k in ["resource", "name", "uid"] {
            if str_of(&r[k]).is_empty() {
                errs.push(FieldError::required(&format!("{at}.{k}"), ""));
            }
        }
        let uid = str_of(&r["uid"]);
        if uids.contains(&uid) {
            errs.push(FieldError::duplicate(&at, uid));
        }
        uids.push(uid);
    }
    if !reserved.is_empty() {
        if ns["allocation"].is_null() {
            errs.push(FieldError::forbidden(
                "status.reservedFor",
                "may not be specified when `allocated` is not set",
            ));
        } else if !new["metadata"]["deletionTimestamp"].is_null()
            && reserved
                .iter()
                .any(|r| !items(&os["reservedFor"]).contains(r))
        {
            errs.push(FieldError::forbidden(
                "status.reservedFor",
                "new entries may not be added while `deallocationRequested` or `deletionTimestamp` are set",
            ));
        }
    }
    if !os["allocation"].is_null()
        && !ns["allocation"].is_null()
        && os["allocation"] != ns["allocation"]
    {
        errs.push(FieldError::invalid(
            "status.allocation",
            &ns["allocation"],
            "field is immutable",
        ));
    }
    errs
}
