//! Creates the PersistentVolumeClaim `<pod>-<volume>` for every generic ephemeral volume of a
//! pod, owned by the pod so it is garbage collected with it. Without it a pod with such a volume
//! stays ContainerCreating with no claim.
//!
//! Matches upstream's `ephemeral` controller: pods are handled when first seen, a claim that
//! exists but is not controlled by the pod is a loud error (event plus retry), and a deleted
//! claim re-queues its pod so it is recreated while the pod lives.

use super::Ctx;
use crate::{
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Object},
    narrow::{Pod, Pvc},
    workqueue,
};
use hyper::Method;
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::{json, Value};

pub const NAME: &str = "ephemeral-volume-controller";
/// Upstream default of `--concurrent-ephemeralvolume-syncs`.
const WORKERS: usize = 1;
const COMPONENT: &str = "ephemeral_volume";

#[derive(Deserialize)]
struct LivePod {
    metadata: LiveMeta,
    #[serde(default)]
    spec: LiveSpec,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveMeta {
    name: String,
    uid: String,
    deletion_timestamp: Option<String>,
}

#[derive(Default, Deserialize)]
struct LiveSpec {
    #[serde(default)]
    volumes: Vec<Volume>,
}

#[derive(Deserialize)]
struct Volume {
    name: String,
    ephemeral: Option<Ephemeral>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ephemeral {
    volume_claim_template: Template,
}

#[derive(Deserialize)]
struct Template {
    #[serde(default)]
    metadata: TemplateMeta,
    spec: Value,
}

#[derive(Default, Deserialize)]
struct TemplateMeta {
    labels: Option<Value>,
    annotations: Option<Value>,
}

/// What one pod needs from the cluster, given which claims exist.
#[derive(Debug, PartialEq)]
pub enum Need {
    Create { claim: Value },
    /// The claim exists but is not this pod's.
    NotOwned { claim: String },
}

fn claim_body(pod: &LiveMeta, vol: &Volume, t: &Template) -> Value {
    let mut meta = json!({
        "name": format!("{}-{}", pod.name, vol.name),
        "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": pod.name,
            "uid": pod.uid, "controller": true, "blockOwnerDeletion": true}],
    });
    if let Some(l) = &t.metadata.labels {
        meta["labels"] = l.clone();
    }
    if let Some(a) = &t.metadata.annotations {
        meta["annotations"] = a.clone();
    }
    json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": meta,
        "spec": t.spec})
}

fn controlled_by(pvc: &Pvc, uid: &str) -> bool {
    pvc.metadata
        .owner_references
        .iter()
        .flatten()
        .any(|o| o.controller == Some(true) && o.uid == uid)
}

/// `existing` looks up a claim in the cache by name.
pub fn needs(pod_json: &str, existing: impl Fn(&str) -> Option<std::sync::Arc<Pvc>>) -> Result<Vec<Need>, String> {
    let pod: LivePod = serde_json::from_str(pod_json).map_err(|e| format!("pod: {e}"))?;
    if pod.metadata.deletion_timestamp.is_some() {
        return Ok(vec![]);
    }
    let mut out = vec![];
    for vol in &pod.spec.volumes {
        let Some(e) = &vol.ephemeral else { continue };
        let claim = format!("{}-{}", pod.metadata.name, vol.name);
        out.push(match existing(&claim) {
            Some(pvc) if controlled_by(&pvc, &pod.metadata.uid) => continue,
            Some(_) => Need::NotOwned { claim },
            None => Need::Create {
                claim: claim_body(&pod.metadata, vol, &e.volume_claim_template),
            },
        });
    }
    Ok(out)
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let pvcs = ctx
        .informers
        .informer::<Pvc>(Config::new("/api/v1/persistentvolumeclaims"));
    let q_pod = q.clone();
    pods.subscribe(move |ev| {
        if let Event::Applied { old: None, new } = ev {
            if new.metadata.deletion_timestamp.is_none()
                && new.spec.as_ref().is_some_and(|s| s.has_ephemeral_volume)
            {
                q_pod.add(format!("{}/{}", new.namespace(), new.name()));
            }
        }
    });
    // Recreate a claim someone deleted from under a live pod.
    let q_pvc = q.clone();
    pvcs.subscribe(move |ev| {
        if let Event::Deleted(pvc) = ev {
            let owner = pvc
                .metadata
                .owner_references
                .iter()
                .flatten()
                .find(|o| o.controller == Some(true) && o.kind == "Pod");
            if let Some(o) = owner {
                q_pvc.add(format!("{}/{}", pvc.namespace(), o.name));
            }
        }
    });
    pods.wait_synced().await?;
    pvcs.wait_synced().await?;
    let recorder = Recorder::new(ctx.client.clone(), COMPONENT);
    let (client, pods, pvcs, recorder) = (&ctx.client, &pods, &pvcs, &recorder);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |key| async move {
        let Some((ns, name)) = key.split_once('/') else {
            return Err(format!("bad key {key:?}"));
        };
        let wanted = pods
            .get(ns, name)
            .is_some_and(|p| p.spec.as_ref().is_some_and(|s| s.has_ephemeral_volume));
        if !wanted {
            return Ok(());
        }
        let Some(pod_json) = get_pod(client, ns, name).await? else {
            return Ok(());
        };
        let needed = needs(&pod_json, |c| pvcs.get(ns, c))?;
        for need in needed {
            let (claim, err) = match need {
                Need::NotOwned { claim } => {
                    let e = format!("PVC {ns}/{claim} was not created for pod {ns}/{name} (pod is not owner)");
                    (claim, e)
                }
                Need::Create { claim } => {
                    let cname = claim["metadata"]["name"].as_str().unwrap_or("").to_owned();
                    match create(client, ns, &claim).await {
                        Ok(()) => continue,
                        Err(e) => {
                            let msg = format!("create PVC {cname}: {e}");
                            (cname, msg)
                        }
                    }
                }
            };
            let vol = claim.strip_prefix(&format!("{name}-")).unwrap_or(&claim);
            let uid = pods
                .get(ns, name)
                .and_then(|p| p.metadata.uid.as_deref().map(str::to_owned))
                .unwrap_or_default();
            recorder.emit(
                &Subject { api_version: "v1", kind: "Pod", namespace: ns, name, uid: &uid },
                Kind::Warning,
                "FailedBinding",
                format!("ephemeral volume {vol}: {err}"),
            );
            return Err(format!("pod {key}, ephemeral volume {vol}: {err}"));
        }
        Ok(())
    })
    .await
}

async fn get_pod(client: &HyperApiClient, ns: &str, name: &str) -> Result<Option<String>, String> {
    let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
    let (st, body) = client
        .request(Method::GET, &path, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
    match st.as_u16() {
        404 => Ok(None),
        s if (200..300).contains(&s) => Ok(Some(body)),
        _ => Err(format!("GET {path}: HTTP {st}: {body}")),
    }
}

async fn create(client: &HyperApiClient, ns: &str, claim: &Value) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{ns}/persistentvolumeclaims");
    let (st, body) = client
        .request(Method::POST, &path, Some(claim.to_string()))
        .await
        .map_err(|e| format!("{e:#}"))?;
    if st.is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {st}: {body}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn pod(deleting: bool) -> String {
        json!({"metadata": {"name": "p", "uid": "u1",
                "deletionTimestamp": deleting.then_some("2026-01-01T00:00:00Z")},
            "spec": {"volumes": [
                {"name": "cfg", "emptyDir": {}},
                {"name": "scratch", "ephemeral": {"volumeClaimTemplate": {
                    "metadata": {"labels": {"a": "b"}, "annotations": {"x": "y"}},
                    "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": "fast",
                             "resources": {"requests": {"storage": "1Gi"}}}}}}]}})
        .to_string()
    }

    fn pvc(owner_uid: Option<&str>) -> Arc<Pvc> {
        let owners = owner_uid.map(|u| json!([{"apiVersion": "v1", "kind": "Pod", "name": "p",
            "uid": u, "controller": true}]));
        Arc::new(
            serde_json::from_value(json!({"metadata": {"name": "p-scratch",
                "ownerReferences": owners}}))
            .unwrap(),
        )
    }

    #[test]
    fn missing_claim_is_created_owned_by_the_pod_with_the_template_verbatim() {
        let n = needs(&pod(false), |_| None).unwrap();
        let [Need::Create { claim }] = &n[..] else {
            panic!("one ephemeral volume needs one claim, got {n:?}");
        };
        assert_eq!(claim["metadata"]["name"], "p-scratch");
        let o = &claim["metadata"]["ownerReferences"][0];
        assert_eq!((o["uid"].as_str(), o["controller"].as_bool()), (Some("u1"), Some(true)));
        assert_eq!(o["blockOwnerDeletion"], true, "the claim must outlive the pod's deletion");
        assert_eq!(claim["metadata"]["labels"], json!({"a": "b"}));
        assert_eq!(claim["metadata"]["annotations"], json!({"x": "y"}));
        assert_eq!(claim["spec"]["storageClassName"], "fast");
    }

    #[test]
    fn claim_the_pod_controls_needs_nothing() {
        assert!(needs(&pod(false), |_| Some(pvc(Some("u1")))).unwrap().is_empty());
    }

    #[test]
    fn same_named_claim_of_someone_else_is_reported_not_adopted() {
        for other in [Some("u2"), None] {
            let n = needs(&pod(false), |_| Some(pvc(other))).unwrap();
            assert_eq!(
                n,
                [Need::NotOwned { claim: "p-scratch".into() }],
                "mounting a stranger's claim would expose its data to this pod"
            );
        }
    }

    #[test]
    fn deleting_pod_gets_no_claims() {
        assert!(needs(&pod(true), |_| None).unwrap().is_empty());
    }
}
