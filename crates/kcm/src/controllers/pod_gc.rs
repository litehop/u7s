//! Pod garbage collector: bounds terminated pods, and force-deletes pods that no
//! kubelet will ever finish (node deleted, node out of service, never scheduled).
//!
//! Matches upstream's `podgc` (release-1.37): a 20s pass; non-terminal pods are
//! patched to phase Failed before the grace-period-0 delete, orphans also get a
//! DisruptionTarget condition.

use super::Ctx;
use crate::{
    informer::Config,
    narrow::{Node, Pod},
    store::Store,
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

pub const NAME: &str = "pod-garbage-collector-controller";
/// Upstream's default for `--terminated-pod-gc-threshold`.
pub const DEFAULT_THRESHOLD: i32 = 12500;
const CHECK_PERIOD: Duration = Duration::from_secs(20);
/// How long a node must stay missing from the cache before a GET confirms it is gone.
const QUARANTINE: Duration = Duration::from_secs(40);
const OUT_OF_SERVICE_TAINT: &str = "node.kubernetes.io/out-of-service";

#[derive(Debug, PartialEq)]
pub struct Delete {
    pub namespace: String,
    pub name: String,
    pub uid: String,
    /// Strategic-merge patch for `pods/status`; None when the pod is already terminal.
    pub status_patch: Option<Value>,
}

fn phase(p: &Pod) -> &str {
    p.status.as_ref().map(|s| s.phase.as_str()).unwrap_or("")
}

fn node_name(p: &Pod) -> &str {
    p.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .unwrap_or("")
}

fn is_terminated(p: &Pod) -> bool {
    !matches!(phase(p), "Pending" | "Running" | "Unknown")
}

fn is_evicted(p: &Pod) -> bool {
    phase(p) == "Failed"
        && p.status
            .as_ref()
            .and_then(|s| s.reason.as_deref())
            .is_some_and(|r| r == "Evicted")
}

fn is_terminating(p: &Pod) -> bool {
    p.metadata.deletion_timestamp.is_some()
}

/// Evicted pods first (so controller-made terminated pods outlive them), then oldest first.
fn oldest_first(pods: &mut [&Pod]) {
    pods.sort_by(|a, b| {
        (
            !is_evicted(a),
            &a.metadata.creation_timestamp,
            &a.metadata.name,
        )
            .cmp(&(
                !is_evicted(b),
                &b.metadata.creation_timestamp,
                &b.metadata.name,
            ))
    });
}

fn node_is_out_of_service(n: &Node) -> bool {
    let ready = n
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|c| {
            c.iter()
                .any(|c| &*c.type_ == "Ready" && &*c.status == "True")
        });
    let tainted = n
        .spec
        .as_ref()
        .and_then(|s| s.taints.as_ref())
        .is_some_and(|t| t.iter().any(|t| t.key == OUT_OF_SERVICE_TAINT));
    !ready && tainted
}

/// `cond` is (reason, message) of a DisruptionTarget condition to record.
fn status_patch(p: &Pod, cond: Option<(&str, &str)>, now: &str) -> Option<Value> {
    if matches!(phase(p), "Succeeded" | "Failed") {
        return None;
    }
    let generation = p.metadata.generation.filter(|g| *g > 0);
    let mut status = json!({"phase": "Failed"});
    if let Some(g) = generation {
        status["observedGeneration"] = json!(g);
    }
    if let Some((reason, message)) = cond {
        let mut c = json!({
            "type": "DisruptionTarget", "status": "True", "reason": reason, "message": message,
        });
        if let Some(g) = generation {
            c["observedGeneration"] = json!(g);
        }
        let already_true = p
            .status
            .as_ref()
            .is_some_and(|s| s.conditions.is_true("DisruptionTarget"));
        if !already_true {
            c["lastTransitionTime"] = json!(now);
        }
        status["conditions"] = json!([c]);
    }
    Some(json!({"metadata": {"uid": p.metadata.uid}, "status": status}))
}

/// Node names that pods are bound to but the node cache does not hold.
pub fn missing_nodes(pods: &Store<Pod>, nodes: &Store<Node>) -> HashSet<String> {
    pods.iter()
        .map(node_name)
        .filter(|n| !n.is_empty() && !nodes.contains("", n))
        .map(str::to_owned)
        .collect()
}

/// Everything one pass deletes. `deleted_nodes` are nodes confirmed gone by GET.
pub fn plan(
    pods: &Store<Pod>,
    nodes: &Store<Node>,
    threshold: i32,
    deleted_nodes: &HashSet<String>,
    now: &str,
) -> Vec<Delete> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: &Pod, cond: Option<(&str, &str)>| {
        let Some(uid) = p.metadata.uid.as_deref() else {
            return;
        };
        let namespace = p.metadata.namespace.as_deref().unwrap_or("").to_owned();
        if seen.insert((namespace.clone(), p.metadata.name.to_string())) {
            out.push(Delete {
                namespace,
                name: p.metadata.name.to_string(),
                uid: uid.to_owned(),
                status_patch: status_patch(p, cond, now),
            });
        }
    };

    if threshold > 0 {
        let mut terminated: Vec<&Pod> = pods.iter().filter(|p| is_terminated(p)).collect();
        let excess = terminated.len().saturating_sub(threshold as usize);
        if excess > 0 {
            oldest_first(&mut terminated);
            for p in &terminated[..excess] {
                push(p, None);
            }
        }
    }

    let mut stranded: Vec<&Pod> = pods
        .iter()
        .filter(|p| is_terminating(p))
        .filter(|p| {
            nodes
                .get("", node_name(p))
                .is_some_and(node_is_out_of_service)
        })
        .collect();
    oldest_first(&mut stranded);
    for p in stranded {
        push(p, None);
    }

    for p in pods.iter() {
        if deleted_nodes.contains(node_name(p)) {
            push(p, Some(("DeletionByPodGC", "PodGC: node no longer exists")));
        }
    }

    for p in pods.iter() {
        if is_terminating(p) && node_name(p).is_empty() {
            push(p, None);
        }
    }
    out
}

/// Tracks how long each node has been missing, so a node briefly absent from the cache
/// is not mistaken for a deleted one.
#[derive(Default)]
pub struct Quarantine(HashMap<String, Instant>);

impl Quarantine {
    /// Nodes missing for at least `QUARANTINE`; they leave quarantine and must be
    /// re-observed to be reported again.
    pub fn due(&mut self, now: Instant, missing: &HashSet<String>) -> Vec<String> {
        self.0.retain(|n, _| missing.contains(n));
        for n in missing {
            self.0.entry(n.clone()).or_insert(now);
        }
        let due: Vec<String> = self
            .0
            .iter()
            .filter(|(_, since)| now.duration_since(**since) >= QUARANTINE)
            .map(|(n, _)| n.clone())
            .collect();
        for n in &due {
            self.0.remove(n);
        }
        due
    }
}

pub(crate) fn rfc3339_now() -> String {
    rfc3339(crate::time::now_secs())
}

pub(crate) fn rfc3339(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let nodes = ctx.informers.informer::<Node>(Config::new("/api/v1/nodes"));
    pods.wait_synced().await?;
    nodes.wait_synced().await?;
    tracing::info!("{NAME} started");

    let mut quarantine = Quarantine::default();
    let mut tick = tokio::time::interval(CHECK_PERIOD);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let missing = pods.with(|p| nodes.with(|n| missing_nodes(p, n)));
        let mut deleted_nodes = HashSet::new();
        for name in quarantine.due(Instant::now(), &missing) {
            match ctx
                .client
                .request(Method::GET, &format!("/api/v1/nodes/{name}"), None)
                .await
            {
                Ok((StatusCode::NOT_FOUND, _)) => {
                    deleted_nodes.insert(name);
                }
                Ok((st, _)) if st.is_success() => {}
                Ok((st, body)) => tracing::warn!("get node {name}: HTTP {st}: {body}"),
                Err(e) => tracing::warn!("get node {name}: {e:#}"),
            }
        }
        let now = rfc3339_now();
        let deletes = pods.with(|p| {
            nodes.with(|n| plan(p, n, ctx.terminated_pod_gc_threshold, &deleted_nodes, &now))
        });
        for d in &deletes {
            if let Err(e) = force_delete(&ctx.client, d).await {
                tracing::warn!("force delete {}/{}: {e}", d.namespace, d.name);
            }
        }
    }
}

/// The UID precondition keeps a stale cache entry from force-deleting a same-named pod recreated since.
fn delete_options(uid: &str) -> Value {
    json!({
        "apiVersion": "v1", "kind": "DeleteOptions", "gracePeriodSeconds": 0,
        "preconditions": {"uid": uid},
    })
}

async fn force_delete(client: &HyperApiClient, d: &Delete) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{}/pods/{}", d.namespace, d.name);
    tracing::info!("force deleting pod {}/{}", d.namespace, d.name);
    if let Some(patch) = &d.status_patch {
        let (st, body) = client
            .request_with_content_type(
                Method::PATCH,
                &format!("{path}/status"),
                Some(patch.to_string()),
                crate::api::STRATEGIC_PATCH,
            )
            .await
            .map_err(|e| format!("patch status: {e:#}"))?;
        if st == StatusCode::NOT_FOUND {
            return Ok(());
        }
        if !st.is_success() {
            return Err(format!("patch status: HTTP {st}: {body}"));
        }
    }
    let opts = delete_options(&d.uid);
    let (st, body) = client
        .request(Method::DELETE, &path, Some(opts.to_string()))
        .await
        .map_err(|e| format!("delete: {e:#}"))?;
    delete_outcome(st, &body)
}

/// 404: already gone. 409: the only precondition sent is the UID, so the name now belongs to a
/// different pod that the next sync judges on its own.
fn delete_outcome(st: StatusCode, body: &str) -> Result<(), String> {
    if st.is_success() || st == StatusCode::NOT_FOUND || st == StatusCode::CONFLICT {
        Ok(())
    } else {
        Err(format!("delete: HTTP {st}: {body}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(name: &str, phase: &str, node: &str, created: &str, terminating: bool) -> Pod {
        serde_json::from_value(json!({
            "metadata": {
                "name": name, "namespace": "d", "uid": format!("uid-{name}"), "generation": 2,
                "creationTimestamp": created,
                "deletionTimestamp": terminating.then_some("2026-01-01T00:00:00Z"),
            },
            "spec": {"nodeName": node},
            "status": {"phase": phase},
        }))
        .unwrap()
    }

    fn node(name: &str, ready: bool, tainted: bool) -> Node {
        let taints = if tainted {
            json!([{"key": OUT_OF_SERVICE_TAINT, "effect": "NoExecute"}])
        } else {
            json!([])
        };
        serde_json::from_value(json!({
            "metadata": {"name": name},
            "spec": {"taints": taints},
            "status": {"conditions": [{"type": "Ready", "status": if ready {"True"} else {"False"}}]},
        }))
        .unwrap()
    }

    #[test]
    fn force_delete_is_pinned_to_the_uid_the_plan_saw() {
        let pods: Store<Pod> = [pod("stuck", "Pending", "", "2026-01-01T00:00:00Z", true)]
            .into_iter()
            .collect();
        let d = plan(&pods, &Store::new(), 100, &HashSet::new(), "t");
        assert_eq!(d[0].uid, "uid-stuck", "the delete must carry the cached pod's UID");
        assert_eq!(
            delete_options("uid-a")["preconditions"],
            json!({"uid": "uid-a"}),
            "without it a pod recreated under the same name is force-deleted with grace 0"
        );
        assert_eq!(delete_options("uid-a")["gracePeriodSeconds"], 0);
    }

    #[test]
    fn a_uid_precondition_conflict_counts_as_done_but_real_failures_do_not() {
        assert!(
            delete_outcome(StatusCode::CONFLICT, "").is_ok(),
            "the pod was recreated under the same name; failing here would retry-loop on a pod that is not ours"
        );
        assert!(delete_outcome(StatusCode::NOT_FOUND, "").is_ok());
        assert!(delete_outcome(StatusCode::OK, "").is_ok());
        assert!(
            delete_outcome(StatusCode::INTERNAL_SERVER_ERROR, "boom").is_err(),
            "a server error must surface so the pod is retried"
        );
    }

    #[test]
    fn a_cached_pod_without_a_uid_is_not_planned_for_deletion() {
        let mut p = pod("stuck", "Pending", "", "2026-01-01T00:00:00Z", true);
        p.metadata.uid = None;
        let pods: Store<Pod> = [p].into_iter().collect();
        assert!(
            plan(&pods, &Store::new(), 100, &HashSet::new(), "t").is_empty(),
            "an empty-UID precondition matches no pod, so the delete would be meaningless"
        );
    }

    fn names(d: &[Delete]) -> Vec<&str> {
        d.iter().map(|d| d.name.as_str()).collect()
    }

    #[test]
    fn terminated_pods_over_threshold_are_deleted_oldest_first() {
        let pods: Store<Pod> = [
            pod("new", "Succeeded", "n1", "2026-01-03T00:00:00Z", false),
            pod("old", "Failed", "n1", "2026-01-01T00:00:00Z", false),
            pod("mid", "Succeeded", "n1", "2026-01-02T00:00:00Z", false),
            pod("run", "Running", "n1", "2025-01-01T00:00:00Z", false),
        ]
        .into_iter()
        .collect();
        let nodes: Store<Node> = [node("n1", true, false)].into_iter().collect();
        let d = plan(&pods, &nodes, 1, &HashSet::new(), "t");
        assert_eq!(
            names(&d),
            ["old", "mid"],
            "terminated pods accumulate in the store without bound unless the oldest are culled; running pods never count"
        );
        assert!(plan(&pods, &nodes, 3, &HashSet::new(), "t").is_empty());
        assert!(
            plan(&pods, &nodes, 0, &HashSet::new(), "t").is_empty(),
            "threshold 0 disables terminated-pod collection"
        );
    }

    #[test]
    fn evicted_pods_go_before_older_terminated_pods() {
        let mut evicted = pod("evicted", "Failed", "n1", "2026-01-09T00:00:00Z", false);
        evicted.status.as_mut().unwrap().reason = Some("Evicted".into());
        let pods: Store<Pod> = [
            pod("older", "Succeeded", "n1", "2026-01-01T00:00:00Z", false),
            evicted,
        ]
        .into_iter()
        .collect();
        let nodes: Store<Node> = [node("n1", true, false)].into_iter().collect();
        let d = plan(&pods, &nodes, 1, &HashSet::new(), "t");
        assert_eq!(
            names(&d),
            ["evicted"],
            "evicted pods are noise; completed Job pods users may still want to read logs from stay"
        );
    }

    #[test]
    fn pod_on_deleted_node_is_failed_then_deleted_but_live_node_pod_is_kept() {
        let pods: Store<Pod> = [
            pod("orphan", "Running", "gone", "2026-01-01T00:00:00Z", false),
            pod("live", "Running", "n1", "2026-01-01T00:00:00Z", false),
        ]
        .into_iter()
        .collect();
        let nodes: Store<Node> = [node("n1", true, false)].into_iter().collect();
        let gone = HashSet::from(["gone".to_owned()]);
        let d = plan(&pods, &nodes, 100, &gone, "2026-02-02T00:00:00Z");
        assert_eq!(
            names(&d),
            ["orphan"],
            "no kubelet will ever finish an orphan"
        );
        let patch = d[0].status_patch.as_ref().unwrap();
        assert_eq!(patch["metadata"]["uid"], "uid-orphan");
        assert_eq!(patch["status"]["phase"], "Failed");
        assert_eq!(patch["status"]["observedGeneration"], 2);
        let c = &patch["status"]["conditions"][0];
        assert_eq!(c["type"], "DisruptionTarget");
        assert_eq!(c["reason"], "DeletionByPodGC");
        assert_eq!(c["lastTransitionTime"], "2026-02-02T00:00:00Z");
    }

    #[test]
    fn terminal_orphan_is_deleted_without_a_status_patch() {
        let pods: Store<Pod> = [pod(
            "done",
            "Succeeded",
            "gone",
            "2026-01-01T00:00:00Z",
            false,
        )]
        .into_iter()
        .collect();
        let gone = HashSet::from(["gone".to_owned()]);
        let d = plan(&pods, &Store::new(), 100, &gone, "t");
        assert_eq!(
            d[0].status_patch, None,
            "a Succeeded pod must not be rewritten to Failed"
        );
    }

    #[test]
    fn unscheduled_terminating_pod_is_deleted_but_unscheduled_live_pod_is_kept() {
        let pods: Store<Pod> = [
            pod("stuck", "Pending", "", "2026-01-01T00:00:00Z", true),
            pod("waiting", "Pending", "", "2026-01-01T00:00:00Z", false),
        ]
        .into_iter()
        .collect();
        let d = plan(&pods, &Store::new(), 100, &HashSet::new(), "t");
        assert_eq!(
            names(&d),
            ["stuck"],
            "no kubelet exists to ever finish terminating an unscheduled pod"
        );
    }

    #[test]
    fn terminating_pod_on_not_ready_out_of_service_node_is_deleted_only_with_both() {
        let pods: Store<Pod> = [
            pod("a", "Running", "oos", "2026-01-01T00:00:00Z", true),
            pod(
                "b",
                "Running",
                "ready-tainted",
                "2026-01-01T00:00:00Z",
                true,
            ),
            pod(
                "c",
                "Running",
                "down-untainted",
                "2026-01-01T00:00:00Z",
                true,
            ),
            pod("d", "Running", "oos", "2026-01-01T00:00:00Z", false),
        ]
        .into_iter()
        .collect();
        let nodes: Store<Node> = [
            node("oos", false, true),
            node("ready-tainted", true, true),
            node("down-untainted", false, false),
        ]
        .into_iter()
        .collect();
        let d = plan(&pods, &nodes, 100, &HashSet::new(), "t");
        assert_eq!(
            names(&d),
            ["a"],
            "force-deleting on a merely unready node would double-run stateful pods"
        );
    }

    #[test]
    fn pod_matched_by_two_rules_is_deleted_once() {
        let pods: Store<Pod> = [pod("both", "Failed", "gone", "2026-01-01T00:00:00Z", false)]
            .into_iter()
            .collect();
        let gone = HashSet::from(["gone".to_owned()]);
        assert_eq!(plan(&pods, &Store::new(), 0, &gone, "t").len(), 1);
        assert_eq!(plan(&pods, &Store::new(), 1, &gone, "t").len(), 1);
    }

    #[test]
    fn node_must_stay_missing_for_the_quarantine_before_it_counts_as_deleted() {
        let mut q = Quarantine::default();
        let t0 = Instant::now();
        let missing = HashSet::from(["n".to_owned()]);
        assert!(q.due(t0, &missing).is_empty());
        assert!(
            q.due(t0 + QUARANTINE - Duration::from_secs(1), &missing)
                .is_empty(),
            "a node that merely lags the cache must not have its pods killed"
        );
        assert_eq!(q.due(t0 + QUARANTINE, &missing), ["n"]);
        assert!(
            q.due(t0 + QUARANTINE, &missing).is_empty(),
            "a node leaves quarantine once reported"
        );
    }

    #[test]
    fn node_that_reappears_restarts_its_quarantine() {
        let mut q = Quarantine::default();
        let t0 = Instant::now();
        let missing = HashSet::from(["n".to_owned()]);
        q.due(t0, &missing);
        q.due(t0 + Duration::from_secs(30), &HashSet::new());
        assert!(q.due(t0 + QUARANTINE, &missing).is_empty());
    }

    #[test]
    fn rfc3339_now_has_the_apiserver_wire_shape() {
        let s = rfc3339_now();
        assert_eq!(s.len(), 20);
        assert!(
            s.starts_with("20") && s.ends_with('Z') && &s[10..11] == "T",
            "{s}"
        );
    }
}
