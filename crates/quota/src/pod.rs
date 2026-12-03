use crate::quantity::parse_quantity_milli;
use serde_json::Value;

/// Classify a quota resource name into its resource-request category.
///
/// Returns (request_or_limits, resource_name_in_container) where `request_or_limits` is
/// "requests" or "limits". Returns None for names that are not pod compute resources, which
/// includes the PVC names `requests.storage` and `<class>.storageclass.storage.k8s.io/...`.
pub fn quota_to_pod_resource(quota_resource: &str) -> Option<(&'static str, &str)> {
    if crate::is_pvc_resource(quota_resource) {
        return None;
    }
    if let Some(rest) = quota_resource.strip_prefix("requests.") {
        return Some(("requests", rest));
    }
    if let Some(rest) = quota_resource.strip_prefix("limits.") {
        return Some(("limits", rest));
    }
    match quota_resource {
        "cpu" | "memory" | "ephemeral-storage" => Some(("requests", quota_resource)),
        s if s.starts_with("hugepages-") => Some(("requests", s)),
        _ => None,
    }
}

fn quantity_milli(qty: &Value) -> i64 {
    match qty {
        Value::String(s) => parse_quantity_milli(s),
        Value::Number(n) => parse_quantity_milli(&n.to_string()),
        _ => None,
    }
    .unwrap_or(0)
}

/// The pod's effective request or limit of `resource`, in milli-units, as upstream's
/// `resourcehelper.PodRequests`/`PodLimits`: regular containers plus restartable init
/// containers, raised to the largest init-time peak, overridden by a pod-level amount, plus
/// `spec.overhead`. Overhead is added to `limits` only when the containers already declare a
/// limit: a RuntimeClass never invents one.
///
/// Returns 0 if the pod is None or has no matching entries.
pub fn pod_resource_milli(pod: Option<&Value>, field: &str, resource: &str) -> i64 {
    let Some(pod) = pod else { return 0 };
    let spec = &pod["spec"];
    let of = |c: &Value| quantity_milli(&c["resources"][field][resource]);
    let mut total: i64 = spec["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(of)
        .sum();
    let (mut sidecars, mut init_peak) = (0i64, 0i64);
    for c in spec["initContainers"].as_array().into_iter().flatten() {
        let r = of(c);
        if c["restartPolicy"] == "Always" {
            total += r;
            sidecars += r;
            init_peak = init_peak.max(sidecars);
        } else {
            init_peak = init_peak.max(r + sidecars);
        }
    }
    total = total.max(init_peak);
    if !spec["resources"][field][resource].is_null() {
        total = quantity_milli(&spec["resources"][field][resource]);
    }
    if field == "requests" || total > 0 {
        if let Some(milli) = spec["overhead"][resource]
            .as_str()
            .and_then(parse_quantity_milli)
        {
            total += milli;
        }
    }
    total
}

/// Succeeded/Failed pods no longer consume quota upstream, so admitting one must not charge growth.
pub fn pod_is_terminal(pod: Option<&Value>) -> bool {
    matches!(
        pod.and_then(|p| p["status"]["phase"].as_str()),
        Some("Succeeded" | "Failed")
    )
}

/// Seconds since the epoch of an RFC 3339 UTC timestamp as the apiserver writes them
/// (`2026-01-02T03:04:05Z`).
fn parse_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || !s.ends_with('Z') || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400 + h * 3600 + mi * 60 + sec)
}

/// Whether the pod still holds quota (upstream `QuotaV1Pod`): not in a terminal phase, and not
/// stuck terminating past its grace period, which would otherwise keep a lost node's pods from
/// ever being replaced.
pub fn pod_is_charged(pod: &Value, now_secs: i64) -> bool {
    if pod_is_terminal(Some(pod)) {
        return false;
    }
    let deleted_at = pod["metadata"]["deletionTimestamp"]
        .as_str()
        .and_then(parse_time);
    match (
        deleted_at,
        pod["metadata"]["deletionGracePeriodSeconds"].as_i64(),
    ) {
        (Some(at), Some(grace)) => now_secs <= at + grace,
        _ => true,
    }
}

/// Milli-units `pod` adds to the pod-sourced quota entry `resource`. `count/pods` counts every
/// stored pod; every other entry, `pods` included, only the pods that still hold quota.
pub fn pod_usage_milli(resource: &str, pod: &Value, now_secs: i64) -> i64 {
    if resource == "count/pods" {
        return 1000;
    }
    if !pod_is_charged(pod, now_secs) {
        return 0;
    }
    if resource == "pods" {
        return 1000;
    }
    quota_to_pod_resource(resource)
        .map_or(0, |(field, key)| pod_resource_milli(Some(pod), field, key))
}
