/// The scheduler's watch/schedule loop, callable both from `u7s-scheduler`'s own thin
/// `main.rs` binary shell and — embedded — from `u7s-apiserver`'s `run()` (see
/// `crates/apiserver/src/lib.rs`, `--embedded-scheduler`). Extracted out of
/// `main.rs` into the lib target for exactly that reason: a binary's `main()` cannot be
/// called as a library function, but `run_scheduler` here can be `tokio::spawn`ed inside
/// another process's own runtime.
///
/// Watches ALL pods cluster-wide via a long-poll watch on the API server: an
/// unscheduled pod (spec.nodeName absent) enters the scheduling cycle below;
/// every other ADDED/MODIFIED/DELETED event instead feeds `NodeTally`, an
/// in-memory running tally of each node's committed resource usage that
/// `pick_node`/`find_preemption_plan` read instead of issuing a live GET per
/// candidate node. The scheduler picks the first available node and binds
/// via POST /api/v1/namespaces/:ns/pods/:name/binding.
///
/// When no node has free capacity, falls back to preemption: evicts
/// lower-priority pods to make room rather than leaving a higher-priority pod
/// Pending forever (see `find_preemption_plan`/`select_preemption_victims` in
/// lib.rs — pod-count, cpu/memory/ephemeral-storage, and extended resources
/// are all accounted for).
///
/// No leader election logic is implemented; `u7s-scheduler`'s `--leader-elect` flag is
/// accepted and silently ignored, and there is no embedded equivalent.
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use politeia::{kubeconfig_client_with_reload, DEFAULT_RELOAD_INTERVAL};
use tracing::{error, info};

use crate::{
    bind_pod, delete_pod, disruption_target_patch, emit_scheduling_event,
    failed_scheduling_status_patch, fetch_bound_pv_node_affinities, fetch_csi_volume_counts,
    fetch_node, fetch_pv_info_batch, fetch_pvc_binding_info_batch,
    fetch_read_write_once_pod_pvc_names, fetch_unbound_csi_pvc_drivers, find_preemption_plan,
    http_get, is_bind_noop, needs_scheduling, nominated_node_name_patch, patch_pod_status,
    pick_node, pods_needing_resync, preemption_reservation_still_fits,
    scheduling_gate_status_patch, scheduling_gate_status_reset,
    should_retry_after_preemption_plan_error, should_retry_without_preempting, should_schedule,
    stamp_selected_node_for_pvcs, stream_watch_events, unscheduled_pod_uids, ApiClient, BindError,
    NodeTally, PendingPod, PodList, PodRecreated,
};

/// Bind `pending` to `node`, which `pick_node` has already reserved in
/// `tally` atomically with its fit check (see `pick_node`'s doc comment for
/// why the reservation must not happen in a second, later lock acquisition
/// here instead). Rolls the reservation back if the bind itself fails, so a
/// failed bind never permanently overcounts `node`'s tallied usage — UNLESS
/// the bind was rejected as `BindError::AlreadyAssigned`: that means an
/// EARLIER, successful bind of this exact pod already claimed this
/// reservation, so it is already correct and must be left alone (removing it
/// here would under-count `node`'s real usage for a pod that is actually
/// running fine).
async fn bind_reserved_node(
    client: &ApiClient,
    tally: &Mutex<NodeTally>,
    pending: &PendingPod,
    node: &str,
) -> Result<(), BindError> {
    // Stamp selected-node on any of `pending`'s unbound WaitForFirstConsumer
    // PVCs BEFORE the bind POST below, so external-provisioner sees the node
    // choice the instant the pod is bound rather than after (see
    // `stamp_selected_node_for_pvcs`'s doc comment).
    stamp_selected_node_for_pvcs(client, &pending.namespace, &pending.pvc_names, node).await;
    if let Err(e) = bind_pod(
        client,
        &pending.namespace,
        &pending.pod_name,
        &pending.uid,
        node,
    )
    .await
    {
        if !is_bind_noop(&e) {
            tally.lock().expect("tally lock poisoned").remove_if_uid(
                &pending.namespace,
                &pending.pod_name,
                &pending.uid,
            );
        }
        return Err(e);
    }
    Ok(())
}

/// Maximum number of times `preempt_and_pick_node` re-plans preemption for
/// the same pending pod before giving up — bounds the retry below so a
/// pathological cluster that keeps recreating evicted pods can't stall this
/// pod's scheduling task forever.
const MAX_PREEMPTION_ATTEMPTS: u32 = 5;

/// Distinguishes, once `preempt_and_pick_node` gives up, a genuine
/// scheduling failure (`Fail` — no viable plan, or eviction itself failed;
/// worth a `FailedScheduling` event) from a run whose every attempt's
/// failure was `find_preemption_plan`'s own GET-nodes error (`Skip` — no
/// node was ever actually checked, so the pod should stay Pending for the
/// watch to retry instead of being marked unschedulable off a transient
/// infra hiccup). Mirrors `PickNodeError`'s `NoCapacity`/`ApiError` split,
/// but as its own type since the caller (`handle_pod_event`'s `outcome`
/// block) needs to fold this in alongside a plain bind failure, one level
/// deeper than where `PickNodeError` is consumed.
enum PreemptionFailure {
    Skip(anyhow::Error),
    Fail(anyhow::Error),
}

/// The outcome of one scheduling attempt's core decision in
/// `handle_pod_event`, controlling exactly when `key` may be released from
/// `in_flight`.
///
/// `Deferred` is the one variant that must NOT release it immediately:
/// `preempt_and_pick_node` returning `Ok(())` means victims have already been
/// evicted but the bind itself is deferred until `attempt_deferred_bind`
/// resolves it (see that function's doc comment) — releasing `in_flight`
/// here, before that resolution, is exactly the race that let a second,
/// independent scheduling attempt for the same still-Pending pod start,
/// preempt an unrelated bystander pod on a different node, and double-bind
/// the pod. `Skipped` and `Done` both represent an attempt that made no
/// lasting commitment beyond this point (a transient retry, or an outcome
/// worth reporting), so `key` is safe to release right away for either.
/// `Skipped` also covers a bind rejected as `BindError::AlreadyAssigned`
/// (see `bind_reserved_node`): the pod was already correctly bound by an
/// earlier attempt, so there is nothing left to report — no
/// Scheduled/FailedScheduling event, no PodScheduled patch — and the pod's
/// own `spec.nodeName` (already set from that earlier bind) keeps it out of
/// `needs_scheduling` on every future tick anyway.
enum SchedulingOutcome {
    Deferred,
    Skipped,
    Done(anyhow::Result<String>),
}

/// Plan preemption for `pending` and evict its victims, retrying up to
/// `MAX_PREEMPTION_ATTEMPTS` times if `find_preemption_plan`'s atomic
/// reservation loses to a fresher read.
///
/// Does NOT bind `pending` on success — only registers it as waiting for its
/// victims' real removal (see `NodeTally::register_preemption_waiter`). A
/// victim's graceful DELETE (see `delete_pod`'s doc comment) only stamps
/// `deletionTimestamp`; the real, out-of-process kubelet running it keeps the
/// container up, and the node's actual capacity occupied, until it finishes
/// tearing it down — live-reproduced at ~1.2s after the DELETE call returns.
/// Binding here, synchronously, is exactly what a live kubelet's own
/// admission check then rejects with `OutOfResource`, which sets a bare
/// Pod's `phase` to the terminal `Failed` — unrecoverable, since nothing
/// retries a pod once it leaves a non-terminal phase. `handle_pod_event`
/// instead attempts the deferred bind once `NodeTally::apply_event`'s
/// DELETED-branch hook confirms every victim is actually gone (see
/// `attempt_deferred_bind`).
///
/// `find_preemption_plan` reserves `pending` on the chosen node before this
/// function evicts anyone (see its doc comment for why: reserving only
/// AFTER eviction leaves a window where a third, concurrently-scheduled pod —
/// e.g. a controller's replacement for a pod just evicted — can repeatedly
/// claim each freed slot first; reproduced live against the
/// PreemptionExecutionPath conformance scenario, fast enough that even a
/// several-attempt "evict, then re-check" retry never won). So once a plan
/// comes back here, `pending`'s slot is already safely held — eviction
/// failing partway through is the only way this loop needs to retry, and if
/// it does, the reservation is rolled back first so the failed attempt does
/// not permanently strand that capacity.
async fn preempt_and_pick_node(
    client: &ApiClient,
    pending: &PendingPod,
    tally: &Mutex<NodeTally>,
    namespace: &str,
    pod_name: &str,
) -> Result<(), PreemptionFailure> {
    let mut last_err: Option<PreemptionFailure> = None;
    for _ in 0..MAX_PREEMPTION_ATTEMPTS {
        let plan = match find_preemption_plan(pending, tally) {
            Ok(plan) => plan,
            Err(e) => {
                last_err = Some(if should_retry_after_preemption_plan_error(&e) {
                    PreemptionFailure::Skip(e.into())
                } else {
                    PreemptionFailure::Fail(e.into())
                });
                continue;
            }
        };
        info!(
            "preempting {} pod(s) on {} to schedule higher-priority pod {namespace}/{pod_name}",
            plan.victims.len(),
            plan.node_name
        );
        // Nominate BEFORE evicting anyone, matching upstream kube-scheduler's
        // nominate-then-evict-async ordering: a client polling this pod's
        // status.nominatedNodeName (e.g. SchedulerAsyncPreemption's e2e test)
        // must see it non-empty while eviction is still in flight, not only
        // once binding finally completes. Best-effort: a failed PATCH here
        // must not block the eviction itself, since freeing the slot for the
        // higher-priority pod matters more than the nomination annotation.
        if let Err(e) = patch_pod_status(
            client,
            namespace,
            pod_name,
            &nominated_node_name_patch(&plan.node_name),
        )
        .await
        {
            error!(
                "failed to set nominatedNodeName={} on preempting pod {namespace}/{pod_name}: {e}",
                plan.node_name
            );
        }
        match evict_victims(client, &plan.victim_uids, tally, pod_name).await {
            Ok(evicted) => {
                // Every victim in `plan.victims` has had its graceful DELETE
                // acknowledged — NOT confirmed physically gone (see this
                // function's doc comment). Release the claim bookkeeping
                // `verify_and_reserve_preemption` set up (`pods_on` already
                // hides them via `tally.remove`, done inside `evict_victims`)
                // and defer the actual bind until `apply_event` observes each
                // victim's real removal.
                let mut guard = tally.lock().expect("tally lock poisoned");
                guard.release_victims(&plan.victims);
                guard.register_preemption_waiter(pending.clone(), plan.node_name.clone(), &evicted);
                return Ok(());
            }
            Err(e) => {
                // Unlike the success path, some of `plan.victims` may still
                // be real, un-evicted pods here — releasing their claim is
                // what matters: without it, they would stay excluded from
                // every future preemption plan's candidate pool forever,
                // even though nothing is actually still trying to evict them.
                let mut guard = tally.lock().expect("tally lock poisoned");
                guard.remove_if_uid(&pending.namespace, &pending.pod_name, &pending.uid);
                guard.release_victims(&plan.victims);
                last_err = Some(PreemptionFailure::Fail(e));
            }
        }
    }
    match last_err.expect("loop runs at least once, so this is always Some") {
        PreemptionFailure::Skip(e) => Err(PreemptionFailure::Skip(e)),
        PreemptionFailure::Fail(e) => Err(PreemptionFailure::Fail(e.context(
            "no node still fits after preemption, even after retrying \
             (capacity kept being claimed concurrently)",
        ))),
    }
}

/// Evict every `(key, uid)` in `victims` ("namespace/name" keys, UIDs captured when the plan
/// was committed), stamping the DisruptionTarget condition on each first (best-effort, mirrors
/// upstream kube-scheduler). Split out of `preempt_and_pick_node` so a mid-loop eviction
/// failure is a single `?` there, making the reservation-rollback path easy to see. A victim
/// recreated since the plan is never deleted: its DELETE is refused by UID precondition and the
/// loop stops with an error, evicting nothing further. Returns each evicted victim as `(key,
/// uid)`, so the deferred bind waits for that incarnation's removal.
async fn evict_victims(
    client: &ApiClient,
    victims: &[(String, String)],
    tally: &Mutex<NodeTally>,
    pod_name: &str,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut evicted = Vec::with_capacity(victims.len());
    for (victim, victim_uid) in victims {
        let Some((v_ns, v_name)) = victim.split_once('/') else {
            continue;
        };
        // Best-effort: mirrors upstream kube-scheduler, which stamps
        // DisruptionTarget on the victim before deleting it. A patch
        // failure must not block the eviction itself — freeing the slot
        // for the higher-priority pod matters more than the condition.
        if let Err(e) = patch_pod_status(
            client,
            v_ns,
            v_name,
            &disruption_target_patch(pod_name, victim_uid),
        )
        .await
        {
            if e.downcast_ref::<PodRecreated>().is_some() {
                anyhow::bail!(
                    "victim {v_ns}/{v_name} was recreated since the plan (uid {victim_uid} is \
                     gone): {e}"
                );
            }
            error!(
                "failed to set DisruptionTarget condition on preemption victim {v_ns}/{v_name}: {e}"
            );
        }
        let deleted_uid = delete_pod(client, v_ns, v_name, victim_uid).await?;
        // By UID: a same-name pod recreated while the DELETE was in flight must keep its
        // reservation.
        tally
            .lock()
            .expect("tally lock poisoned")
            .remove_if_uid(v_ns, v_name, &deleted_uid);
        evicted.push((victim.clone(), deleted_uid));
    }
    Ok(evicted)
}

/// Attempt the bind `preempt_and_pick_node` deferred, once
/// `NodeTally::apply_event`'s DELETED-branch hook confirms every victim in
/// `pending`'s plan is actually gone (see `handle_pod_event`'s
/// `ready_deferred_binds` loop, the only caller).
///
/// Re-verifies `pending`'s reservation on `node_name` against the CURRENT
/// tally first (`preemption_reservation_still_fits`) — the plan may have
/// committed seconds ago, and a watch reconnect (`NodeTally::clear`) can
/// erase that reservation in the meantime, so this must never bind purely
/// because `PreemptionWaiters` says the plan's victims are gone (see that
/// function's doc comment for the concrete drift scenario this guards
/// against).
///
/// On a fit-check or bind failure, does NOT mark `pending` FailedScheduling
/// or emit any event — unlike a direct scheduling failure, this is not
/// `pending`'s last chance: it stays Pending, still `spec.nodeName`-empty, so
/// `pods_needing_resync` (see its doc comment) re-plans it from scratch
/// within `RESYNC_INTERVAL`, exactly as it would for any other stranded pod.
///
/// Releases `pending`'s key from `in_flight` once this resolves, whichever
/// way — this is the OTHER place (besides `handle_pod_event`'s own immediate
/// bind path) allowed to do so: `preempt_and_pick_node`'s `Ok(())` deliberately
/// leaves the key reserved so a second, independent scheduling attempt for
/// this same still-Pending pod can never start while this deferred bind is
/// outstanding — releasing it any earlier reproduces the exact race where
/// such a second attempt preempts a DIFFERENT node's innocent bystander pod
/// and the pod ends up bound twice.
async fn attempt_deferred_bind(
    client: &ApiClient,
    tally: &Mutex<NodeTally>,
    in_flight: &Arc<Mutex<HashSet<String>>>,
    pending: PendingPod,
    node_name: String,
) {
    let key = pending.in_flight_key();
    async {
        let node = match fetch_node(tally, &node_name) {
            Some(node) => node,
            None => {
                info!(
                    "deferred bind for {key}: node {node_name} no longer exists — \
                     leaving pod Pending for the periodic resync to re-plan"
                );
                tally.lock().expect("tally lock poisoned").remove_if_uid(
                    &pending.namespace,
                    &pending.pod_name,
                    &pending.uid,
                );
                return;
            }
        };
        if !preemption_reservation_still_fits(&pending, &node, tally) {
            info!(
                "deferred bind for {key}: reservation on {node_name} no longer fits \
                 (capacity drifted while waiting for the victim's real removal) — \
                 leaving pod Pending for the periodic resync to re-plan"
            );
            tally.lock().expect("tally lock poisoned").remove_if_uid(
                &pending.namespace,
                &pending.pod_name,
                &pending.uid,
            );
            return;
        }
        info!(
            "deferred bind for {key}: every victim confirmed gone and fit re-verified — \
             attempting bind to {node_name}"
        );
        match bind_reserved_node(client, tally, &pending, &node_name).await {
            Ok(()) => {
                let message = format!(
                    "Successfully assigned {}/{} to {node_name}",
                    pending.namespace, pending.pod_name
                );
                if let Err(e) = emit_scheduling_event(
                    client,
                    &pending.namespace,
                    &pending.pod_name,
                    "Scheduled",
                    &message,
                    "Normal",
                )
                .await
                {
                    error!("failed to emit Scheduled event for {key}: {e}");
                }
            }
            Err(e) => {
                error!(
                    "deferred bind failed for {key}: {e} — leaving pod Pending for \
                     the periodic resync to re-plan"
                );
            }
        }
    }
    .await;
    in_flight
        .lock()
        .expect("in_flight lock poisoned")
        .remove(&key);
}

/// How often the periodic resync (spawned in `run_scheduler`) re-lists `/api/v1/pods`
/// and re-attempts scheduling for anything still unscheduled, independent of
/// whatever the watch stream has delivered. Matches upstream kube-scheduler's
/// `flushUnschedulablePodsLeftover`, which runs on this same 30s cadence: a
/// pod that fails a scheduling attempt (e.g. exhausts preemption retries)
/// now gets its own `PodScheduled=False` status PATCH, which echoes back
/// through the watch and retries it almost immediately, but that PATCH is
/// itself best-effort and can be dropped by a transient failure — this
/// timer is the independent backstop that still catches such a pod even if
/// its own retry-triggering event never arrives.
const RESYNC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Path the periodic resync GETs on every `RESYNC_INTERVAL` tick.
///
/// `fieldSelector=spec.nodeName=` pre-filters server-side to unscheduled
/// pods: the store's `spec.nodeName` fast-path matches an empty selector
/// value against both SQL-equal-to-`''` AND SQL-NULL, so it correctly
/// selects a pod whose `nodeName` key is entirely absent — the actual
/// on-the-wire shape of every real unscheduled pod (`Option<String>` with
/// `skip_serializing_if`). This cuts the resync's wire transfer to just the
/// pods it can possibly act on, instead of every pod in the cluster
/// (most of which are already scheduled) on every 30s tick.
///
/// This is a wire-transfer optimization, not a replacement for
/// `pods_needing_resync`'s in-process filter: the server-side selector only
/// narrows by `spec.nodeName`, while `pods_needing_resync` additionally
/// excludes scheduling-gated pods and pods already `in_flight`, so it still
/// runs on the (now smaller) result set below.
const RESYNC_PODS_PATH: &str = "/api/v1/pods?fieldSelector=spec.nodeName%3D";

/// Path for the scheduler's cluster-wide pod watch. `allowWatchBookmarks=true`
/// requests the apiserver's 60s bookmark heartbeat so `watch_stream`'s 5-min
/// per-frame idle timeout (`WATCH_IDLE_TIMEOUT` in `politeia`) never
/// trips on a healthy cluster that is simply quiet — without it, an idle
/// cluster forces a harmless but unnecessary reconnect every 5 minutes.
///
/// `sendInitialEvents=true` is kept for its explicit snapshot contract: every
/// (re)connect — including the one the apiserver forces on any open watch
/// after its ~30-minute default `stream_timeout_secs` — gets one ADDED event
/// per currently-existing pod reflecting its CURRENT `spec.nodeName`, then an
/// initial-events-end BOOKMARK. A bare `resourceVersion`-less watch now also
/// serves current state as synthetic ADDED (never the raw write history), but
/// carries no end-of-snapshot bookmark. `needs_scheduling` only looks at the
/// event's own embedded object body, so it relies on never seeing a stale,
/// long-superseded creation event for an already-bound pod.
const POD_WATCH_PATH: &str =
    "/api/v1/pods?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";

/// Cluster-wide watch paths feeding `NodeTally`'s PVC/PV/StorageClass/CSINode
/// caches (see `NodeTally::resolve_csi_driver`) — same
/// `allowWatchBookmarks=true&sendInitialEvents=true` rationale as
/// `POD_WATCH_PATH`'s doc comment.
const PVC_WATCH_PATH: &str =
    "/api/v1/persistentvolumeclaims?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";
const PV_WATCH_PATH: &str =
    "/api/v1/persistentvolumes?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";
const STORAGE_CLASS_WATCH_PATH: &str = "/apis/storage.k8s.io/v1/storageclasses?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";
const CSI_NODE_WATCH_PATH: &str =
    "/apis/storage.k8s.io/v1/csinodes?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";
const CSI_DRIVER_WATCH_PATH: &str =
    "/apis/storage.k8s.io/v1/csidrivers?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";

/// Watch path feeding `NodeTally`'s node cache (`NodeTally::apply_node_event`)
/// — the same query params as `POD_WATCH_PATH`, for the same reason: this
/// replaces the live GET /api/v1/nodes `pick_node`/`find_preemption_plan`/
/// `fetch_node` used to issue once per scheduling decision, so it needs the
/// same "current state, not raw history" (`sendInitialEvents=true`) and
/// idle-reconnect (`allowWatchBookmarks=true`) guarantees that GET's
/// replacement now depends on.
const NODE_WATCH_PATH: &str =
    "/api/v1/nodes?watch=true&allowWatchBookmarks=true&sendInitialEvents=true";

/// What `ReplayBuffer::absorb` did with an event.
enum Replay {
    /// Part of the in-progress replay; the live tally is untouched.
    Consumed,
    /// The initial-events-end bookmark: the replayed state was just swapped in.
    Synced,
    /// The replay already completed on this connection; apply to the live tally.
    Live,
}

/// Builds one watch connection's `sendInitialEvents=true` replay into a fresh
/// `NodeTally`, so the live tally keeps its previous complete state until the
/// initial-events-end bookmark swaps the finished replay in.
#[derive(Default)]
struct ReplayBuffer {
    fresh: NodeTally,
    synced: bool,
}

impl ReplayBuffer {
    fn absorb(
        &mut self,
        event: &serde_json::Value,
        live: &Mutex<NodeTally>,
        apply: impl FnOnce(&mut NodeTally, &serde_json::Value),
        replace: impl FnOnce(&mut NodeTally, &mut NodeTally),
    ) -> Replay {
        if self.synced {
            return Replay::Live;
        }
        if is_initial_events_end_bookmark(event) {
            replace(
                &mut live.lock().expect("tally lock poisoned"),
                &mut self.fresh,
            );
            self.synced = true;
            return Replay::Synced;
        }
        apply(&mut self.fresh, event);
        Replay::Consumed
    }
}

/// What `PodReplay::absorb` decided for one pod watch event.
enum PodReplayStep {
    /// Mid-replay: held back, no scheduling decision may run yet.
    Deferred,
    /// The initial-events-end bookmark: the replayed pod state is now live.
    /// `deferred` is every event held back during the replay, to be handled
    /// in order now that the pod cache is complete.
    Synced {
        abandoned_deferred_binds: Vec<String>,
        deferred: Vec<serde_json::Value>,
    },
    /// Replay already complete: handle immediately.
    Live(serde_json::Value),
}

/// The pod watch's `ReplayBuffer`, plus the events whose handling (scheduling,
/// gate-status patches) must wait until the replay has completed.
#[derive(Default)]
struct PodReplay {
    buffer: ReplayBuffer,
    deferred: Vec<serde_json::Value>,
}

impl PodReplay {
    fn absorb(&mut self, event: serde_json::Value, live: &Mutex<NodeTally>) -> PodReplayStep {
        let mut abandoned_deferred_binds = Vec::new();
        let step = self.buffer.absorb(
            &event,
            live,
            |fresh, event| {
                let _ = fresh.apply_event(event);
            },
            |live, fresh| {
                let unscheduled = unscheduled_pod_uids(self.deferred.iter().map(|e| &e["object"]));
                abandoned_deferred_binds = live.replace_pods(fresh, &unscheduled);
            },
        );
        match step {
            Replay::Consumed => {
                self.deferred.push(event);
                PodReplayStep::Deferred
            }
            Replay::Synced => PodReplayStep::Synced {
                abandoned_deferred_binds,
                deferred: std::mem::take(&mut self.deferred),
            },
            Replay::Live => PodReplayStep::Live(event),
        }
    }
}

/// Run one of the scheduler's secondary cache-maintenance watches (PVC/PV/
/// StorageClass/CSINode). Unlike the primary pod watch, these never trigger
/// scheduling directly — they only keep `NodeTally`'s CSI-driver-resolution
/// caches current, so `select_and_reserve_node` can resolve a PVC's backing
/// driver synchronously (zero I/O) at scheduling-decision time instead of a
/// live GET chain per decision (see that function's doc comment for why the
/// live-GET version raced under concurrent scheduling).
///
/// Every (re)connect replays into a fresh `NodeTally` (`ReplayBuffer`) and
/// `replace` swaps the finished cache into the live tally at the
/// initial-events-end bookmark (upstream informer `Replace`): a delete missed
/// while disconnected is dropped by the swap, and a concurrent scheduling
/// decision reads the previous complete cache, never an empty or partial
/// replay.
///
/// `ready` is set to `true` the first time this watch's initial
/// `sendInitialEvents=true` relist completes (the apiserver's
/// `k8s.io/initial-events-end` BOOKMARK — see `is_initial_events_end_bookmark`).
/// `run_scheduler` joins every cache's `ready` before serving any scheduling
/// decision. It is never reset: a later reconnect keeps serving the previous
/// complete cache until its own bookmark swaps in the new one.
///
/// `apply` returns whether the event changed something a pending pod's last
/// failure could depend on; a live change, and every cache swap, wake
/// `requeue` (see `run_requeue_loop`).
#[allow(clippy::too_many_arguments)]
async fn run_cache_watch_loop(
    client: ApiClient,
    tally: Arc<Mutex<NodeTally>>,
    path: &'static str,
    apply: fn(&mut NodeTally, &serde_json::Value) -> bool,
    replace: fn(&mut NodeTally, &mut NodeTally),
    ready: tokio::sync::watch::Sender<bool>,
    requeue: Arc<tokio::sync::Notify>,
) {
    loop {
        info!("starting cache watch on {path}");
        let tally_ref = &tally;
        let mut replay = ReplayBuffer::default();
        let result = stream_watch_events(&client, path, |event| {
            match replay.absorb(
                &event,
                tally_ref,
                |fresh, event| {
                    apply(fresh, event);
                },
                replace,
            ) {
                Replay::Consumed => {}
                Replay::Synced => {
                    let _ = ready.send(true);
                    requeue.notify_one();
                }
                Replay::Live => {
                    if apply(&mut tally_ref.lock().expect("tally lock poisoned"), &event) {
                        requeue.notify_one();
                    }
                }
            }
        })
        .await;
        if let Err(e) = result {
            error!("cache watch on {path} error: {e} — reconnecting in 5s");
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// The PVC watch: maintains `NodeTally`'s PVC cache exactly like
/// `run_cache_watch_loop` would, but ALSO re-drives every pod
/// `NodeTally::apply_pvc_event` reports as waiting on the PVC an
/// ADDED/MODIFIED event just brought into existence (see `PvcWaiters` in
/// lib.rs) — the moment `main.rs`'s missing-PVC branch deferred it on, not
/// `pods_needing_resync`'s RESYNC_INTERVAL (30s) bound. Split out of
/// `run_cache_watch_loop`'s generic `fn(&mut NodeTally, &Value)` dispatch
/// because this needs `in_flight`/`client` to act on a waiter,
/// which that shared signature has no room to carry.
async fn run_pvc_watch_loop(
    client: ApiClient,
    tally: Arc<Mutex<NodeTally>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    ready: tokio::sync::watch::Sender<bool>,
    requeue: Arc<tokio::sync::Notify>,
) {
    loop {
        info!("starting cache watch on {PVC_WATCH_PATH}");
        let mut replay = ReplayBuffer::default();
        let result = stream_watch_events(&client, PVC_WATCH_PATH, |event| {
            let mut waiting_pods = Vec::new();
            match replay.absorb(
                &event,
                &tally,
                |fresh, event| {
                    fresh.apply_pvc_event(event);
                },
                |live, fresh| waiting_pods = live.replace_pvc_cache(fresh),
            ) {
                Replay::Consumed => return,
                Replay::Synced => {
                    let _ = ready.send(true);
                    requeue.notify_one();
                }
                Replay::Live => {
                    if event["type"] != "BOOKMARK" {
                        requeue.notify_one();
                    }
                    waiting_pods = tally
                        .lock()
                        .expect("tally lock poisoned")
                        .apply_pvc_event(&event);
                }
            }
            for pod_key in waiting_pods {
                let client = client.clone();
                let in_flight = in_flight.clone();
                let tally = tally.clone();
                tokio::spawn(async move {
                    redrive_pod(&pod_key, &client, &in_flight, &tally).await;
                });
            }
        })
        .await;
        if let Err(e) = result {
            error!("cache watch on {PVC_WATCH_PATH} error: {e} — reconnecting in 5s");
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

/// Re-fetch `pod_key` ("namespace/name") live and feed the result through
/// `handle_pod_event` exactly as `run_resync_loop`'s next tick would — used
/// by `run_pvc_watch_loop` to re-drive a pod the instant the PVC it was
/// deferred on appears, instead of waiting out RESYNC_INTERVAL.
/// `handle_pod_event`'s own `in_flight` dedup is the sole authority on
/// whether this attempt actually proceeds (e.g. a concurrent resync tick
/// already claimed it) — this function does no dedup of its own, mirroring
/// `run_resync_loop`'s identical reliance on that same check.
///
/// A GET failure (the pod itself was deleted while deferred, a transient
/// disconnect, ...) is not logged as an error: `pods_needing_resync`'s own
/// retry covers it regardless, so this is just a missed opportunity to go
/// faster, never a correctness gap.
async fn redrive_pod(
    pod_key: &str,
    client: &ApiClient,
    in_flight: &Arc<Mutex<HashSet<String>>>,
    tally: &Arc<Mutex<NodeTally>>,
) {
    let Some((namespace, pod_name)) = pod_key.split_once('/') else {
        return;
    };
    let path = format!("/api/v1/namespaces/{namespace}/pods/{pod_name}");
    let Ok((status, body)) = http_get(client, &path).await else {
        return;
    };
    if !status.is_success() {
        return;
    }
    let Ok(object) = serde_json::from_str::<serde_json::Value>(&body) else {
        return;
    };
    handle_pod_event(
        serde_json::json!({"type": "MODIFIED", "object": object}),
        client,
        in_flight,
        tally,
    );
}

/// A real object event (not a bookmark heartbeat).
fn is_object_event(event: &serde_json::Value) -> bool {
    matches!(
        event["type"].as_str(),
        Some("ADDED" | "MODIFIED" | "DELETED")
    )
}

/// True for the single synthetic BOOKMARK the apiserver sends to mark the end
/// of a `sendInitialEvents=true` relist (Kubernetes 1.27+ informer protocol —
/// see `crates/apiserver/src/handlers/watch.rs`). Distinct from an ordinary
/// watch bookmark (a bare resourceVersion heartbeat, no annotation): only
/// THIS one means "you have now seen every object that existed at connect
/// time," which is the signal `run_cache_watch_loop`'s `ready` barrier needs.
fn is_initial_events_end_bookmark(event: &serde_json::Value) -> bool {
    event["type"] == "BOOKMARK"
        && event["object"]["metadata"]["annotations"]["k8s.io/initial-events-end"] == "true"
}

/// Periodic re-sync, independent of the primary pod watch: every
/// `RESYNC_INTERVAL`, re-list every still-unscheduled pod and feed it back
/// through `handle_pod_event`, exactly as a live watch event would. This is
/// what eventually retries a pod stranded by a failed scheduling attempt
/// (see `RESYNC_INTERVAL`'s doc comment for why the watch alone cannot be
/// relied on to do that).
///
/// `synced_rx` gates the very first tick on every cache's initial sync,
/// the pod cache included: a tick that fired earlier would decide against
/// partial state (no nodes, a partial pod set, or an unsynced CSIDriver cache
/// read as "no opt-in"), reproducing the primary watch's own gap via this
/// independent 30s timer instead of a fresh connect. A function of its own (not inlined in
/// `run_scheduler`) so this gating can be exercised directly in a test
/// without also standing up the primary pod watch and every secondary cache
/// watch.
///
/// `interval` is always `RESYNC_INTERVAL` in production; a parameter only so
/// a test can shrink it to a few milliseconds instead of waiting out the
/// real 30s cadence to prove the gate holds across several ticks.
async fn run_resync_loop(
    client: ApiClient,
    in_flight: Arc<Mutex<HashSet<String>>>,
    tally: Arc<Mutex<NodeTally>>,
    mut synced_rx: tokio::sync::watch::Receiver<bool>,
    interval: std::time::Duration,
) {
    let _ = synced_rx.wait_for(|synced| *synced).await;
    loop {
        tokio::time::sleep(interval).await;
        let _ = resync_once(&client, &in_flight, &tally, false).await;
    }
}

/// One resync pass: re-list every unscheduled pod and re-attempt scheduling.
/// With `respect_backoff`, pods still inside their `FailureBackoff` window
/// are skipped; the periodic resync passes `false` and re-attempts them all.
/// Returns the time until the earliest skipped backoff expires.
async fn resync_once(
    client: &ApiClient,
    in_flight: &Arc<Mutex<HashSet<String>>>,
    tally: &Arc<Mutex<NodeTally>>,
    respect_backoff: bool,
) -> Option<std::time::Duration> {
    let (status, body) = match http_get(client, RESYNC_PODS_PATH).await {
        Ok(resp) => resp,
        Err(e) => {
            error!("resync: GET {RESYNC_PODS_PATH} failed: {e}");
            return None;
        }
    };
    if !status.is_success() {
        error!("resync: GET {RESYNC_PODS_PATH} returned {status}");
        return None;
    }
    let list: PodList = match serde_json::from_str(&body) {
        Ok(list) => list,
        Err(e) => {
            error!("resync: failed to parse pod list: {e}");
            return None;
        }
    };
    tally
        .lock()
        .expect("tally lock poisoned")
        .failures
        .retain_pending(&unscheduled_pod_uids(&list.items));
    let mut in_flight_snapshot = in_flight.lock().expect("in_flight lock poisoned").clone();
    let mut earliest_expiry = None;
    if respect_backoff {
        let backed_off = tally
            .lock()
            .expect("tally lock poisoned")
            .failures
            .backed_off(std::time::Instant::now());
        earliest_expiry = backed_off.iter().map(|(_, left)| *left).min();
        in_flight_snapshot.extend(backed_off.into_iter().map(|(key, _)| key));
    }
    for event in pods_needing_resync(&list.items, &in_flight_snapshot) {
        handle_pod_event(event, client, in_flight, tally);
    }
    earliest_expiry
}

/// Debounce between a cluster event and the requeue pass it triggers, so a
/// burst (node registration, a PVC replay) costs one pass.
const REQUEUE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Upstream's `MoveAllToActiveOrBackoffQueue` on a cluster event: when a
/// node, PVC, PV, StorageClass, CSINode or CSIDriver change (or a cache
/// swap) wakes `requeue`, re-attempt every unscheduled pod now instead of at
/// the next `RESYNC_INTERVAL` tick. Re-attempting all of them rather than
/// tracking which predicate each failed on costs one indexed list of
/// unscheduled pods per debounced burst, and `handle_pod_event`'s `in_flight`
/// dedup bounds the rest. Gated on the pod cache like `run_resync_loop`.
async fn run_requeue_loop(
    client: ApiClient,
    in_flight: Arc<Mutex<HashSet<String>>>,
    tally: Arc<Mutex<NodeTally>>,
    mut synced_rx: tokio::sync::watch::Receiver<bool>,
    requeue: Arc<tokio::sync::Notify>,
) {
    let _ = synced_rx.wait_for(|synced| *synced).await;
    let mut rearm: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        requeue.notified().await;
        tokio::time::sleep(REQUEUE_DEBOUNCE).await;
        // An event that lands while a pod is backing off is swallowed above;
        // re-wake once the backoff expires so it is not left to the resync.
        let wait = resync_once(&client, &in_flight, &tally, true).await;
        if let Some(old) = rearm.take() {
            old.abort();
        }
        if let Some(wait) = wait {
            let requeue = requeue.clone();
            rearm = Some(tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                requeue.notify_one();
            }));
        }
    }
}

/// Handle one pod watch event — a real one from the live watch, or a
/// synthetic `{"type": "MODIFIED", "object": ...}` manufactured by the
/// periodic resync loop from a fresh `/api/v1/pods` list (see
/// `RESYNC_INTERVAL`). Both callers feed events through this same function
/// so a resync-triggered scheduling attempt is handled identically to a
/// watch-triggered one — in particular, the `in_flight` dedup below is
/// shared between them, so a resync tick can never spawn a second,
/// concurrent `bind_pod` for a pod the watch is already scheduling.
fn handle_pod_event(
    event: serde_json::Value,
    client: &ApiClient,
    in_flight: &Arc<Mutex<HashSet<String>>>,
    tally: &Arc<Mutex<NodeTally>>,
) {
    // Every pod in the cluster passes through here now (not just
    // unscheduled ones) so NodeTally can track already-bound pods'
    // resource usage. Must run unconditionally, before the
    // needs_scheduling early-return below, so a later event in this
    // same stream never reads a tally missing an earlier one.
    //
    // `ready_deferred_binds` are preemption plans (see
    // `preempt_and_pick_node`/`NodeTally::register_preemption_waiter`) whose
    // LAST awaited victim this exact event just confirmed physically gone —
    // attempt each one's bind now instead of waiting for the next resync.
    let ready_deferred_binds = tally
        .lock()
        .expect("tally lock poisoned")
        .apply_event(&event);
    for (pending, node_name) in ready_deferred_binds {
        let client_clone = client.clone();
        let tally_clone = tally.clone();
        let in_flight_clone = in_flight.clone();
        tokio::spawn(async move {
            attempt_deferred_bind(
                &client_clone,
                &tally_clone,
                &in_flight_clone,
                pending,
                node_name,
            )
            .await;
        });
    }

    // A gated pod never enters the scheduling cycle below (needs_scheduling
    // returns None for it) — without this, its PodScheduled condition never
    // gets touched at all, and WaitForPodsSchedulingGated (which polls for
    // {type: PodScheduled, reason: SchedulingGated}, not just "unscheduled")
    // times out even though the pod correctly stays Pending.
    if let Some(gated) = scheduling_gate_status_patch(&event) {
        let client_clone = client.clone();
        tokio::spawn(async move {
            if let Err(e) = patch_pod_status(
                &client_clone,
                &gated.namespace,
                &gated.pod_name,
                &gated.patch,
            )
            .await
            {
                error!(
                    "failed to set SchedulingGated status for {}/{}: {e}",
                    gated.namespace, gated.pod_name
                );
            }
        });
    }
    // Computed from this same event, before the pod potentially gets bound
    // below — cleared once bound (needs_scheduling's already_scheduled check
    // has no bearing here since this reads the same event, not a later one).
    let stale_gate_reset = scheduling_gate_status_reset(&event);

    let Some(pending) = needs_scheduling(&event) else {
        return;
    };

    let key = format!("{}/{}", pending.namespace, pending.pod_name);
    let flight_key = pending.in_flight_key();

    // Dedup: skip if a bind task for this pod is already in flight.
    {
        let mut guard = in_flight.lock().expect("in_flight lock poisoned");
        if !should_schedule(&guard, &flight_key) {
            info!("skipping duplicate scheduling request for {key}");
            return;
        }
        guard.insert(flight_key.clone());
    }

    info!(
        "unscheduled pod detected: {}/{}",
        pending.namespace, pending.pod_name
    );

    // Schedule asynchronously — spawn a task so we don't block the stream.
    let client_clone = client.clone();
    let in_flight_clone = in_flight.clone();
    let tally_clone = tally.clone();
    tokio::spawn(async move {
        let mut pending = pending;
        let namespace = pending.namespace.clone();
        let pod_name = pending.pod_name.clone();
        // Best-effort: clear the stale SchedulingGated reason before attempting
        // to schedule below. Not folded into `outcome` via `?` — a transient
        // failure here must not block the actual scheduling attempt that
        // follows, since getting the pod running matters more than tidying up
        // a status message.
        if let Some(reset) = stale_gate_reset {
            if let Err(e) = patch_pod_status(&client_clone, &namespace, &pod_name, &reset).await {
                error!(
                    "failed to clear stale SchedulingGated status for {namespace}/{pod_name}: {e}"
                );
            }
        }
        // Resolve every already-bound PVC's PV nodeAffinity BEFORE the first
        // pick_node attempt below, so node_qualifies_for_pod can reject a
        // node that cannot actually mount the volume — without this, an
        // Immediate-mode (the StorageClass default) PVC's topology
        // constraint is never enforced, and the kubelet blocks forever on
        // `MountVolume.NodeAffinity check failed` once the scheduler commits
        // a bad bind. A lookup failure here is treated exactly like
        // pick_node's own GET /api/v1/nodes failure below: leave the pod
        // Pending for the next watch tick rather than schedule it as if the
        // bound PV had no topology constraint at all.
        //
        // The four derivations below all need this pod's own PVCs' (and any
        // already-bound PV's) state. `pvc_info`/`pv_info` are each fetched
        // ONCE here — one GET per distinct PVC, one GET per distinct bound
        // PV — and threaded through all four in place of each independently
        // re-GETting the same PVCs/PVs.
        if !pending.pvc_names.is_empty() {
            let pvc_info = match fetch_pvc_binding_info_batch(
                &client_clone,
                &namespace,
                &pending.pvc_names,
            )
            .await
            {
                Ok(info) => info,
                Err(e) => {
                    error!(
                        "could not resolve PVC binding info while scheduling {namespace}/{pod_name}: {e} — retrying on next watch tick"
                    );
                    in_flight_clone
                        .lock()
                        .expect("in_flight lock poisoned")
                        .remove(&flight_key);
                    return;
                }
            };
            // `pending`'s own spec.volumes named every one of `pvc_names` moments
            // ago, so a name missing here is (almost always) the populator/
            // ephemeral-volume creation race — the pod's own just-created PVC
            // hasn't landed yet when this live GET runs — not a truly deleted
            // PVC. `fetch_pvc_binding_info_batch`'s 404-is-absent convention is
            // correct for a genuinely gone PVC, but treating a RACY absence the
            // same way would make every one of the four derivations below (most
            // importantly `fetch_unbound_csi_pvc_drivers`) silently see this PVC
            // as carrying no constraint at all — which is exactly how the
            // AnyVolumeDataSource populate-pod got bound onto a node lacking the
            // CSI driver its still-unbound PVC needs. Defer instead, exactly
            // like the GET-failure branch above.
            if let Some(missing) = pending
                .pvc_names
                .iter()
                .find(|name| !pvc_info.contains_key(name.as_str()))
                .cloned()
            {
                info!(
                    "PVC {namespace}/{missing} referenced by {pod_name} not found yet — deferring \
                     until it appears (re-driven immediately on its own watch event, or within \
                     RESYNC_INTERVAL at worst)"
                );
                // Upstream visibility for the case this really is a
                // permanently-missing PVC (typo'd claimName, deleted out from
                // under the pod, wrong namespace), not the populator race the
                // comment above is about: without this, such a pod sits
                // Pending forever with nothing but a log line nobody outside
                // this process ever sees. Fired on every deferral, including
                // the race case, exactly like the FailedScheduling event this
                // async block's own Err(no-node-fits) branch below already
                // emits unconditionally on every failed cycle — the race
                // case self-heals within microseconds either way (this fix's
                // whole point), so the extra Event/condition churn it costs
                // is negligible.
                let message = format!(r#"persistentvolumeclaim "{missing}" not found"#);
                if let Some(patch) = failed_scheduling_status_patch(&event, &message) {
                    if let Err(patch_err) =
                        patch_pod_status(&client_clone, &namespace, &pod_name, &patch).await
                    {
                        error!("failed to set PodScheduled=False status for {key}: {patch_err}");
                    }
                }
                if let Err(e) = emit_scheduling_event(
                    &client_clone,
                    &namespace,
                    &pod_name,
                    "FailedScheduling",
                    &message,
                    "Warning",
                )
                .await
                {
                    error!("failed to emit FailedScheduling event for {key}: {e}");
                }
                tally_clone
                    .lock()
                    .expect("tally lock poisoned")
                    .register_pvc_waiter(&namespace, &missing, key.clone(), pending.uid.clone());
                in_flight_clone
                    .lock()
                    .expect("in_flight lock poisoned")
                    .remove(&flight_key);
                return;
            }
            let bound_volume_names: Vec<String> = pvc_info
                .values()
                .map(|info| info.volume_name.clone())
                .filter(|name| !name.is_empty())
                .collect();
            let pv_info = match fetch_pv_info_batch(&client_clone, &bound_volume_names).await {
                Ok(info) => info,
                Err(e) => {
                    error!(
                            "could not resolve bound PV info while scheduling {namespace}/{pod_name}: {e} — retrying on next watch tick"
                        );
                    in_flight_clone
                        .lock()
                        .expect("in_flight lock poisoned")
                        .remove(&flight_key);
                    return;
                }
            };
            // For the VolumeBinding Filter's topology constraint: without
            // this, an Immediate-mode (the StorageClass default) PVC's
            // bound PV nodeAffinity is never enforced, and the kubelet
            // blocks forever on `MountVolume.NodeAffinity check failed`
            // once the scheduler commits a bad bind.
            pending.pv_node_affinities =
                fetch_bound_pv_node_affinities(&pvc_info, &pv_info, &pending.pvc_names);
            // Same reasoning, for the CSILimits/NodeVolumeLimits predicate:
            // without this, a pod whose PVCs already resolve to a CSI
            // driver never gets its per-driver volume count populated, so
            // `csi_volume_limits_fit` always sees an empty want-set and the
            // pod is bound even past the node's advertised attach limit.
            match fetch_csi_volume_counts(&client_clone, &pvc_info, &pv_info, &pending.pvc_names)
                .await
            {
                Ok(counts) => pending.csi_volume_counts = counts,
                Err(e) => {
                    error!(
                        "could not resolve CSI volume counts while scheduling {namespace}/{pod_name}: {e} — retrying on next watch tick"
                    );
                    in_flight_clone
                        .lock()
                        .expect("in_flight lock poisoned")
                        .remove(&flight_key);
                    return;
                }
            }
            // Same reasoning again, for the VolumeRestrictions/
            // ReadWriteOncePod predicate: without this, a pod's PVCs never
            // get checked for the ReadWriteOncePod access mode, so
            // `read_write_once_pod_conflict_free` always sees an empty
            // want-set and two pods can be bound onto the same node sharing
            // a volume Kubernetes guarantees at most one pod may use at a time.
            pending.read_write_once_pod_pvcs =
                fetch_read_write_once_pod_pvc_names(&pvc_info, &pending.pvc_names);
            // Same reasoning again, for the CSI topology Filter: without
            // this, a pod's own unbound CSI-backed PVCs never get their
            // driver resolved, so `missing_required_csi_driver` always sees an empty
            // want-set and the scheduler can bind the pod to a node the
            // driver never registered — the AnyVolumeDataSource populate-pod
            // hang this predicate exists to close (see
            // `fetch_unbound_csi_pvc_drivers`'s doc comment).
            match fetch_unbound_csi_pvc_drivers(&client_clone, &pvc_info, &pending.pvc_names).await
            {
                Ok(drivers) => pending.unbound_csi_pvc_drivers.extend(drivers),
                Err(e) => {
                    error!(
                        "could not resolve unbound CSI PVC drivers while scheduling {namespace}/{pod_name}: {e} — retrying on next watch tick"
                    );
                    in_flight_clone
                        .lock()
                        .expect("in_flight lock poisoned")
                        .remove(&flight_key);
                    return;
                }
            }
        }
        // Ok(node_name) on a successful bind, Err on any failure to schedule
        // (no node fits, even after preemption) or to bind. Distinguishing
        // the two lets us emit the matching Event below — without it,
        // `kubectl describe pod` and the SchedulerPredicates e2e suite's
        // observeEventAfterAction watch never see a Scheduled/FailedScheduling
        // event and the watch times out.
        let first_pick = pick_node(&pending, &tally_clone);
        if let Err(e) = &first_pick {
            if should_retry_without_preempting(e) {
                // A GET /api/v1/nodes failure (or an unparseable
                // response) says nothing about whether the cluster
                // actually has room — unlike a genuine NoCapacity,
                // treating it as one would run preemption (evicting
                // real lower-priority pods) or mark this pod
                // FailedScheduling off a transient infra hiccup.
                // Leave the pod Pending: the watch redelivers a
                // MODIFIED event for it, so pick_node simply runs
                // again on the next tick.
                error!(
                    "pick_node could not reach the API server while scheduling {key}: {e} — retrying on next watch tick"
                );
                in_flight_clone
                    .lock()
                    .expect("in_flight lock poisoned")
                    .remove(&flight_key);
                return;
            }
        }
        // See `SchedulingOutcome` for why `Deferred` must NOT release `key`
        // from `in_flight` the way `Skipped`/`Done` do.
        let outcome: SchedulingOutcome = async {
            let node = match first_pick {
                Ok(node) => node,
                Err(no_capacity_err) => {
                    // No node has a free slot — try preemption before giving
                    // up: evict lower-priority pods to make room rather than
                    // leaving a higher-priority pod Pending forever.
                    match preempt_and_pick_node(
                        &client_clone,
                        &pending,
                        &tally_clone,
                        &namespace,
                        &pod_name,
                    )
                    .await
                    {
                        Ok(()) => {
                            // Victims evicted; the bind itself is deferred
                            // until `apply_event`'s DELETED-branch hook
                            // confirms they're actually gone (see
                            // `preempt_and_pick_node`'s doc comment and
                            // `attempt_deferred_bind`). Nothing to report
                            // yet — no Scheduled/FailedScheduling event, and
                            // `key` stays IN `in_flight`: `attempt_deferred_bind`
                            // is what releases it, once this deferred bind
                            // actually resolves.
                            return SchedulingOutcome::Deferred;
                        }
                        Err(PreemptionFailure::Skip(e)) => {
                            error!(
                                "find_preemption_plan could not reach the API server while scheduling {key}: {e} — retrying on next watch tick"
                            );
                            return SchedulingOutcome::Skipped;
                        }
                        Err(PreemptionFailure::Fail(preemption_err)) => {
                            // `find_preemption_plan`'s own failure text ("no
                            // node still fits after preemption...") says
                            // nothing about WHY no node worked in the first
                            // place — reporting the ORIGINAL `pick_node`
                            // failure instead preserves a predicate-specific
                            // reason (e.g. CSILimits' "node(s) exceed max
                            // volume count") that a conformance test's
                            // PodScheduled condition message may depend on,
                            // and is more actionable either way. Logged (not
                            // dropped) so the preemption-specific detail
                            // isn't lost entirely.
                            error!(
                                "preemption also failed while scheduling {key}: {preemption_err}"
                            );
                            return SchedulingOutcome::Done(Err(no_capacity_err.into()));
                        }
                    }
                }
            };
            match bind_reserved_node(&client_clone, &tally_clone, &pending, &node)
                .await
            {
                Ok(()) => SchedulingOutcome::Done(Ok(node)),
                Err(e) if is_bind_noop(&e) => {
                    // The apiserver rejected this bind because the pod is
                    // ALREADY correctly bound (an earlier bind of this exact
                    // pod already succeeded) — a benign no-op, not a
                    // scheduling failure. Do not patch PodScheduled=False or
                    // emit FailedScheduling onto a pod that is actually
                    // running fine, and do not roll back its tally
                    // reservation (see `bind_reserved_node`'s doc comment).
                    match &e {
                        BindError::StalePod(_) => info!(
                            "bind for {key} rejected as stale (pod recreated since the \
                             decision): {e} — treating as a no-op, not a scheduling failure"
                        ),
                        _ => info!(
                            "bind for {key} rejected as already-assigned: {e} — pod is already \
                             correctly bound from an earlier bind; treating as a no-op, not a \
                             scheduling failure"
                        ),
                    }
                    SchedulingOutcome::Skipped
                }
                Err(e) => SchedulingOutcome::Done(Err(e.into())),
            }
        }
        .await;

        let outcome = match outcome {
            // `key` stays in `in_flight` — `attempt_deferred_bind` releases
            // it once the deferred bind this pod is now waiting on resolves.
            SchedulingOutcome::Deferred => return,
            SchedulingOutcome::Skipped => {
                in_flight_clone
                    .lock()
                    .expect("in_flight lock poisoned")
                    .remove(&flight_key);
                return;
            }
            SchedulingOutcome::Done(outcome) => {
                in_flight_clone
                    .lock()
                    .expect("in_flight lock poisoned")
                    .remove(&flight_key);
                outcome
            }
        };

        let mut emit_event = true;
        let (reason, message, event_type) = match &outcome {
            Ok(node) => {
                tally_clone
                    .lock()
                    .expect("tally lock poisoned")
                    .clear_backoff_after_schedule(&key, &event);
                (
                    "Scheduled",
                    format!("Successfully assigned {namespace}/{pod_name} to {node}"),
                    "Normal",
                )
            }
            Err(e) => {
                error!("scheduling error for {key}: {e}");
                let message = format!("{e}");
                // Best-effort, mirrors the DisruptionTarget/SchedulingGated
                // patches elsewhere in this file: the FailedScheduling Event
                // below is not enough on its own — upstream kube-scheduler
                // also patches the pod's own PodScheduled condition on every
                // failed cycle, which is what conformance waits actually poll.
                // None when the condition already reads this exact message
                // (see failed_scheduling_status_patch's doc comment) — a
                // pod that keeps failing identically must NOT keep
                // self-retriggering via its own PATCH's watch echo.
                if let Some(patch) = failed_scheduling_status_patch(&event, &message) {
                    if let Err(patch_err) =
                        patch_pod_status(&client_clone, &namespace, &pod_name, &patch).await
                    {
                        error!("failed to set PodScheduled=False status for {key}: {patch_err}");
                    }
                }
                emit_event = tally_clone
                    .lock()
                    .expect("tally lock poisoned")
                    .record_scheduling_failure(&key, &event, &message, std::time::Instant::now());
                ("FailedScheduling", message, "Warning")
            }
        };
        if !emit_event {
            return;
        }
        if let Err(e) = emit_scheduling_event(
            &client_clone,
            &namespace,
            &pod_name,
            reason,
            &message,
            event_type,
        )
        .await
        {
            error!("failed to emit {reason} event for {key}: {e}");
        }
    });
}

/// The scheduler's single API client, built once from `kubeconfig_path` and shared by
/// every request and watch reconnect so rotated client certs and CA bundles are
/// picked up in place (file-path kubeconfigs) without a restart. `server_override`
/// replaces the kubeconfig's server address.
pub fn build_client(
    kubeconfig_path: &str,
    server_override: Option<&str>,
    reload: Option<std::time::Duration>,
) -> anyhow::Result<ApiClient> {
    let mut client = kubeconfig_client_with_reload(kubeconfig_path, reload)?;
    if let Some(server_override) = server_override {
        info!("API server overridden to {server_override}");
        client.server = server_override.to_string();
    }
    Ok(Arc::new(client))
}

/// Run the scheduler's watch/schedule loop until the process is killed — this call never
/// returns `Ok`, only `Err` on a setup failure before the loop starts (a malformed
/// kubeconfig or a TLS connector that can't be built). Shared by `u7s-scheduler`'s own
/// `main()` and `u7s-apiserver`'s `--embedded-scheduler` task: both dial out over TLS to
/// `kubeconfig_path`'s server exactly the same way, rather than the apiserver wiring in
/// an in-process client — see the PR description for why that's the proportionate choice.
///
/// `server_override`, when set, replaces the server address `kubeconfig_path` itself
/// names (mirrors `u7s-scheduler --server`).
pub async fn run_scheduler(
    kubeconfig_path: &str,
    server_override: Option<&str>,
) -> anyhow::Result<()> {
    let client = build_client(
        kubeconfig_path,
        server_override,
        Some(DEFAULT_RELOAD_INTERVAL),
    )?;
    info!("connecting to API server at {}", client.server);

    // in_flight tracks pod keys ("namespace/name") for which a bind task is already
    // running. Two rapid ADDED/MODIFIED events for the same pod must not spawn two
    // concurrent bind_pod calls — the second would receive 409 Conflict from the API
    // server. The key is inserted before spawn and removed when the task finishes.
    let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

    // The in-memory per-node resource tally pick_node/find_preemption_plan read
    // instead of a live GET fan-out (see NodeTally in lib.rs). Rebuilt from
    // scratch on every watch (re)connect below, since a fresh connect always
    // replays the full history the store still holds.
    let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));

    // One readiness signal per cache the predicates read (nodes, CSINode,
    // CSIDriver, PVC, PV, StorageClass), joined into `caches_synced`: the
    // one-time startup gate (upstream WaitForCacheSync) for the primary pod
    // watch and the resync loop. A `watch` channel, not a `Notify`: both are
    // independent consumers of the same one-time transition, and `watch`
    // retains the value so each cloned receiver sees it in any arrival order.
    let mut cache_ready_rxs = Vec::new();
    let mut new_cache_ready = || {
        let (tx, rx) = tokio::sync::watch::channel(false);
        cache_ready_rxs.push(rx);
        tx
    };
    let pvc_ready_tx = new_cache_ready();
    let pv_ready_tx = new_cache_ready();
    let storage_class_ready_tx = new_cache_ready();
    let csi_node_ready_tx = new_cache_ready();
    let csi_driver_ready_tx = new_cache_ready();
    let node_ready_tx = new_cache_ready();
    let (caches_synced_tx, mut caches_synced_rx) = tokio::sync::watch::channel(false);
    let (pods_synced_tx, pods_synced_rx) = tokio::sync::watch::channel(false);
    // Deferred until the pod watch's own bookmark: the pod cache feeds
    // capacity, affinity and preemption, so no decision may run on a partial
    // replay of it (upstream's pod informer is part of WaitForCacheSync too).
    tokio::spawn(async move {
        for mut rx in cache_ready_rxs {
            if rx.wait_for(|synced| *synced).await.is_err() {
                return;
            }
        }
        let _ = caches_synced_tx.send(true);
    });

    let requeue = Arc::new(tokio::sync::Notify::new());
    tokio::spawn(run_requeue_loop(
        client.clone(),
        in_flight.clone(),
        tally.clone(),
        pods_synced_rx.clone(),
        requeue.clone(),
    ));

    // Periodic re-sync, independent of the watch stream below — see
    // `run_resync_loop`'s doc comment for what it does and why it is gated
    // on the pod watch's own initial sync (itself after `caches_synced`).
    tokio::spawn(run_resync_loop(
        client.clone(),
        in_flight.clone(),
        tally.clone(),
        pods_synced_rx,
        RESYNC_INTERVAL,
    ));

    // Secondary caches NodeTally maintains alongside the primary pod tally —
    // CSI-driver resolution (PVC/PV/StorageClass/CSINode) plus the node
    // informer cache pick_node/find_preemption_plan/fetch_node read instead
    // of a live GET /api/v1/nodes (see `run_cache_watch_loop`'s doc comment)
    // — each watched independently so one's reconnect never blocks the
    // others or the primary pod watch.
    //
    // The PVC watch runs its own dedicated loop (below), not this generic
    // one: unlike the other three caches, a PVC ADDED/MODIFIED event can also
    // mean "re-drive a pod `main.rs`'s missing-PVC branch deferred" (see
    // `run_pvc_watch_loop`'s doc comment), which needs `in_flight` and the
    // connector/server to act on — context this generic loop's `fn(&mut
    // NodeTally, &Value)` apply signature has no room for.
    tokio::spawn(run_pvc_watch_loop(
        client.clone(),
        tally.clone(),
        in_flight.clone(),
        pvc_ready_tx,
        requeue.clone(),
    ));
    for (path, apply, replace, ready) in [
        (
            PV_WATCH_PATH,
            (|tally, event| {
                NodeTally::apply_pv_event(tally, event);
                is_object_event(event)
            }) as fn(&mut NodeTally, &serde_json::Value) -> bool,
            NodeTally::replace_pv_cache as fn(&mut NodeTally, &mut NodeTally),
            pv_ready_tx,
        ),
        (
            STORAGE_CLASS_WATCH_PATH,
            (|tally, event| {
                NodeTally::apply_storage_class_event(tally, event);
                is_object_event(event)
            }) as fn(&mut NodeTally, &serde_json::Value) -> bool,
            NodeTally::replace_storage_class_cache as fn(&mut NodeTally, &mut NodeTally),
            storage_class_ready_tx,
        ),
        (
            CSI_NODE_WATCH_PATH,
            (|tally, event| {
                NodeTally::apply_csi_node_event(tally, event);
                is_object_event(event)
            }) as fn(&mut NodeTally, &serde_json::Value) -> bool,
            NodeTally::replace_csi_node_cache as fn(&mut NodeTally, &mut NodeTally),
            csi_node_ready_tx,
        ),
        (
            CSI_DRIVER_WATCH_PATH,
            (|tally, event| {
                NodeTally::apply_csi_driver_event(tally, event);
                is_object_event(event)
            }) as fn(&mut NodeTally, &serde_json::Value) -> bool,
            NodeTally::replace_csi_driver_cache as fn(&mut NodeTally, &mut NodeTally),
            csi_driver_ready_tx,
        ),
        (
            NODE_WATCH_PATH,
            NodeTally::apply_node_event as fn(&mut NodeTally, &serde_json::Value) -> bool,
            NodeTally::replace_node_cache as fn(&mut NodeTally, &mut NodeTally),
            node_ready_tx,
        ),
    ] {
        tokio::spawn(run_cache_watch_loop(
            client.clone(),
            tally.clone(),
            path,
            apply,
            replace,
            ready,
            requeue.clone(),
        ));
    }

    // Block the pod watch (and therefore every scheduling decision) until
    // every cache's initial list has landed, as upstream's WaitForCacheSync
    // does. An unsynced node cache fail-safes every decision; an unsynced
    // CSIDriver cache reads as "no opt-in" and fails the CSI-driver check open.
    // Watch errors before a cache's bookmark are retried by its own loop.
    info!("waiting for node/CSINode/CSIDriver/PVC/PV/StorageClass caches to sync before serving scheduling decisions");
    let _ = caches_synced_rx.wait_for(|synced| *synced).await;
    info!("all scheduler caches synced — starting pod watch");

    // Watch loop — reconnect on error with a short backoff.
    loop {
        info!("starting pod watch on {POD_WATCH_PATH}");
        let path = POD_WATCH_PATH;
        // Collect events; for each ADDED/MODIFIED pod with empty nodeName, schedule it.
        let client_ref = &client;
        let in_flight_ref = &in_flight;
        let tally_ref = &tally;
        let pods_synced_tx_ref = &pods_synced_tx;
        let mut replay = PodReplay::default();

        let result = stream_watch_events(client_ref, path, |event| {
            let events = match replay.absorb(event, tally_ref) {
                PodReplayStep::Deferred => return,
                PodReplayStep::Live(event) => vec![event],
                PodReplayStep::Synced {
                    abandoned_deferred_binds,
                    deferred,
                } => {
                    // Any preemption plan still waiting on a victim's real removal
                    // was abandoned by the swap — release `in_flight` for each one
                    // too, or a pod whose deferred bind can now never resolve (see
                    // `attempt_deferred_bind`) would stay wrongly deduped forever
                    // instead of being re-planned by the next watch tick or resync.
                    if !abandoned_deferred_binds.is_empty() {
                        let mut guard = in_flight_ref.lock().expect("in_flight lock poisoned");
                        for key in &abandoned_deferred_binds {
                            info!(
                                "watch reconnect: releasing in_flight for {key} — its deferred \
                                 preemption bind was abandoned; the fresh watch replay or \
                                 periodic resync will re-plan it from scratch"
                            );
                            guard.remove(key);
                        }
                    }
                    info!(
                        "pod cache synced — releasing {} events held during the replay",
                        deferred.len()
                    );
                    let _ = pods_synced_tx_ref.send(true);
                    deferred
                }
            };
            for event in events {
                handle_pod_event(event, client_ref, in_flight_ref, tally_ref);
            }
        })
        .await;

        if let Err(e) = result {
            error!("watch error: {e} — reconnecting in 5s");
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResourceRequests;
    use serde_json::json;

    #[test]
    fn resync_pods_path_filters_to_unscheduled_pods_server_side() {
        // The store's spec.nodeName fast-path matches an empty selector
        // value against both SQL-equal-to-'' and SQL-NULL, so this selector
        // correctly narrows the resync GET to unscheduled pods (nodeName key
        // absent, the real shape of every such pod) instead of transferring
        // every pod in the cluster on every 30s tick. Losing this selector
        // reintroduces the wire-transfer cost this resync is meant to avoid.
        assert!(
            RESYNC_PODS_PATH.contains("fieldSelector=spec.nodeName%3D"),
            "resync must pre-filter to unscheduled pods server-side; \
             got: {RESYNC_PODS_PATH}"
        );
    }

    #[test]
    fn pod_watch_path_requests_allow_watch_bookmarks() {
        // Without allowWatchBookmarks=true, the apiserver never sends the 60s
        // bookmark heartbeat, so an idle-but-healthy cluster would trip
        // watch_stream's 5-min idle timeout and force a spurious reconnect
        // every 5 minutes. Losing this param would reintroduce that churn.
        assert!(
            POD_WATCH_PATH.contains("allowWatchBookmarks=true"),
            "pod watch path must request allowWatchBookmarks=true to avoid \
             spurious idle-timeout reconnects on a quiet cluster; got: {POD_WATCH_PATH}"
        );
    }

    #[test]
    fn pod_watch_path_requests_send_initial_events() {
        // This watch never carries a resourceVersion, so without
        // sendInitialEvents=true the apiserver's from_revision=0 default replays
        // raw ring-buffer write history on every (re)connect — including the one
        // the apiserver forces on every long-lived watch roughly every 30
        // minutes. That history includes each pod's ORIGINAL creation event
        // (spec.nodeName still empty at that point), which needs_scheduling
        // cannot tell apart from a genuinely new unscheduled pod: in production
        // this manifested as the scheduler re-issuing POST .../binding for
        // EVERY pod it had ever bound, roughly every 30 minutes, for the life
        // of the process — wasted apiserver load and confusing log noise on a
        // live cluster. sendInitialEvents=true makes a (re)connect relist
        // CURRENT pod state (one ADDED per pod, from a LIST) instead, so an
        // already-bound pod's ADDED event carries its real spec.nodeName and
        // needs_scheduling correctly skips it, the same as it does on the live
        // tail.
        assert!(
            POD_WATCH_PATH.contains("sendInitialEvents=true"),
            "pod watch path must request sendInitialEvents=true so a watch \
             reconnect relists CURRENT pod state instead of replaying stale \
             historical ADDED events for pods already bound; got: {POD_WATCH_PATH}"
        );
    }

    /// The 5 secondary cache-maintenance watch paths (PVC/PV/StorageClass/
    /// CSINode/Node) need the exact same two query params as
    /// `POD_WATCH_PATH`, for the exact same reasons (see its own two tests
    /// above): `allowWatchBookmarks=true` avoids a spurious reconnect every 5
    /// min on an idle cluster, and `sendInitialEvents=true` makes every
    /// (re)connect relist CURRENT state instead of replaying stale
    /// ring-buffer history — without it, `NodeTally::apply_pvc_event`/etc.
    /// would see each PVC/PV/StorageClass/CSINode/Node's original creation
    /// event on every ~30-min forced reconnect, which is harmless here
    /// (these events are idempotent upserts, unlike the pod watch's
    /// bind-reissue bug) but still wastes apiserver load for no reason.
    #[test]
    fn secondary_cache_watch_paths_request_bookmarks_and_initial_events() {
        for path in [
            PVC_WATCH_PATH,
            PV_WATCH_PATH,
            STORAGE_CLASS_WATCH_PATH,
            CSI_NODE_WATCH_PATH,
            CSI_DRIVER_WATCH_PATH,
            NODE_WATCH_PATH,
        ] {
            assert!(
                path.contains("allowWatchBookmarks=true"),
                "cache watch path must request allowWatchBookmarks=true to \
                 avoid spurious idle-timeout reconnects on a quiet cluster; \
                 got: {path}"
            );
            assert!(
                path.contains("sendInitialEvents=true"),
                "cache watch path must request sendInitialEvents=true so a \
                 reconnect relists CURRENT state instead of replaying stale \
                 historical events; got: {path}"
            );
        }
    }

    /// Poll `cond` up to a 2s budget, yielding to the runtime between checks
    /// so the spawned tasks `handle_pod_event` fires off actually get to run
    /// on this test's single-threaded executor. Panics with `what` if the
    /// budget is exhausted — a hang here means the scheduling task this test
    /// is waiting on never made the progress it should have.
    async fn wait_until(mut cond: impl FnMut() -> bool, what: &str) {
        for _ in 0..400 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    /// Regression for the all-caches readiness barrier in `run_scheduler`:
    /// without it, the pod watch loop starts in parallel with the caches'
    /// own initial `sendInitialEvents=true` relists, so a restart with a
    /// pending-pod backlog decides against partial state — no cached node
    /// fail-safes every pod, and an unsynced CSIDriver cache reads as "no
    /// opt-in" so a pod needing an opted-in driver can land on a driverless
    /// node. Each of the six caches in turn has its initial-events-end
    /// BOOKMARK (the sync signal) withheld past when the pod watch would
    /// otherwise already be connected; the pod watch endpoint must never be
    /// DIALED until that BOOKMARK is released. Gating on only some of the
    /// caches fails the case for each one left out.
    #[tokio::test]
    async fn run_scheduler_defers_pod_watch_until_every_cache_initial_sync() {
        for withheld_path in [
            NODE_WATCH_PATH,
            CSI_NODE_WATCH_PATH,
            CSI_DRIVER_WATCH_PATH,
            PVC_WATCH_PATH,
            PV_WATCH_PATH,
            STORAGE_CLASS_WATCH_PATH,
        ] {
            assert_pod_watch_deferred_until_released(withheld_path).await;
        }
    }

    async fn assert_pod_watch_deferred_until_released(withheld_path: &'static str) {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::sync::Notify;
        use tokio_rustls::TlsAcceptor;

        fn pem_encode(label: &str, der: &[u8]) -> String {
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(der);
            let mut out = format!("-----BEGIN {label}-----\n");
            for chunk in b64.as_bytes().chunks(64) {
                out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
                out.push('\n');
            }
            out.push_str(&format!("-----END {label}-----\n"));
            out
        }

        fn initial_events_end_bookmark(kind: &str) -> serde_json::Value {
            json!({
                "type": "BOOKMARK",
                "object": {
                    "apiVersion": "v1",
                    "kind": kind,
                    "metadata": {
                        "resourceVersion": "1",
                        "annotations": {"k8s.io/initial-events-end": "true"}
                    }
                }
            })
        }

        async fn send_chunk(
            tls: &mut tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
            event: &serde_json::Value,
        ) {
            let mut line = event.to_string();
            line.push('\n');
            let chunk = format!("{:x}\r\n{line}\r\n", line.len());
            let _ = tls.write_all(chunk.as_bytes()).await;
            let _ = tls.flush().await;
        }

        // Server identity: self-signed, added directly to the client's trust
        // root below (mirroring every other mock server in this file) — no
        // separate CA needed since nothing here validates a chain, just this
        // exact leaf.
        let server_key = KeyPair::generate().expect("generate server key");
        let mut server_params = CertificateParams::default();
        server_params.subject_alt_names =
            vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let server_cert = server_params
            .self_signed(&server_key)
            .expect("self-sign server cert");
        let server_cert_der = server_cert.der().clone();
        let server_key_der = PrivateKeyDer::Pkcs8(server_key.serialize_der().into());

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert_der.clone()], server_key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        // build_tls_connector requires SOME client cert/key (mTLS), even
        // though the server above never asks for one (with_no_client_auth) —
        // any self-signed pair satisfies rustls's config builder.
        let client_key = KeyPair::generate().expect("generate client key");
        let client_cert = CertificateParams::default()
            .self_signed(&client_key)
            .expect("self-sign client cert");

        let kubeconfig_yaml = format!(
            "apiVersion: v1\n\
             kind: Config\n\
             clusters:\n\
             - cluster:\n\
             \x20   server: https://127.0.0.1:{port}\n\
             \x20   certificate-authority-data: {}\n\
             \x20 name: u7s\n\
             users:\n\
             - name: admin\n\
             \x20 user:\n\
             \x20   client-certificate-data: {}\n\
             \x20   client-key-data: {}\n",
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                pem_encode("CERTIFICATE", &server_cert_der)
            ),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                pem_encode("CERTIFICATE", client_cert.der())
            ),
            base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                client_key.serialize_pem()
            ),
        );
        let kubeconfig_path = std::env::temp_dir().join(format!(
            "u7s-scheduler-readiness-barrier-test-{}.yaml",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::write(&kubeconfig_path, &kubeconfig_yaml).expect("write temp kubeconfig");

        let pod_watch_connected = Arc::new(AtomicBool::new(false));
        let release_withheld_bookmark = Arc::new(Notify::new());

        {
            let pod_watch_connected = pod_watch_connected.clone();
            let release_withheld_bookmark = release_withheld_bookmark.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((tcp, _)) = listener.accept().await else {
                        break;
                    };
                    let acceptor = acceptor.clone();
                    let pod_watch_connected = pod_watch_connected.clone();
                    let release_withheld_bookmark = release_withheld_bookmark.clone();
                    tokio::spawn(async move {
                        let Ok(mut tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let mut buf = vec![0u8; 8192];
                        let mut total = 0usize;
                        loop {
                            let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                            if n == 0 {
                                return;
                            }
                            total += n;
                            if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let request = String::from_utf8_lossy(&buf[..total]);
                        let request_line = request.lines().next().unwrap_or("");
                        let path = request_line.split_whitespace().nth(1).unwrap_or("");

                        // Watch responses are unbounded streams — chunked
                        // transfer-encoding, exactly as the real apiserver's
                        // own hyper server picks for a body of unknown
                        // length (see crates/apiserver/src/handlers/watch.rs).
                        let _ = tls
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
                            )
                            .await;
                        let _ = tls.flush().await;

                        if path == POD_WATCH_PATH {
                            // Set BEFORE writing anything further: the
                            // property under test is whether this endpoint
                            // was ever dialed at all, not whether its relist
                            // round-trip completed.
                            pod_watch_connected.store(true, Ordering::SeqCst);
                            send_chunk(&mut tls, &initial_events_end_bookmark("Pod")).await;
                        } else if path == withheld_path {
                            // Held back until the test releases it — this is
                            // what the readiness barrier is waiting on.
                            release_withheld_bookmark.notified().await;
                            send_chunk(&mut tls, &initial_events_end_bookmark("Node")).await;
                        } else {
                            // PVC/PV/StorageClass/CSINode: irrelevant to this
                            // test, synced immediately so their loops don't
                            // spam reconnects for the test's duration.
                            send_chunk(&mut tls, &initial_events_end_bookmark("Unrelated")).await;
                        }
                    });
                }
            });
        }

        let kubeconfig_path_string = kubeconfig_path.to_string_lossy().into_owned();
        tokio::spawn(async move {
            let _ = run_scheduler(&kubeconfig_path_string, None).await;
        });

        // Give every watch loop ample time to dial in and, for the four
        // paths that sync immediately, complete their relist — if the
        // barrier were missing, the pod watch would already be among them.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !pod_watch_connected.load(Ordering::SeqCst),
            "the pod watch must not connect before the {withheld_path} cache's initial sync \
             completes — scheduling against a partially synced cache set fails closed (no \
             nodes) or open (CSIDriver opt-in unseen) after a scheduler restart"
        );

        release_withheld_bookmark.notify_one();

        wait_until(
            || pod_watch_connected.load(Ordering::SeqCst),
            "the pod watch to connect promptly once the withheld cache's initial sync completes",
        )
        .await;

        let _ = std::fs::remove_file(&kubeconfig_path);
    }

    /// Regression for the resync loop's OWN readiness gate (see
    /// `run_resync_loop`'s doc comment): a revert that removed the gate from
    /// just this call site — while leaving the primary pod watch's identical
    /// barrier above untouched — would pass every test of the primary watch
    /// alone, so this drives `run_resync_loop` directly against a
    /// `watch::Receiver` this test controls, without the rest of
    /// `run_scheduler`'s watches involved at all.
    ///
    /// Runs with a millisecond-scale `interval` (see `run_resync_loop`'s
    /// `interval` parameter) instead of the real 30s `RESYNC_INTERVAL`, so a
    /// reverted (ungated) loop would fire several ticks — and dial the mock
    /// listener — well within this test's short real-time budget, instead of
    /// needing a genuine 30-second wait to prove the difference.
    #[tokio::test]
    async fn resync_loop_gates_on_node_cache_synced() {
        use rcgen::{CertificateParams, KeyPair};
        use rustls::pki_types::PrivateKeyDer;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let connect_count = Arc::new(AtomicUsize::new(0));
        {
            let connect_count = connect_count.clone();
            tokio::spawn(async move {
                // Each accepted connection is dropped immediately (out of
                // scope at the end of this block) — run_resync_loop's
                // http_get will fail the TLS handshake and log+continue,
                // exactly like any other transient resync error. All this
                // test needs is proof a connection was ever attempted.
                while let Ok((_tcp, _)) = listener.accept().await {
                    connect_count.fetch_add(1, Ordering::SeqCst);
                }
            });
        }

        // build_tls_connector requires SOME client cert/key (mTLS) and CA
        // cert, even though nothing here ever completes a handshake — any
        // self-signed pair satisfies rustls's config builder.
        let key = KeyPair::generate().expect("generate key");
        let cert = CertificateParams::default()
            .self_signed(&key)
            .expect("self-sign cert");
        let creds = politeia::ClientCreds {
            server: format!("https://{addr}"),
            ca_cert: cert.der().clone(),
            client_cert: cert.der().clone(),
            client_key: PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        };
        let client = crate::fixed_client(
            politeia::build_tls_connector(&creds).expect("build connector"),
            creds.server.clone(),
        );

        let (node_cache_synced_tx, node_cache_synced_rx) = tokio::sync::watch::channel(false);
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        let tally = Arc::new(Mutex::new(NodeTally::default()));
        tokio::spawn(run_resync_loop(
            client,
            in_flight,
            tally,
            node_cache_synced_rx,
            std::time::Duration::from_millis(10),
        ));

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            connect_count.load(Ordering::SeqCst),
            0,
            "the resync loop must not attempt its GET before the node cache's \
             initial sync completes — with a 10ms tick interval, 200ms is ample \
             time for a reverted (ungated) loop to have dialed out already; this \
             is the same fail-safe-every-decision gap the primary pod watch's \
             barrier closes, just reached via this independent timer instead of \
             a fresh connect"
        );

        node_cache_synced_tx
            .send(true)
            .expect("receiver still alive");
        wait_until(
            || connect_count.load(Ordering::SeqCst) > 0,
            "the resync loop to attempt its GET promptly once the node cache's \
             initial sync completes",
        )
        .await;
    }

    /// Regression for the exact race live-reproduced against
    /// `validates basic preemption works`/`validates lower priority pod
    /// preemption by critical pod`: `handle_pod_event` used to release a
    /// pod's `in_flight` key the instant `preempt_and_pick_node` returned
    /// `Ok(())` — the moment its victim's graceful DELETE was ISSUED, not the
    /// moment the pod actually got bound (which waits for the victim's real,
    /// kubelet-confirmed removal via `PreemptionWaiters`). A second,
    /// independent "unscheduled pod detected" tick for the SAME still-Pending
    /// pod arriving in that window used to sail straight past the dedup
    /// check, run its own preemption cycle, evict a completely unrelated
    /// bystander pod on a DIFFERENT node, and eventually double-bind the pod
    /// once both deferred binds resolved.
    ///
    /// Drives `handle_pod_event` itself (not a reimplementation of its
    /// logic) against a real in-process TLS mock server, exactly mirroring
    /// the production sequence: first tick evicts the legitimate victim and
    /// defers the bind; a second tick for the same pod arrives before that
    /// bind resolves; only then are both victims' real removals confirmed
    /// (as a live kubelet's DELETED watch events would). If the fix
    /// regresses, the second tick evicts the bystander and both deferred
    /// binds go on to succeed, corrupting two nodes' capacity accounting
    /// instead of one.
    #[tokio::test]
    async fn second_scheduling_attempt_for_same_pod_is_deduped_while_first_deferred_bind_pending() {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let key = KeyPair::generate().expect("generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let cert = params.self_signed(&key).expect("self-sign cert");
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(key.serialize_der().into());

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        // Two single-victim-capacity nodes: "worker-0" hosts the legitimate
        // preemption victim, "worker-1" hosts an unrelated bystander that
        // must NEVER be touched if the second tick is correctly deduped.
        let delete_victim_count = Arc::new(AtomicUsize::new(0));
        let delete_bystander_count = Arc::new(AtomicUsize::new(0));
        let bind_count = Arc::new(AtomicUsize::new(0));
        let delete_victim_count_srv = delete_victim_count.clone();
        let delete_bystander_count_srv = delete_bystander_count.clone();
        let bind_count_srv = bind_count.clone();

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let delete_victim_count = delete_victim_count_srv.clone();
                let delete_bystander_count = delete_bystander_count_srv.clone();
                let bind_count = bind_count_srv.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 8192];
                    let mut total = 0usize;
                    loop {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        total += n;
                        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buf[..total]);
                    let request_line = request.lines().next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    let body = r#"{"kind":"Status","status":"Success"}"#.to_owned();
                    if method == "DELETE" && path == "/api/v1/namespaces/default/pods/victim" {
                        delete_victim_count.fetch_add(1, Ordering::SeqCst);
                    } else if method == "DELETE"
                        && path == "/api/v1/namespaces/default/pods/bystander"
                    {
                        delete_bystander_count.fetch_add(1, Ordering::SeqCst);
                    } else if method == "POST" && path.ends_with("/binding") {
                        bind_count.fetch_add(1, Ordering::SeqCst);
                    }

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert_der).expect("add cert to root store");
        let client_config = crate::test_tls::client_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client = crate::fixed_client(
            tokio_rustls::TlsConnector::from(Arc::new(client_config)),
            format!("https://127.0.0.1:{port}"),
        );

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        {
            let mut guard = tally.lock().expect("tally lock poisoned");
            // pick_node/find_preemption_plan read the node cache, not a live
            // GET — the mock server above serves no /api/v1/nodes route, so
            // seed it directly the way the node watch would.
            guard.apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
            guard.apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-1"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
            guard.assume(
                "default",
                "victim",
                "",
                "worker-0",
                0,
                ResourceRequests {
                    cpu_milli: 1000,
                    ..Default::default()
                },
                Vec::new(),
                std::collections::HashMap::new(),
                Vec::new(),
            );
            guard.assume(
                "default",
                "bystander",
                "",
                "worker-1",
                0,
                ResourceRequests {
                    cpu_milli: 1000,
                    ..Default::default()
                },
                Vec::new(),
                std::collections::HashMap::new(),
                Vec::new(),
            );
        }

        let pod_added_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "preemptor", "namespace": "default"},
                "spec": {
                    "priority": 1000,
                    "containers": [{"resources": {"requests": {"cpu": "1000m"}}}]
                },
                "status": {}
            }
        });
        let deleted_event = |name: &str| {
            json!({
                "type": "DELETED",
                "object": {"metadata": {"name": name, "namespace": "default"}}
            })
        };

        // First tick: pick_node finds no room on either node, so this falls
        // to preemption, which evicts "victim" on worker-0 and defers the
        // bind. Wait for that eviction to actually land — this is the exact
        // "victims evicted, bind not yet attempted" window the race lived in.
        handle_pod_event(pod_added_event.clone(), &client, &in_flight, &tally);
        wait_until(
            || delete_victim_count.load(Ordering::SeqCst) >= 1,
            "the first attempt's preemption to evict the legitimate victim",
        )
        .await;
        // Let the first attempt's task fully settle into its post-eviction
        // state (waiter registered, `in_flight` decision made) before racing
        // it — on real loopback this is comfortably sub-millisecond, so this
        // is generous, and it mirrors production's much larger real window.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // THE RACE: a second, independent watch tick for the SAME
        // still-unscheduled pod (spec.nodeName is still empty — the deferred
        // bind from the first tick has not landed yet). With the fix, `key`
        // is still in `in_flight` and this is deduped synchronously, right
        // here, before any network call. Without the fix, this spawns its
        // own preempt_and_pick_node cycle.
        handle_pod_event(pod_added_event, &client, &in_flight, &tally);

        // Give a would-be second preemption cycle (the bug) time to run to
        // completion against the in-process mock server — everything here is
        // loopback TLS with an instant response, so this is generous.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // Now confirm each victim's real removal, exactly as a live
        // kubelet's own DELETED watch event would — this is what resolves
        // whichever `PreemptionWaiters` plan(s) are actually outstanding.
        handle_pod_event(deleted_event("victim"), &client, &in_flight, &tally);
        handle_pod_event(deleted_event("bystander"), &client, &in_flight, &tally);
        wait_until(
            || bind_count.load(Ordering::SeqCst) >= 1,
            "the deferred bind to actually complete",
        )
        .await;
        // Drain a second, spurious deferred bind if the fix regressed.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(
            delete_bystander_count.load(Ordering::SeqCst),
            0,
            "a second, undeduped scheduling attempt for the same still-Pending pod must never \
             run its own preemption cycle while the first attempt's deferred bind is \
             outstanding — evicting this innocent bystander pod is exactly the collateral \
             damage the race caused live"
        );
        assert_eq!(
            bind_count.load(Ordering::SeqCst),
            1,
            "the pod must be bound exactly once — a second successful bind means it was \
             double-scheduled onto two different nodes, corrupting both nodes' capacity \
             accounting"
        );
    }

    // bind-outcome classification tests — before `BindError::AlreadyAssigned`
    // existed, a bind rejected because the pod was ALREADY correctly bound
    // (e.g. by a stray duplicate bind attempt for a pod whose earlier bind
    // already succeeded) was folded into the exact same FailedScheduling
    // path as a genuine bind failure: `handle_pod_event` patched
    // PodScheduled=False, emitted FailedScheduling, and `bind_reserved_node`
    // rolled back the tally reservation that was still correctly counting
    // that pod's real usage — corrupting the status of a pod that was
    // actually running fine. Both tests below drive `handle_pod_event`
    // itself (not a reimplementation of its bind-outcome handling) against a
    // real in-process TLS mock server, exactly as
    // `second_scheduling_attempt_for_same_pod_is_deduped_while_first_deferred_bind_pending`
    // above does.

    /// How many times each side effect `handle_pod_event`'s bind-outcome
    /// handling must (or must not) trigger was recorded by
    /// `spawn_bind_outcome_mock_server` against.
    #[derive(Default)]
    struct BindOutcomeCounts {
        bind: std::sync::atomic::AtomicUsize,
        patch_status: std::sync::atomic::AtomicUsize,
        event: std::sync::atomic::AtomicUsize,
        bind_bodies: Mutex<Vec<String>>,
        /// Runs once when a DELETE arrives, before its response is written.
        on_delete: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        delete_bodies: Mutex<Vec<String>>,
        /// UID of the victim pod as the mock apiserver sees it: a DELETE whose
        /// `preconditions.uid` differs is refused with the 409 the real apiserver returns.
        live_victim_uid: Mutex<Option<String>>,
        /// Live UID of the pod each accepted status PATCH landed on.
        stamped_pods: Mutex<Vec<String>>,
    }

    /// Spin up an in-process TLS mock server for the two bind-outcome tests
    /// below: answers every `POST .../binding` with `(bind_status,
    /// bind_body)`, and answers every other request with a bare 200 OK —
    /// while recording how many `POST .../binding`, `PATCH .../status`, and
    /// `POST .../events` calls it saw in the returned `BindOutcomeCounts`,
    /// which is what each test asserts on. Node candidates come from the
    /// caller seeding `NodeTally` directly (`pick_node` reads the node
    /// cache, not a live GET), not from anything this server serves.
    async fn spawn_bind_outcome_mock_server(
        bind_status: u16,
        bind_body: &'static str,
    ) -> (ApiClient, Arc<BindOutcomeCounts>) {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let key = KeyPair::generate().expect("generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let cert = params.self_signed(&key).expect("self-sign cert");
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(key.serialize_der().into());

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        let counts = Arc::new(BindOutcomeCounts::default());
        let counts_srv = counts.clone();

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let counts = counts_srv.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 8192];
                    let mut total = 0usize;
                    loop {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        total += n;
                        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&buf[..total]);
                    let request_line = request.lines().next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");

                    let (status_line, body): (String, String) = if method == "POST"
                        && path.ends_with("/binding")
                    {
                        counts.bind.fetch_add(1, Ordering::SeqCst);
                        counts.bind_bodies.lock().unwrap().push(
                            request
                                .split("\r\n\r\n")
                                .nth(1)
                                .unwrap_or_default()
                                .to_owned(),
                        );
                        (format!("{bind_status} bind-response"), bind_body.to_owned())
                    } else if method == "PATCH" && path.ends_with("/status") {
                        counts.patch_status.fetch_add(1, Ordering::SeqCst);
                        let sent_uid = serde_json::from_str::<serde_json::Value>(
                            request.split("\r\n\r\n").nth(1).unwrap_or_default(),
                        )
                        .ok()
                        .and_then(|v| v["metadata"]["uid"].as_str().map(str::to_owned));
                        let live = counts.live_victim_uid.lock().unwrap().clone();
                        match (live, sent_uid) {
                            (Some(live), Some(sent)) if sent != live => (
                                "422 Unprocessable Entity".to_owned(),
                                format!(
                                    r#"{{"kind":"Status","reason":"Invalid","code":422,"message":"Pod \"p\" is invalid: metadata.uid: Invalid value: \"{sent}\": field is immutable"}}"#
                                ),
                            ),
                            (live, _) => {
                                counts
                                    .stamped_pods
                                    .lock()
                                    .unwrap()
                                    .push(live.unwrap_or_default());
                                (
                                    "200 OK".to_owned(),
                                    r#"{"kind":"Status","status":"Success"}"#.to_owned(),
                                )
                            }
                        }
                    } else if method == "DELETE" {
                        let hook = counts.on_delete.lock().unwrap().take();
                        if let Some(hook) = hook {
                            hook();
                        }
                        let sent_body = request
                            .split("\r\n\r\n")
                            .nth(1)
                            .unwrap_or_default()
                            .to_owned();
                        let sent_uid = serde_json::from_str::<serde_json::Value>(&sent_body)
                            .ok()
                            .and_then(|v| v["preconditions"]["uid"].as_str().map(str::to_owned));
                        counts.delete_bodies.lock().unwrap().push(sent_body);
                        let live = counts.live_victim_uid.lock().unwrap().clone();
                        match live {
                            Some(live) if sent_uid.as_deref().is_some_and(|u| u != live) => (
                                "409 Conflict".to_owned(),
                                format!(
                                    r#"{{"kind":"Status","reason":"Conflict","message":"Precondition failed: UID in precondition: {}, UID in object meta: {live}"}}"#,
                                    sent_uid.unwrap_or_default()
                                ),
                            ),
                            Some(live) => (
                                "200 OK".to_owned(),
                                format!(r#"{{"kind":"Pod","metadata":{{"uid":"{live}"}}}}"#),
                            ),
                            None => (
                                "200 OK".to_owned(),
                                r#"{"kind":"Status","status":"Success"}"#.to_owned(),
                            ),
                        }
                    } else if method == "POST" && path.ends_with("/events") {
                        counts.event.fetch_add(1, Ordering::SeqCst);
                        ("201 Created".to_owned(), r#"{"kind":"Event"}"#.to_owned())
                    } else {
                        (
                            "200 OK".to_owned(),
                            r#"{"kind":"Status","status":"Success"}"#.to_owned(),
                        )
                    };

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert_der).expect("add cert to root store");
        let client_config = crate::test_tls::client_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client = crate::fixed_client(
            tokio_rustls::TlsConnector::from(Arc::new(client_config)),
            format!("https://127.0.0.1:{port}"),
        );

        (client, counts)
    }

    /// One unscheduled pod, shared by both bind-outcome tests: no
    /// schedulingGates and no existing conditions, so `pick_node` reserves
    /// it on `worker-0` without any preemption or gating detour, isolating
    /// the test to the bind-outcome classification itself.
    fn bind_outcome_test_pod_event() -> serde_json::Value {
        json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}]
                },
                "status": {}
            }
        })
    }

    fn bound_pod_event(event_type: &str, uid: &str) -> serde_json::Value {
        json!({
            "type": event_type,
            "object": {
                "metadata": {"name": "victim", "namespace": "default", "uid": uid},
                "spec": {"nodeName": "worker-0", "containers": []},
                "status": {"phase": "Running"}
            }
        })
    }

    /// A victim deleted and recreated under the same name while its DELETE is in flight: the
    /// recreation's tally entry must survive the post-eviction removal, or the node looks
    /// emptier than it is and a later pod is force-bound onto a full node.
    #[tokio::test]
    async fn evicting_a_victim_does_not_release_a_same_name_recreations_reservation() {
        let (client, counts) = spawn_bind_outcome_mock_server(201, "{}").await;
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        tally
            .lock()
            .unwrap()
            .apply_event(&bound_pod_event("ADDED", "uid-old"));
        let hook_tally = tally.clone();
        *counts.on_delete.lock().unwrap() = Some(Box::new(move || {
            let mut t = hook_tally.lock().unwrap();
            t.apply_event(&bound_pod_event("DELETED", "uid-old"));
            t.apply_event(&bound_pod_event("ADDED", "uid-new"));
        }));

        evict_victims(
            &client,
            &[("default/victim".to_owned(), "uid-old".to_owned())],
            &tally,
            "preemptor",
        )
        .await
        .expect("eviction succeeds");

        assert_eq!(
            tally.lock().unwrap().tallied_uid("default", "victim"),
            Some("uid-new".to_owned()),
            "the recreated pod's reservation must survive the old pod's eviction cleanup"
        );
    }

    /// A victim deleted and recreated under the same name between plan and evict: the new pod must
    /// not be evicted for a plan made about its predecessor, nothing further is evicted, and the
    /// new pod's reservation survives, or a healthy workload dies for a preemption that never
    /// needed it.
    #[tokio::test]
    async fn victim_recreated_between_plan_and_evict_is_not_evicted() {
        let (client, counts) = spawn_bind_outcome_mock_server(201, "{}").await;
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        tally
            .lock()
            .unwrap()
            .apply_event(&bound_pod_event("ADDED", "uid-old"));
        let planned = vec![
            ("default/victim".to_owned(), "uid-old".to_owned()),
            ("default/other".to_owned(), "uid-other".to_owned()),
        ];
        {
            let mut t = tally.lock().unwrap();
            t.apply_event(&bound_pod_event("DELETED", "uid-old"));
            t.apply_event(&bound_pod_event("ADDED", "uid-new"));
        }
        *counts.live_victim_uid.lock().unwrap() = Some("uid-new".to_owned());

        let err = evict_victims(&client, &planned, &tally, "preemptor")
            .await
            .expect_err("a recreated victim must abort the eviction");

        assert!(
            format!("{err:#}").contains("recreated"),
            "unexpected error: {err:#}"
        );
        let stamped = counts.stamped_pods.lock().unwrap().clone();
        assert!(
            stamped.is_empty(),
            "the recreated pod must not be marked DisruptionTarget for a plan about its \
             predecessor: {stamped:?}"
        );
        let bodies = counts.delete_bodies.lock().unwrap().clone();
        assert!(
            bodies.is_empty(),
            "the 422 on the DisruptionTarget patch already proves the victim was recreated, so \
             nothing may be deleted, the stale victim or any later one: {bodies:?}"
        );
        assert_eq!(
            tally.lock().unwrap().tallied_uid("default", "victim"),
            Some("uid-new".to_owned()),
            "the recreated pod's reservation must survive the refused eviction"
        );
    }

    /// A victim whose UID the tally never learned: the apiserver refuses any stored UID against
    /// `preconditions.uid=""`, so sending it would abort every such eviction. The DELETE goes
    /// out unconditionally and the UID the apiserver reports for the deleted pod is what the
    /// bind waiter is registered with, so a same-name recreation cannot release it.
    #[tokio::test]
    async fn victim_with_unknown_uid_is_evicted_without_precondition_and_learns_its_uid() {
        let (client, counts) = spawn_bind_outcome_mock_server(201, "{}").await;
        *counts.live_victim_uid.lock().unwrap() = Some("uid-live".to_owned());
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));

        let evicted = evict_victims(
            &client,
            &[("default/victim".to_owned(), String::new())],
            &tally,
            "preemptor",
        )
        .await
        .expect("an unknown-UID victim must still be evictable");

        let bodies = counts.delete_bodies.lock().unwrap().clone();
        assert!(
            !bodies[0].contains("preconditions"),
            "an empty UID precondition always mismatches and would abort the eviction: {}",
            bodies[0]
        );
        assert_eq!(
            evicted,
            vec![("default/victim".to_owned(), "uid-live".to_owned())],
            "the waiter must be keyed to the incarnation actually deleted"
        );
    }

    #[tokio::test]
    async fn bind_rejected_as_already_assigned_is_treated_as_a_benign_no_op() {
        use std::sync::atomic::Ordering;

        // The exact 409 body the apiserver's own binding handler returns
        // when `spec.nodeName` is already set — see
        // `crates/apiserver/src/handlers/pods.rs`'s `bind_pod`.
        let (client, counts) = spawn_bind_outcome_mock_server(
            409,
            r#"{"kind":"Status","status":"Failure","message":"Pod \"web-0\" is already assigned to node \"worker-0\"","reason":"Conflict","code":409}"#,
        )
        .await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        // pick_node reads the node cache, not a live GET — seed it directly
        // with a single node, or pick_node would see zero candidates and
        // never even attempt the bind this test means to exercise.
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));

        handle_pod_event(bind_outcome_test_pod_event(), &client, &in_flight, &tally);
        wait_until(
            || counts.bind.load(Ordering::SeqCst) >= 1,
            "the bind attempt to reach the mock server",
        )
        .await;
        // Give a would-be PodScheduled patch or FailedScheduling event (the
        // bug this test guards against) time to fire against the mock
        // server before asserting they never did.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(
            counts.patch_status.load(Ordering::SeqCst),
            0,
            "a bind rejected because the pod is ALREADY correctly bound elsewhere must never \
             patch PodScheduled=False — the pod's containers are actually running fine, and \
             this exact patch is what corrupted a live conformance run's PodScheduled status"
        );
        assert_eq!(
            counts.event.load(Ordering::SeqCst),
            0,
            "a bind rejected as already-assigned must never emit a FailedScheduling (or any \
             other) event — nothing about this pod's scheduling actually failed"
        );
        assert_eq!(
            tally
                .lock()
                .expect("tally lock poisoned")
                .pods_on("worker-0")
                .len(),
            1,
            "the tally reservation pick_node made for this pod must survive an \
             already-assigned bind rejection — it is already correctly counting this pod's \
             real usage from the earlier, successful bind, so removing it here would \
             under-count worker-0's real usage"
        );
    }

    /// A deferred preemption plan decided for a pod that has since been deleted and
    /// recreated under the same name must not release the recreated pod's tally
    /// reservation when it gives up — releasing it would let another pod take the
    /// capacity the new pod's own scheduling attempt just reserved.
    #[tokio::test]
    async fn stale_deferred_plan_giving_up_keeps_recreated_pods_reservation() {
        let (client, _counts) = spawn_bind_outcome_mock_server(201, "{}").await;
        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        let pod_with_uid = |uid: &str| {
            let mut ev = bind_outcome_test_pod_event();
            ev["object"]["metadata"]["uid"] = json!(uid);
            needs_scheduling(&ev).expect("pending pod")
        };
        let old = pod_with_uid("uid-old");
        let new = pod_with_uid("uid-new");
        {
            let mut guard = tally.lock().expect("tally lock poisoned");
            guard.apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
            guard.assume(
                &new.namespace,
                &new.pod_name,
                &new.uid,
                "worker-0",
                0,
                new.requests.clone(),
                Vec::new(),
                std::collections::HashMap::new(),
                Vec::new(),
            );
        }

        attempt_deferred_bind(
            &client,
            &tally,
            &in_flight,
            old.clone(),
            "node-that-vanished".to_owned(),
        )
        .await;
        let on_worker = |tally: &Mutex<NodeTally>| {
            tally
                .lock()
                .expect("tally lock poisoned")
                .pods_on("worker-0")
                .len()
        };
        assert_eq!(
            on_worker(&tally),
            1,
            "a stale plan whose node vanished must not drop the recreated pod's reservation"
        );

        let tiny = json!({
            "type": "ADDED",
            "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "10m"}}}
        });
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&tiny);
        attempt_deferred_bind(&client, &tally, &in_flight, old, "worker-0".to_owned()).await;
        assert_eq!(
            on_worker(&tally),
            1,
            "a stale plan whose reservation no longer fits must not drop the recreated pod's \
             reservation"
        );
    }

    /// A bind decided for a pod that was deleted and recreated under the same name
    /// while the bind was in flight must (1) not be deduped against the recreated pod,
    /// so the new pod gets its own scheduling attempt, (2) carry its own UID so the
    /// apiserver can refuse a stale one, and (3) when refused as stale, never patch
    /// PodScheduled=False, emit FailedScheduling or release the predecessor's
    /// in-flight entry — all of which would now hit the healthy recreated pod.
    #[tokio::test]
    async fn stale_bind_for_recreated_pod_is_not_applied_to_the_new_pod() {
        use std::sync::atomic::Ordering;

        let (client, counts) = spawn_bind_outcome_mock_server(
            409,
            r#"{"kind":"Status","status":"Failure","message":"Operation cannot be fulfilled on pods \"web-0\": StorageError: invalid object, Code: 4, Key: /registry/pods/default/web-0, ResourceVersion: 0, AdditionalErrorMsg: Precondition failed: UID in precondition: uid-old, UID in object meta: uid-new","reason":"Conflict","code":409}"#,
        )
        .await;
        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
        in_flight
            .lock()
            .expect("in_flight lock poisoned")
            .insert(crate::in_flight_key("default", "web-0", "uid-old"));

        let mut recreated = bind_outcome_test_pod_event();
        recreated["object"]["metadata"]["uid"] = json!("uid-new");
        handle_pod_event(recreated, &client, &in_flight, &tally);
        wait_until(
            || counts.bind.load(Ordering::SeqCst) >= 1,
            "the recreated pod to get its own bind attempt while its predecessor's is in flight",
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let bodies = counts.bind_bodies.lock().unwrap().clone();
        assert!(
            bodies.iter().any(|b| b.contains(r#""uid":"uid-new""#)),
            "the bind must carry the scheduled pod's own UID so the apiserver can refuse a \
             stale one — got {bodies:?}"
        );
        assert_eq!(
            counts.patch_status.load(Ordering::SeqCst),
            0,
            "a stale-UID rejection must not patch PodScheduled=False onto the recreated pod"
        );
        assert_eq!(
            counts.event.load(Ordering::SeqCst),
            0,
            "a stale-UID rejection must not emit FailedScheduling for the recreated pod"
        );
        assert!(
            in_flight
                .lock()
                .expect("in_flight lock poisoned")
                .contains(&crate::in_flight_key("default", "web-0", "uid-old")),
            "finishing the recreated pod's attempt must not release its predecessor's \
             in-flight entry"
        );
    }

    #[tokio::test]
    async fn bind_rejected_for_another_reason_still_reports_failed_scheduling() {
        use std::sync::atomic::Ordering;

        // Regression guard for the SAME classification: a bind rejected for
        // any OTHER reason (here, a plain 500, not the "already assigned to
        // node" 409) must still be a genuine scheduling failure, exactly as
        // before `BindError::AlreadyAssigned` existed. Without this test, an
        // over-broadened classification could silently swallow a real
        // scheduling failure too.
        let (client, counts) = spawn_bind_outcome_mock_server(
            500,
            r#"{"kind":"Status","status":"Failure","message":"internal error","reason":"InternalError","code":500}"#,
        )
        .await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        // pick_node reads the node cache, not a live GET — seed it directly
        // with a single node, or pick_node would see zero candidates and
        // never even attempt the bind this test means to exercise.
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));

        handle_pod_event(bind_outcome_test_pod_event(), &client, &in_flight, &tally);
        wait_until(
            || counts.event.load(Ordering::SeqCst) >= 1,
            "the FailedScheduling event for a genuine bind failure",
        )
        .await;

        assert_eq!(
            counts.patch_status.load(Ordering::SeqCst),
            1,
            "a bind rejected for a genuine (non-already-assigned) reason must still patch \
             PodScheduled=False exactly as before — weakening this path for every OTHER bind \
             failure, not just the already-assigned no-op, would leave a truly unschedulable \
             pod's status stuck Pending forever"
        );
        assert_eq!(
            tally
                .lock()
                .expect("tally lock poisoned")
                .pods_on("worker-0")
                .len(),
            0,
            "a genuine bind failure must still roll back its tally reservation exactly as \
             before — otherwise worker-0's capacity accounting would overcount a pod that was \
             never actually bound"
        );
    }

    // stamp_selected_node_for_pvcs wiring — before this fix, u7s's scheduler
    // never stamped volume.kubernetes.io/selected-node on a pod's unbound
    // WaitForFirstConsumer PVCs at bind time, so external-provisioner (which
    // watches exactly that annotation to learn which node to provision a
    // topology-aware volume on) never saw any signal at all: the PVC stayed
    // Pending forever and the pod never left ContainerCreating. Drives
    // `handle_pod_event` itself (not a reimplementation of the bind-path
    // wiring) against a real in-process TLS mock server that also serves
    // PVC/StorageClass GETs, mirroring the bind-outcome tests above.

    /// What `spawn_volume_binding_mock_server` recorded: every PATCH's
    /// (path, body), and how many binds it saw — what the test below
    /// asserts on.
    #[derive(Default)]
    struct VolumeBindingRecorder {
        patches: std::sync::Mutex<Vec<(String, String)>>,
        bind_count: std::sync::atomic::AtomicUsize,
    }

    /// Spin up an in-process TLS mock server serving: two unbound PVCs,
    /// `data-pvc` (StorageClass `wfc-class`, WaitForFirstConsumer) and
    /// `cache-pvc` (StorageClass `immediate-class`, Immediate); those two
    /// StorageClasses' `volumeBindingMode`; and `POST .../binding` (counted,
    /// always 201 Created). Every PATCH is recorded (path + body) into the
    /// returned `VolumeBindingRecorder` rather than reasoned about here —
    /// the test itself decides which PATCHes should or should not exist.
    /// Node candidates come from the caller seeding `NodeTally` directly
    /// (`pick_node` reads the node cache, not a live GET), not from anything
    /// this server serves.
    async fn spawn_volume_binding_mock_server() -> (ApiClient, Arc<VolumeBindingRecorder>) {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let key = KeyPair::generate().expect("generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let cert = params.self_signed(&key).expect("self-sign cert");
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(key.serialize_der().into());

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        let recorder = Arc::new(VolumeBindingRecorder::default());
        let recorder_srv = recorder.clone();

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let recorder = recorder_srv.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 8192];
                    let mut total = 0usize;
                    let header_end = loop {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        total += n;
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let request_line = head.lines().next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    // Needed to read the full PATCH body below — the initial
                    // read above may have captured only the headers if the
                    // body arrived in a later TCP segment.
                    let content_length: usize = head
                        .lines()
                        .find_map(|l| {
                            let (name, value) = l.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while total < header_end + content_length {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        total += n;
                    }
                    let body_end = (header_end + content_length).min(total);
                    let request_body =
                        String::from_utf8_lossy(&buf[header_end..body_end]).to_string();

                    let (status_line, resp_body): (String, String) = if method == "GET"
                        && path == "/api/v1/namespaces/default/persistentvolumeclaims/data-pvc"
                    {
                        (
                            "200 OK".to_owned(),
                            json!({"metadata": {"annotations": {}}, "spec": {"storageClassName": "wfc-class"}})
                                .to_string(),
                        )
                    } else if method == "GET"
                        && path == "/api/v1/namespaces/default/persistentvolumeclaims/cache-pvc"
                    {
                        (
                            "200 OK".to_owned(),
                            json!({"metadata": {"annotations": {}}, "spec": {"storageClassName": "immediate-class"}})
                                .to_string(),
                        )
                    } else if method == "GET"
                        && path == "/apis/storage.k8s.io/v1/storageclasses/wfc-class"
                    {
                        (
                            "200 OK".to_owned(),
                            json!({"volumeBindingMode": "WaitForFirstConsumer"}).to_string(),
                        )
                    } else if method == "GET"
                        && path == "/apis/storage.k8s.io/v1/storageclasses/immediate-class"
                    {
                        (
                            "200 OK".to_owned(),
                            json!({"volumeBindingMode": "Immediate"}).to_string(),
                        )
                    } else if method == "PATCH" {
                        recorder
                            .patches
                            .lock()
                            .expect("recorder lock poisoned")
                            .push((path.clone(), request_body));
                        (
                            "200 OK".to_owned(),
                            r#"{"kind":"PersistentVolumeClaim"}"#.to_owned(),
                        )
                    } else if method == "POST" && path.ends_with("/binding") {
                        recorder.bind_count.fetch_add(1, Ordering::SeqCst);
                        ("201 Created".to_owned(), r#"{"kind":"Binding"}"#.to_owned())
                    } else {
                        (
                            "200 OK".to_owned(),
                            r#"{"kind":"Status","status":"Success"}"#.to_owned(),
                        )
                    };

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert_der).expect("add cert to root store");
        let client_config = crate::test_tls::client_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client = crate::fixed_client(
            tokio_rustls::TlsConnector::from(Arc::new(client_config)),
            format!("https://127.0.0.1:{port}"),
        );

        (client, recorder)
    }

    #[tokio::test]
    async fn bind_stamps_selected_node_on_unbound_wait_for_first_consumer_pvc_only() {
        use std::sync::atomic::Ordering;

        let (client, recorder) = spawn_volume_binding_mock_server().await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        // pick_node reads the node cache, not a live GET — seed it directly
        // with a single node, or pick_node would see zero candidates and
        // never bind this pod at all.
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));

        // web-0 references two PVCs directly: one whose StorageClass is
        // WaitForFirstConsumer (must be stamped once bound to worker-0), one
        // whose StorageClass is Immediate (must never be touched).
        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "data", "persistentVolumeClaim": {"claimName": "data-pvc"}},
                        {"name": "cache", "persistentVolumeClaim": {"claimName": "cache-pvc"}}
                    ]
                },
                "status": {}
            }
        });

        handle_pod_event(pod_event, &client, &in_flight, &tally);
        wait_until(
            || recorder.bind_count.load(Ordering::SeqCst) >= 1,
            "the pod bind to actually complete",
        )
        .await;
        // Give a spurious cache-pvc PATCH (the bug this test guards against)
        // time to land before asserting it never did.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let patches = recorder.patches.lock().expect("recorder lock poisoned");
        let data_pvc_patches: Vec<&(String, String)> = patches
            .iter()
            .filter(|(path, _)| path.ends_with("/persistentvolumeclaims/data-pvc"))
            .collect();
        let cache_pvc_patches: Vec<&(String, String)> = patches
            .iter()
            .filter(|(path, _)| path.ends_with("/persistentvolumeclaims/cache-pvc"))
            .collect();

        assert_eq!(
            data_pvc_patches.len(),
            1,
            "an unbound PVC whose StorageClass is WaitForFirstConsumer must be PATCHed exactly \
             once with the selected-node annotation at bind time — without this, \
             external-provisioner never learns which node to provision the volume on and the \
             PVC stays Pending forever"
        );
        assert!(
            data_pvc_patches[0]
                .1
                .contains(r#""volume.kubernetes.io/selected-node":"worker-0""#),
            "the PATCH body must set volume.kubernetes.io/selected-node to the bound node's \
             name; got {:?}",
            data_pvc_patches[0].1
        );
        assert!(
            cache_pvc_patches.is_empty(),
            "a PVC whose StorageClass is Immediate must never be stamped — it already has its \
             own non-topology-gated provisioning path, and stamping it anyway would just be a \
             dead write nothing ever reads"
        );
    }

    /// Spin up an in-process TLS mock server that answers the first
    /// `flip_after` `GET .../persistentvolumeclaims/prime-pvc` requests with
    /// a 404 (simulating the AnyVolumeDataSource populator race: the pod
    /// referencing it was just watched, but the PVC it names hasn't landed
    /// in the store yet) and every one after that with 200 (the PVC has now
    /// been created — unbound, backed by a StorageClass whose provisioner is
    /// a real CSI driver). `flip_after` set past any real test's attempt
    /// count (e.g. `usize::MAX`) reproduces the original always-404 mock —
    /// a PVC that truly never appears.
    ///
    /// Also answers the StorageClass GET the once-visible PVC's provisioner
    /// lookup needs, and `POST .../binding` with 201 Created while recording
    /// each bind's target node name (parsed from the request body) — so a
    /// caller can assert not just THAT a bind happened, but WHICH node it
    /// landed on. Everything else gets a bare 200 OK.
    async fn spawn_missing_referenced_pvc_mock_server(
        flip_after: usize,
    ) -> (
        ApiClient,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let (client, bind_count, bound_nodes, _, _) =
            spawn_counting_pvc_mock_server(flip_after).await;
        (client, bind_count, bound_nodes)
    }

    /// `spawn_missing_referenced_pvc_mock_server`, additionally returning the
    /// number of `PATCH .../status` requests (one per failed scheduling
    /// attempt) and `POST .../events` requests received.
    async fn spawn_counting_pvc_mock_server(
        flip_after: usize,
    ) -> (
        ApiClient,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let key = KeyPair::generate().expect("generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let cert = params.self_signed(&key).expect("self-sign cert");
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(key.serialize_der().into());

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        let bind_count = Arc::new(AtomicUsize::new(0));
        let bind_count_srv = bind_count.clone();
        let pvc_get_count = Arc::new(AtomicUsize::new(0));
        let pvc_get_count_srv = pvc_get_count.clone();
        let bound_nodes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bound_nodes_srv = bound_nodes.clone();
        let status_patches = Arc::new(AtomicUsize::new(0));
        let status_patches_srv = status_patches.clone();
        let event_posts = Arc::new(AtomicUsize::new(0));
        let event_posts_srv = event_posts.clone();

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let bind_count = bind_count_srv.clone();
                let pvc_get_count = pvc_get_count_srv.clone();
                let bound_nodes = bound_nodes_srv.clone();
                let status_patches = status_patches_srv.clone();
                let event_posts = event_posts_srv.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 8192];
                    let mut total = 0usize;
                    let header_end = loop {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        total += n;
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let request_line = head.lines().next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let content_length: usize = head
                        .lines()
                        .find_map(|l| {
                            let (name, value) = l.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while total < header_end + content_length {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        total += n;
                    }
                    let body_end = (header_end + content_length).min(total);
                    let request_body =
                        String::from_utf8_lossy(&buf[header_end..body_end]).to_string();

                    let (status_line, body): (String, String) = if method == "GET"
                        && path == "/api/v1/namespaces/default/persistentvolumeclaims/prime-pvc"
                    {
                        if pvc_get_count.fetch_add(1, Ordering::SeqCst) < flip_after {
                            (
                                "404 Not Found".to_owned(),
                                r#"{"kind":"Status","status":"Failure","code":404}"#.to_owned(),
                            )
                        } else {
                            (
                                "200 OK".to_owned(),
                                json!({
                                    "metadata": {"name": "prime-pvc", "namespace": "default"},
                                    "spec": {"storageClassName": "csi-hostpath-class"}
                                })
                                .to_string(),
                            )
                        }
                    } else if method == "GET"
                        && path == "/apis/storage.k8s.io/v1/storageclasses/csi-hostpath-class"
                    {
                        (
                            "200 OK".to_owned(),
                            json!({"provisioner": "csi-hostpath.csi.k8s.io"}).to_string(),
                        )
                    } else if method == "GET" && path == "/api/v1/namespaces/default/pods/web-0" {
                        // `redrive_pod`'s own single-pod GET, re-fetching
                        // web-0 exactly as it stood when deferred.
                        (
                            "200 OK".to_owned(),
                            json!({
                                "metadata": {"name": "web-0", "namespace": "default"},
                                "spec": {
                                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                                    "volumes": [
                                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                                    ]
                                },
                                "status": {}
                            })
                            .to_string(),
                        )
                    } else if method == "GET" && path == RESYNC_PODS_PATH {
                        // Replays web-0's still-unscheduled pod object exactly
                        // as `run_resync_loop` would fetch it fresh from the
                        // store — the caller relies on this to redrive the
                        // pod deferred earlier via the resync path.
                        (
                            "200 OK".to_owned(),
                            json!({
                                "items": [{
                                    "metadata": {"name": "web-0", "namespace": "default"},
                                    "spec": {
                                        "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                                        "volumes": [
                                            {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                                        ]
                                    },
                                    "status": {}
                                }]
                            })
                            .to_string(),
                        )
                    } else if method == "POST" && path.ends_with("/binding") {
                        bind_count.fetch_add(1, Ordering::SeqCst);
                        let target: serde_json::Value =
                            serde_json::from_str(&request_body).unwrap_or_default();
                        let node = target["target"]["name"].as_str().unwrap_or("").to_owned();
                        bound_nodes
                            .lock()
                            .expect("bound_nodes lock poisoned")
                            .push(node);
                        ("201 Created".to_owned(), r#"{"kind":"Binding"}"#.to_owned())
                    } else {
                        if method == "PATCH" && path.ends_with("/status") {
                            status_patches.fetch_add(1, Ordering::SeqCst);
                        } else if method == "POST" && path.ends_with("/events") {
                            event_posts.fetch_add(1, Ordering::SeqCst);
                        }
                        (
                            "200 OK".to_owned(),
                            r#"{"kind":"Status","status":"Success"}"#.to_owned(),
                        )
                    };

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert_der).expect("add cert to root store");
        let client_config = crate::test_tls::client_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client = crate::fixed_client(
            tokio_rustls::TlsConnector::from(Arc::new(client_config)),
            format!("https://127.0.0.1:{port}"),
        );

        (client, bind_count, bound_nodes, status_patches, event_posts)
    }

    #[tokio::test]
    async fn pod_is_never_bound_while_its_own_referenced_pvc_still_404s() {
        use std::sync::atomic::Ordering;

        // Regression for the AnyVolumeDataSource populate-pod hang: the
        // populator creates the PVC and the pod that mounts it back-to-back,
        // so the scheduler can observe the pod's ADDED watch event before its
        // own just-created PVC is visible to a live GET. Before this fix,
        // that 404 made `fetch_unbound_csi_pvc_drivers` (and the other three
        // PVC-derived predicates) silently see an EMPTY constraint for
        // prime-pvc, so `pick_node` bound the pod to worker-0 as if it had no
        // CSI driver requirement at all — exactly how the real conformance
        // run landed the populate-pod on a node lacking the csi-hostpath
        // driver.
        //
        // The PVC GET flips from 404 to 200 after 2 attempts — the mock's
        // stand-in for the populator's own create eventually landing —
        // proving out the second half of this regression: a deferred pod
        // must not just stay unbound while its PVC is still missing, it must
        // actually recover and bind once the PVC exists. A bug that
        // permanently dropped this pod from resync (e.g. a
        // `pods_needing_resync` filter regression) would leave `bind_count`
        // at 0 forever and this test would time out instead of passing.
        let (client, bind_count, bound_nodes) = spawn_missing_referenced_pvc_mock_server(2).await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        {
            let mut guard = tally.lock().expect("tally lock poisoned");
            guard.apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
            // A second node that DOES register the CSI driver the eventually-
            // visible PVC needs — the exact real-world shape this bug hangs
            // on: a single-replica CSI driver StatefulSet, so only ONE of the
            // rig's nodes has a CSINode entry for it. If the fix regressed
            // back to ignoring `unbound_csi_pvc_drivers` on retry, pick_node
            // would once again treat both nodes as equally eligible and
            // could land back on worker-0 — the node without the driver.
            guard.apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-1"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
            guard.apply_csi_node_event(&json!({
                "type": "ADDED",
                "object": {
                    "metadata": {"name": "worker-1"},
                    "spec": {"drivers": [{"name": "csi-hostpath.csi.k8s.io"}]}
                }
            }));
            guard.apply_csi_driver_event(&json!({
                "type": "ADDED",
                "object": {
                    "metadata": {"name": "csi-hostpath.csi.k8s.io"},
                    "spec": {"preventPodSchedulingIfMissing": true}
                }
            }));
        }

        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                    ]
                },
                "status": {}
            }
        });

        handle_pod_event(pod_event, &client, &in_flight, &tally);
        wait_until(
            || {
                in_flight
                    .lock()
                    .expect("in_flight lock poisoned")
                    .is_empty()
            },
            "the deferred scheduling attempt to release its in_flight dedup key",
        )
        .await;
        // Give a would-be (buggy) bind time to reach the mock server before
        // asserting it never did.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(
            bind_count.load(Ordering::SeqCst),
            0,
            "a pod must never be bound while a PVC its OWN spec.volumes directly references is \
             still absent from a live GET — that absence is (almost always) the populator's \
             creation race, not a truly deleted PVC, and binding anyway throws away the CSI \
             topology constraint that PVC was about to carry"
        );
        assert_eq!(
            tally
                .lock()
                .expect("tally lock poisoned")
                .pods_on("worker-0")
                .len(),
            0,
            "worker-0 must not carry a tallied reservation for a pod that was never actually \
             bound to it"
        );

        // Drive the deferred pod's retry via the same periodic resync loop
        // production uses, on a millisecond-scale interval so this test
        // doesn't need to wait out the real 30s RESYNC_INTERVAL — mirrors
        // `resync_loop_gates_on_node_cache_synced`'s own pattern for driving
        // `run_resync_loop` directly in a test.
        let (_node_cache_synced_tx, node_cache_synced_rx) = tokio::sync::watch::channel(true);
        tokio::spawn(run_resync_loop(
            client.clone(),
            in_flight.clone(),
            tally.clone(),
            node_cache_synced_rx,
            std::time::Duration::from_millis(10),
        ));

        wait_until(
            || bind_count.load(Ordering::SeqCst) >= 1,
            "the deferred pod to actually bind once its PVC becomes visible — if the resync \
             loop dropped it instead of retrying, bind_count would stay 0 forever and this \
             wait would time out",
        )
        .await;

        // The mock's RESYNC_PODS_PATH response always replays web-0 as still
        // unscheduled (it doesn't model the bind sticking), so the resync
        // loop may fire more than one successful bind attempt before this
        // assertion runs — harmless for what this test cares about: EVERY
        // one of them must land on worker-1, never worker-0.
        let bound = bound_nodes
            .lock()
            .expect("bound_nodes lock poisoned")
            .clone();
        assert!(
            !bound.is_empty() && bound.iter().all(|n| n == "worker-1"),
            "the pod must bind to worker-1 — the only node whose CSINode registers the \
             csi-hostpath driver its now-visible PVC needs — never worker-0, which has no \
             CSINode entry for it at all; got {bound:?}"
        );
    }

    /// Regression for the other half of the PVC-add re-drive fix: before it,
    /// a PVC ADDED event never re-triggered scheduling of a pod deferred on
    /// it — only the 30s periodic resync did (`crates/scheduler/src/lib.rs`'s
    /// `apply_pvc_event`, pre-fix, only ever mutated the PVC cache). This
    /// drives `redrive_pod` — what `run_pvc_watch_loop` calls the instant
    /// `NodeTally::apply_pvc_event` reports a waiter for the PVC that just
    /// appeared — directly, with NO resync loop running at all, so a
    /// regression that dropped the pod back to resync-only recovery would
    /// leave `bind_count` at 0 forever here (this test would time out)
    /// instead of passing.
    #[tokio::test]
    async fn redrive_pod_binds_the_deferred_pod_once_its_pvc_appears() {
        use std::sync::atomic::Ordering;

        let (client, bind_count, bound_nodes) = spawn_missing_referenced_pvc_mock_server(1).await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        {
            let mut guard = tally.lock().expect("tally lock poisoned");
            guard.apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));
            guard.apply_csi_node_event(&json!({
                "type": "ADDED",
                "object": {
                    "metadata": {"name": "worker-0"},
                    "spec": {"drivers": [{"name": "csi-hostpath.csi.k8s.io"}]}
                }
            }));
        }

        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                    ]
                },
                "status": {}
            }
        });

        handle_pod_event(pod_event, &client, &in_flight, &tally);
        wait_until(
            || {
                in_flight
                    .lock()
                    .expect("in_flight lock poisoned")
                    .is_empty()
            },
            "the deferred scheduling attempt to release its in_flight dedup key",
        )
        .await;
        assert_eq!(
            bind_count.load(Ordering::SeqCst),
            0,
            "the pod must still be deferred (PVC still 404s) before redrive_pod is ever called"
        );

        redrive_pod("default/web-0", &client, &in_flight, &tally).await;

        wait_until(
            || bind_count.load(Ordering::SeqCst) >= 1,
            "redrive_pod's own live GET + resubmission through handle_pod_event to actually \
             bind the pod once its PVC exists — a regression that only released in_flight (or \
             only refreshed the cache) without re-attempting scheduling would leave this at 0 \
             forever",
        )
        .await;

        assert_eq!(
            bound_nodes
                .lock()
                .expect("bound_nodes lock poisoned")
                .as_slice(),
            ["worker-0"],
            "the redriven attempt must bind to worker-0 — the only node, which does register \
             the driver its now-visible PVC needs"
        );
    }

    /// A pod that failed for lack of node capacity must bind as soon as a node
    /// event makes room — via `run_requeue_loop` with no resync tick running —
    /// not up to RESYNC_INTERVAL later (the 30s stall seen when a conformance
    /// spec labels a node and expects prompt scheduling).
    #[tokio::test]
    async fn node_change_requeues_pending_pod_without_waiting_for_the_resync_tick() {
        use std::sync::atomic::Ordering;

        let (client, bind_count, bound_nodes) = spawn_missing_referenced_pvc_mock_server(0).await;
        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        let node_event = |cpu: &str| {
            json!({
                "type": "MODIFIED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": cpu}}}
            })
        };
        {
            let mut guard = tally.lock().expect("tally lock poisoned");
            guard.apply_node_event(&node_event("50m"));
            guard.apply_csi_node_event(&json!({
                "type": "ADDED",
                "object": {
                    "metadata": {"name": "worker-0"},
                    "spec": {"drivers": [{"name": "csi-hostpath.csi.k8s.io"}]}
                }
            }));
        }

        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                    ]
                },
                "status": {}
            }
        });
        handle_pod_event(pod_event, &client, &in_flight, &tally);
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            bind_count.load(Ordering::SeqCst),
            0,
            "the only node lacks the capacity, so the pod must stay pending"
        );

        let requeue = Arc::new(tokio::sync::Notify::new());
        let (_synced_tx, synced_rx) = tokio::sync::watch::channel(true);
        tokio::spawn(run_requeue_loop(
            client.clone(),
            in_flight.clone(),
            tally.clone(),
            synced_rx,
            requeue.clone(),
        ));
        let changed = tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&node_event("1000m"));
        assert!(changed);
        requeue.notify_one();

        wait_until(
            || bind_count.load(Ordering::SeqCst) >= 1,
            "the pending pod to bind right after the node event, with no resync loop running",
        )
        .await;
        assert_eq!(
            bound_nodes
                .lock()
                .expect("bound_nodes lock poisoned")
                .as_slice(),
            ["worker-0"]
        );
    }

    type PendingFixture = (
        ApiClient,
        Arc<Mutex<HashSet<String>>>,
        Arc<Mutex<NodeTally>>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    );

    fn worker_node_event(cpu: &str) -> serde_json::Value {
        json!({
            "type": "MODIFIED",
            "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": cpu}}}
        })
    }

    /// A pod that has already failed once for lack of CPU on its only node:
    /// returns after the first FailedScheduling Event landed, plus the
    /// (bind, status-patch, event) request counters.
    async fn pod_failed_once_for_cpu() -> PendingFixture {
        use std::sync::atomic::Ordering;

        let (client, bind_count, _bound, patches, events) = spawn_counting_pvc_mock_server(0).await;
        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        {
            let mut guard = tally.lock().expect("tally lock poisoned");
            guard.apply_node_event(&worker_node_event("50m"));
            guard.apply_csi_node_event(&json!({
                "type": "ADDED",
                "object": {
                    "metadata": {"name": "worker-0"},
                    "spec": {"drivers": [{"name": "csi-hostpath.csi.k8s.io"}]}
                }
            }));
        }
        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                    ]
                },
                "status": {}
            }
        });
        handle_pod_event(pod_event, &client, &in_flight, &tally);
        wait_until(
            || events.load(Ordering::SeqCst) >= 1,
            "the first FailedScheduling event",
        )
        .await;
        (client, in_flight, tally, bind_count, patches, events)
    }

    /// Under PV/PVC churn every event wakes the requeue loop; without a
    /// per-pod backoff each wake re-attempts the pod (a status PATCH and a
    /// FailedScheduling Event POST each time), hammering a 1 vCPU apiserver.
    #[tokio::test]
    async fn event_burst_attempts_unschedulable_pod_at_most_twice_and_posts_one_event() {
        use std::sync::atomic::Ordering;

        let (client, in_flight, tally, _bind, patches, events) = pod_failed_once_for_cpu().await;
        let requeue = Arc::new(tokio::sync::Notify::new());
        let (_synced_tx, synced_rx) = tokio::sync::watch::channel(true);
        tokio::spawn(run_requeue_loop(
            client,
            in_flight,
            tally,
            synced_rx,
            requeue.clone(),
        ));
        for _ in 0..50 {
            requeue.notify_one();
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;

        let attempts = patches.load(Ordering::SeqCst);
        assert!(
            attempts <= 2,
            "50 events inside ~1s must cost at most the first attempt plus one post-backoff \
             retry, got {attempts} attempts"
        );
        assert_eq!(
            events.load(Ordering::SeqCst),
            1,
            "an unchanged failure message must not be re-posted as a new Event inside the \
             repeat window"
        );
    }

    /// A pod backing off must not be stranded until the 30s resync: a node
    /// change after its backoff expired binds it on the very next pass.
    #[tokio::test]
    async fn node_change_after_backoff_expiry_binds_promptly() {
        use std::sync::atomic::Ordering;

        let (client, in_flight, tally, bind_count, _patches, _events) =
            pod_failed_once_for_cpu().await;
        let requeue = Arc::new(tokio::sync::Notify::new());
        let (_synced_tx, synced_rx) = tokio::sync::watch::channel(true);
        tokio::spawn(run_requeue_loop(
            client,
            in_flight,
            tally.clone(),
            synced_rx,
            requeue.clone(),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        assert!(tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&worker_node_event("1000m")));
        let changed_at = std::time::Instant::now();
        requeue.notify_one();
        wait_until(
            || bind_count.load(Ordering::SeqCst) >= 1,
            "the pod to bind after the node change once its backoff expired",
        )
        .await;
        assert!(
            changed_at.elapsed() < std::time::Duration::from_millis(600),
            "a post-backoff node change must bind within the debounce, not wait on a timer"
        );
    }

    /// With no event after the one that started the pass, the self re-wake
    /// timer alone must re-attempt a backed-off pod once its backoff expires.
    #[tokio::test]
    async fn backed_off_pod_is_retried_by_the_rearm_timer_without_further_events() {
        use std::sync::atomic::Ordering;

        let (client, in_flight, tally, bind_count, _patches, _events) =
            pod_failed_once_for_cpu().await;
        assert!(tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&worker_node_event("1000m")));
        let requeue = Arc::new(tokio::sync::Notify::new());
        let (_synced_tx, synced_rx) = tokio::sync::watch::channel(true);
        tokio::spawn(run_requeue_loop(
            client,
            in_flight,
            tally,
            synced_rx,
            requeue.clone(),
        ));
        requeue.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(
            bind_count.load(Ordering::SeqCst),
            0,
            "the pass must skip the pod while it is still inside its backoff"
        );
        wait_until(
            || bind_count.load(Ordering::SeqCst) >= 1,
            "the rearm timer to re-attempt the pod after its backoff expired",
        )
        .await;
    }

    #[test]
    fn failure_backoff_doubles_to_cap_and_clears_on_bind() {
        use std::time::{Duration, Instant};
        let mut b = crate::FailureBackoff::default();
        let t0 = Instant::now();
        b.record_failure("default/p", "u1", "m", t0);
        let left = |b: &crate::FailureBackoff, at: Duration| {
            b.backed_off(t0 + at).into_iter().next().map(|(_, l)| l)
        };
        assert!(left(&b, Duration::from_millis(999)).is_some());
        assert!(
            left(&b, Duration::from_secs(1)).is_none(),
            "initial backoff is 1s"
        );
        b.record_failure("default/p", "u1", "m", t0);
        assert!(
            left(&b, Duration::from_millis(1999)).is_some(),
            "second failure doubles to 2s"
        );
        for _ in 0..10 {
            b.record_failure("default/p", "u1", "m", t0);
        }
        assert!(left(&b, Duration::from_millis(9999)).is_some());
        assert!(
            left(&b, Duration::from_secs(10)).is_none(),
            "backoff is capped at 10s"
        );
        b.clear("default/p", "");
        assert!(
            b.backed_off(t0).is_empty(),
            "a bound or deleted pod must not stay backed off"
        );
    }

    #[test]
    fn failure_event_repeats_only_on_new_message_or_after_window() {
        use std::time::{Duration, Instant};
        let mut b = crate::FailureBackoff::default();
        let t0 = Instant::now();
        assert!(b.record_failure("default/p", "u1", "no fit", t0));
        assert!(
            !b.record_failure("default/p", "u1", "no fit", t0 + Duration::from_secs(30)),
            "identical message inside the window is suppressed"
        );
        assert!(
            b.record_failure("default/p", "u1", "taint", t0 + Duration::from_secs(31)),
            "a changed reason must be reported immediately"
        );
        assert!(
            b.record_failure("default/p", "u1", "taint", t0 + Duration::from_secs(91)),
            "an unchanged failure is re-announced once the 60s window passes"
        );
    }

    #[test]
    fn pod_deletion_clears_failure_state() {
        use std::time::Instant;
        let mut tally = NodeTally::default();
        tally
            .failures
            .record_failure("default/web-0", "u1", "m", Instant::now());
        tally.apply_event(&json!({
            "type": "DELETED",
            "object": {"metadata": {"name": "web-0", "namespace": "default"}}
        }));
        assert!(
            tally.failures.backed_off(Instant::now()).is_empty(),
            "failure state must not outlive the pod"
        );
    }

    #[test]
    fn replay_swap_prunes_failure_state_of_pods_deleted_while_disconnected() {
        use std::time::Instant;
        let mut live = NodeTally::default();
        for (key, uid) in [("default/gone", "u-gone"), ("default/kept", "u-kept")] {
            live.failures.record_failure(key, uid, "m", Instant::now());
        }
        let replay = [json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "kept", "namespace": "default", "uid": "u-kept"},
                "spec": {"nodeName": ""}
            }
        })];
        let unscheduled = crate::unscheduled_pod_uids(replay.iter().map(|e| &e["object"]));
        let _ = live.replace_pods(&mut NodeTally::default(), &unscheduled);
        let left: Vec<String> = live
            .failures
            .backed_off(Instant::now())
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(
            left,
            ["default/kept/u-kept"],
            "a pod deleted while the watch was down must not leave backoff state behind forever"
        );
    }

    #[test]
    fn recreated_pod_does_not_inherit_a_stale_failure_entry() {
        use std::time::Instant;
        let mut b = crate::FailureBackoff::default();
        let t0 = Instant::now();
        assert!(b.record_failure("default/web-0", "old", "no fit", t0));
        b.clear("default/web-0", "");
        // The deleted pod's in-flight attempt finishes after the DELETED echo.
        b.record_failure("default/web-0", "old", "no fit", t0);
        assert!(
            b.record_failure("default/web-0", "new", "no fit", t0),
            "the recreated pod's first FailedScheduling Event must not be swallowed by its \
             predecessor's dedupe window"
        );
        let left = b.backed_off(t0);
        assert_eq!(left.len(), 1);
        assert_eq!(
            left[0].1,
            std::time::Duration::from_secs(1),
            "the recreated pod starts at the initial backoff, not its predecessor's count"
        );
    }

    #[test]
    fn retain_pending_drops_entry_of_recreated_pod_uid() {
        use std::time::Instant;
        let mut b = crate::FailureBackoff::default();
        b.record_failure("default/web-0", "old", "m", Instant::now());
        let pending =
            std::collections::HashSet::from([("default/web-0".to_owned(), "new".to_owned())]);
        b.retain_pending(&pending);
        assert!(
            b.backed_off(Instant::now()).is_empty(),
            "a list showing a different UID under the same key means the tracked pod is gone"
        );
    }

    /// A PVC ADDED through the real watch loop must wake the requeue pass —
    /// a dropped notify would leave a pod waiting on its volume until the
    /// 30s resync.
    #[tokio::test]
    async fn pvc_added_through_watch_loop_wakes_requeue() {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let key = KeyPair::generate().expect("generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let cert = params.self_signed(&key).expect("self-sign cert");
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(key.serialize_der().into());
        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut tls) = acceptor.accept(tcp).await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            let mut total = 0usize;
            loop {
                let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                total += n;
                if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let _ = tls
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await;
            let events = [
                json!({"type": "BOOKMARK", "object": {"kind": "PersistentVolumeClaim",
                    "metadata": {"resourceVersion": "1",
                        "annotations": {"k8s.io/initial-events-end": "true"}}}}),
                json!({"type": "ADDED", "object": {
                    "metadata": {"name": "data", "namespace": "default"},
                    "spec": {"storageClassName": "csi-hostpath-class"}}}),
            ];
            for (i, event) in events.iter().enumerate() {
                if i > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
                let mut line = event.to_string();
                line.push('\n');
                let chunk = format!("{:x}\r\n{line}\r\n", line.len());
                let _ = tls.write_all(chunk.as_bytes()).await;
                let _ = tls.flush().await;
            }
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        });

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert_der).expect("add cert to root store");
        let client_config = crate::test_tls::client_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client = crate::fixed_client(
            tokio_rustls::TlsConnector::from(Arc::new(client_config)),
            format!("https://127.0.0.1:{port}"),
        );

        let requeue = Arc::new(tokio::sync::Notify::new());
        let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(false);
        tokio::spawn(run_pvc_watch_loop(
            client,
            Arc::new(Mutex::new(NodeTally::default())),
            Arc::new(Mutex::new(HashSet::new())),
            ready_tx,
            requeue.clone(),
        ));
        ready_rx
            .wait_for(|ready| *ready)
            .await
            .expect("pvc cache to sync");
        // Drain the permit the initial sync stored, so only the live ADDED
        // can satisfy the wait below.
        requeue.notified().await;
        tokio::time::timeout(std::time::Duration::from_secs(2), requeue.notified())
            .await
            .expect("a live PVC ADDED must wake the requeue loop");
    }

    /// Spin up an in-process TLS mock server for a PVC that NEVER appears
    /// (a typo'd `claimName`, one deleted out from under the pod, ...) —
    /// unlike `spawn_missing_referenced_pvc_mock_server`, this always 404s
    /// the PVC GET. Captures every `PATCH .../status` and
    /// `POST .../events` request body, so a test can assert on the
    /// FailedScheduling event and PodScheduled=False condition the
    /// missing-PVC branch must emit for this case.
    async fn spawn_permanently_missing_pvc_mock_server(
    ) -> (ApiClient, Arc<Mutex<Vec<String>>>, Arc<Mutex<Vec<String>>>) {
        use rcgen::{CertificateParams, KeyPair, SanType};
        use rustls::pki_types::PrivateKeyDer;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let key = KeyPair::generate().expect("generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = vec![SanType::IpAddress("127.0.0.1".parse().expect("parse IP"))];
        let cert = params.self_signed(&key).expect("self-sign cert");
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(key.serialize_der().into());

        let server_config = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key_der)
            .expect("server TLS config");
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let port = listener.local_addr().unwrap().port();

        let status_patches: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let status_patches_srv = status_patches.clone();
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_srv = events.clone();

        tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let status_patches = status_patches_srv.clone();
                let events = events_srv.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 8192];
                    let mut total = 0usize;
                    let header_end = loop {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        total += n;
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let request_line = head.lines().next().unwrap_or("");
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let content_length: usize = head
                        .lines()
                        .find_map(|l| {
                            let (name, value) = l.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while total < header_end + content_length {
                        let n = tls.read(&mut buf[total..]).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        total += n;
                    }
                    let body_end = (header_end + content_length).min(total);
                    let request_body =
                        String::from_utf8_lossy(&buf[header_end..body_end]).to_string();

                    let (status_line, body): (String, String) = if method == "GET"
                        && path == "/api/v1/namespaces/default/persistentvolumeclaims/prime-pvc"
                    {
                        (
                            "404 Not Found".to_owned(),
                            r#"{"kind":"Status","status":"Failure","code":404}"#.to_owned(),
                        )
                    } else if method == "PATCH" && path.ends_with("/status") {
                        status_patches
                            .lock()
                            .expect("status_patches lock poisoned")
                            .push(request_body);
                        ("200 OK".to_owned(), r#"{"kind":"Pod"}"#.to_owned())
                    } else if method == "POST" && path.ends_with("/events") {
                        events
                            .lock()
                            .expect("events lock poisoned")
                            .push(request_body);
                        ("201 Created".to_owned(), r#"{"kind":"Event"}"#.to_owned())
                    } else {
                        (
                            "200 OK".to_owned(),
                            r#"{"kind":"Status","status":"Success"}"#.to_owned(),
                        )
                    };

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.flush().await;
                });
            }
        });

        let mut root_store = rustls::RootCertStore::empty();
        root_store.add(cert_der).expect("add cert to root store");
        let client_config = crate::test_tls::client_builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let client = crate::fixed_client(
            tokio_rustls::TlsConnector::from(Arc::new(client_config)),
            format!("https://127.0.0.1:{port}"),
        );

        (client, status_patches, events)
    }

    /// Upstream visibility for a PVC that never appears at all (typo'd
    /// `claimName`, deleted out from under the pod, wrong namespace, ...) —
    /// before this fix, the missing-PVC branch left such a pod silently
    /// Pending forever with nothing but an `info!` log line nobody outside
    /// this process ever sees. Matches upstream kube-scheduler: a
    /// FailedScheduling Event AND a PodScheduled=False/Unschedulable status
    /// condition, both carrying the exact
    /// `persistentvolumeclaim "<name>" not found` message a client (or a
    /// conformance test's condition-message assertion) would look for.
    #[tokio::test]
    async fn missing_pvc_branch_emits_failed_scheduling_event_and_condition() {
        let (client, status_patches, events) = spawn_permanently_missing_pvc_mock_server().await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));

        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                    ]
                },
                "status": {}
            }
        });

        handle_pod_event(pod_event, &client, &in_flight, &tally);
        wait_until(
            || !events.lock().expect("events lock poisoned").is_empty(),
            "a FailedScheduling event to be posted for a pod whose referenced PVC never appears",
        )
        .await;

        let events = events.lock().expect("events lock poisoned").clone();
        assert!(
            events
                .iter()
                .any(|e| e.contains(r#""reason":"FailedScheduling""#)
                    && e.contains(r#""message":"persistentvolumeclaim \"prime-pvc\" not found""#)),
            "expected a FailedScheduling event carrying the exact \
             persistentvolumeclaim \"prime-pvc\" not found message; got {events:?}"
        );

        let patches = status_patches
            .lock()
            .expect("status_patches lock poisoned")
            .clone();
        assert!(
            patches.iter().any(|p| {
                p.contains(r#""type":"PodScheduled""#)
                    && p.contains(r#""status":"False""#)
                    && p.contains(r#""reason":"Unschedulable""#)
                    && p.contains(r#""message":"persistentvolumeclaim \"prime-pvc\" not found""#)
            }),
            "expected a PodScheduled=False/Unschedulable status patch carrying the exact \
             persistentvolumeclaim \"prime-pvc\" not found message; got {patches:?}"
        );
    }

    /// `PvcWaiters::register` used to push unconditionally: the missing-PVC
    /// branch releases `in_flight` on every defer (unlike the preemption
    /// Deferred path, which keeps the key in `in_flight` so its own waiter
    /// registers exactly once), so a permanently-missing PVC got this same
    /// pod key re-registered every RESYNC_INTERVAL — an unbounded leak for
    /// any typo'd `claimName` or PVC deleted out from under a pod and never
    /// recreated. This drives several resync ticks against the same
    /// permanently-missing PVC and checks the waiter set still holds exactly
    /// one entry, then registers once more and checks the pod's own
    /// deletion drops it to zero. A revert of either the set-semantics fix
    /// or the delete-cleanup hook makes this fail: the count would grow with
    /// every tick, or the deleted pod's entry would still be handed back.
    #[tokio::test]
    async fn missing_pvc_waiter_holds_one_entry_per_pod_across_repeated_resync_ticks_and_drops_on_pod_delete(
    ) {
        let (client, _status_patches, _events) = spawn_permanently_missing_pvc_mock_server().await;

        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let tally: Arc<Mutex<NodeTally>> = Arc::new(Mutex::new(NodeTally::default()));
        tally
            .lock()
            .expect("tally lock poisoned")
            .apply_node_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "worker-0"}, "status": {"allocatable": {"cpu": "1000m"}}}
            }));

        let pod_event = json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": "web-0", "namespace": "default"},
                "spec": {
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}],
                    "volumes": [
                        {"name": "target", "persistentVolumeClaim": {"claimName": "prime-pvc"}}
                    ]
                },
                "status": {}
            }
        });

        // Several resync ticks against the same permanently-missing PVC —
        // exactly what production's 30s RESYNC_INTERVAL loop does forever
        // for a pod stuck this way.
        for _ in 0..5 {
            handle_pod_event(pod_event.clone(), &client, &in_flight, &tally);
            wait_until(
                || {
                    in_flight
                        .lock()
                        .expect("in_flight lock poisoned")
                        .is_empty()
                },
                "each repeated defer to release its in_flight dedup key before the next tick",
            )
            .await;
        }

        let ready = tally
            .lock()
            .expect("tally lock poisoned")
            .apply_pvc_event(&json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "prime-pvc", "namespace": "default"}, "spec": {}}
            }));
        assert_eq!(
            ready,
            vec!["default/web-0".to_owned()],
            "5 resync ticks against the same permanently-missing PVC must leave exactly one \
             waiter entry for the pod, not one per tick — got {ready:?}"
        );

        // Register the waiter again, then delete the pod — its own entry
        // must be dropped, or it would sit here forever waiting on a PVC it
        // can never actually use once the pod referencing it is gone.
        handle_pod_event(pod_event.clone(), &client, &in_flight, &tally);
        wait_until(
            || {
                in_flight
                    .lock()
                    .expect("in_flight lock poisoned")
                    .is_empty()
            },
            "the defer to release its in_flight dedup key before the pod is deleted",
        )
        .await;

        handle_pod_event(
            json!({
                "type": "DELETED",
                "object": {
                    "metadata": {"name": "web-0", "namespace": "default"},
                    "spec": {},
                    "status": {}
                }
            }),
            &client,
            &in_flight,
            &tally,
        );

        let ready_after_delete = tally.lock().expect("tally lock poisoned").apply_pvc_event(
            &json!({
                "type": "ADDED",
                "object": {"metadata": {"name": "prime-pvc", "namespace": "default"}, "spec": {}}
            }),
        );
        assert!(
            ready_after_delete.is_empty(),
            "a deleted pod's waiter must not linger — resolving its PVC afterward must not \
             hand back a pod key that no longer exists; got {ready_after_delete:?}"
        );
    }

    fn replay_pod_event(name: &str, node: &str) -> serde_json::Value {
        json!({
            "type": "ADDED",
            "object": {
                "metadata": {"name": name, "namespace": "default"},
                "spec": {
                    "nodeName": node,
                    "containers": [{"resources": {"requests": {"cpu": "100m"}}}]
                },
                "status": {}
            }
        })
    }

    fn end_bookmark() -> serde_json::Value {
        json!({
            "type": "BOOKMARK",
            "object": {"metadata": {"annotations": {"k8s.io/initial-events-end": "true"}}}
        })
    }

    /// A pod seen mid-replay must not reach scheduling before the pod
    /// watch's own bookmark: capacity, affinity and preemption read the pod
    /// cache, which is only complete then. Deciding earlier packs a node that
    /// the not-yet-replayed pods already fill.
    #[test]
    fn pending_pod_seen_mid_replay_is_held_until_the_pod_bookmark() {
        let live = Mutex::new(NodeTally::default());
        let mut replay = PodReplay::default();

        let pending = replay_pod_event("pending", "");
        let step = replay.absorb(pending.clone(), &live);
        assert!(
            matches!(step, PodReplayStep::Deferred),
            "a pending pod mid-replay must be held back, not handed to scheduling"
        );
        replay.absorb(replay_pod_event("bound", "node-a"), &live);

        let step = replay.absorb(end_bookmark(), &live);
        let PodReplayStep::Synced { deferred, .. } = step else {
            panic!("the bookmark must complete the replay");
        };
        assert_eq!(
            deferred[0], pending,
            "held pods are released in arrival order"
        );
        assert_eq!(
            live.lock().unwrap().pods_on("node-a").len(),
            1,
            "the replayed bound pod must be in the pod cache before any held pod is decided"
        );
        assert!(
            matches!(
                replay.absorb(replay_pod_event("later", ""), &live),
                PodReplayStep::Live(_)
            ),
            "after the bookmark events flow straight through"
        );
    }

    /// On reconnect the live pod cache must keep its previous complete state
    /// until the new replay finishes: a decision racing the relist must never
    /// see an empty or partial pod set, and a pod deleted while disconnected
    /// must still vanish at the swap.
    #[test]
    fn pod_cache_reader_sees_old_state_during_reconnect_replay_then_the_new_one() {
        let live = Mutex::new(NodeTally::default());
        let mut first = PodReplay::default();
        first.absorb(replay_pod_event("old-a", "node-a"), &live);
        first.absorb(replay_pod_event("gone", "node-a"), &live);
        first.absorb(end_bookmark(), &live);
        assert_eq!(live.lock().unwrap().pods_on("node-a").len(), 2);

        let mut second = PodReplay::default();
        second.absorb(replay_pod_event("old-a", "node-a"), &live);
        assert_eq!(
            live.lock().unwrap().pods_on("node-a").len(),
            2,
            "mid-replay the reader must still see the old complete pod set"
        );
        second.absorb(end_bookmark(), &live);
        assert_eq!(
            live.lock().unwrap().pods_on("node-a").len(),
            1,
            "the swap must drop the pod deleted while disconnected"
        );
    }

    /// Same guarantee for the secondary caches: an empty CSIDriver set reads
    /// as "no opt-in" and would fail the CSI-driver check open mid-relist.
    #[test]
    fn csi_driver_cache_reader_never_sees_an_empty_set_during_reconnect_replay() {
        let live = Mutex::new(NodeTally::default());
        let driver = |name: &str| {
            json!({
                "type": "ADDED",
                "object": {
                    "metadata": {"name": name},
                    "spec": {"preventPodSchedulingIfMissing": true}
                }
            })
        };
        let absorb = |replay: &mut ReplayBuffer, event: &serde_json::Value| {
            replay.absorb(
                event,
                &live,
                NodeTally::apply_csi_driver_event,
                NodeTally::replace_csi_driver_cache,
            )
        };

        let mut first = ReplayBuffer::default();
        absorb(&mut first, &driver("old.csi"));
        assert!(matches!(
            absorb(&mut first, &end_bookmark()),
            Replay::Synced
        ));

        let mut second = ReplayBuffer::default();
        assert!(matches!(
            absorb(&mut second, &driver("new.csi")),
            Replay::Consumed
        ));
        let mid = live.lock().unwrap().csi_prevent_scheduling_drivers();
        assert!(
            mid.contains("old.csi") && !mid.contains("new.csi"),
            "mid-replay readers must see the old complete set, got {mid:?}"
        );
        absorb(&mut second, &end_bookmark());
        let after = live.lock().unwrap().csi_prevent_scheduling_drivers();
        assert!(
            after.contains("new.csi") && !after.contains("old.csi"),
            "the bookmark must swap in the replayed set, got {after:?}"
        );
    }
}
