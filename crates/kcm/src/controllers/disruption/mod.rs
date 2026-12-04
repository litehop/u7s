//! Computes every PodDisruptionBudget's `status`: how many of its pods are healthy, how many
//! must stay so, and so how many the eviction API may still disrupt. Also clears
//! `DisruptionTarget` conditions that were set for a disruption that never happened.
//!
//! Matches upstream's `disruption` controller (release-1.37). Pods, ReplicationControllers,
//! ReplicaSets, Deployments and StatefulSets come from the shared caches; the scale of any other
//! controller is read live through its `scale` subresource, found by API discovery. The
//! `unhealthyPodEvictionPolicy` field does not enter the status: only the eviction API reads it.

pub(crate) mod logic;
pub mod types;

use super::{
    pod_gc::rfc3339_now,
    replicaset::types::{ReplicaSet, ReplicationController},
    Ctx,
};
use crate::{
    api::{self, get_json},
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer},
    narrow::{ControllerRef, Phase, Pod},
    time::{now_ms, now_secs},
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use types::{Budget, Status};

pub const NAME: &str = "disruption-controller";
/// Upstream default of `--concurrent-disruption-syncs`.
const WORKERS: usize = 1;

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let reg = &ctx.informers;
    let c = Arc::new(Controller {
        client: ctx.client.clone(),
        budgets: reg.informer(Config::new("/apis/policy/v1/poddisruptionbudgets")),
        pods: reg.informer(Config::new("/api/v1/pods")),
        rcs: reg.informer(Config::new("/api/v1/replicationcontrollers")),
        replica_sets: reg.informer(Config::new("/apis/apps/v1/replicasets")),
        deployments: reg.informer(Config::new("/apis/apps/v1/deployments")),
        stateful_sets: reg.informer(Config::new("/apis/apps/v1/statefulsets")),
        queue: workqueue::queue(),
        stale: workqueue::queue(),
        recorder: Recorder::new(ctx.client.clone(), NAME),
        resources: Mutex::default(),
    });
    c.subscribe();
    c.budgets.wait_synced().await?;
    c.pods.wait_synced().await?;
    c.rcs.wait_synced().await?;
    c.replica_sets.wait_synced().await?;
    c.deployments.wait_synced().await?;
    c.stateful_sets.wait_synced().await?;
    let (q, stale_q) = (c.queue.clone(), c.stale.clone());
    let (c1, c2) = (c.clone(), c.clone());
    tokio::select! {
        r = workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, move |key| {
            let c = c1.clone();
            async move { c.sync(&key).await }
        }) => r,
        r = workqueue::serve("disruption stale-condition cleanup", stale_q, WORKERS, workqueue::RETRY, move |key| {
            let c = c2.clone();
            async move { c.sync_stale(&key).await }
        }) => r,
    }
}

/// A conflict is retried without the fail-safe write, which would only conflict again.
enum Failure {
    Conflict(String),
    Other(String),
}

struct Controller {
    client: Arc<HyperApiClient>,
    budgets: Arc<Informer<Budget>>,
    pods: Arc<Informer<Pod>>,
    rcs: Arc<Informer<ReplicationController>>,
    replica_sets: Arc<Informer<ReplicaSet>>,
    deployments: Arc<Informer<crate::controllers::deployment::types::Deployment>>,
    stateful_sets: Arc<Informer<crate::controllers::statefulset::types::StatefulSet>>,
    queue: Queue,
    /// Pod keys whose `DisruptionTarget` condition may be stale.
    stale: Queue,
    recorder: Recorder,
    /// `(group-version path, kind)` to the plural resource name, for kinds found by discovery.
    resources: Mutex<HashMap<(String, String), String>>,
}

fn pod_subject(p: &Pod) -> Subject<'_> {
    Subject {
        api_version: "v1",
        kind: "Pod",
        namespace: p.metadata.namespace.as_deref().unwrap_or(""),
        name: &p.metadata.name,
        uid: p.metadata.uid.as_deref().unwrap_or(""),
    }
}

fn budget_subject(b: &Budget) -> Subject<'_> {
    Subject {
        api_version: "policy/v1",
        kind: "PodDisruptionBudget",
        namespace: &b.namespace,
        name: &b.name,
        uid: &b.uid,
    }
}

/// `(group, version)` of an `apiVersion`, as `schema.ParseGroupVersion`.
fn parse_group_version(api_version: &str) -> Result<(&str, &str), String> {
    match api_version.split_once('/') {
        None => Ok(("", api_version)),
        Some((g, v)) if !v.contains('/') => Ok((g, v)),
        Some(_) => Err(format!(
            "unexpected GroupVersion string: {api_version}"
        )),
    }
}

/// Whether `r` is `kind` in one of `groups`.
fn is_kind(r: &ControllerRef, kind: &str, groups: &[&str]) -> Result<bool, String> {
    let (group, _) = parse_group_version(r.api_version())?;
    Ok(r.kind() == kind && groups.contains(&group))
}

/// How long to wait before re-examining a pod that carries a live `DisruptionTarget` condition;
/// `None` when there is nothing to watch.
fn stale_recheck_delay(pod: &Pod, first_seen: bool) -> Option<Duration> {
    let status = pod.status.as_ref()?;
    if pod.metadata.deletion_timestamp.is_some()
        || matches!(status.phase, Phase::Succeeded | Phase::Failed)
        || !status.conditions.is_true("DisruptionTarget")
    {
        return None;
    }
    Some(if first_seen {
        Duration::ZERO
    } else {
        Duration::from_secs(logic::STALE_DISRUPTION_SECS as u64)
    })
}

impl Controller {
    fn subscribe(self: &Arc<Self>) {
        let c = self.clone();
        self.budgets.subscribe(move |ev| match ev {
            Event::Applied { new, .. } => c.queue.add(new.key()),
            Event::Deleted(b) => c.queue.add(b.key()),
        });
        let c = self.clone();
        self.pods.subscribe(move |ev| match ev {
            Event::Applied { old, new } => {
                c.wake_budget(new);
                c.watch_disruption_target(new, old.is_none());
            }
            Event::Deleted(p) => c.wake_budget(p),
        });
    }

    /// Queues the budget that covers `pod`; with several, the first by name, as there is one
    /// status to keep per pod.
    fn wake_budget(&self, pod: &Pod) {
        let ns = pod.metadata.namespace.as_deref().unwrap_or("");
        let covering = self.budgets.with(|s| {
            let mut all: Vec<_> = s
                .in_namespace_arc(ns)
                .filter(|b| {
                    b.selector
                        .as_ref()
                        .is_some_and(|sel| !sel.is_empty() && sel.matches(&pod.metadata.labels))
                })
                .cloned()
                .collect();
            all.sort_by(|a, b| a.name.cmp(&b.name));
            all
        });
        let Some(first) = covering.first() else {
            return;
        };
        if covering.len() > 1 {
            self.recorder.emit(
                &pod_subject(pod),
                Kind::Warning,
                "MultiplePodDisruptionBudgets",
                format!(
                    "Pod \"{ns}\"/\"{}\" matches multiple PodDisruptionBudgets.  Chose \"{}\" arbitrarily.",
                    pod.metadata.name, first.name
                ),
            );
        }
        self.queue.add(first.key());
    }

    /// A pod that carries a `DisruptionTarget` condition without being deleted gets looked at
    /// again once the condition has had time to turn into a deletion. A pod first seen with the
    /// condition (a restart) is looked at at once, as its age is unknown.
    fn watch_disruption_target(&self, pod: &Pod, first_seen: bool) {
        if let Some(delay) = stale_recheck_delay(pod, first_seen) {
            let key = format!(
                "{}/{}",
                pod.metadata.namespace.as_deref().unwrap_or(""),
                pod.metadata.name
            );
            self.stale.add_after(key, delay);
        }
    }

    async fn sync_stale(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let flagged = self.pods.get(ns, name).is_some_and(|p| {
            p.status
                .as_ref()
                .is_some_and(|s| s.conditions.is_true("DisruptionTarget"))
        });
        if !flagged {
            return Ok(());
        }
        let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
        let Some(live) = get_json(&self.client, &path).await? else {
            return Ok(());
        };
        match logic::stale_disruption(&live, now_secs()) {
            logic::Stale::No => Ok(()),
            logic::Stale::Wait(secs) => {
                self.stale
                    .add_after(key.to_owned(), Duration::from_secs(secs as u64));
                Ok(())
            }
            logic::Stale::Clean => {
                let uid = live["metadata"]["uid"].as_str().unwrap_or("").to_owned();
                let (client, url) = (&self.client, format!("{path}/status"));
                let url_ref = &url;
                let now = rfc3339_now();
                api::put_status(
                    &url,
                    &uid,
                    api::STATUS_ATTEMPTS_RETRY_ONCE,
                    || get_json(client, &path),
                    |live| async move {
                        client
                            .request(Method::PUT, url_ref, Some(live.to_string()))
                            .await
                            .map_err(|e| format!("PUT {url_ref}: {e:#}"))
                    },
                    |live| logic::clear_disruption_target(live, &now),
                )
                .await?;
                tracing::info!("reset stale DisruptionTarget condition of pod {key} to False");
                Ok(())
            }
        }
    }

    async fn sync(&self, key: &str) -> Result<(), String> {
        let (ns, name) = key.split_once('/').ok_or(format!("bad key {key:?}"))?;
        let Some(budget) = self.budgets.get(ns, name) else {
            return Ok(());
        };
        match self.try_sync(&budget).await {
            Ok(()) => Ok(()),
            Err(Failure::Conflict(e)) => Err(e),
            Err(Failure::Other(e)) => {
                tracing::warn!("failed to sync PDB {key}: {e}");
                let s = logic::fail_safe_status(&budget, &e, &rfc3339_now());
                self.write_status(&budget, &s)
                    .await
                    .map_err(|f| match f {
                        Failure::Conflict(e) | Failure::Other(e) => e,
                    })
            }
        }
    }

    async fn try_sync(&self, b: &Budget) -> Result<(), Failure> {
        let pods: Vec<Arc<Pod>> = match &b.selector {
            None => Vec::new(),
            Some(sel) => self.pods.with(|s| {
                s.in_namespace_arc(&b.namespace)
                    .filter(|p| sel.matches(&p.metadata.labels))
                    .cloned()
                    .collect()
            }),
        };
        let subject = budget_subject(b);
        if pods.is_empty() {
            self.recorder.emit(
                &subject,
                Kind::Normal,
                "NoPods",
                "No matching pods found".into(),
            );
        }
        let counted = async {
            let (scale, unmanaged) = if logic::needs_scale(b) {
                self.expected_scale(&pods).await?
            } else {
                (0, Vec::new())
            };
            let counts = logic::expected_and_desired(b, pods.len() as i32, scale)?;
            Ok::<_, String>((counts, unmanaged))
        };
        let ((expected, desired), unmanaged) = match counted.await {
            Ok(c) => c,
            Err(e) => {
                self.recorder.emit(
                    &subject,
                    Kind::Warning,
                    "CalculateExpectedPodCountFailed",
                    format!("Failed to calculate the number of expected pods: {e}"),
                );
                return Err(Failure::Other(e));
            }
        };
        if !unmanaged.is_empty() {
            self.recorder.emit(
                &subject,
                Kind::Warning,
                "UnmanagedPods",
                "Pods selected by this PodDisruptionBudget were found to be unmanaged. As a result, \
                 the status of the PDB cannot be calculated correctly, which may result in undefined \
                 behavior. To account for these pods please set \".spec.minAvailable\" field of the \
                 PDB to an integer value."
                    .into(),
            );
        }
        let now = now_ms();
        let disrupted = logic::build_disrupted(&pods, &b.status.disrupted_pods, now);
        for p in pods
            .iter()
            .filter(|p| disrupted.not_deleted.iter().any(|n| **n == *p.metadata.name))
        {
            self.recorder.emit(
                &pod_subject(p),
                Kind::Warning,
                "NotDeleted",
                format!(
                    "Pod was expected by PDB {}/{} to be deleted but it wasn't",
                    b.namespace, b.name
                ),
            );
        }
        let healthy = logic::count_healthy(&pods, &disrupted.live, now);
        let recheck = disrupted.recheck_at_ms;
        if let Some(s) = logic::new_status(b, healthy, desired, expected, disrupted.live, &rfc3339_now())
        {
            self.write_status(b, &s).await?;
        }
        if let Some(at) = recheck {
            self.queue
                .add_after(b.key(), Duration::from_millis((at - now).max(0) as u64));
        }
        Ok(())
    }

    /// The summed scale of the pods' controllers and the names of pods that have none.
    async fn expected_scale(&self, pods: &[Arc<Pod>]) -> Result<(i32, Vec<String>), String> {
        let mut scales: HashMap<String, i32> = HashMap::new();
        let mut unmanaged = Vec::new();
        for pod in pods {
            let Some(r) = &pod.metadata.controller else {
                unmanaged.push(pod.metadata.name.to_string());
                continue;
            };
            if scales.contains_key(r.uid()) {
                continue;
            }
            let ns = pod.metadata.namespace.as_deref().unwrap_or("");
            let (uid, scale) = self
                .find_controller(r, ns)
                .await?
                .ok_or_else(|| format!("found no controllers for pod {:?}", pod.metadata.name))?;
            scales.insert(uid, scale);
        }
        Ok((scales.values().fold(0, |a, s| a.wrapping_add(*s)), unmanaged))
    }

    /// The `(uid, scale)` of the controller `r` names, trying upstream's finders in order. A
    /// ReplicaSet owned by a Deployment counts as the Deployment.
    async fn find_controller(
        &self,
        r: &ControllerRef,
        ns: &str,
    ) -> Result<Option<(String, i32)>, String> {
        if is_kind(r, "ReplicationController", &[""])? {
            if let Some(rc) = self.rcs.get(ns, r.name()).filter(|o| o.0.uid == r.uid()) {
                return Ok(Some((rc.0.uid.clone(), rc.0.replicas)));
            }
        }
        let rs = if is_kind(r, "ReplicaSet", &["apps", "extensions"])? {
            self.replica_sets
                .get(ns, r.name())
                .filter(|o| o.0.uid == r.uid())
        } else {
            None
        };
        if let Some(rs) = &rs {
            if let Some(dep) = rs.0.owner_name.as_deref().and_then(|n| self.deployments.get(ns, n)) {
                if rs.0.owner_uid.as_deref() == Some(dep.uid.as_str()) {
                    return Ok(Some((dep.uid.clone(), dep.replicas)));
                }
            }
            if rs.0.owner_kind.as_deref() != Some("Deployment") {
                return Ok(Some((rs.0.uid.clone(), rs.0.replicas)));
            }
        }
        if is_kind(r, "StatefulSet", &["apps"])? {
            if let Some(set) = self.stateful_sets.get(ns, r.name()).filter(|o| o.uid == r.uid()) {
                return Ok(Some((set.uid.clone(), set.replicas)));
            }
        }
        self.scale_of(r, ns).await
    }

    /// Reads `spec.replicas` through the `scale` subresource of any kind that has one.
    async fn scale_of(&self, r: &ControllerRef, ns: &str) -> Result<Option<(String, i32)>, String> {
        let (group, version) = parse_group_version(r.api_version())?;
        let base = if group.is_empty() {
            format!("/api/{version}")
        } else {
            format!("/apis/{group}/{version}")
        };
        let resource = self.resource_of(&base, r.kind()).await?;
        let path = format!("{base}/namespaces/{ns}/{resource}/{}/scale", r.name());
        let Some(scale) = get_json(&self.client, &path).await? else {
            return if self.has_scale(&base, &resource).await? {
                Ok(None)
            } else {
                Err(format!(
                    "{resource}.{group} does not implement the scale subresource"
                ))
            };
        };
        if scale["metadata"]["uid"] != r.uid() {
            return Ok(None);
        }
        let replicas = scale["spec"]["replicas"].as_i64().unwrap_or(0) as i32;
        Ok(Some((r.uid().to_owned(), replicas)))
    }

    async fn discover(&self, base: &str) -> Result<Vec<Value>, String> {
        let list = get_json(&self.client, base).await?.unwrap_or_default();
        Ok(list["resources"].as_array().cloned().unwrap_or_default())
    }

    /// The resource a kind is served as. Only hits are remembered: a CRD may appear later.
    async fn resource_of(&self, base: &str, kind: &str) -> Result<String, String> {
        let key = (base.to_owned(), kind.to_owned());
        if let Some(r) = self.resources.lock().unwrap().get(&key) {
            return Ok(r.clone());
        }
        let found = self
            .discover(base)
            .await?
            .iter()
            .find(|r| r["kind"] == kind && !r["name"].as_str().unwrap_or("/").contains('/'))
            .and_then(|r| r["name"].as_str().map(str::to_owned));
        let Some(resource) = found else {
            return Err(format!("no matches for kind {kind:?} in {base}"));
        };
        self.resources.lock().unwrap().insert(key, resource.clone());
        Ok(resource)
    }

    async fn has_scale(&self, base: &str, resource: &str) -> Result<bool, String> {
        let want = format!("{resource}/scale");
        Ok(self
            .discover(base)
            .await?
            .iter()
            .any(|r| r["name"] == want.as_str() && r["kind"] == "Scale"))
    }

    /// Writes `status` onto the live budget: a GET first, because the cache holds only the
    /// fields the controller reads. No retry on a conflict; the queue retries the whole sync.
    async fn write_status(&self, b: &Budget, status: &Status) -> Result<(), Failure> {
        let path = format!(
            "/apis/policy/v1/namespaces/{}/poddisruptionbudgets/{}",
            b.namespace, b.name
        );
        let url = format!("{path}/status");
        let (client, url_ref) = (&self.client, &url);
        let conflicted = AtomicBool::new(false);
        let conflicted_ref = &conflicted;
        api::put_status(
            &url,
            &b.uid,
            1,
            || get_json(client, &path),
            |live| async move {
                let r = client
                    .request(Method::PUT, url_ref, Some(live.to_string()))
                    .await
                    .map_err(|e| format!("PUT {url_ref}: {e:#}"))?;
                if r.0 == StatusCode::CONFLICT {
                    conflicted_ref.store(true, Ordering::Relaxed);
                }
                Ok(r)
            },
            |live| live["status"] = logic::status_json(status),
        )
        .await
        .map_err(|e| {
            if conflicted.load(Ordering::Relaxed) {
                Failure::Conflict(e)
            } else {
                Failure::Other(e)
            }
        })
    }
}

#[cfg(test)]
mod tests;
