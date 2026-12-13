//! Records `status.observedGeneration` on each ValidatingAdmissionPolicy so clients can tell
//! whether the policy's current spec has been processed.
//!
//! Matches upstream's `validatingadmissionpolicystatus` except that `status.typeChecking` is
//! never written: u7s has no static CEL type checker, and an empty `typeChecking` would claim
//! "checked, no warnings". The write is upstream's: a forced server-side apply of the status
//! subresource under field manager `validatingadmissionpolicy-status`, so other writers'
//! status fields (`conditions`, `typeChecking`) are left alone.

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
            "status": {"observedGeneration": p.metadata.generation},
        })
    })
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

    fn policy(generation: i64, observed: Option<i64>) -> Policy {
        let mut v = json!({"metadata": {"name": "p", "generation": generation}, "spec": {}});
        if let Some(o) = observed {
            v["status"] = json!({"observedGeneration": o, "conditions": [{"type": "x"}]});
        }
        serde_json::from_value(v).unwrap()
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
    async fn write_is_a_forced_apply_of_observed_generation_only() {
        let (_, calls) = run_reconcile(&policy(2, Some(1)), 200).await;
        let (path, body) = &calls[0];
        assert_eq!(
            path,
            &format!("{PATH}/p/status?fieldManager=validatingadmissionpolicy-status&force=true")
        );
        assert_eq!(
            body["status"],
            json!({"observedGeneration": 2}),
            "conditions owned by other writers must stay out of the apply, and an empty \
             typeChecking would falsely report 'checked, no warnings'"
        );
    }

    #[tokio::test]
    async fn failed_write_is_returned_so_the_policy_is_retried() {
        let (r, _) = run_reconcile(&policy(2, Some(1)), 409).await;
        assert!(r.unwrap_err().contains("409"), "a swallowed conflict leaves observedGeneration stale forever");
    }
}
