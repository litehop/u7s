//! Publishes the cluster CA bundle as ConfigMap `kube-root-ca.crt` (key
//! `ca.crt`) in every namespace. Pods that project a service account token
//! mount it; without it they never start.
//!
//! Matches upstream's `rootcacertpublisher`: create when missing, restore the
//! data and the description annotation on drift, skip terminating namespaces.

use super::Ctx;
use crate::{
    informer::{Config, Event, Informer},
    narrow::{NarrowCm, NarrowNs},
    workqueue,
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde_json::{json, Map, Value};

pub const NAME: &str = "root-ca-certificate-publisher-controller";
pub const CONFIGMAP: &str = "kube-root-ca.crt";
const DESCRIPTION_KEY: &str = "kubernetes.io/description";
const DESCRIPTION: &str = "Contains a CA bundle that can be used to verify the kube-apiserver when using internal endpoints such as the internal service IP or kubernetes.default.svc. No other usage is guaranteed across distributions of Kubernetes clusters.";

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Create,
    /// Merge-patch body restoring the data and the description annotation.
    Patch(Value),
}

/// `ns` is the namespace's cached object (None if gone), `cm` the cached ConfigMap.
pub fn plan(ns: Option<&NarrowNs>, cm: Option<&NarrowCm>, root_ca: &str) -> Action {
    let Some(ns) = ns else {
        return Action::None;
    };
    let terminating = ns
        .status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .is_some_and(|p| p != "Active");
    if terminating {
        return Action::None;
    }
    let Some(cm) = cm else {
        return Action::Create;
    };
    let data_ok = cm
        .data
        .as_ref()
        .is_some_and(|d| d.len() == 1 && d.get("ca.crt").map(String::as_str) == Some(root_ca));
    let described = cm
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(DESCRIPTION_KEY))
        .is_some_and(|d| !d.is_empty());
    if data_ok && described {
        return Action::None;
    }
    Action::Patch(restore(cm.data.iter().flat_map(|d| d.keys()), root_ca))
}

/// Foreign keys in `existing` are nulled out; the cache may not hold them yet, which is fine:
/// the watch event for the write requeues the namespace and the next plan removes any left.
fn restore<'a>(existing: impl Iterator<Item = &'a String>, root_ca: &str) -> Value {
    let mut data = Map::new();
    for k in existing {
        data.insert(k.clone(), Value::Null);
    }
    data.insert("ca.crt".into(), json!(root_ca));
    json!({
        "metadata": {"annotations": {DESCRIPTION_KEY: DESCRIPTION}},
        "data": data,
    })
}

/// A create that loses to the apiserver's own seeding means the ConfigMap exists and our cache has
/// not seen it: reconcile it now instead of backing off.
fn on_conflict(action: &Action, st: StatusCode, root_ca: &str) -> Option<Action> {
    (matches!(action, Action::Create) && st == StatusCode::CONFLICT)
        .then(|| Action::Patch(restore(std::iter::empty(), root_ca)))
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let root_ca = std::fs::read_to_string(&ctx.root_ca_file)
        .map_err(|e| format!("reading root CA {}: {e}", ctx.root_ca_file))?;
    if root_ca.trim().is_empty() {
        return Err(format!("root CA {} is empty", ctx.root_ca_file));
    }

    let (q, rx) = workqueue::queue();
    let q_ns = q.clone();
    let namespaces = Informer::<NarrowNs>::spawn(
        ctx.client.clone(),
        Config::new("/api/v1/namespaces"),
        move |ev| match ev {
            Event::Applied(k) | Event::Deleted(k) => q_ns.add(k.trim_start_matches('/')),
        },
    );
    let q_cm = q.clone();
    let mut cfg = Config::new("/api/v1/configmaps");
    cfg.field_selector = Some(format!("metadata.name={CONFIGMAP}"));
    let configmaps = Informer::<NarrowCm>::spawn(ctx.client.clone(), cfg, move |ev| match ev {
        Event::Applied(k) | Event::Deleted(k) => {
            q_cm.add(k.split_once('/').map_or(k.as_str(), |(ns, _)| ns))
        }
    });
    namespaces.wait_synced().await;
    configmaps.wait_synced().await;
    tracing::info!("{NAME} started");

    let (client, root_ca) = (&ctx.client, &root_ca);
    let (namespaces, configmaps) = (&namespaces, &configmaps);
    workqueue::run(q, rx, workqueue::RETRY, |ns| async move {
        let action = namespaces.with(|n| {
            configmaps.with(|c| {
                plan(
                    n.get(&format!("/{ns}")),
                    c.get(&format!("{ns}/{CONFIGMAP}")),
                    root_ca,
                )
            })
        });
        apply(client, &ns, action, root_ca).await
    })
    .await;
    Err("work queue closed".into())
}

pub async fn apply(
    client: &HyperApiClient,
    ns: &str,
    action: Action,
    root_ca: &str,
) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{ns}/configmaps");
    if action == Action::None {
        return Ok(());
    }
    let mut action = action;
    loop {
        let (st, body) = send(client, &path, &action, root_ca).await?;
        if let Some(next) = on_conflict(&action, st, root_ca) {
            action = next;
            continue;
        }
        return if st.is_success() || tolerated(st, &body) {
            Ok(())
        } else {
            Err(format!("{path}: HTTP {st}: {body}"))
        };
    }
}

async fn send(
    client: &HyperApiClient,
    path: &str,
    action: &Action,
    root_ca: &str,
) -> Result<(StatusCode, String), String> {
    match action {
        Action::None => Ok((StatusCode::OK, String::new())), // never sent; apply returns first
        Action::Create => {
            let cm = json!({
                "apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": CONFIGMAP, "annotations": {DESCRIPTION_KEY: DESCRIPTION}},
                "data": {"ca.crt": root_ca},
            });
            client
                .request(Method::POST, path, Some(cm.to_string()))
                .await
        }
        Action::Patch(p) => {
            client
                .request_with_content_type(
                    Method::PATCH,
                    &format!("{path}/{CONFIGMAP}"),
                    Some(p.to_string()),
                    "application/merge-patch+json",
                )
                .await
        }
    }
    .map_err(|e| format!("{e:#}"))
}

/// The namespace is gone or terminating: nothing to publish, and retrying cannot help.
fn tolerated(st: StatusCode, body: &str) -> bool {
    st == StatusCode::NOT_FOUND
        || (st == StatusCode::FORBIDDEN && body.contains("NamespaceTerminating"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CA: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    fn ns(phase: Option<&str>) -> NarrowNs {
        serde_json::from_value(json!({"metadata": {"name": "n"}, "status": {"phase": phase}}))
            .unwrap()
    }

    fn cm(data: Value, annotation: Option<&str>) -> NarrowCm {
        let a = annotation.map(|v| json!({DESCRIPTION_KEY: v}));
        serde_json::from_value(
            json!({"metadata": {"name": CONFIGMAP, "namespace": "n", "annotations": a}, "data": data}),
        )
        .unwrap()
    }

    #[test]
    fn missing_configmap_is_created() {
        assert_eq!(plan(Some(&ns(Some("Active"))), None, CA), Action::Create);
    }

    #[test]
    fn matching_configmap_is_left_alone() {
        let c = cm(json!({"ca.crt": CA}), Some("x"));
        assert_eq!(plan(Some(&ns(Some("Active"))), Some(&c), CA), Action::None);
    }

    #[test]
    fn terminating_namespace_gets_no_configmap() {
        assert_eq!(
            plan(Some(&ns(Some("Terminating"))), None, CA),
            Action::None,
            "creating into a terminating namespace is rejected and would retry forever"
        );
    }

    #[test]
    fn deleted_namespace_is_ignored() {
        let c = cm(json!({"ca.crt": CA}), Some("x"));
        assert_eq!(plan(None, Some(&c), CA), Action::None);
    }

    #[test]
    fn edited_ca_and_foreign_keys_are_restored() {
        let c = cm(json!({"ca.crt": "tampered", "extra": "1"}), Some("x"));
        let Action::Patch(p) = plan(Some(&ns(Some("Active"))), Some(&c), CA) else {
            panic!("drift must be patched");
        };
        assert_eq!(
            p["data"],
            json!({"ca.crt": CA, "extra": null}),
            "pods trust this CA; extra keys are removed as upstream's Update does"
        );
    }

    #[test]
    fn missing_description_annotation_is_restored() {
        let c = cm(json!({"ca.crt": CA}), None);
        assert!(matches!(
            plan(Some(&ns(Some("Active"))), Some(&c), CA),
            Action::Patch(_)
        ));
        let empty = cm(json!({"ca.crt": CA}), Some(""));
        assert!(matches!(
            plan(Some(&ns(Some("Active"))), Some(&empty), CA),
            Action::Patch(_)
        ));
    }

    #[test]
    fn create_losing_to_apiserver_seeding_reconciles_immediately() {
        let Some(Action::Patch(p)) = on_conflict(&Action::Create, StatusCode::CONFLICT, CA) else {
            panic!("409 on create must turn into a patch, not a backoff retry");
        };
        assert_eq!(p["data"], json!({"ca.crt": CA}));
        assert_eq!(p["metadata"]["annotations"][DESCRIPTION_KEY], DESCRIPTION);
        assert!(on_conflict(&Action::Create, StatusCode::FORBIDDEN, CA).is_none());
        assert!(
            on_conflict(&Action::Patch(json!({})), StatusCode::CONFLICT, CA).is_none(),
            "a conflicting patch is a real error, not an exists-race"
        );
    }

    #[test]
    fn terminating_namespace_errors_are_tolerated_others_retried() {
        assert!(tolerated(StatusCode::NOT_FOUND, ""));
        assert!(tolerated(
            StatusCode::FORBIDDEN,
            "unable to create new content in namespace x because it is being terminated: NamespaceTerminating"
        ));
        assert!(!tolerated(StatusCode::FORBIDDEN, "RBAC: denied"));
        assert!(!tolerated(StatusCode::CONFLICT, ""));
    }
}
