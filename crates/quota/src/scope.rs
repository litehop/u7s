use serde_json::Value;

/// Returns true if a pod body is BestEffort QoS class.
///
/// A pod is BestEffort when ALL containers (including init containers) have
/// no `resources.requests` and no `resources.limits`. This matches the
/// Kubernetes QoS class definition for BestEffort pods.
pub fn pod_is_best_effort(pod: &Value) -> bool {
    let spec = &pod["spec"];
    // Check main containers and init containers.
    for containers_field in &["containers", "initContainers"] {
        if let Some(arr) = spec[containers_field].as_array() {
            for container in arr {
                let requests = &container["resources"]["requests"];
                let limits = &container["resources"]["limits"];
                // Any non-null, non-empty requests or limits means not BestEffort.
                if requests.as_object().is_some_and(|m| !m.is_empty())
                    || limits.as_object().is_some_and(|m| !m.is_empty())
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Returns true if the pod has spec.activeDeadlineSeconds set (is a terminating pod).
///
/// A pod is Terminating-scoped when it has an active deadline — i.e. it will be
/// forcibly terminated after a finite time. This matches the Kubernetes definition:
/// https://kubernetes.io/docs/concepts/workloads/pods/#pod-termination
pub fn pod_is_terminating(pod: &Value) -> bool {
    pod["spec"]["activeDeadlineSeconds"].is_number()
}

/// Returns true if a single PodAffinityTerm-shaped object declares cross-namespace
/// affinity — i.e. it sets a non-empty `namespaces` list or a non-null `namespaceSelector`.
///
/// Mirrors upstream `crossNamespacePodAffinityTerm`
/// (pkg/quota/v1/evaluator/core/pods.go, release-1.36).
fn affinity_term_is_cross_namespace(term: &Value) -> bool {
    term["namespaces"]
        .as_array()
        .is_some_and(|ns| !ns.is_empty())
        || term["namespaceSelector"].is_object()
}

/// Returns true if the pod declares at least one cross-namespace podAffinity or
/// podAntiAffinity term (required or preferred).
///
/// Mirrors upstream `usesCrossNamespacePodAffinity`
/// (pkg/quota/v1/evaluator/core/pods.go, release-1.36): a pod only "uses" cross-namespace
/// affinity when a term reaches beyond its own namespace via `namespaces` or
/// `namespaceSelector` — a same-namespace affinity/anti-affinity term (topologyKey only)
/// does not count.
pub fn pod_uses_cross_namespace_affinity(pod: &Value) -> bool {
    let affinity = &pod["spec"]["affinity"];
    for kind in ["podAffinity", "podAntiAffinity"] {
        let terms = &affinity[kind];
        if terms["requiredDuringSchedulingIgnoredDuringExecution"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(affinity_term_is_cross_namespace))
        {
            return true;
        }
        if terms["preferredDuringSchedulingIgnoredDuringExecution"]
            .as_array()
            .is_some_and(|arr| {
                arr.iter()
                    .any(|w| affinity_term_is_cross_namespace(&w["podAffinityTerm"]))
            })
        {
            return true;
        }
    }
    false
}

/// Returns true if the object matches the given ResourceQuota scope.
///
/// Implemented scopes: BestEffort, NotBestEffort, Terminating, NotTerminating,
/// CrossNamespacePodAffinity, PriorityClass. Unknown scopes are treated conservatively:
/// the object is assumed to match (quota applies), which is the safe default.
pub fn object_matches_scope(scope: &str, object: Option<&Value>) -> bool {
    match scope {
        "BestEffort" => object.is_some_and(pod_is_best_effort),
        "NotBestEffort" => object.is_none_or(|pod| !pod_is_best_effort(pod)),
        // A pod matches Terminating iff spec.activeDeadlineSeconds is set.
        "Terminating" => object.is_some_and(pod_is_terminating),
        "NotTerminating" => object.is_none_or(|pod| !pod_is_terminating(pod)),
        // A pod matches CrossNamespacePodAffinity iff it declares a podAffinity or
        // podAntiAffinity term with `namespaces` or `namespaceSelector` set — i.e. it is
        // genuinely cross-namespace, not just any pod with affinity/anti-affinity rules.
        "CrossNamespacePodAffinity" => object.is_some_and(pod_uses_cross_namespace_affinity),
        // Bare `PriorityClass` (and scopeSelector's Exists operator, routed here from
        // object_matches_scope_selector) is a plain existence check — In/NotIn are
        // handled separately by object_matches_scope_selector.
        "PriorityClass" => object.is_some_and(|pod| {
            pod["spec"]["priorityClassName"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        }),
        // A PVC-only scope: no pod ever matches it.
        "VolumeAttributesClass" => false,
        // Unknown scopes: assume match (conservative — don't silently skip quotas).
        _ => true,
    }
}

/// Returns true if the pod's `spec.priorityClassName` is one of `values`.
///
/// A pod with no `priorityClassName` set never matches any non-empty `values` list —
/// this makes `NotIn` correctly include unclassed pods (they're "not in" any named
/// priority class) and `In` correctly exclude them.
fn pod_matches_priority_class(object: Option<&Value>, values: &[&str]) -> bool {
    object.is_some_and(|pod| {
        pod["spec"]["priorityClassName"]
            .as_str()
            .is_some_and(|pc| values.contains(&pc))
    })
}

/// Returns true if the object matches all expressions in a scopeSelector.
///
/// Supported operators: Exists (pod must match scopeName), DoesNotExist (must not match),
/// and In/NotIn for the `PriorityClass` scope (pod's `priorityClassName` in/not-in
/// `values`). Without In/NotIn support, a quota scoped to e.g. `PriorityClass In
/// [pclass4]` degenerated to unscoped — every pod counted against it regardless of
/// priority class (upstream conformance: "should verify ResourceQuota's priority class
/// scope"). In/NotIn on any other scope name is unimplemented and treated as matching
/// (conservative default), as are unknown operators.
pub fn object_matches_scope_selector(scope_selector: &Value, object: Option<&Value>) -> bool {
    let exprs = match scope_selector["matchExpressions"].as_array() {
        Some(arr) => arr,
        None => return true, // no expressions — matches everything
    };
    exprs.iter().all(|expr| {
        let scope_name = expr["scopeName"].as_str().unwrap_or("");
        let operator = expr["operator"].as_str().unwrap_or("");
        match operator {
            "Exists" => object_matches_scope(scope_name, object),
            "DoesNotExist" => !object_matches_scope(scope_name, object),
            "In" | "NotIn" if scope_name == "PriorityClass" => {
                let values: Vec<&str> = expr["values"]
                    .as_array()
                    .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                let in_values = pod_matches_priority_class(object, &values);
                if operator == "In" {
                    in_values
                } else {
                    !in_values
                }
            }
            _ if scope_name == "VolumeAttributesClass" => false,
            // In/NotIn for scope names other than PriorityClass — not implemented;
            // treat as match (conservative default).
            _ => true,
        }
    })
}

/// Returns true if `quota` restricts pod counting by scope — a non-empty `spec.scopes`
/// array, or a `spec.scopeSelector` with at least one `matchExpressions` entry.
///
/// Safe to use for ANY scope name: `object_matches_scope`'s conservative default
/// (`_ => true`) makes an unrecognized scope match every pod, so routing through the
/// scope-filtered path never produces a stricter (wrong) result than the unfiltered count.
pub fn quota_has_pod_scopes(quota: &Value) -> bool {
    quota["spec"]["scopes"]
        .as_array()
        .is_some_and(|arr| !arr.is_empty())
        || quota["spec"]["scopeSelector"]["matchExpressions"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty())
}

/// Returns true if `pod` matches every scope constraint (`spec.scopes` AND
/// `spec.scopeSelector`) declared on `quota`. A quota with no scope constraints at all
/// matches unconditionally. Mirrors the identical gate duplicated inline in
/// `check_resource_quota`, `adjust_pod_quota_usage`, and `record_pod_resized`.
pub fn pod_matches_quota_scope(quota: &Value, pod: &Value) -> bool {
    if let Some(scopes) = quota["spec"]["scopes"].as_array() {
        let matches = scopes
            .iter()
            .filter_map(|s| s.as_str())
            .all(|s| object_matches_scope(s, Some(pod)));
        if !matches {
            return false;
        }
    }
    let scope_selector = &quota["spec"]["scopeSelector"];
    !(scope_selector.is_object() && !object_matches_scope_selector(scope_selector, Some(pod)))
}

fn pvc_vac_names(pvc: &Value) -> Vec<&str> {
    [
        &pvc["spec"]["volumeAttributesClassName"],
        &pvc["status"]["currentVolumeAttributesClassName"],
        &pvc["status"]["modifyVolumeStatus"]["targetVolumeAttributesClassName"],
    ]
    .into_iter()
    .filter_map(|v| v.as_str())
    .filter(|s| !s.is_empty())
    .collect()
}

/// A PVC matches a quota's scopes iff every entry names `VolumeAttributesClass`, the only PVC
/// scope, and the VolumeAttributesClass names the claim references satisfy it.
pub fn pvc_matches_quota_scope(quota: &Value, pvc: &Value) -> bool {
    let names = pvc_vac_names(pvc);
    let bare = quota["spec"]["scopes"].as_array().into_iter().flatten();
    if bare
        .filter_map(|s| s.as_str())
        .any(|s| s != "VolumeAttributesClass" || names.is_empty())
    {
        return false;
    }
    quota["spec"]["scopeSelector"]["matchExpressions"]
        .as_array()
        .into_iter()
        .flatten()
        .all(|expr| {
            if expr["scopeName"] != "VolumeAttributesClass" {
                return false;
            }
            let values: Vec<&str> = expr["values"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str())
                .collect();
            match expr["operator"].as_str().unwrap_or("") {
                "Exists" => !names.is_empty(),
                "DoesNotExist" => names.is_empty(),
                "In" => names.iter().any(|n| values.contains(n)),
                "NotIn" => names.is_empty() || names.iter().any(|n| !values.contains(n)),
                _ => false,
            }
        })
}
