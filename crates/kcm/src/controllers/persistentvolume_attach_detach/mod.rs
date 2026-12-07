//! Attaches the CSI volumes of scheduled pods to their node and detaches them once unused.
//! A CSI driver that requires attach (the default) gets one VolumeAttachment per volume and
//! node, and the node advertises the result in `status.volumesAttached`, which a kubelet that
//! leaves attach to the controller (its default) waits on before mounting.
//!
//! Matches upstream's `attachdetach` for what u7s runs: PVC-backed CSI volumes (static, dynamic
//! and generic ephemeral) on nodes carrying `volumes.kubernetes.io/controller-managed-attach-detach`,
//! `CSIDriver.attachRequired`, the exclusive-attach rule for volumes without a multi-node access
//! mode, and detach delayed up to six minutes while the kubelet still reports the volume in use.
//! Not ported: in-tree plugins, inline CSI volumes and CSI migration.

pub mod plan;

use super::Ctx;
use crate::{
    api::MERGE_PATCH,
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer, Object},
    narrow::{CsiDriver, Pod, Pv, Va as VaObj},
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use plan::*;
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const NAME: &str = "persistentvolume-attach-detach-controller";
const COMPONENT: &str = "attachdetach-controller";
const ANN_MANAGED: &str = "volumes.kubernetes.io/controller-managed-attach-detach";
const POD_KEY: &str = "pod:";
const NODE_KEY: &str = "node:";
const VA_PATH: &str = "/apis/storage.k8s.io/v1/volumeattachments";
const SETTLE: Duration = Duration::from_secs(1);
const RECHECK: Duration = Duration::from_secs(5);

#[derive(Deserialize)]
struct LivePod {
    #[serde(default)]
    spec: LiveSpec,
}

#[derive(Default, Deserialize)]
struct LiveSpec {
    #[serde(default)]
    volumes: Vec<LiveVolume>,
}

#[derive(Deserialize)]
struct LiveVolume {
    name: String,
    #[serde(rename = "persistentVolumeClaim")]
    claim: Option<ClaimName>,
    ephemeral: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct ClaimName {
    #[serde(rename = "claimName")]
    claim_name: String,
}

/// The PVC names a pod mounts, a generic ephemeral volume's being `<pod>-<volume>`.
pub fn claims_of(pod_name: &str, pod_json: &str) -> Result<Vec<String>, String> {
    let pod: LivePod = serde_json::from_str(pod_json).map_err(|e| format!("pod: {e}"))?;
    Ok(pod
        .spec
        .volumes
        .into_iter()
        .filter_map(|v| match (v.claim, v.ephemeral) {
            (Some(c), _) => Some(c.claim_name),
            (None, Some(_)) => Some(format!("{pod_name}-{}", v.name)),
            _ => None,
        })
        .collect())
}

struct PodEntry {
    uid: String,
    node: String,
    claims: Vec<String>,
}

struct Controller<'a> {
    client: &'a HyperApiClient,
    recorder: &'a Recorder,
    pods: &'a Informer<Pod>,
    pvs: &'a Informer<Pv>,
    vas: &'a Informer<VaObj>,
    drivers: &'a Informer<CsiDriver>,
    queue: &'a Queue,
    /// Desired state of the world: the scheduled, unfinished pods that mount claims.
    dsw: Dsw,
    unneeded_since: Mutex<HashMap<String, Instant>>,
    /// When each unreferenced VolumeAttachment was first seen so, keyed `node/name`.
    stray_since: Mutex<HashMap<String, Instant>>,
    /// Set once the existing pods are all in the desired state.
    populated: AtomicBool,
    /// VolumeAttachments created here that the informer may not show yet, by name. Upstream
    /// records an attach in its actual state of the world on create; reading only the informer
    /// would let the next node's sync attach an exclusive volume a second time.
    created: Mutex<Created>,
}

async fn request(
    client: &HyperApiClient,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, String), String> {
    client
        .request_with_content_type(method, path, body.map(Value::to_string), MERGE_PATCH)
        .await
        .map_err(|e| format!("{e:#}"))
}

async fn get_json(client: &HyperApiClient, path: &str) -> Result<Option<String>, String> {
    let (st, body) = request(client, Method::GET, path, None).await?;
    match st {
        StatusCode::NOT_FOUND => Ok(None),
        s if s.is_success() => Ok(Some(body)),
        s => Err(format!("GET {path}: HTTP {s}: {body}")),
    }
}

impl Controller<'_> {
    fn node_of(&self, key: &str) -> Option<String> {
        self.dsw.lock().unwrap().get(key).map(|e| e.node.clone())
    }

    /// Records what a pod needs, fetching its volumes only when the pod is new to the desired
    /// state or moved: status churn of a running pod costs nothing.
    async fn sync_pod(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let cached = self.pods.get(ns, name);
        let live = cached.as_ref().filter(|p| {
            let spec = p.spec.as_ref();
            let finished = matches!(
                p.status.as_ref().map(|s| s.phase),
                Some(crate::narrow::Phase::Succeeded | crate::narrow::Phase::Failed)
            );
            !finished
                && spec.is_some_and(|s| {
                    s.node_name.is_some() && (s.has_claim_volume || s.has_ephemeral_volume)
                })
        });
        let before = self.node_of(key);
        let entry = match live {
            None => None,
            Some(p) => {
                let node = p
                    .spec
                    .as_ref()
                    .and_then(|s| s.node_name.as_deref())
                    .unwrap_or("")
                    .to_owned();
                let uid = p.metadata.uid.as_deref().unwrap_or("").to_owned();
                let same = self
                    .dsw
                    .lock()
                    .unwrap()
                    .get(key)
                    .is_some_and(|e| e.uid == uid && e.node == node);
                if same {
                    return Ok(());
                }
                let Some(body) = get_json(self.client, &format!("/api/v1/namespaces/{ns}/pods/{name}")).await?
                else {
                    return Ok(());
                };
                Some(PodEntry {
                    uid,
                    node,
                    claims: claims_of(name, &body)?,
                })
            }
        };
        let after = entry.as_ref().map(|e| e.node.clone());
        {
            let mut dsw = self.dsw.lock().unwrap();
            match entry {
                Some(e) => dsw.insert(key.to_owned(), e),
                None => dsw.remove(key),
            };
        }
        for n in [before, after].into_iter().flatten() {
            self.queue.add(format!("{NODE_KEY}{n}"));
        }
        Ok(())
    }

    fn attach_required(&self, driver: &str) -> bool {
        self.drivers
            .get("", driver)
            .is_none_or(|d| d.spec.attach_required != Some(false))
    }

    /// What the pods on `node` need attached. A claim whose volume is not bound yet, is not CSI,
    /// or whose driver needs no attach contributes nothing.
    fn wanted(&self, node: &str) -> Vec<Wanted> {
        let mut by_pv: HashMap<String, Wanted> = HashMap::new();
        let dsw = self.dsw.lock().unwrap();
        for (key, e) in dsw.iter().filter(|(_, e)| e.node == node) {
            let (ns, name) = key.split_once('/').unwrap_or(("", key));
            for claim in &e.claims {
                let pv = self.pvs.with(|s| {
                    s.iter_arc()
                        .find(|pv| {
                            pv.status.phase.as_deref() == Some("Bound")
                                && pv
                                    .spec
                                    .claim_ref
                                    .as_ref()
                                    .is_some_and(|r| r.namespace == ns && &r.name == claim)
                        })
                        .cloned()
                });
                let Some(pv) = pv else { continue };
                let Some(csi) = pv.spec.csi.as_ref() else {
                    continue;
                };
                if !self.attach_required(&csi.driver) {
                    continue;
                }
                let shared = pv
                    .spec
                    .access_modes
                    .iter()
                    .any(|m| m == "ReadWriteMany" || m == "ReadOnlyMany");
                by_pv
                    .entry(pv.metadata.name.clone())
                    .or_insert_with(|| Wanted {
                        pv: pv.metadata.name.clone(),
                        driver: csi.driver.clone(),
                        handle: csi.volume_handle.clone(),
                        exclusive: !shared,
                        pods: vec![],
                    })
                    .pods
                    .push((ns.to_owned(), name.to_owned(), e.uid.clone()));
            }
        }
        let mut v: Vec<_> = by_pv.into_values().collect();
        v.sort_by(|a, b| a.pv.cmp(&b.pv));
        v
    }

    /// PVs of `vas` that `wanted` skips only because they are not Bound yet while a pod on
    /// `node` claims them.
    fn undetermined(&self, node: &str, vas: &HashMap<String, plan::Va>) -> BTreeSet<String> {
        let dsw = self.dsw.lock().unwrap();
        let claimed = |ns: &str, claim: &str| {
            dsw.iter().any(|(key, e)| {
                e.node == node
                    && key.split_once('/').is_some_and(|(n, _)| n == ns)
                    && e.claims.iter().any(|c| c == claim)
            })
        };
        self.pvs.with(|s| {
            s.iter_arc()
                .filter(|pv| {
                    vas.values().any(|v| v.pv == pv.metadata.name)
                        && pv.status.phase.as_deref() != Some("Bound")
                        && pv.spec.claim_ref.as_ref().is_some_and(|r| claimed(&r.namespace, &r.name))
                })
                .map(|pv| pv.metadata.name.clone())
                .collect()
        })
    }

    async fn sync_node(&self, node: &str) -> Result<(), String> {
        let Some(body) = get_json(self.client, &format!("/api/v1/nodes/{node}")).await? else {
            return Ok(());
        };
        let n: Value = serde_json::from_str(&body).map_err(|e| format!("node {node}: {e}"))?;
        if n["metadata"]["annotations"][ANN_MANAGED] != "true" {
            return Ok(());
        }
        let names = |v: &Value, key: &str| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e[key].as_str().or_else(|| e.as_str()))
                .map(str::to_owned)
                .collect()
        };
        let attached = names(&n["status"]["volumesAttached"], "name");
        let in_use: BTreeSet<String> = names(&n["status"]["volumesInUse"], "").into_iter().collect();
        let wanted = self.wanted(node);

        let vas: HashMap<String, plan::Va> = self.vas.with(|s| {
            s.iter()
                .filter(|v| v.spec.node_name == node && v.spec.source.persistent_volume_name.is_some())
                .map(|v| {
                    (
                        v.metadata.name.clone(),
                        plan::Va {
                            deleting: v.metadata.deletion_timestamp.is_some(),
                            attached: v.status.attached,
                            pv: v.spec.source.persistent_volume_name.clone().unwrap_or_default(),
                            volume: v
                                .spec
                                .source
                                .persistent_volume_name
                                .as_deref()
                                .and_then(|pv| self.pvs.get("", pv))
                                .and_then(|pv| {
                                    pv.spec.csi.as_ref().map(|c| plan::unique_name(&c.driver, &c.volume_handle))
                                }),
                        },
                    )
                })
                .collect()
        });
        let wanted_names: BTreeSet<String> = wanted.iter().map(Wanted::unique).collect();
        let undetermined = self.undetermined(node, &vas);
        let since = {
            let mut m = self.unneeded_since.lock().unwrap();
            let now = Instant::now();
            m.retain(|k, _| {
                k.strip_prefix(node)
                    .and_then(|r| r.strip_prefix('/'))
                    .is_none_or(|v| attached.iter().any(|a| a == v) && !wanted_names.contains(v))
            });
            for a in attached.iter().filter(|a| !wanted_names.contains(*a)) {
                m.entry(format!("{node}/{a}")).or_insert(now);
            }
            let mut all = m.clone();
            all.extend(self.stray_since.lock().unwrap().iter().map(|(k, t)| (k.clone(), *t)));
            all
        };
        resolve_uncertain(&self.created, |id| async move {
            Ok(get_json(self.client, &format!("{VA_PATH}/{id}")).await?.is_some())
        })
        .await?;
        let elsewhere = |pv: &str| {
            let cached: Vec<(String, bool, Option<String>)> = self.vas.with(|s| {
                s.iter()
                    .map(|v| {
                        (
                            v.spec.node_name.clone(),
                            v.metadata.deletion_timestamp.is_some(),
                            v.spec.source.persistent_volume_name.clone(),
                        )
                    })
                    .collect()
            });
            plan::attached_elsewhere(
                cached.iter().map(|(n, d, p)| (n.as_str(), *d, p.as_deref())),
                &mut self.created.lock().unwrap(),
                pv,
                node,
                &|id| self.vas.get("", id).is_some(),
            )
        };
        let unneeded = |name: &str| {
            since
                .get(&format!("{node}/{name}"))
                .map_or(Duration::ZERO, Instant::elapsed)
        };
        let p = plan(&Input {
            node,
            populated: self.populated.load(Ordering::Acquire),
            undetermined: &undetermined,
            wanted: &wanted,
            attached: &attached,
            in_use: &in_use,
            vas: &vas,
            attached_elsewhere: &elsewhere,
            unneeded_for: &unneeded,
        });
        plan::track_stray(&mut self.stray_since.lock().unwrap(), node, &p, Instant::now());

        for w in &p.create {
            let id = attach_id(&w.handle, &w.driver, node);
            let va = json!({"apiVersion": "storage.k8s.io/v1", "kind": "VolumeAttachment",
                "metadata": {"name": id},
                "spec": {"attacher": w.driver, "nodeName": node,
                         "source": {"persistentVolumeName": w.pv}}});
            begin_create(&mut self.created.lock().unwrap(), &id, &w.pv, node);
            let res = request(self.client, Method::POST, VA_PATH, Some(&va)).await;
            let (outcome, err) = match res {
                Ok((st, _)) if st.is_success() || st == StatusCode::CONFLICT => (Post::Done, None),
                Ok((st, resp)) => (Post::Rejected, Some(format!("POST {VA_PATH}: HTTP {st}: {resp}"))),
                Err(e) => (Post::Transport, Some(e)),
            };
            finish_create(&mut self.created.lock().unwrap(), &id, outcome);
            if let Some(e) = err {
                return Err(e);
            }
        }
        for w in &p.blocked {
            for (ns, name, uid) in &w.pods {
                self.recorder.emit(
                    &Subject { api_version: "v1", kind: "Pod", namespace: ns, name, uid },
                    Kind::Warning,
                    "FailedAttachVolume",
                    format!(
                        "Multi-Attach error for volume {:?} Volume is already exclusively attached to one node and can't be attached to another",
                        w.pv
                    ),
                );
            }
        }
        for id in &p.delete {
            self.created.lock().unwrap().forget(id);
            let (st, resp) =
                request(self.client, Method::DELETE, &format!("{VA_PATH}/{id}"), None).await?;
            if !st.is_success() && st != StatusCode::NOT_FOUND {
                return Err(format!("DELETE {VA_PATH}/{id}: HTTP {st}: {resp}"));
            }
        }
        let current: BTreeSet<String> = attached.iter().cloned().collect();
        if p.attached != current {
            let list: Vec<Value> = p
                .attached
                .iter()
                .map(|n| json!({"name": n, "devicePath": ""}))
                .collect();
            let path = format!("/api/v1/nodes/{node}/status");
            let (st, resp) = request(
                self.client,
                Method::PATCH,
                &path,
                Some(&json!({"status": {"volumesAttached": list}})),
            )
            .await?;
            if !st.is_success() {
                return Err(format!("PATCH {path}: HTTP {st}: {resp}"));
            }
        }
        if p.settling {
            self.queue
                .add_after(format!("{NODE_KEY}{node}"), if p.delete.is_empty() && p.create.is_empty() { RECHECK } else { SETTLE });
        }
        Ok(())
    }
}

type Dsw = Arc<Mutex<HashMap<String, PodEntry>>>;

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let dsw: Dsw = Arc::default();
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let pvs = ctx
        .informers
        .informer::<Pv>(Config::new("/api/v1/persistentvolumes"));
    let vas = ctx.informers.informer::<VaObj>(Config::new(VA_PATH));
    let drivers = ctx
        .informers
        .informer::<CsiDriver>(Config::new("/apis/storage.k8s.io/v1/csidrivers"));

    let q_pod = q.clone();
    pods.subscribe(move |ev| {
        let p = ev.object();
        let wants = p
            .spec
            .as_ref()
            .is_some_and(|s| s.has_claim_volume || s.has_ephemeral_volume);
        if wants || matches!(ev, Event::Deleted(_)) {
            q_pod.add(format!("{POD_KEY}{}/{}", p.namespace(), p.name()));
        }
    });
    // A PV or driver change can turn a pod's claim into an attachable volume.
    let wake_nodes = {
        let (q, dsw) = (q.clone(), dsw.clone());
        move || {
            let nodes: BTreeSet<String> =
                dsw.lock().unwrap().values().map(|e| e.node.clone()).collect();
            nodes.into_iter().for_each(|n| q.add(format!("{NODE_KEY}{n}")));
        }
    };
    let wake = wake_nodes.clone();
    pvs.subscribe(move |ev| {
        if ev.object().spec.csi.is_some() {
            wake();
        }
    });
    drivers.subscribe(move |_| wake_nodes());
    let q_va = q.clone();
    vas.subscribe(move |ev| {
        q_va.add(format!("{NODE_KEY}{}", ev.object().spec.node_name));
    });
    pods.wait_synced().await?;
    pvs.wait_synced().await?;
    vas.wait_synced().await?;
    drivers.wait_synced().await?;

    let recorder = Recorder::new(ctx.client.clone(), COMPONENT);
    let c = Controller {
        client: &ctx.client,
        recorder: &recorder,
        pods: &pods,
        pvs: &pvs,
        vas: &vas,
        drivers: &drivers,
        queue: &q,
        dsw,
        unneeded_since: Mutex::default(),
        stray_since: Mutex::default(),
        populated: AtomicBool::new(false),
        created: Mutex::default(),
    };
    let c = &c;
    // Detaching from a half-built desired state would pull volumes out from under running pods,
    // so the existing pods are all recorded before any node is reconciled.
    let existing: Vec<String> = pods.with(|s| {
        s.iter()
            .filter(|p| p.spec.as_ref().is_some_and(|s| s.has_claim_volume || s.has_ephemeral_volume))
            .map(|p| format!("{}/{}", p.namespace(), p.name()))
            .collect()
    });
    for key in &existing {
        c.sync_pod(key).await?;
    }
    c.populated.store(true, Ordering::Release);

    let q_all = q.clone();
    let resync = async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            let nodes: BTreeSet<String> = c.dsw.lock().unwrap().values().map(|e| e.node.clone()).collect();
            let attached_nodes: BTreeSet<String> = c.vas.with(|s| s.iter().map(|v| v.spec.node_name.clone()).collect());
            for n in nodes.into_iter().chain(attached_nodes) {
                q_all.add(format!("{NODE_KEY}{n}"));
            }
        }
    };
    let serve = workqueue::serve(NAME, q.clone(), 1, workqueue::RETRY, |key| async move {
        if let Some(k) = key.strip_prefix(POD_KEY) {
            c.sync_pod(k).await
        } else if let Some(n) = key.strip_prefix(NODE_KEY) {
            c.sync_node(n).await
        } else {
            Err(format!("bad key {key:?}"))
        }
    });
    tokio::select! {
        r = serve => r,
        () = resync => Err("resync ended".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_volumes_resolve_to_claim_names_including_generic_ephemeral() {
        let pod = r#"{"spec": {"volumes": [
            {"name": "a", "persistentVolumeClaim": {"claimName": "data"}},
            {"name": "scratch", "ephemeral": {"volumeClaimTemplate": {}}},
            {"name": "cfg", "emptyDir": {}}]}}"#;
        assert_eq!(
            claims_of("web", pod).unwrap(),
            ["data", "web-scratch"],
            "an ephemeral volume's claim is named <pod>-<volume>; missing it leaves the volume unattached"
        );
    }
}
