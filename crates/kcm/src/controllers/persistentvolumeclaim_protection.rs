//! Keeps `kubernetes.io/pvc-protection` on every PersistentVolumeClaim and removes it from a
//! deleted claim once no scheduled pod uses it, so a mounted volume is never released (and
//! deleted by its provisioner) under a running pod.
//!
//! Matches upstream's `pvcprotection`: a pod uses a claim once it is scheduled, by a
//! `persistentVolumeClaim` volume or by a generic ephemeral volume of that pod that is not yet
//! shut down. Usage is judged on a live pod LIST of the claim's namespace, never the cache, which
//! can lag a just-created pod; only deleting claims pay for it. The `PersistentVolumeClaimUnusedSinceTime`
//! alpha condition is not implemented.

use super::Ctx;
use crate::{
    informer::{Config, Event, Object},
    narrow::{Pod, Pvc},
    protection::{self, Step, PVC_FINALIZER},
    workqueue,
};
use hyper::Method;
use politeia::HyperApiClient;
use serde::de::IgnoredAny;
use serde::Deserialize;

pub const NAME: &str = "persistentvolumeclaim-protection-controller";
const WORKERS: usize = 1;

#[derive(Deserialize)]
struct PodList {
    items: Vec<LivePod>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LivePod {
    metadata: LiveMeta,
    #[serde(default)]
    spec: LiveSpec,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveMeta {
    name: String,
    uid: Option<String>,
    deletion_timestamp: Option<String>,
    deletion_grace_period_seconds: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LiveSpec {
    node_name: Option<String>,
    #[serde(default)]
    volumes: Vec<Volume>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Volume {
    name: String,
    persistent_volume_claim: Option<ClaimSource>,
    ephemeral: Option<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaimSource {
    claim_name: String,
}

fn is_shut_down(m: &LiveMeta) -> bool {
    m.deletion_timestamp.is_some() && m.deletion_grace_period_seconds == Some(0)
}

/// The pod's generic ephemeral claim `<pod>-<volume>` only counts if the pod controls it, so a
/// claim someone else created under that name is not held by an unrelated pod.
fn controlled_by(pvc: &Pvc, pod_uid: Option<&str>) -> bool {
    let Some(uid) = pod_uid else { return false };
    pvc.metadata
        .owner_references
        .iter()
        .flatten()
        .any(|o| o.controller == Some(true) && o.uid == uid)
}

fn uses(pod: &LivePod, pvc: &Pvc) -> bool {
    if pod.spec.node_name.as_deref().unwrap_or("").is_empty() {
        return false;
    }
    pod.spec.volumes.iter().any(|v| {
        v.persistent_volume_claim
            .as_ref()
            .is_some_and(|c| c.claim_name == pvc.metadata.name.as_ref())
            || (!is_shut_down(&pod.metadata)
                && v.ephemeral.is_some()
                && format!("{}-{}", pod.metadata.name, v.name) == pvc.metadata.name.as_ref()
                && controlled_by(pvc, pod.metadata.uid.as_deref()))
    })
}

pub fn in_use(pods_json: &str, pvc: &Pvc) -> Result<bool, String> {
    let list: PodList = serde_json::from_str(pods_json).map_err(|e| format!("pod list: {e}"))?;
    Ok(list.items.iter().any(|p| uses(p, pvc)))
}

async fn live_pods(client: &HyperApiClient, ns: &str) -> Result<String, String> {
    let path = format!("/api/v1/namespaces/{ns}/pods");
    let (st, body) = client
        .request(Method::GET, &path, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if st.is_success() {
        Ok(body)
    } else {
        Err(format!("GET {path}: HTTP {st}: {body}"))
    }
}

fn wants_sync(pvc: &Pvc) -> bool {
    pvc.metadata.deletion_timestamp.is_some() == pvc.metadata.protected
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let pvcs = ctx
        .informers
        .informer::<Pvc>(Config::new("/api/v1/persistentvolumeclaims"));
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let q_pvc = q.clone();
    pvcs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            if wants_sync(new) {
                q_pvc.add(format!("{}/{}", new.namespace(), new.name()));
            }
        }
    });
    // A pod going away is what releases a deleting claim; the claim's own event cannot say so.
    let (q_pod, pvcs_pod) = (q.clone(), pvcs.clone());
    pods.subscribe(move |ev| {
        let ns = ev.object().namespace();
        pvcs_pod.with(|s| {
            for pvc in s.in_namespace(ns).filter(|p| wants_sync(p)) {
                q_pod.add(format!("{ns}/{}", pvc.name()));
            }
        });
    });
    pvcs.wait_synced().await?;
    pods.wait_synced().await?;
    let (client, pvcs) = (&ctx.client, &pvcs);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |key| async move {
        let Some((ns, name)) = key.split_once('/') else {
            return Err(format!("bad key {key:?}"));
        };
        let Some(pvc) = pvcs.get(ns, name) else {
            return Ok(());
        };
        if !wants_sync(&pvc) {
            return Ok(());
        }
        let path = format!("/api/v1/namespaces/{ns}/persistentvolumeclaims/{name}");
        let Some(live) = protection::fetch(client, &path).await? else {
            return Ok(());
        };
        let m = &live.metadata;
        let deleting = m.deletion_timestamp.is_some();
        let pods = if deleting && m.finalizers.iter().any(|f| f == PVC_FINALIZER) {
            live_pods(client, ns).await?
        } else {
            String::new()
        };
        let step: Step = protection::step(deleting, &m.finalizers, PVC_FINALIZER, || {
            in_use(&pods, &pvc)
        })?;
        protection::apply(
            client,
            &path,
            step,
            &m.finalizers,
            PVC_FINALIZER,
            m.resource_version.as_deref().unwrap_or(""),
        )
        .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn pvc(name: &str, owner_uid: Option<&str>) -> Pvc {
        let owners = owner_uid.map(|u| {
            json!([{"apiVersion": "v1", "kind": "Pod", "name": "p", "uid": u, "controller": true}])
        });
        serde_json::from_value(json!({"metadata": {"name": name, "namespace": "n",
            "ownerReferences": owners}}))
        .unwrap()
    }

    fn pods(items: Value) -> String {
        json!({"items": items}).to_string()
    }

    fn pod(node: &str, volumes: Value) -> Value {
        json!({"metadata": {"name": "p", "uid": "u1"}, "spec": {"nodeName": node, "volumes": volumes}})
    }

    fn claim_vol(c: &str) -> Value {
        json!({"name": "data", "persistentVolumeClaim": {"claimName": c}})
    }

    #[test]
    fn scheduled_pod_mounting_the_claim_blocks_its_deletion() {
        let body = pods(json!([pod("node1", json!([claim_vol("c")]))]));
        assert!(in_use(&body, &pvc("c", None)).unwrap());
        assert!(!in_use(&body, &pvc("other", None)).unwrap());
    }

    #[test]
    fn unscheduled_pod_does_not_block_since_kubelet_refuses_a_deleting_claim() {
        let body = pods(json!([pod("", json!([claim_vol("c")]))]));
        assert!(!in_use(&body, &pvc("c", None)).unwrap());
    }

    #[test]
    fn ephemeral_claim_is_held_only_by_its_own_live_pod() {
        let eph = json!([{"name": "scratch", "ephemeral": {"volumeClaimTemplate": {}}}]);
        let body = pods(json!([pod("node1", eph.clone())]));
        assert!(in_use(&body, &pvc("p-scratch", Some("u1"))).unwrap());
        assert!(
            !in_use(&body, &pvc("p-scratch", Some("someone-else"))).unwrap(),
            "a same-named claim the pod does not control is not its volume"
        );
        assert!(!in_use(&body, &pvc("p-scratch", None)).unwrap());

        let mut shut = pod("node1", eph);
        shut["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        shut["metadata"]["deletionGracePeriodSeconds"] = json!(0);
        assert!(
            !in_use(&pods(json!([shut])), &pvc("p-scratch", Some("u1"))).unwrap(),
            "a shut-down pod's ephemeral claim must be releasable or it is never garbage collected"
        );
    }

    #[test]
    fn shut_down_pod_still_holds_a_plain_claim_as_upstream_does() {
        let mut shut = pod("node1", json!([claim_vol("c")]));
        shut["metadata"]["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        shut["metadata"]["deletionGracePeriodSeconds"] = json!(0);
        assert!(in_use(&pods(json!([shut])), &pvc("c", None)).unwrap());
    }

    #[test]
    fn unparseable_pod_list_is_an_error_never_unused() {
        assert!(in_use("not json", &pvc("c", None)).is_err());
    }
}
