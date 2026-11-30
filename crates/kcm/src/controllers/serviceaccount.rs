//! Ensures a `default` ServiceAccount exists in every active namespace and
//! recreates it when deleted. Pods in a namespace without one are rejected by
//! the ServiceAccount admission plugin.
//!
//! Matches upstream's `serviceaccounts_controller`: namespaces that are not
//! Active are skipped, a namespace that terminates mid-create is tolerated,
//! and failures are retried.

use super::Ctx;
use crate::{
    informer::{Config, Event, Informer, Object},
    narrow::{Meta, NarrowNs},
    workqueue,
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::json;

pub const NAME: &str = "serviceaccount-controller";
pub const DEFAULT_SA: &str = "default";

#[derive(Deserialize)]
pub struct NarrowSa {
    pub metadata: Meta,
}

impl Object for NarrowSa {
    fn key(&self) -> String {
        self.metadata.key()
    }
}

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
    let (q, rx) = workqueue::queue();
    let q_ns = q.clone();
    let namespaces = Informer::<NarrowNs>::spawn(
        ctx.client.clone(),
        Config::new("/api/v1/namespaces"),
        move |ev| {
            if let Event::Applied(k) = ev {
                q_ns.add(k.trim_start_matches('/'));
            }
        },
    );
    let q_sa = q.clone();
    let mut cfg = Config::new("/api/v1/serviceaccounts");
    cfg.field_selector = Some(format!("metadata.name={DEFAULT_SA}"));
    let accounts = Informer::<NarrowSa>::spawn(ctx.client.clone(), cfg, move |ev| {
        if let Event::Deleted(k) = ev {
            q_sa.add(k.split_once('/').map_or(k.as_str(), |(ns, _)| ns));
        }
    });
    accounts.wait_synced().await;
    namespaces.wait_synced().await;
    tracing::info!("{NAME} started");

    let client = &ctx.client;
    let (namespaces, accounts) = (&namespaces, &accounts);
    workqueue::run(q, rx, workqueue::RETRY, |ns| async move {
        let action = namespaces.with(|n| {
            accounts.with(|a| {
                plan(
                    n.get(&format!("/{ns}")),
                    a.contains_key(&format!("{ns}/{DEFAULT_SA}")),
                )
            })
        });
        apply(client, &ns, action).await
    })
    .await;
    Err("work queue closed".into())
}

async fn apply(client: &HyperApiClient, ns: &str, action: Action) -> Result<(), String> {
    if action == Action::None {
        return Ok(());
    }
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
    st == StatusCode::CONFLICT
        || (st == StatusCode::FORBIDDEN && body.contains("NamespaceTerminating"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "unable to create new content in namespace x because it is being terminated: NamespaceTerminating"
        ));
        assert!(!tolerated(StatusCode::FORBIDDEN, "RBAC: denied"));
        assert!(!tolerated(StatusCode::NOT_FOUND, ""));
    }
}
