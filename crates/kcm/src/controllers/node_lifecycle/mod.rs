//! Watches node heartbeats, marks silent nodes Unknown, taints unhealthy nodes, and marks the
//! pods of a not-Ready node not Ready. Eviction itself belongs to the taint-eviction controller.
//!
//! Matches upstream's `nodelifecycle` controller (release-1.37): the same timeouts and the lease
//! circuit breaker, the per-zone rate-limited NoExecute tainting, and the rule that a cluster
//! whose every zone is fully disrupted stops tainting and has its NoExecute taints removed.
//! Everything that touches the health map, the zones and the taint queues runs on one task, so
//! the tainting pass can never run between a node being queued and the disruption check that may
//! take it off again. Differences: node health is evaluated one node at a time; a node written
//! Unknown is first read live and judged again, so a heartbeat the cache has not seen yet is
//! never overwritten; taints are written with the node's resourceVersion, not as a patch; an
//! existing taint keeps its `timeAdded`; zone bookkeeping does not depend on map order.

pub(crate) mod logic;
#[cfg(test)]
mod tests;

use super::Ctx;
use crate::{
    api::{api_error, get_json, MERGE_PATCH},
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer},
    narrow::{Lease, Node, ObjCondition, Pod},
    time::now_ms,
    workqueue::{self, Retry},
};
use hyper::{Method, StatusCode};
use logic::{
    expired, mark_unknown, needs_unknown, observe, ready_condition, zone_key, Disruption, Health,
    Rates, ReadyView, SeenLease, Zones, NO_EXECUTE, NO_SCHEDULE, TAINT_NOT_READY,
    TAINT_UNREACHABLE,
};
use crate::client::ApiClient;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

pub const NAME: &str = "node-lifecycle-controller";
const COMPONENT: &str = "node-controller";
const LEASE_NAMESPACE: &str = "kube-node-lease";
/// Upstream's `NodeEvictionPeriod`.
const TAINT_PERIOD: Duration = Duration::from_millis(100);
const NODE_WORKERS: usize = 8;
const POD_WORKERS: usize = 4;
/// Upstream's `NodeHealthUpdateRetry` and the writes' conflict retries.
const WRITE_ATTEMPTS: usize = 5;
/// How long a lease cache that fell behind a live read may keep the whole pass from judging
/// nodes before the pass trusts the cache again.
const STALE_LEASE_LIMIT_MS: i64 = 30_000;
const RETRY: Retry = Retry {
    base: Duration::from_millis(5),
    max: Duration::from_secs(1000),
    qps: 10.0,
    burst: 100.0,
};

/// The kube-controller-manager flags that configure this controller.
#[derive(Clone, Debug)]
pub struct Flags {
    pub node_monitor_period: Duration,
    pub node_monitor_grace_period: Duration,
    pub node_startup_grace_period: Duration,
    pub node_eviction_rate: f32,
    pub secondary_node_eviction_rate: f32,
    pub large_cluster_size_threshold: i32,
    pub unhealthy_zone_threshold: f32,
}

impl Default for Flags {
    fn default() -> Self {
        Flags {
            node_monitor_period: Duration::from_secs(5),
            node_monitor_grace_period: Duration::from_secs(50),
            node_startup_grace_period: Duration::from_secs(60),
            node_eviction_rate: 0.1,
            secondary_node_eviction_rate: 0.01,
            large_cluster_size_threshold: 50,
            unhealthy_zone_threshold: 0.55,
        }
    }
}

impl Flags {
    fn validate(&self) -> Result<(), String> {
        if self.node_monitor_period.is_zero() {
            return Err("--node-monitor-period must be positive".into());
        }
        Ok(())
    }
}

/// A Go duration such as `5s`, `1m30s`, `250ms` or `1.5h`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    if s.is_empty() {
        return Err("empty duration".into());
    }
    let (mut total, mut rest) = (0f64, s);
    while !rest.is_empty() {
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .ok_or_else(|| format!("duration {s:?} lacks a unit"))?;
        let value: f64 = rest[..n]
            .parse()
            .map_err(|_| format!("duration {s:?}: bad number {:?}", &rest[..n]))?;
        rest = &rest[n..];
        let (unit, len) = ["ms", "s", "m", "h"]
            .iter()
            .find(|u| rest.starts_with(*u))
            .map(|u| (*u, u.len()))
            .ok_or_else(|| format!("duration {s:?}: unknown unit in {rest:?}"))?;
        total += value
            * match unit {
                "ms" => 0.001,
                "s" => 1.0,
                "m" => 60.0,
                _ => 3600.0,
            };
        rest = &rest[len..];
    }
    Ok(Duration::from_secs_f64(total))
}

fn rfc3339(secs: i64) -> String {
    crate::controllers::pod_gc::rfc3339(secs)
}

fn lease_path(node: &str) -> String {
    format!("/apis/coordination.k8s.io/v1/namespaces/{LEASE_NAMESPACE}/leases/{node}")
}

fn node_of(p: &Pod) -> &str {
    p.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .unwrap_or("")
}

fn has_taint(node: &Node, key: &str) -> bool {
    node.spec
        .iter()
        .flat_map(|s| s.taints.iter().flatten())
        .any(|t| t.key == key && t.effect.as_deref() == Some(NO_EXECUTE))
}

/// GETs `get_path`, applies `edit`, and PUTs the result to `put_path`, again from a fresh read
/// while the PUT conflicts. `Ok(false)` if the object is gone or `edit` found nothing to do.
async fn update_live(
    client: &ApiClient,
    get_path: &str,
    put_path: &str,
    edit: impl Fn(&mut Value) -> bool,
) -> Result<bool, String> {
    let mut last = String::new();
    for _ in 0..WRITE_ATTEMPTS {
        let Some(mut live) = get_json(client, get_path).await? else {
            return Ok(false);
        };
        if !edit(&mut live) {
            return Ok(false);
        }
        let (st, body) = client
            .request(Method::PUT, put_path, Some(live.to_string()))
            .await
            .map_err(|e| format!("PUT {put_path}: {e:#}"))?;
        if st.is_success() {
            return Ok(true);
        }
        if st == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        last = api_error(&format!("PUT {put_path}"), st, &body);
        if st != StatusCode::CONFLICT {
            break;
        }
    }
    Err(last)
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let flags = (*ctx.node_lifecycle).clone();
    flags.validate()?;
    let nodes = ctx.informers.informer::<Node>(Config::new("/api/v1/nodes"));
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let leases = ctx.informers.informer::<Lease>(Config::new(format!(
        "/apis/coordination.k8s.io/v1/namespaces/{LEASE_NAMESPACE}/leases"
    )));
    nodes.wait_synced().await?;
    pods.wait_synced().await?;
    leases.wait_synced().await?;

    let shared = Arc::new(Shared {
        client: ctx.client.clone(),
        recorder: Recorder::new(ctx.client.clone(), COMPONENT),
        nodes,
        pods,
        leases,
        flags,
    });
    let node_queue = workqueue::queue();
    let pod_queue = workqueue::queue();
    let q = node_queue.clone();
    shared.nodes.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q.add(new.metadata.name.clone());
        }
    });
    let q = pod_queue.clone();
    shared.pods.subscribe(move |ev| {
        if let Event::Applied { old, new } = ev {
            let node = node_of(new);
            if !node.is_empty() && old.as_ref().is_none_or(|o| node_of(o) != node) {
                q.add(format!(
                    "{}/{}",
                    new.metadata.namespace.as_deref().unwrap_or(""),
                    new.metadata.name
                ));
            }
        }
    });

    let view = ReadyView::default();
    let mut monitor = Monitor::new(shared.clone(), view.clone());
    tracing::info!("{NAME} started");
    node_queue.instrument("node-lifecycle-controller nodes");
    pod_queue.instrument("node-lifecycle-controller pods");
    let (s1, s2) = (shared.clone(), shared.clone());
    tokio::select! {
        never = workqueue::run(node_queue, NODE_WORKERS, RETRY, move |k| {
            let s = s1.clone();
            async move { s.sync_node(&k).await }
        }) => match never {},
        never = workqueue::run(pod_queue.clone(), POD_WORKERS, RETRY, move |k| {
            let (s, view) = (s2.clone(), view.clone());
            async move { s.sync_pod(&k, &view).await }
        }) => match never {},
        () = monitor.run() => Err("monitor stopped".into()),
    }
}

struct Shared {
    client: Arc<ApiClient>,
    recorder: Recorder,
    nodes: Arc<Informer<Node>>,
    pods: Arc<Informer<Pod>>,
    leases: Arc<Informer<Lease>>,
    flags: Flags,
}

impl Shared {
    fn node_event(&self, node: &Node, kind: Kind, reason: &str, message: String) {
        self.recorder.emit(
            &Subject {
                api_version: "v1",
                kind: "Node",
                namespace: "",
                name: &node.metadata.name,
                uid: node.metadata.uid.as_deref().unwrap_or(""),
            },
            kind,
            reason,
            message,
        );
    }

    /// Adds and removes taints on the live node in one write.
    async fn swap_taints(
        &self,
        name: &str,
        add: &[(&str, &str)],
        remove: &[(&str, &str)],
    ) -> Result<bool, String> {
        let path = format!("/api/v1/nodes/{name}");
        let now = rfc3339(crate::time::now_secs());
        update_live(&self.client, &path, &path, |n| {
            logic::swap_taints(n, add, remove, &now)
        })
        .await
    }

    /// Drops both NoExecute health taints; skips the API when the cached node has neither.
    async fn remove_health_taints(&self, node: &Node) -> Result<(), String> {
        if !has_taint(node, TAINT_NOT_READY) && !has_taint(node, TAINT_UNREACHABLE) {
            return Ok(());
        }
        self.swap_taints(
            &node.metadata.name,
            &[],
            &[
                (TAINT_UNREACHABLE, NO_EXECUTE),
                (TAINT_NOT_READY, NO_EXECUTE),
            ],
        )
        .await
        .map(|_| ())
    }

    /// The NoSchedule taints and beta labels of one node.
    async fn sync_node(&self, name: &str) -> Result<(), String> {
        let Some(node) = self.nodes.get("", name) else {
            return Ok(());
        };
        let mut errors = Vec::new();
        let (add, del) = logic::no_schedule_diff(&node);
        if !add.is_empty() || !del.is_empty() {
            let add: Vec<_> = add.iter().map(|k| (*k, NO_SCHEDULE)).collect();
            let del: Vec<_> = del.iter().map(|k| (k.as_str(), NO_SCHEDULE)).collect();
            if let Err(e) = self.swap_taints(name, &add, &del).await {
                errors.push(format!("taints of node {name}: {e}"));
            }
        }
        let fixes = node
            .metadata
            .labels
            .as_ref()
            .map(logic::label_fixes)
            .unwrap_or_default();
        if !fixes.is_empty() {
            let path = format!("/api/v1/nodes/{name}");
            let patch = json!({"metadata": {"labels": fixes}});
            let res = self
                .client
                .request_with_content_type(
                    Method::PATCH,
                    &path,
                    Some(patch.to_string()),
                    MERGE_PATCH,
                )
                .await;
            match res {
                Ok((st, _)) if st.is_success() || st == StatusCode::NOT_FOUND => {}
                Ok((st, body)) => errors.push(api_error(&format!("PATCH {path}"), st, &body)),
                Err(e) => errors.push(format!("PATCH {path}: {e:#}")),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    /// A pod newly bound to a node that is not Ready is marked not Ready too.
    async fn sync_pod(&self, key: &str, view: &ReadyView) -> Result<(), String> {
        let (ns, name) = key.split_once('/').unwrap_or(("", key));
        let Some(pod) = self.pods.get(ns, name) else {
            return Ok(());
        };
        let node = node_of(&pod);
        let status = match view.lock().unwrap().get(node) {
            None | Some(None) => return Ok(()),
            Some(Some(s)) => s.clone(),
        };
        if self.nodes.get("", node).is_none() {
            return Err(format!("node {node} is not in the cache"));
        }
        if &*status != "True" {
            self.mark_pod_not_ready(&pod).await?;
        }
        Ok(())
    }

    /// Sets Ready to False on the live pod unless it already is, or the pod is a different one.
    async fn mark_pod_not_ready(&self, pod: &Pod) -> Result<(), String> {
        let (ns, name) = (pod.metadata.namespace.as_deref().unwrap_or(""), &*pod.metadata.name);
        let uid = pod.metadata.uid.as_deref().unwrap_or("");
        let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
        let now = rfc3339(crate::time::now_secs());
        let changed = update_live(&self.client, &path, &format!("{path}/status"), |live| {
            if live["metadata"]["uid"].as_str().unwrap_or("") != uid {
                return false;
            }
            let Some(c) = live["status"]["conditions"]
                .as_array_mut()
                .and_then(|c| c.iter_mut().find(|c| c["type"] == "Ready"))
            else {
                return false;
            };
            if c["status"] == "False" {
                return false;
            }
            c["status"] = "False".into();
            c["lastTransitionTime"] = now.clone().into();
            true
        })
        .await?;
        if changed {
            self.recorder.emit(
                &Subject {
                    api_version: "v1",
                    kind: "Pod",
                    namespace: ns,
                    name,
                    uid,
                },
                Kind::Warning,
                "NodeNotReady",
                "Node is not ready".into(),
            );
        }
        Ok(())
    }

    async fn mark_pods_not_ready(&self, node: &str) -> Result<(), String> {
        let pods: Vec<Arc<Pod>> = self.pods.with(|s| {
            s.iter_arc()
                .filter(|p| node_of(p) == node)
                .filter(|p| {
                    p.status.as_ref().is_some_and(|s| {
                        s.conditions.has("Ready", "True") || s.conditions.has("Ready", "Unknown")
                    })
                })
                .cloned()
                .collect()
        });
        let mut errors = Vec::new();
        for p in pods {
            if let Err(e) = self.mark_pod_not_ready(&p).await {
                errors.push(e);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// What a health check of one node ended with.
struct Verdict {
    observed: ObjCondition,
    current: Option<ObjCondition>,
}

struct Monitor {
    shared: Arc<Shared>,
    view: ReadyView,
    health: HashMap<String, Health>,
    known: HashSet<String>,
    zones: Zones,
    retry: HashSet<String>,
    /// A node whose live lease was newer than the cache's: `(node, resourceVersion, since_ms)`.
    stale_lease: Option<(String, String, i64)>,
}

impl Monitor {
    fn new(shared: Arc<Shared>, view: ReadyView) -> Self {
        let rates = Rates {
            eviction_qps: shared.flags.node_eviction_rate,
            secondary_eviction_qps: shared.flags.secondary_node_eviction_rate,
            large_cluster_threshold: shared.flags.large_cluster_size_threshold,
            unhealthy_zone_threshold: shared.flags.unhealthy_zone_threshold,
        };
        Monitor {
            shared,
            view,
            health: HashMap::new(),
            known: HashSet::new(),
            zones: Zones::new(rates),
            retry: HashSet::new(),
            stale_lease: None,
        }
    }

    async fn run(&mut self) {
        let mut monitor = tokio::time::interval(self.shared.flags.node_monitor_period);
        let mut taint = tokio::time::interval(TAINT_PERIOD);
        monitor.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        taint.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = monitor.tick() => self.monitor_node_health().await,
                _ = taint.tick() => self.no_execute_tainting_pass().await,
            }
        }
    }

    async fn monitor_node_health(&mut self) {
        let sh = self.shared.clone();
        let nodes: Vec<Arc<Node>> = sh.nodes.with(|s| s.iter_arc().cloned().collect());
        let present: HashSet<&str> = nodes.iter().map(|n| n.metadata.name.as_str()).collect();
        let now = now_ms();

        for n in nodes.iter().filter(|n| self.known.contains(&n.metadata.name)) {
            let zone = zone_key(n);
            if !self.zones.has_zone(&zone) {
                self.zones.ensure_zone(&zone, now);
            }
        }
        let added: Vec<&Arc<Node>> = nodes
            .iter()
            .filter(|n| !self.known.contains(&n.metadata.name))
            .collect();
        for n in added {
            tracing::info!("observed a new node {}", n.metadata.name);
            sh.node_event(
                n,
                Kind::Normal,
                "RegisteredNode",
                format!("Registered Node {} in Controller", n.metadata.name),
            );
            self.known.insert(n.metadata.name.clone());
            self.zones.ensure_zone(&zone_key(n), now);
            self.mark_node_as_reachable(n).await;
        }
        let gone: Vec<String> = self
            .known
            .iter()
            .filter(|k| !present.contains(k.as_str()))
            .cloned()
            .collect();
        for name in gone {
            tracing::info!("observed deletion of node {name}");
            self.known.remove(&name);
            self.health.remove(&name);
            self.view.lock().unwrap().remove(&name);
        }
        self.retry.retain(|n| present.contains(n.as_str()));

        let mut zone_ready: BTreeMap<String, Vec<Option<Arc<str>>>> = BTreeMap::new();
        for node in &nodes {
            self.check_node(node, &mut zone_ready).await;
        }
        let zone_ready: BTreeMap<String, Vec<Option<&str>>> = zone_ready
            .iter()
            .map(|(z, v)| (z.clone(), v.iter().map(|s| s.as_deref()).collect()))
            .collect();
        match self.zones.handle_disruption(&zone_ready, now_ms()) {
            Disruption::None => {}
            Disruption::EnteredFull => {
                tracing::warn!("all nodes are not Ready: entering master disruption mode, no evictions");
                for node in &nodes {
                    self.mark_node_as_reachable(node).await;
                }
            }
            Disruption::ExitedFull => {
                tracing::info!("some nodes are Ready again: leaving master disruption mode");
                let now = now_ms();
                for node in &nodes {
                    if let Some(h) = self.health.get_mut(&node.metadata.name) {
                        h.probe_ms = now;
                        h.transition_ms = now;
                    }
                }
            }
        }
    }

    async fn check_node(
        &mut self,
        node: &Arc<Node>,
        zone_ready: &mut BTreeMap<String, Vec<Option<Arc<str>>>>,
    ) {
        let name = node.metadata.name.as_str();
        let verdict = match self.try_update_node_health(node).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("health of node {name} not updated, no pods will be evicted: {e}");
                if !logic::excluded_from_disruption(node) {
                    zone_ready
                        .entry(zone_key(node))
                        .or_default()
                        .push(ready_condition(node).map(|c| c.status.clone()));
                }
                return;
            }
        };
        let current_status = verdict.current.as_ref().map(|c| c.status.clone());
        if !logic::excluded_from_disruption(node) {
            zone_ready
                .entry(zone_key(node))
                .or_default()
                .push(current_status.clone());
        }
        let Some(current) = verdict.current else {
            self.retry.remove(name);
            return;
        };
        self.process_taint_base_eviction(node, &current).await;
        let sh = self.shared.clone();
        let was_ready = &*verdict.observed.status == "True";
        let now_ready = &*current.status == "True";
        let transitioned = !now_ready && was_ready;
        if transitioned {
            sh.node_event(
                node,
                Kind::Normal,
                "NodeNotReady",
                format!("Node {name} status is now: NodeNotReady"),
            );
        }
        if transitioned || (self.retry.contains(name) && !was_ready) {
            if let Err(e) = sh.mark_pods_not_ready(name).await {
                tracing::warn!("unable to mark all pods NotReady on node {name}; will retry: {e}");
                self.retry.insert(name.to_owned());
                return;
            }
        }
        self.retry.remove(name);
    }

    /// Upstream's `tryUpdateNodeHealth`.
    async fn try_update_node_health(&mut self, node: &Arc<Node>) -> Result<Verdict, String> {
        let sh = self.shared.clone();
        let name = node.metadata.name.as_str();
        let now = now_ms();
        self.ensure_lease_cache(now)?;
        let grace = i64::try_from(sh.flags.node_monitor_grace_period.as_millis()).unwrap_or(i64::MAX);
        let startup = i64::try_from(sh.flags.node_startup_grace_period.as_millis()).unwrap_or(i64::MAX);
        let lease = sh.leases.get(LEASE_NAMESPACE, name);
        let prev = self.health.get(name).cloned();
        let obs = observe(prev.as_ref(), node, lease.as_deref(), now, grace, startup);
        let observed = obs.observed_ready.clone();
        let current = ready_condition(node).cloned();
        let (grace_ms, mut health) = (obs.grace_ms, obs.health);
        let mut verdict = Verdict {
            observed,
            current,
        };

        let result = if expired(&health, grace_ms, now) {
            self.judge_silent(node, prev.as_ref(), lease.as_deref(), &mut health, &mut verdict)
                .await
        } else {
            Ok(())
        };
        self.view.lock().unwrap().insert(
            name.to_owned(),
            health.saved.as_ref().map(|c| c.status.clone()),
        );
        self.health.insert(name.to_owned(), health);
        result.map(|()| verdict)
    }

    /// The circuit breaker, then the write that marks a silent node Unknown.
    async fn judge_silent(
        &mut self,
        node: &Arc<Node>,
        prev: Option<&Health>,
        lease: Option<&Lease>,
        health: &mut Health,
        verdict: &mut Verdict,
    ) -> Result<(), String> {
        let sh = self.shared.clone();
        let name = node.metadata.name.as_str();
        let live_lease = get_json(&sh.client, &lease_path(name))
            .await
            .map_err(|e| format!("verifying the lease of node {name}: {e}"))?;
        if let Some(live) = live_lease {
            let live_rv = live["metadata"]["resourceVersion"].as_str().unwrap_or("");
            let saved_rv = health
                .lease
                .as_ref()
                .and_then(|l| l.resource_version.as_deref())
                .unwrap_or("");
            if live_rv != saved_rv {
                self.stale_lease = Some((name.to_owned(), live_rv.to_owned(), now_ms()));
                return Err(format!(
                    "lease of node {name} is at resourceVersion {live_rv}, the cache has {saved_rv:?}"
                ));
            }
        }

        let grace = i64::try_from(sh.flags.node_monitor_grace_period.as_millis()).unwrap_or(i64::MAX);
        let startup = i64::try_from(sh.flags.node_startup_grace_period.as_millis()).unwrap_or(i64::MAX);
        if !needs_unknown(&verdict.observed, verdict.current.is_some()) {
            return Ok(());
        }
        let path = format!("/api/v1/nodes/{name}");
        let status_path = format!("{path}/status");
        let mut last = String::new();
        for _ in 0..WRITE_ATTEMPTS {
            let Some(mut live) = get_json(&sh.client, &path).await? else {
                return Err(format!("node {name} is gone"));
            };
            let live_node: Node = serde_json::from_value(live.clone())
                .map_err(|e| format!("decoding node {name}: {e}"))?;
            let now = now_ms();
            let obs = observe(prev, &live_node, lease, now, grace, startup);
            if !expired(&obs.health, obs.grace_ms, now) || !needs_unknown(&obs.observed_ready, ready_condition(&live_node).is_some()) {
                *health = obs.health;
                verdict.observed = obs.observed_ready;
                verdict.current = ready_condition(&live_node).cloned();
                return Ok(());
            }
            let created = live["metadata"]["creationTimestamp"].as_str().unwrap_or("").to_owned();
            let stamp = rfc3339(now / 1000);
            let mut conditions = live["status"]["conditions"].as_array().cloned().unwrap_or_default();
            mark_unknown(&mut conditions, &created, &stamp);
            let ready = conditions.iter().find(|c| c["type"] == "Ready").cloned().unwrap_or_default();
            live["status"]["conditions"] = Value::Array(conditions);
            let (st, body) = sh
                .client
                .request(Method::PUT, &status_path, Some(live.to_string()))
                .await
                .map_err(|e| format!("PUT {status_path}: {e:#}"))?;
            if st.is_success() {
                let current: ObjCondition = serde_json::from_value(ready)
                    .map_err(|e| format!("decoding Ready condition of node {name}: {e}"))?;
                *health = Health {
                    probe_ms: obs.health.probe_ms,
                    transition_ms: now,
                    saved: Some(current.clone()),
                    lease: lease.map(SeenLease::from),
                };
                verdict.observed = obs.observed_ready;
                verdict.current = Some(current);
                return Ok(());
            }
            last = api_error(&format!("PUT {status_path}"), st, &body);
            if st != StatusCode::CONFLICT {
                break;
            }
        }
        Err(last)
    }

    /// Nodes are not judged while the lease cache is known to be behind the apiserver: a silent
    /// lease would then say nothing about the node.
    fn ensure_lease_cache(&mut self, now: i64) -> Result<(), String> {
        let Some((node, rv, since)) = self.stale_lease.clone() else {
            return Ok(());
        };
        let cached = self.shared.leases.get(LEASE_NAMESPACE, &node);
        let cached_rv = cached.as_ref().and_then(|l| l.metadata.resource_version.as_deref());
        if logic::lease_cache_caught_up(cached_rv, &rv) || now - since > STALE_LEASE_LIMIT_MS {
            self.stale_lease = None;
            return Ok(());
        }
        Err(format!("lease cache has not reached resourceVersion {rv} of node {node}"))
    }

    async fn process_taint_base_eviction(&mut self, node: &Arc<Node>, current: &ObjCondition) {
        let sh = self.shared.clone();
        let name = node.metadata.name.as_str();
        let zone = zone_key(node);
        let now = now_ms();
        let (taint, opposite) = match &*current.status {
            "False" => (TAINT_NOT_READY, TAINT_UNREACHABLE),
            "Unknown" => (TAINT_UNREACHABLE, TAINT_NOT_READY),
            "True" => {
                self.mark_node_as_reachable(node).await;
                return;
            }
            _ => return,
        };
        if has_taint(node, opposite) {
            if let Err(e) = sh
                .swap_taints(name, &[(taint, NO_EXECUTE)], &[(opposite, NO_EXECUTE)])
                .await
            {
                tracing::warn!("swapping {opposite} for {taint} on node {name} failed, will try again: {e}");
            }
        } else if self
            .zones
            .mark_for_tainting(&zone, name, has_taint(node, taint), now)
        {
            tracing::debug!("node {name} is {}: queued for tainting", current.status);
        }
    }

    /// Removes the NoExecute health taints and forgets the node in its zone's taint queue.
    async fn mark_node_as_reachable(&mut self, node: &Arc<Node>) {
        if let Err(e) = self.shared.remove_health_taints(node).await {
            tracing::warn!("removing health taints from node {}: {e}", node.metadata.name);
            return;
        }
        if self.zones.remove(&zone_key(node), &node.metadata.name) {
            tracing::debug!("node {} left the taint queue", node.metadata.name);
        }
    }

    /// Upstream's `doNoExecuteTaintingPass`: one taint swap per token each zone's limiter gives.
    async fn no_execute_tainting_pass(&mut self) {
        let sh = self.shared.clone();
        for zone in self.zones.zone_names() {
            loop {
                let now = now_ms();
                let Some(name) = self.zones.queue(&zone).and_then(|q| q.next_due(now)) else {
                    break;
                };
                let outcome = self.taint_one(&sh, &name).await;
                let Some(q) = self.zones.queue(&zone) else {
                    break;
                };
                match outcome {
                    Ok(()) => q.done(&name),
                    Err(wait) => q.retry(&name, now_ms() + wait.as_millis() as i64 + 1),
                }
            }
        }
    }

    /// `Err(wait)` asks for another try after `wait`.
    async fn taint_one(&self, sh: &Shared, name: &str) -> Result<(), Duration> {
        let Some(node) = sh.nodes.get("", name) else {
            tracing::info!("node {name} is no longer in the cache");
            return Ok(());
        };
        let Some(ready) = ready_condition(&node) else {
            tracing::info!("node {name} has no Ready condition");
            return Err(Duration::from_millis(50));
        };
        let (add, remove) = match &*ready.status {
            "False" => (TAINT_NOT_READY, TAINT_UNREACHABLE),
            "Unknown" => (TAINT_UNREACHABLE, TAINT_NOT_READY),
            _ => return Ok(()),
        };
        match sh
            .swap_taints(name, &[(add, NO_EXECUTE)], &[(remove, NO_EXECUTE)])
            .await
        {
            Ok(_) => {
                tracing::info!("tainted node {name} {add}:NoExecute");
                Ok(())
            }
            Err(e) => {
                tracing::warn!("tainting node {name}: {e}");
                Err(Duration::ZERO)
            }
        }
    }
}
