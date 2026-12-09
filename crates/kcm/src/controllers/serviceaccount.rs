//! Ensures a `default` ServiceAccount exists in every active namespace and
//! recreates it when deleted. Pods in a namespace without one are rejected by
//! the ServiceAccount admission plugin.
//!
//! Matches upstream's `serviceaccounts_controller`: namespaces that are not
//! Active are skipped, a namespace that terminates mid-create is tolerated,
//! and failures are retried.

use super::Ctx;
use crate::{
    api::namespace_terminating,
    informer::{Config, Event, Object},
    narrow::{namespaced_object, Meta, NarrowNs},
    workqueue,
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::json;

pub const NAME: &str = "serviceaccount-controller";
/// Upstream runs one worker.
const WORKERS: usize = 1;
pub const DEFAULT_SA: &str = "default";

#[derive(Deserialize)]
pub struct NarrowSa {
    pub metadata: Meta,
}

namespaced_object!(NarrowSa);

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Create,
}

/// `ns` is the namespace's cached object (None if gone), `sa_cached` whether the cache holds
/// the default ServiceAccount.
pub fn plan(ns: Option<&NarrowNs>, sa_cached: bool) -> Action {
    let active = ns
        .and_then(|n| n.status.as_ref())
        .and_then(|s| s.phase.as_deref())
        .is_some_and(|p| p == "Active");
    if active && !sa_cached {
        Action::Create
    } else {
        Action::None
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let namespaces = ctx.informers.namespaces();
    let q_ns = q.clone();
    namespaces.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_ns.add(new.name());
        }
    });
    let mut cfg = Config::new("/api/v1/serviceaccounts");
    cfg.field_selector = Some(format!("metadata.name={DEFAULT_SA}"));
    let accounts = ctx.informers.informer::<NarrowSa>(cfg);
    let q_sa = q.clone();
    accounts.subscribe(move |ev| {
        if let Event::Deleted(sa) = ev {
            q_sa.add(sa.namespace());
        }
    });
    accounts.wait_synced().await?;
    namespaces.wait_synced().await?;
    let client = &ctx.client;
    let (namespaces, accounts) = (&namespaces, &accounts);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |ns| async move {
        let n = namespaces.get("", &ns);
        let action = plan(n.as_deref(), accounts.get(&ns, DEFAULT_SA).is_some());
        apply(client, &ns, action).await
    })
    .await
}

async fn apply(client: &HyperApiClient, ns: &str, action: Action) -> Result<(), String> {
    if action == Action::None {
        return Ok(());
    }
    tracing::info!("creating default ServiceAccount in namespace {ns}");
    let path = format!("/api/v1/namespaces/{ns}/serviceaccounts");
    let sa =
        json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": DEFAULT_SA}});
    let (st, body) = client
        .request(Method::POST, &path, Some(sa.to_string()))
        .await
        .map_err(|e| format!("{e:#}"))?;
    if st.is_success() || tolerated(st, &body) {
        Ok(())
    } else {
        Err(format!("{path}: HTTP {st}: {body}"))
    }
}

/// Already exists (stale cache) or the namespace is terminating: nothing to create, and
/// retrying cannot help.
fn tolerated(st: StatusCode, body: &str) -> bool {
    st == StatusCode::CONFLICT || namespace_terminating(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS_TERMINATING: &str = r#"{"kind":"Status","message":"unable to create new content in namespace x because it is being terminated","details":{"causes":[{"reason":"NamespaceTerminating"}]}}"#;

    fn ns(phase: Option<&str>) -> NarrowNs {
        serde_json::from_value(json!({"metadata": {"name": "n"}, "status": {"phase": phase}}))
            .unwrap()
    }

    #[test]
    fn active_namespace_without_default_sa_gets_one() {
        assert_eq!(plan(Some(&ns(Some("Active"))), false), Action::Create);
    }

    #[test]
    fn existing_default_sa_is_left_alone() {
        assert_eq!(plan(Some(&ns(Some("Active"))), true), Action::None);
    }

    #[test]
    fn terminating_or_deleted_namespace_gets_no_sa() {
        assert_eq!(
            plan(Some(&ns(Some("Terminating"))), false),
            Action::None,
            "creating into a terminating namespace is rejected and would retry forever"
        );
        assert_eq!(plan(None, false), Action::None);
    }

    #[test]
    fn create_races_are_tolerated_real_errors_retried() {
        assert!(tolerated(StatusCode::CONFLICT, ""));
        assert!(tolerated(
            StatusCode::FORBIDDEN,
            NS_TERMINATING
        ));
        assert!(
            !tolerated(
                StatusCode::FORBIDDEN,
                r#"{"message":"quota: NamespaceTerminating is mentioned but is no cause"}"#
            ),
            "only the structured cause may suppress an error"
        );
        assert!(!tolerated(StatusCode::FORBIDDEN, "RBAC: denied"));
        assert!(!tolerated(StatusCode::NOT_FOUND, ""));
    }
}
