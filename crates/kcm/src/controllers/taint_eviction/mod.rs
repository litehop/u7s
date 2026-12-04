//! Evicts pods from nodes whose NoExecute taints they do not tolerate: at once when a taint is
//! not tolerated, otherwise when the shortest `tolerationSeconds` among the tolerations that
//! match runs out. Removing the taint, or deleting the pod, cancels the eviction.
//!
//! Matches upstream's `tainteviction` controller (release-1.37): the same per-pod decision, the
//! `DisruptionTarget` condition stamped before the delete, five delete attempts 10 ms apart, and
//! the `TaintManagerEviction` events. Pending evictions live in memory only; at start every node
//! and pod is replayed from the cache, which schedules them again. Unlike upstream the delete is
//! made against the live pod and carries its uid, so a pod recreated under the same name before
//! the timer fires is never evicted for its predecessor's taints.

pub(crate) mod logic;
#[cfg(test)]
mod tests;

use super::Ctx;
use crate::{
    api::{api_error, get_json, STRATEGIC_PATCH},
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer},
    narrow::{Node, Pod, Taint},
    time::now_ms,
};
use hyper::{Method, StatusCode};
use logic::{Due, Evictions, Plan};
use politeia::HyperApiClient;
use serde_json::json;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::mpsc, task::JoinSet};

pub const NAME: &str = "taint-eviction-controller";
const DELETE_ATTEMPTS: usize = 5;
const DELETE_RETRY_PAUSE: Duration = Duration::from_millis(10);

enum Msg {
    Node(String),
    Pod {
        namespace: String,
        name: String,
        node: String,
    },
}

fn node_name(p: &Pod) -> &str {
    p.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .unwrap_or("")
}

/// Whether a pod update can change what the taints mean for it. A replaced pod (new uid, same
/// name and node) is a different pod whose eviction was never scheduled.
fn pod_needs_attention(old: &Pod, new: &Pod) -> bool {
    let same_tolerations = match (&old.spec, &new.spec) {
        (Some(a), Some(b)) => a.tolerations == b.tolerations,
        (None, None) => true,
        _ => false,
    };
    old.metadata.uid != new.metadata.uid || node_name(old) != node_name(new) || !same_tolerations
}

fn noexecute_taints(n: &Node) -> Vec<Taint> {
    let taints = n.spec.as_ref().and_then(|s| s.taints.as_deref());
    logic::no_execute_taints(taints.unwrap_or(&[]))
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let nodes = ctx.informers.informer::<Node>(Config::new("/api/v1/nodes"));
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    nodes.wait_synced().await?;
    pods.wait_synced().await?;

    let (node_tx, node_rx) = mpsc::unbounded_channel();
    let (pod_tx, pod_rx) = mpsc::unbounded_channel();
    nodes.subscribe(move |ev| {
        let changed = match ev {
            Event::Applied { old: Some(old), new } => noexecute_taints(old) != noexecute_taints(new),
            _ => true,
        };
        if changed {
            let _ = node_tx.send(Msg::Node(ev.object().metadata.name.clone()));
        }
    });
    pods.subscribe(move |ev| {
        if let Event::Applied { old: Some(old), new } = ev {
            if !pod_needs_attention(old, new) {
                return;
            }
        }
        let p = ev.object();
        let _ = pod_tx.send(Msg::Pod {
            namespace: p.metadata.namespace.as_deref().unwrap_or("").to_owned(),
            name: p.metadata.name.to_string(),
            node: node_name(p).to_owned(),
        });
    });


    let mut c = Controller {
        core: Core {
            nodes,
            pods,
            tainted: Default::default(),
            evictions: Evictions::default(),
        },
        client: ctx.client.clone(),
        recorder: Arc::new(Recorder::new(ctx.client.clone(), NAME)),
        running: JoinSet::new(),
    };
    tracing::info!("{NAME} started");
    c.serve(node_rx, pod_rx).await
}

/// What the decisions ask the controller to do.
#[derive(Debug, PartialEq, Eq)]
enum Effect {
    Evict(Due),
    /// A pending eviction was called off.
    Cancelled { key: String, uid: Box<str> },
}

/// The caches and the table of pending evictions; every decision is made here, with the effects
/// returned for the caller to carry out.
struct Core {
    nodes: Arc<Informer<Node>>,
    pods: Arc<Informer<Pod>>,
    /// The NoExecute taints of each node that has any.
    tainted: HashMap<String, Vec<Taint>>,
    evictions: Evictions,
}

fn key_of(p: &Pod) -> String {
    format!(
        "{}/{}",
        p.metadata.namespace.as_deref().unwrap_or(""),
        p.metadata.name
    )
}

impl Core {
    fn handle(&mut self, m: Msg, now: i64) -> Vec<Effect> {
        match m {
            Msg::Node(name) => self.node_updated(&name, now),
            Msg::Pod {
                namespace,
                name,
                node,
            } => self.pod_updated(&namespace, &name, &node, now),
        }
    }

    fn node_updated(&mut self, name: &str, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(node) = self.nodes.get("", name) else {
            self.tainted.remove(name);
            return out;
        };
        let taints = noexecute_taints(&node);
        if taints.is_empty() {
            self.tainted.remove(name);
        } else {
            self.tainted.insert(name.to_owned(), taints.clone());
        }
        let pods: Vec<Arc<Pod>> = self.pods.with(|s| {
            s.iter_arc()
                .filter(|p| node_name(p) == name)
                .cloned()
                .collect()
        });
        for p in pods {
            if taints.is_empty() {
                self.cancel(&key_of(&p), &mut out);
            } else {
                self.process(&p, &taints, now, &mut out);
            }
        }
        out
    }

    fn pod_updated(&mut self, namespace: &str, name: &str, node: &str, now: i64) -> Vec<Effect> {
        let mut out = Vec::new();
        let Some(pod) = self.pods.get(namespace, name) else {
            self.cancel(&format!("{namespace}/{name}"), &mut out);
            return out;
        };
        let current = node_name(&pod);
        if current != node || current.is_empty() {
            return out;
        }
        if let Some(taints) = self.tainted.get(current).cloned() {
            self.process(&pod, &taints, now, &mut out);
        }
        out
    }

    fn process(&mut self, pod: &Pod, taints: &[Taint], now: i64, out: &mut Vec<Effect>) {
        let key = key_of(pod);
        let uid = pod.metadata.uid.as_deref().unwrap_or("");
        if self.evictions.pending(&key).is_some_and(|p| &*p.uid != uid) {
            self.cancel(&key, out);
        }
        let tolerations = pod
            .spec
            .as_ref()
            .map(|s| &s.tolerations[..])
            .unwrap_or(&[]);
        let pending = self.evictions.pending(&key).cloned();
        let (created_at, fire_at) = match logic::plan(taints, tolerations, pending.as_ref(), now) {
            Plan::Keep => return,
            Plan::Cancel => {
                self.cancel(&key, out);
                return;
            }
            Plan::EvictNow => {
                self.cancel(&key, out);
                (now, now)
            }
            Plan::Schedule {
                created_at,
                fire_at,
            } => {
                if pending.is_some() {
                    self.cancel(&key, out);
                }
                (created_at, fire_at)
            }
        };
        if let Some(due) = self.evictions.add(&key, uid, created_at, fire_at, now) {
            out.push(Effect::Evict(due));
        }
    }

    fn cancel(&mut self, key: &str, out: &mut Vec<Effect>) {
        if let Some(p) = self.evictions.cancel(key) {
            out.push(Effect::Cancelled {
                key: key.to_owned(),
                uid: p.uid,
            });
        }
    }

    fn due(&mut self, now: i64) -> Vec<Effect> {
        self.evictions
            .pop_due(now)
            .into_iter()
            .map(Effect::Evict)
            .collect()
    }
}

struct Controller {
    core: Core,
    client: Arc<HyperApiClient>,
    recorder: Arc<Recorder>,
    running: JoinSet<String>,
}

impl Controller {
    /// Node changes are taken before pod changes, so a taint is known before the pods it
    /// concerns are looked at.
    async fn serve(
        &mut self,
        mut nodes: mpsc::UnboundedReceiver<Msg>,
        mut pods: mpsc::UnboundedReceiver<Msg>,
    ) -> Result<(), String> {
        loop {
            let wait = self
                .core
                .evictions
                .next_fire()
                .map(|at| Duration::from_millis((at - now_ms()).max(0) as u64));
            let effects = tokio::select! {
                biased;
                Some(m) = nodes.recv() => self.core.handle(m, now_ms()),
                Some(m) = pods.recv() => self.core.handle(m, now_ms()),
                Some(done) = self.running.join_next(), if !self.running.is_empty() => match done {
                    Ok(key) => {
                        self.core.evictions.finish(&key);
                        Vec::new()
                    }
                    Err(e) => return Err(format!("eviction task failed: {e}")),
                },
                _ = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => {
                    self.core.due(now_ms())
                }
            };
            for e in effects {
                self.apply(e);
            }
        }
    }

    fn apply(&mut self, effect: Effect) {
        match effect {
            Effect::Evict(due) => self.start(due),
            Effect::Cancelled { key, uid } => {
                let (ns, name) = key.split_once('/').unwrap_or(("", &key));
                self.recorder.emit(
                    &Subject {
                        api_version: "v1",
                        kind: "Pod",
                        namespace: ns,
                        name,
                        uid: &uid,
                    },
                    Kind::Normal,
                    "TaintManagerEviction",
                    format!("Cancelling deletion of Pod {key}"),
                );
            }
        }
    }

    fn start(&mut self, due: Due) {
        let (client, recorder) = (self.client.clone(), self.recorder.clone());
        self.running.spawn(async move {
            let (ns, name) = due.key.split_once('/').unwrap_or(("", &due.key));
            recorder.emit(
                &Subject {
                    api_version: "v1",
                    kind: "Pod",
                    namespace: ns,
                    name,
                    uid: &due.uid,
                },
                Kind::Normal,
                "TaintManagerEviction",
                format!("Marking for deletion Pod {}", due.key),
            );
            tracing::info!("deleting pod {} (uid {}) for a NoExecute taint", due.key, due.uid);
            let mut last = Ok(());
            for _ in 0..DELETE_ATTEMPTS {
                last = delete_pod(&client, ns, name, &due.uid).await;
                if last.is_ok() {
                    break;
                }
                tokio::time::sleep(DELETE_RETRY_PAUSE).await;
            }
            if let Err(e) = last {
                tracing::warn!("evicting pod {}: {e}", due.key);
            }
            due.key
        });
    }
}

/// Records the disruption on the live pod, then deletes it, both pinned to `uid`. A pod that is
/// gone or has been replaced needs nothing.
pub async fn delete_pod(
    client: &HyperApiClient,
    namespace: &str,
    name: &str,
    uid: &str,
) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{namespace}/pods/{name}");
    let Some(live) = get_json(client, &path).await? else {
        return Ok(());
    };
    if live["metadata"]["uid"].as_str().unwrap_or("") != uid {
        return Ok(());
    }
    let now = crate::controllers::pod_gc::rfc3339_now();
    if let Some(patch) = logic::disruption_patch(&live, &now) {
        let (st, body) = client
            .request_with_content_type(
                Method::PATCH,
                &format!("{path}/status"),
                Some(patch.to_string()),
                STRATEGIC_PATCH,
            )
            .await
            .map_err(|e| format!("PATCH {path}/status: {e:#}"))?;
        if st == StatusCode::NOT_FOUND {
            return Ok(());
        }
        if !st.is_success() {
            return Err(api_error(&format!("PATCH {path}/status"), st, &body));
        }
    }
    let opts = json!({"apiVersion": "v1", "kind": "DeleteOptions", "preconditions": {"uid": uid}});
    let (st, body) = client
        .request(Method::DELETE, &path, Some(opts.to_string()))
        .await
        .map_err(|e| format!("DELETE {path}: {e:#}"))?;
    if delete_settled(st) {
        Ok(())
    } else {
        Err(api_error(&format!("DELETE {path}"), st, &body))
    }
}

/// A DELETE needs no retry when the pod went (404) or the uid precondition failed (409): either
/// way the pod this eviction was for is gone.
fn delete_settled(st: StatusCode) -> bool {
    st.is_success() || st == StatusCode::NOT_FOUND || st == StatusCode::CONFLICT
}
