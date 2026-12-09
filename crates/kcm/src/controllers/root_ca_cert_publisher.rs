//! Publishes the cluster CA bundle as ConfigMap `kube-root-ca.crt` (key
//! `ca.crt`) in every namespace. Pods that project a service account token
//! mount it; without it they never start.
//!
//! Matches upstream's `rootcacertpublisher`: create when missing, restore the
//! data and the description annotation on drift by updating the cached copy
//! (the role grants create and update, not get or patch), skip terminating
//! namespaces.

use super::Ctx;
use crate::{
    api::namespace_terminating,
    informer::{Config, Object},
    narrow::NarrowNs,
    workqueue,
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};

pub const NAME: &str = "root-ca-certificate-publisher-controller";
/// Upstream runs one worker.
const WORKERS: usize = 1;
pub const CONFIGMAP: &str = "kube-root-ca.crt";
const DESCRIPTION_KEY: &str = "kubernetes.io/description";
const DESCRIPTION: &str = "Contains a CA bundle that can be used to verify the kube-apiserver when using internal endpoints such as the internal service IP or kubernetes.default.svc. No other usage is guaranteed across distributions of Kubernetes clusters.";

/// The whole cached ConfigMap: an update is a PUT of the full object, so the narrow shape the
/// other controllers cache would drop labels, owner references and the like.
#[derive(Clone, Debug)]
pub struct CachedCm(pub Value);

impl<'de> Deserialize<'de> for CachedCm {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Value::deserialize(d).map(CachedCm)
    }
}

impl Object for CachedCm {
    fn namespace(&self) -> &str {
        self.0["metadata"]["namespace"].as_str().unwrap_or("")
    }
    fn name(&self) -> &str {
        self.0["metadata"]["name"].as_str().unwrap_or("")
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Create,
    /// The cached ConfigMap with data and description annotation restored, PUT at its cached
    /// resourceVersion: a concurrent writer makes the apiserver answer 409 and the sync retries.
    Update(Value),
}

/// `ns` is the namespace's cached object (None if gone), `cm` the cached ConfigMap.
pub fn plan(ns: Option<&NarrowNs>, cm: Option<&CachedCm>, root_ca: &str) -> Action {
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
    let data_ok = cm.0["data"]
        .as_object()
        .is_some_and(|d| d.len() == 1 && d.get("ca.crt").and_then(Value::as_str) == Some(root_ca));
    let no_binary = cm.0["binaryData"].as_object().is_none_or(|b| b.is_empty());
    let described =cm.0["metadata"]["annotations"][DESCRIPTION_KEY]
        .as_str()
        .is_some_and(|d| !d.is_empty());
    if data_ok && no_binary && described {
        return Action::None;
    }
    let mut next = cm.0.clone();
    restore(&mut next, root_ca);
    Action::Update(next)
}

/// Replaces the data wholesale, so foreign keys disappear as with upstream's Update.
fn restore(cm: &mut Value, root_ca: &str) {
    cm["data"] = json!({"ca.crt": root_ca});
    if let Some(o) = cm.as_object_mut() {
        o.remove("binaryData");
    }
    if !cm["metadata"]["annotations"].is_object() {
        cm["metadata"]["annotations"] = json!({});
    }
    cm["metadata"]["annotations"][DESCRIPTION_KEY] = json!(DESCRIPTION);
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let root_ca = std::fs::read_to_string(&ctx.root_ca_file)
        .map_err(|e| format!("reading root CA {}: {e}", ctx.root_ca_file))?;
    if root_ca.trim().is_empty() {
        return Err(format!("root CA {} is empty", ctx.root_ca_file));
    }

    let q = workqueue::queue();
    let namespaces = ctx.informers.namespaces();
    let q_ns = q.clone();
    namespaces.subscribe(move |ev| q_ns.add(ev.object().name()));
    let mut cfg = Config::new("/api/v1/configmaps");
    cfg.field_selector = Some(format!("metadata.name={CONFIGMAP}"));
    let configmaps = ctx.informers.informer::<CachedCm>(cfg);
    let q_cm = q.clone();
    configmaps.subscribe(move |ev| q_cm.add(ev.object().namespace()));
    namespaces.wait_synced().await?;
    configmaps.wait_synced().await?;
    let (client, root_ca) = (&ctx.client, &root_ca);
    let (namespaces, configmaps) = (&namespaces, &configmaps);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |ns| async move {
        let (n, c) = (namespaces.get("", &ns), configmaps.get(&ns, CONFIGMAP));
        let action = plan(n.as_deref(), c.as_deref(), root_ca);
        apply(client, &ns, action, root_ca).await
    })
    .await
}

/// A 409 on create means the apiserver's own seeding won, which is a success: the seeded ConfigMap's watch
/// event requeues the namespace and the next plan updates it.
pub async fn apply(
    client: &HyperApiClient,
    ns: &str,
    action: Action,
    root_ca: &str,
) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{ns}/configmaps");
    let (method, url, body) = match action {
        Action::None => return Ok(()),
        Action::Create => {
            let cm = json!({
                "apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {"name": CONFIGMAP, "annotations": {DESCRIPTION_KEY: DESCRIPTION}},
                "data": {"ca.crt": root_ca},
            });
            (Method::POST, path.clone(), cm)
        }
        Action::Update(cm) => (Method::PUT, format!("{path}/{CONFIGMAP}"), cm),
    };
    let (st, resp) = client
        .request(method.clone(), &url, Some(body.to_string()))
        .await
        .map_err(|e| format!("{method} {url}: {e:#}"))?;
    let exists = method == Method::POST && st == StatusCode::CONFLICT;
    if st.is_success() || exists || tolerated(st, &resp) {
        Ok(())
    } else {
        Err(format!("{method} {url}: HTTP {st}: {resp}"))
    }
}

/// The namespace is gone or terminating: nothing to publish, and retrying cannot help.
fn tolerated(st: StatusCode, body: &str) -> bool {
    st == StatusCode::NOT_FOUND || namespace_terminating(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS_TERMINATING: &str = r#"{"kind":"Status","message":"unable to create new content in namespace x because it is being terminated","details":{"causes":[{"reason":"NamespaceTerminating"}]}}"#;

    const CA: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    fn ns(phase: Option<&str>) -> NarrowNs {
        serde_json::from_value(json!({"metadata": {"name": "n"}, "status": {"phase": phase}}))
            .unwrap()
    }

    fn cm(data: Value, annotation: Option<&str>) -> CachedCm {
        let a = annotation.map(|v| json!({DESCRIPTION_KEY: v}));
        serde_json::from_value(json!({"metadata": {"name": CONFIGMAP, "namespace": "n",
            "resourceVersion": "7", "labels": {"k": "v"}, "annotations": a}, "data": data}))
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
    fn edited_ca_and_foreign_keys_are_restored_on_the_cached_copy() {
        let c = cm(json!({"ca.crt": "tampered", "extra": "1"}), Some("x"));
        let Action::Update(u) = plan(Some(&ns(Some("Active"))), Some(&c), CA) else {
            panic!("drift must be updated");
        };
        assert_eq!(
            u["data"],
            json!({"ca.crt": CA}),
            "pods trust this CA; extra keys are removed as upstream's Update does"
        );
        assert_eq!(
            u["metadata"]["resourceVersion"], "7",
            "the cached resourceVersion makes a concurrent writer fail the PUT with 409"
        );
        assert_eq!(
            u["metadata"]["labels"],
            json!({"k": "v"}),
            "a PUT replaces the object, so fields we do not own must be carried over"
        );
    }

    #[test]
    fn foreign_binary_data_is_removed() {
        let mut v = serde_json::to_value(&cm(json!({"ca.crt": CA}), Some("x")).0).unwrap();
        v["binaryData"] = json!({"evil": "AAAA"});
        let c: CachedCm = serde_json::from_value(v).unwrap();
        let Action::Update(u) = plan(Some(&ns(Some("Active"))), Some(&c), CA) else {
            panic!("binaryData drift must be updated");
        };
        assert!(
            u.get("binaryData").is_none(),
            "this ConfigMap is mounted into every pod; only ca.crt may live in it"
        );
    }

    #[test]
    fn missing_description_annotation_is_restored() {
        let c = cm(json!({"ca.crt": CA}), None);
        let Action::Update(u) = plan(Some(&ns(Some("Active"))), Some(&c), CA) else {
            panic!("a missing annotation must be restored");
        };
        assert_eq!(u["metadata"]["annotations"][DESCRIPTION_KEY], DESCRIPTION);
        let empty = cm(json!({"ca.crt": CA}), Some(""));
        assert!(matches!(
            plan(Some(&ns(Some("Active"))), Some(&empty), CA),
            Action::Update(_)
        ));
    }

    #[test]
    fn terminating_namespace_errors_are_tolerated_others_retried() {
        assert!(tolerated(StatusCode::NOT_FOUND, ""));
        assert!(tolerated(StatusCode::FORBIDDEN, NS_TERMINATING));
        assert!(
            !tolerated(
                StatusCode::FORBIDDEN,
                r#"{"message":"quota: NamespaceTerminating is mentioned but is no cause"}"#
            ),
            "only the structured cause may suppress an error"
        );
        assert!(!tolerated(StatusCode::FORBIDDEN, "RBAC: denied"));
        assert!(
            !tolerated(StatusCode::CONFLICT, ""),
            "a stale PUT must fail so the namespace is requeued on fresh state"
        );
    }
}
