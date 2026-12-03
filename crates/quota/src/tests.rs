use super::*;
use crate::{quantity::parse_quantity_milli, scope::*};
use serde_json::json;

// -- quota_resource_covers --

/// "pods" quota entry covers core/v1 pods resource.
/// Without this match, ResourceQuota for pods is silently skipped.
#[test]
fn quota_resource_covers_pods() {
    assert!(
        quota_resource_covers("pods", "", "pods"),
        "\"pods\" quota must cover core/v1 pods"
    );
}

/// "count/pods" covers core/v1 pods.
#[test]
fn quota_resource_covers_count_pods() {
    assert!(quota_resource_covers("count/pods", "", "pods"));
}

/// "count/deployments.apps" covers apps/deployments.
#[test]
fn quota_resource_covers_count_deployments_apps() {
    assert!(quota_resource_covers(
        "count/deployments.apps",
        "apps",
        "deployments"
    ));
    assert!(!quota_resource_covers(
        "count/deployments.apps",
        "",
        "deployments"
    ));
}

/// "secrets" quota does not cover "pods".
#[test]
fn quota_resource_covers_mismatch_returns_false() {
    assert!(!quota_resource_covers("secrets", "", "pods"));
}

/// "count/widgets.example.com" (a CRD count quota, group has its own dot) must cover
/// (group="example.com", resource="widgets"). Splitting on the LAST dot instead of the
/// known resource prefix would mis-parse this as resource="widgets.example", group="com",
/// silently making the quota never apply — the exact bug behind upstream conformance's
/// "should create a ResourceQuota and capture the life of a custom resource" (a second CR
/// past the count/1 hard limit was admitted instead of rejected).
#[test]
fn quota_resource_covers_count_crd_with_dotted_group() {
    assert!(
        quota_resource_covers("count/widgets.example.com", "example.com", "widgets"),
        "count/<resource>.<group> must cover the resource even when <group> itself \
         contains dots (CRD groups are conventionally domain-like)"
    );
    assert!(
        !quota_resource_covers("count/widgets.example.com", "example.com", "gadgets"),
        "a mismatched resource name must still not match, even with a dotted group"
    );
}

/// "count/resourceclaims.resource.k8s.io" (DRA's built-in group has two dots) must cover
/// (group="resource.k8s.io", resource="resourceclaims") — same root cause as the CRD case
/// above, reproduces upstream conformance's "[DRA] control plane supports
/// count/resourceclaims.resource.k8s.io ResourceQuota" (a second ResourceClaim past the
/// count/1 hard limit was admitted instead of rejected).
#[test]
fn quota_resource_covers_count_dra_resourceclaims() {
    assert!(quota_resource_covers(
        "count/resourceclaims.resource.k8s.io",
        "resource.k8s.io",
        "resourceclaims"
    ));
}

// -- parse_quantity_milli --

/// A fractional plain-unit quantity ("1.5" CPU cores) must parse per this function's own
/// doc comment. Before the fix, the "m"/binary/decimal/plain-integer branches all called
/// `.parse::<i64>()` directly, which rejects any string with a decimal point — so a pod
/// requesting "1.5" CPU was silently excluded from ResourceQuota usage accounting
/// entirely (contributes 0, not 1500), letting a namespace exceed its real CPU quota.
#[test]
fn parse_quantity_milli_fractional_plain() {
    assert_eq!(
        parse_quantity_milli("1.5"),
        Some(1500),
        "\"1.5\" CPU cores must resolve to 1500 milli-cores, matching this function's own \
         documented contract — silently rejecting it would undercount quota usage"
    );
}

/// A fractional quantity with a binary SI suffix ("1.5Gi" memory) must also parse — the
/// same rejection bug applies independently to the binary-suffix branch.
#[test]
fn parse_quantity_milli_fractional_binary_suffix() {
    assert_eq!(
        parse_quantity_milli("1.5Gi"),
        Some(1_610_612_736_000),
        "\"1.5Gi\" must resolve to 1.5 * 1024^3 * 1000 milli-bytes; rejecting fractional \
         binary-suffixed quantities undercounts memory/storage quota usage the same way \
         fractional CPU does"
    );
}

/// A negative fractional quantity must round-trip through the same f64 fallback path as
/// the positive cases — the sign lives in the numeric parse, not in suffix handling, so a
/// naive fix that only handled positive fractions would still reject this.
#[test]
fn parse_quantity_milli_negative_fractional() {
    assert_eq!(
        parse_quantity_milli("-1.5"),
        Some(-1500),
        "a negative fractional quantity must parse to its exact negative milli-value, not \
         be rejected — CEL's quantity().compareTo() can produce negative operands"
    );
}

/// Whole-number input must stay on the exact i64 path, not get routed through f64 — large
/// magnitudes (e.g. multi-exabyte quantities) would lose precision if every input went
/// through a float, and this function's callers (quota accounting, CEL quantity()) depend
/// on exact integer results for the common non-fractional case.
#[test]
fn parse_quantity_milli_integer_unaffected_by_fractional_support() {
    assert_eq!(
        parse_quantity_milli("2"),
        Some(2000),
        "adding fractional support must not change the exact-integer fast path quota \
         call sites already depend on"
    );
    assert_eq!(
        parse_quantity_milli("30Gi"),
        Some(30 * 1024 * 1024 * 1024 * 1000),
        "existing binary-suffix integer quotas must still resolve exactly"
    );
}

/// `NaN`/`inf` are not valid Kubernetes quantities even though Rust's `f64::from_str`
/// happily parses them — without an explicit finite check, the f64 fallback path added
/// for fractional support would silently accept them as a "valid" (nonsensical) quota
/// value instead of rejecting the malformed input. This only exercises the
/// non-finite half of the fallback's guard — see
/// `parse_quantity_milli_rejects_overflowing_fractional` for the separate
/// finite-but-too-large-to-fit-in-i64 half.
#[test]
fn parse_quantity_milli_rejects_non_finite() {
    assert_eq!(
        parse_quantity_milli("NaN"),
        None,
        "\"NaN\" must be rejected, not accepted as a quantity via the fractional fallback"
    );
    assert_eq!(
        parse_quantity_milli("inf"),
        None,
        "\"inf\" must be rejected, not accepted as a quantity via the fractional fallback"
    );
}

/// `"1e19"` is FINITE (unlike `NaN`/`inf` above) but its milli-scaled value
/// (1e19 * 1000 = 1e22) overflows `i64::MAX` (~9.22e18). Rust's `f64 as i64` cast
/// SATURATES on overflow instead of signaling failure, so before the explicit range
/// check this silently returned `Some(i64::MAX)` — a monster fractional CPU/memory
/// request would be accepted as the saturated max instead of rejected, corrupting
/// ResourceQuota usage accounting with a bogus huge value.
#[test]
fn parse_quantity_milli_rejects_overflowing_fractional() {
    assert_eq!(
        parse_quantity_milli("1e19"),
        None,
        "a fractional value whose milli-scaled magnitude exceeds i64::MAX must be \
         rejected, not silently saturated to i64::MAX"
    );
}

/// Mirrors the positive-overflow case above but for the negative saturation bound
/// (`i64::MIN`) — a naive fix that only range-checked the upper bound would still
/// silently accept `"-1e19"` as the saturated minimum.
#[test]
fn parse_quantity_milli_rejects_negative_overflowing_fractional() {
    assert_eq!(
        parse_quantity_milli("-1e19"),
        None,
        "a fractional value whose milli-scaled magnitude is below i64::MIN must be \
         rejected, not silently saturated to i64::MIN"
    );
}

/// A moderate-looking fractional value combined with a binary suffix ("1e19Gi") must
/// also be rejected — the overflow can come from the numeric literal alone, the binary
/// multiplier alone, or (as tested here) their product, so the guard must run on the
/// fully mult-scaled value, not just the bare parsed float.
#[test]
fn parse_quantity_milli_rejects_overflowing_fractional_binary_suffix() {
    assert_eq!(
        parse_quantity_milli("1e19Gi"),
        None,
        "a fractional binary-suffixed quantity that overflows i64 once scaled by the \
         Gi multiplier must be rejected, not silently saturated"
    );
}

/// `9223372036854775808` is exactly `2^63`, one past `i64::MAX` (`2^63 - 1`). `i64::MAX`
/// itself isn't exactly representable in f64 (63 bits needed, f64 has 53), so `i64::MAX
/// as f64` rounds UP to `2^63.0` — a strict `scaled > i64::MAX as f64` guard would let
/// `scaled == 2^63.0` through, then saturate to `i64::MAX` on the cast. The upper bound
/// must be `>=` to close this exact-boundary hole.
#[test]
fn parse_quantity_milli_rejects_exact_two_pow_63_boundary() {
    assert_eq!(
        parse_quantity_milli("9223372036854775808m"),
        None,
        "2^63 milli-units is one past i64::MAX and must be rejected — a `>` (rather \
         than `>=`) upper-bound check would let this saturate to i64::MAX instead"
    );
}

/// Sanity check for the boundary fix above: `i64::MAX` itself (one milli-unit below
/// `2^63`) must still parse successfully — an overly aggressive `>=` fix applied to the
/// wrong operand, or an off-by-one in the other direction, would over-reject the exact
/// maximum valid value.
#[test]
fn parse_quantity_milli_accepts_exact_i64_max() {
    assert_eq!(
        parse_quantity_milli("9223372036854775807m"),
        Some(i64::MAX),
        "i64::MAX itself is a valid milli-quantity and must not be rejected by the \
         overflow guard"
    );
}
// -- Terminating / NotTerminating scope filtering --

/// A pod WITH activeDeadlineSeconds must match Terminating (and NOT NotTerminating).
/// A pod WITHOUT activeDeadlineSeconds must match NotTerminating (and NOT Terminating).
///
/// If these cases fall through to the always-match default, terminating-scope quota
/// accounting is wrong: non-terminating pods would be counted against a
/// Terminating-scoped quota, causing the ResourceQuota conformance test
/// `should verify ResourceQuota with terminating scopes` to fail.
#[test]
fn terminating_scope_matches_pod_with_active_deadline_seconds() {
    let terminating_pod = json!({
        "spec": {
            "activeDeadlineSeconds": 300,
            "containers": [{"name": "c", "image": "nginx"}]
        }
    });
    assert!(
        object_matches_scope("Terminating", Some(&terminating_pod)),
        "a pod's Terminating-scope membership must follow activeDeadlineSeconds — \
         else terminating-scope quota accounting is wrong (ResourceQuota conformance)"
    );
    assert!(
        !object_matches_scope("NotTerminating", Some(&terminating_pod)),
        "a pod's Terminating-scope membership must follow activeDeadlineSeconds — \
         else terminating-scope quota accounting is wrong (ResourceQuota conformance)"
    );
}

#[test]
fn not_terminating_scope_matches_pod_without_active_deadline_seconds() {
    let non_terminating_pod = json!({
        "spec": {
            "containers": [{"name": "c", "image": "nginx"}]
        }
    });
    assert!(
        object_matches_scope("NotTerminating", Some(&non_terminating_pod)),
        "a pod's Terminating-scope membership must follow activeDeadlineSeconds — \
         else terminating-scope quota accounting is wrong (ResourceQuota conformance)"
    );
    assert!(
        !object_matches_scope("Terminating", Some(&non_terminating_pod)),
        "a pod's Terminating-scope membership must follow activeDeadlineSeconds — \
         else terminating-scope quota accounting is wrong (ResourceQuota conformance)"
    );
}

// -- CrossNamespacePodAffinity scope matching --

/// A pod whose podAffinity term sets a non-empty `namespaces` list is genuinely
/// cross-namespace and must match the CrossNamespacePodAffinity scope. Before this
/// fix, every scope name other than the four hard-coded ones fell through to the
/// `_ => true` default, so this already passed for the wrong reason — the negative
/// test below is what actually pins the fix down.
#[test]
fn cross_namespace_pod_affinity_scope_matches_pod_with_namespaces_on_pod_affinity() {
    let pod = json!({
        "spec": {
            "affinity": {
                "podAffinity": {
                    "requiredDuringSchedulingIgnoredDuringExecution": [{
                        "topologyKey": "kubernetes.io/hostname",
                        "namespaces": ["ns1"]
                    }]
                }
            }
        }
    });
    assert!(
        object_matches_scope("CrossNamespacePodAffinity", Some(&pod)),
        "a podAffinity term with a non-empty `namespaces` list reaches into another \
         namespace and must match CrossNamespacePodAffinity — else a genuinely \
         cross-namespace pod would be excluded from the scope's quota accounting"
    );
}

/// A pod whose podAntiAffinity term sets a `namespaceSelector` (not `namespaces`) is
/// also cross-namespace and must match — upstream's `crossNamespacePodAffinityTerm`
/// treats `namespaces` and `namespaceSelector` as equally sufficient.
#[test]
fn cross_namespace_pod_affinity_scope_matches_pod_with_namespace_selector_on_anti_affinity() {
    let pod = json!({
        "spec": {
            "affinity": {
                "podAntiAffinity": {
                    "requiredDuringSchedulingIgnoredDuringExecution": [{
                        "topologyKey": "kubernetes.io/hostname",
                        "namespaceSelector": {
                            "matchLabels": {"team": "foo"}
                        }
                    }]
                }
            }
        }
    });
    assert!(
        object_matches_scope("CrossNamespacePodAffinity", Some(&pod)),
        "a podAntiAffinity term with a `namespaceSelector` reaches into other \
         namespaces via label selection and must match CrossNamespacePodAffinity"
    );
}

/// A pod with a podAntiAffinity term that has NEITHER `namespaces` NOR
/// `namespaceSelector` (single-namespace anti-affinity) must NOT match
/// CrossNamespacePodAffinity. This is the exact bug reported: before
/// this fix, `object_matches_scope`'s `_ => true` fall-through counted every pod with
/// ANY affinity/anti-affinity rule against a CrossNamespacePodAffinity-scoped quota,
/// so `status.used.pods` incremented for a pod that upstream's conformance test
/// explicitly asserts "does not use cross namespace affinity" and must not count.
#[test]
fn cross_namespace_pod_affinity_scope_does_not_match_single_namespace_anti_affinity() {
    let pod = json!({
        "spec": {
            "affinity": {
                "podAntiAffinity": {
                    "requiredDuringSchedulingIgnoredDuringExecution": [{
                        "topologyKey": "region",
                        "labelSelector": {
                            "matchExpressions": [{
                                "key": "security",
                                "operator": "In",
                                "values": ["S2"]
                            }]
                        }
                    }]
                }
            }
        }
    });
    assert!(
        !object_matches_scope("CrossNamespacePodAffinity", Some(&pod)),
        "a podAntiAffinity term scoped to topologyKey only (no `namespaces` or \
         `namespaceSelector`) stays within its own namespace and must NOT match \
         CrossNamespacePodAffinity — else every anti-affinity pod wrongly consumes a \
         CrossNamespacePodAffinity-scoped quota's hard limit"
    );
}

// -- PriorityClass bare-existence scope matching --

/// A pod with no `priorityClassName` must NOT match the bare `PriorityClass` scope.
///
/// Before this fix, `object_matches_scope` had no arm for the bare scope name
/// `"PriorityClass"` (only the In/NotIn branch of `object_matches_scope_selector`
/// special-cased it), so it fell through to the conservative `_ => true` default and
/// counted every pod — a `spec.scopes: ["PriorityClass"]` quota behaved as unscoped.
#[test]
fn priority_class_scope_does_not_match_pod_without_priority_class_name() {
    let pod = json!({
        "spec": {
            "containers": [{"name": "c", "image": "nginx"}]
        }
    });
    assert!(
        !object_matches_scope("PriorityClass", Some(&pod)),
        "a pod with no priorityClassName set has nothing to scope on and must NOT \
         match the bare PriorityClass scope — else a PriorityClass-scoped quota would \
         wrongly count every unclassed pod against its hard limit"
    );
}

/// A pod with any non-empty `priorityClassName` must match the bare `PriorityClass`
/// scope — upstream's check is existence-only, not tied to a specific class name.
#[test]
fn priority_class_scope_matches_pod_with_priority_class_name() {
    let pod = json!({ "spec": { "priorityClassName": "system-cluster-critical" } });
    assert!(
        object_matches_scope("PriorityClass", Some(&pod)),
        "a pod that declares any priorityClassName must match the bare PriorityClass \
         scope, or a PriorityClass-scoped quota would never capture usage for pods \
         that legitimately belong to it"
    );
}

/// The same bare-existence semantics must apply when the scope is expressed via
/// `scopeSelector.matchExpressions` with `operator: Exists` — that branch of
/// `object_matches_scope_selector` routes straight into `object_matches_scope`, so it
/// shares the exact bug fixed above (and must share the fix).
#[test]
fn scope_selector_exists_priority_class_follows_bare_existence_semantics() {
    let scope_selector = json!({
        "matchExpressions": [{
            "scopeName": "PriorityClass",
            "operator": "Exists"
        }]
    });
    let pod_without_pc = json!({
        "spec": { "containers": [{"name": "c", "image": "nginx"}] }
    });
    let pod_with_pc = json!({ "spec": { "priorityClassName": "pclass8" } });

    assert!(
        !object_matches_scope_selector(&scope_selector, Some(&pod_without_pc)),
        "a `scopeSelector` with operator Exists on PriorityClass must NOT match a pod \
         with no priorityClassName — else the Exists form of the scope diverges from \
         the bare `spec.scopes: [\"PriorityClass\"]` form for the same pod"
    );
    assert!(
        object_matches_scope_selector(&scope_selector, Some(&pod_with_pc)),
        "a `scopeSelector` with operator Exists on PriorityClass must match a pod that \
         declares any priorityClassName — reproduces upstream conformance's \
         \"should verify ResourceQuota's priority class scope ... (ScopeSelectorOpExists)\""
    );
}

// -- PriorityClass scopeSelector (In/NotIn) matching --

/// A quota scoped to `PriorityClass In [pclass4]` must NOT match a pod using a
/// different priority class (pclass3), and MUST match a pod using pclass4.
///
/// Before this fix, `object_matches_scope_selector`'s `_ => true` catch-all made every
/// In/NotIn expression match unconditionally, so a `PriorityClass In [...]` quota
/// behaved as fully unscoped: pods with an unrelated priority class still counted
/// against its hard pod-count limit. This reproduces upstream conformance's "should
/// verify ResourceQuota's priority class scope" — a pod using pclass3 wrongly consumed
/// the quota's `pods: 1` hard limit, causing a subsequent unrelated pod create to be
/// rejected with "exceeded quota".
#[test]
fn scope_selector_in_priority_class_matches_only_listed_values() {
    let scope_selector = json!({
        "matchExpressions": [{
            "scopeName": "PriorityClass",
            "operator": "In",
            "values": ["pclass4"]
        }]
    });
    let pod_pclass3 = json!({ "spec": { "priorityClassName": "pclass3" } });
    let pod_pclass4 = json!({ "spec": { "priorityClassName": "pclass4" } });

    assert!(
        !object_matches_scope_selector(&scope_selector, Some(&pod_pclass3)),
        "a pod whose priorityClassName is NOT in the scopeSelector's In-list must not \
         match the quota's scope — else the quota behaves as unscoped"
    );
    assert!(
        object_matches_scope_selector(&scope_selector, Some(&pod_pclass4)),
        "a pod whose priorityClassName IS in the scopeSelector's In-list must match \
         the quota's scope"
    );
}

/// A quota scoped to `PriorityClass NotIn [pclass7]` must match a pod using a
/// different priority class and must NOT match a pod using pclass7 itself —
/// the exact inverse of the `In` case, both driven by the same operator branch.
#[test]
fn scope_selector_not_in_priority_class_excludes_only_listed_values() {
    let scope_selector = json!({
        "matchExpressions": [{
            "scopeName": "PriorityClass",
            "operator": "NotIn",
            "values": ["pclass7"]
        }]
    });
    let pod_pclass7 = json!({ "spec": { "priorityClassName": "pclass7" } });
    let pod_other = json!({ "spec": { "priorityClassName": "pclass-other" } });

    assert!(
        !object_matches_scope_selector(&scope_selector, Some(&pod_pclass7)),
        "a pod whose priorityClassName IS in the NotIn list must not match the scope"
    );
    assert!(
        object_matches_scope_selector(&scope_selector, Some(&pod_other)),
        "a pod whose priorityClassName is NOT in the NotIn list must match the scope"
    );
}

/// pod_is_best_effort returns true for a pod with no resource constraints.
#[test]
fn pod_is_best_effort_with_no_resources() {
    let pod = json!({
        "spec": {
            "containers": [{"name": "c", "image": "nginx"}]
        }
    });
    assert!(
        pod_is_best_effort(&pod),
        "pod with no requests or limits must be BestEffort"
    );
}

/// pod_is_best_effort returns false when any container has CPU requests.
#[test]
fn pod_is_best_effort_with_cpu_requests_returns_false() {
    let pod = json!({
        "spec": {
            "containers": [{
                "name": "c",
                "resources": {"requests": {"cpu": "100m"}}
            }]
        }
    });
    assert!(
        !pod_is_best_effort(&pod),
        "pod with CPU requests must NOT be BestEffort"
    );
}
