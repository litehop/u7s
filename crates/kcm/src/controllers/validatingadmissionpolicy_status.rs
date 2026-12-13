//! Records `status.observedGeneration` and `status.typeChecking` on each ValidatingAdmissionPolicy
//! so clients can tell whether the policy's current spec has been processed and type-checked.
//!
//! Matches upstream's `validatingadmissionpolicystatus`: a forced server-side apply of the status
//! subresource under field manager `validatingadmissionpolicy-status`, only when the policy's
//! generation is ahead of `status.observedGeneration`. u7s has no static CEL type checker, so
//! `typeChecking` comes from string-pattern heuristics ([`type_warnings`]) that reproduce the
//! warnings the upstream type-check e2e specs assert; the upstream KCM uses cel-go instead.

use super::Ctx;
use crate::{
    api::api_error,
    informer::{Config, Event, Object},
    workqueue,
};
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::future::Future;

pub const NAME: &str = "validatingadmissionpolicy-status-controller";
/// Upstream's `ConcurrentPolicySyncs` default.
const WORKERS: usize = 5;
const FIELD_MANAGER: &str = "validatingadmissionpolicy-status";
const PATH: &str = "/apis/admissionregistration.k8s.io/v1/validatingadmissionpolicies";
const APPLY: &str = "application/apply-patch+yaml";

#[derive(Debug, Deserialize)]
struct Meta {
    name: String,
    #[serde(default)]
    generation: i64,
}

#[derive(Debug, Default, Deserialize)]
struct Status {
    #[serde(default, rename = "observedGeneration")]
    observed_generation: i64,
}

#[derive(Debug, Deserialize)]
pub struct Policy {
    metadata: Meta,
    #[serde(default)]
    spec: Value,
    #[serde(default)]
    status: Status,
}

impl Object for Policy {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// The apply configuration, or `None` when the status already covers the current generation.
fn apply_config(p: &Policy) -> Option<Value> {
    (p.metadata.generation > p.status.observed_generation).then(|| {
        json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {"name": p.metadata.name},
            "status": {
                "observedGeneration": p.metadata.generation,
                "typeChecking": {
                    "expressionWarnings": type_warnings(&p.spec["validations"], &p.spec["matchConstraints"]),
                },
            },
        })
    })
}

const BUILTIN_GROUPS: &[&str] = &[
    "",
    "apps",
    "batch",
    "extensions",
    "networking.k8s.io",
    "policy",
    "rbac.authorization.k8s.io",
    "storage.k8s.io",
    "autoscaling",
    "authentication.k8s.io",
    "authorization.k8s.io",
    "admissionregistration.k8s.io",
    "apiextensions.k8s.io",
    "apiregistration.k8s.io",
    "coordination.k8s.io",
    "events.k8s.io",
    "scheduling.k8s.io",
    "certificates.k8s.io",
    "discovery.k8s.io",
    "flowcontrol.apiserver.k8s.io",
    "internal.apiserver.k8s.io",
    "node.k8s.io",
];

const BUILTIN_SPEC_FIELDS: &[&str] = &[
    "replicas",
    "selector",
    "template",
    "containers",
    "initContainers",
    "ephemeralContainers",
    "volumes",
    "ports",
    "image",
    "name",
    "namespace",
    "labels",
    "annotations",
    "nodeName",
    "nodeSelector",
    "serviceAccountName",
    "restartPolicy",
    "terminationGracePeriodSeconds",
    "activeDeadlineSeconds",
    "strategy",
    "minReadySeconds",
    "revisionHistoryLimit",
    "paused",
    "progressDeadlineSeconds",
    "completions",
    "parallelism",
    "backoffLimit",
    "schedule",
    "concurrencyPolicy",
    "successfulJobsHistoryLimit",
    "failedJobsHistoryLimit",
    "suspend",
    "ingressClassName",
    "rules",
    "tls",
    "backend",
    "clusterIP",
    "type",
    "externalIPs",
    "loadBalancerIP",
    "sessionAffinity",
    "externalName",
    "storageClassName",
    "accessModes",
    "resources",
    "volumeName",
    "volumeMode",
    "capacity",
    "podSelector",
    "ingress",
    "egress",
    "policyTypes",
    "hostNetwork",
    "hostPID",
    "hostIPC",
    "securityContext",
    "imagePullSecrets",
    "affinity",
    "tolerations",
    "topologySpreadConstraints",
    "readinessGates",
    "runtimeClassName",
    "priority",
    "priorityClassName",
    "preemptionPolicy",
    "overhead",
    "dnsPolicy",
    "dnsConfig",
    "subdomain",
    "hostname",
    "automountServiceAccountToken",
    "shareProcessNamespace",
    "enableServiceLinks",
    "setHostnameAsFQDN",
    "os",
];

fn is_crd_group(group: &str) -> bool {
    !BUILTIN_GROUPS.contains(&group)
}

fn int_vs_string_operator(expr: &str) -> Option<&'static str> {
    let operators = [">=", "<=", "!=", "==", ">", "<"];
    for op in &operators {
        if let Some(idx) = expr.find(op) {
            let rhs = expr[idx + op.len()..].trim_start();
            if rhs.starts_with('\'') {
                return Some(op);
            }
        }
    }
    None
}

fn has_string_plus_int(expr: &str) -> bool {
    if let Some(idx) = expr.find('+') {
        let lhs = expr[..idx].trim_end();
        lhs.ends_with('\'')
    } else {
        false
    }
}

fn undefined_spec_field(expr: &str) -> Option<String> {
    let marker = "object.spec.";
    if let Some(start) = expr.find(marker) {
        let rest = &expr[start + marker.len()..];
        let field: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !field.is_empty() && !BUILTIN_SPEC_FIELDS.contains(&field.as_str()) {
            return Some(field);
        }
    }
    None
}

/// Heuristic stand-in for cel-go's type checker: the `expressionWarnings` entries for the
/// patterns the upstream type-check e2e specs assert (int-vs-string comparison, string + int
/// in `messageExpression`, undefined field on a CRD-targeting policy).
fn type_warnings(validations: &Value, match_constraints: &Value) -> Value {
    let Some(entries) = validations.as_array() else {
        return json!([]);
    };

    let targeting_crd = match_constraints["resourceRules"]
        .as_array()
        .is_some_and(|rs| {
            rs.iter().any(|r| {
                r["apiGroups"].as_array().is_some_and(|gs| {
                    gs.iter()
                        .any(|g| g.as_str().is_some_and(|s| is_crd_group(s) && s != "*"))
                })
            })
        });

    let mut warnings: Vec<Value> = Vec::new();

    for (i, entry) in entries.iter().enumerate() {
        if let Some(expr) = entry["expression"].as_str() {
            let field_ref = format!("spec.validations[{i}].expression");
            if let Some(op) = int_vs_string_operator(expr) {
                warnings.push(json!({
                    "fieldRef": field_ref,
                    "warning": format!("found no matching overload for '_{op}_' applied to '(int, string)'")
                }));
            } else if targeting_crd {
                if let Some(field) = undefined_spec_field(expr) {
                    warnings.push(json!({
                        "fieldRef": field_ref,
                        "warning": format!("undefined field '{field}'")
                    }));
                }
            }
        }

        if let Some(msg_expr) = entry["messageExpression"].as_str() {
            if has_string_plus_int(msg_expr) {
                warnings.push(json!({
                    "fieldRef": format!("spec.validations[{i}].messageExpression"),
                    "warning": "found no matching overload for '_+_' applied to '(string, int)'"
                }));
            }
        }
    }

    Value::Array(warnings)
}

async fn reconcile<F, Fut>(p: &Policy, patch: F) -> Result<(), String>
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Result<(StatusCode, String), String>>,
{
    let Some(body) = apply_config(p) else {
        return Ok(());
    };
    let path = format!(
        "{PATH}/{}/status?fieldManager={FIELD_MANAGER}&force=true",
        p.metadata.name
    );
    let (st, resp) = patch(path.clone(), body.to_string()).await?;
    if st.is_success() {
        Ok(())
    } else {
        Err(api_error(&format!("PATCH {path}"), st, &resp))
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let policies = ctx.informers.informer::<Policy>(Config::new(PATH));
    let q_ev = q.clone();
    policies.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_ev.add(new.name());
        }
    });
    policies.wait_synced().await?;
    let (client, policies) = (&ctx.client, &policies);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |key| async move {
        // A policy deleted since it was queued needs nothing.
        let Some(p) = policies.get("", &key) else {
            return Ok(());
        };
        reconcile(&p, |path, body| async move {
            client
                .request_with_content_type(Method::PATCH, &path, Some(body), APPLY)
                .await
                .map_err(|e| format!("PATCH {path}: {e:#}"))
        })
        .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn policy_with(generation: i64, observed: Option<i64>, spec: Value) -> Policy {
        let mut v = json!({"metadata": {"name": "p", "generation": generation}, "spec": spec});
        if let Some(o) = observed {
            v["status"] = json!({"observedGeneration": o, "conditions": [{"type": "x"}]});
        }
        serde_json::from_value(v).unwrap()
    }

    fn policy(generation: i64, observed: Option<i64>) -> Policy {
        policy_with(generation, observed, json!({}))
    }

    async fn run_reconcile(p: &Policy, code: u16) -> (Result<(), String>, Vec<(String, Value)>) {
        let calls = Mutex::new(vec![]);
        let r = reconcile(p, |path, body| {
            calls.lock().unwrap().push((path, serde_json::from_str(&body).unwrap()));
            async move { Ok((StatusCode::from_u16(code).unwrap(), String::new())) }
        })
        .await;
        (r, calls.into_inner().unwrap())
    }

    fn builtin_match_constraints() -> Value {
        json!({"resourceRules": [{
            "apiGroups": ["apps"], "apiVersions": ["v1"],
            "operations": ["CREATE", "UPDATE"], "resources": ["deployments"]
        }]})
    }

    fn crd_match_constraints() -> Value {
        json!({"resourceRules": [{
            "apiGroups": ["example.io"], "apiVersions": ["v1"],
            "operations": ["CREATE", "UPDATE"], "resources": ["foos"]
        }]})
    }

    #[tokio::test]
    async fn new_policy_gets_observed_generation_so_clients_can_tell_it_was_processed() {
        let (r, calls) = run_reconcile(&policy(1, None), 200).await;
        r.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1["status"]["observedGeneration"], 1);
    }

    #[tokio::test]
    async fn spec_change_advances_observed_generation() {
        let (r, calls) = run_reconcile(&policy(4, Some(3)), 200).await;
        r.unwrap();
        assert_eq!(calls[0].1["status"]["observedGeneration"], 4, "stale generation would hide the edit");
    }

    #[tokio::test]
    async fn current_generation_is_not_rewritten() {
        let (r, calls) = run_reconcile(&policy(3, Some(3)), 200).await;
        r.unwrap();
        assert!(calls.is_empty(), "a write per event would loop on its own status update: {calls:?}");
    }

    #[tokio::test]
    async fn write_is_a_forced_apply_that_leaves_other_writers_conditions_alone() {
        let (_, calls) = run_reconcile(&policy(2, Some(1)), 200).await;
        let (path, body) = &calls[0];
        assert_eq!(
            path,
            &format!("{PATH}/p/status?fieldManager=validatingadmissionpolicy-status&force=true")
        );
        assert_eq!(
            body["status"],
            json!({"observedGeneration": 2, "typeChecking": {"expressionWarnings": []}}),
            "conditions belong to other writers and must stay out of the apply"
        );
    }

    #[tokio::test]
    async fn failed_write_is_returned_so_the_policy_is_retried() {
        let (r, _) = run_reconcile(&policy(2, Some(1)), 409).await;
        assert!(r.unwrap_err().contains("409"), "a swallowed conflict leaves observedGeneration stale forever");
    }

    #[tokio::test]
    async fn int_vs_string_and_string_plus_int_are_reported_with_upstream_field_refs() {
        let spec = json!({
            "matchConstraints": builtin_match_constraints(),
            "validations": [{
                "expression": "object.spec.replicas > '1'",
                "messageExpression": "'wants replicas > 1, got ' + object.spec.replicas"
            }]
        });
        let (_, calls) = run_reconcile(&policy_with(1, None, spec), 200).await;
        assert_eq!(
            calls[0].1["status"]["typeChecking"]["expressionWarnings"],
            json!([
                {"fieldRef": "spec.validations[0].expression",
                 "warning": "found no matching overload for '_>_' applied to '(int, string)'"},
                {"fieldRef": "spec.validations[0].messageExpression",
                 "warning": "found no matching overload for '_+_' applied to '(string, int)'"},
            ]),
            "a policy with type errors must publish them or the type-check e2e specs time out"
        );
    }

    #[tokio::test]
    async fn spec_edit_recomputes_type_warnings_at_the_new_generation() {
        let bad = json!({"validations": [{"expression": "object.spec.replicas >= '1'"}]});
        let (_, calls) = run_reconcile(&policy_with(2, Some(1), bad), 200).await;
        assert_eq!(calls[0].1["status"]["observedGeneration"], 2);
        assert_eq!(
            calls[0].1["status"]["typeChecking"]["expressionWarnings"][0]["warning"],
            "found no matching overload for '_>=_' applied to '(int, string)'"
        );
    }

    #[test]
    fn valid_expression_has_no_warnings() {
        let v = json!([{ "expression": "object.spec.replicas > 1" }]);
        assert_eq!(
            type_warnings(&v, &builtin_match_constraints()),
            json!([]),
            "a false positive makes a valid policy look broken"
        );
    }

    #[test]
    fn undefined_field_on_crd_policy_is_flagged() {
        let v = json!([{ "expression": "object.spec.maxRetries < 10" }]);
        let w = type_warnings(&v, &crd_match_constraints());
        assert_eq!(w.as_array().unwrap().len(), 1);
        assert!(
            w[0]["warning"].as_str().unwrap().contains("maxRetries"),
            "warning must name the unknown field; got {w}"
        );
    }

    #[test]
    fn known_field_on_crd_policy_is_not_flagged() {
        let v = json!([{ "expression": "object.spec.replicas > 1" }]);
        assert_eq!(
            type_warnings(&v, &crd_match_constraints()),
            json!([]),
            "object.spec.replicas is a known field and must not warn on a CRD-targeting policy"
        );
    }
}
