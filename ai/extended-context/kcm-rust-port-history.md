---
as_of: 2026-12-01
kind: initiative-state
---

# KCM Rust port history

Finished-phase record (Phases 0, 1, 2) with measurements and per-controller
deviations from upstream; current state, targets and the forward plan are in
`kcm-rust-port-state.md`.

## Phase 0 re-measure

- 2026-11-28, SHA f85b2873, 3 interleaved runs: PASS, R−T idle / WordPress /
  50-pod burst 9.57 / 10.46 / 8.28 MiB. Artefact
  `docs/benchmarks/2026-11-28-f85b2873-lima-kcm-mem`. The 35.99 cap is
  WordPress-only; burst samples (60 s settle) are not comparable with 45.2.
- Client stack: C (hardened); #2284 adds seat pools.

## Phase 1 outcome (2026-11-30)

Four Phase 1 controllers plus endpointslice, endpointslice-mirroring and endpoints
(Phase 2) run in `u7s-kcm` on the shared registry (root-ca, serviceaccount,
ttl-after-finished, pod-gc, endpointslice, endpointslice-mirroring, endpoints; host rig,
`--rust-kcm`), each with black-box L1 tests and its upstream e2e specs. At
most 5.8 MiB Pss_Anon at 100 pods versus about 45 MiB for the Go KCM. Memory
traps from this phase: `kcm-rust-port-state.md`.

Registry PR, lima-node, builds swapped back to back, Pss_Anon kB, 2 starts per
cell:

| Build | Idle | 0 to 100 pods via watch | Restart with 100 pods present |
|---|---|---|---|
| main (`f6d5a5aa`) | 5228 / 5496 | 5228 / 5556 | 11900 / 10848 |
| registry | 3360 / 4988 | 3432 / 5020 | 3964 / 3564 |

Restart is `run-all.sh --stack-only --keep-store`. 100 pods = 10 Deployments x
10 replicas across 10 namespaces, Running and quiet for 60 s. Per-pod cost is
too small to see at 100 pods; re-measure at thousands once Phase 3 widens the
Pod projection.

## Phase 2a: endpointslice-controller

`controllers/endpointslice/` ports upstream's reconciler (release-1.37). Deviations:

- Key-order packing, not `PopAny`; no 15-retry drop; no
  `last-change-trigger-time`.
- `topology-mode: Auto` allocates no hints, even with `trafficDistribution`.
- Updates GET the live slice, replace the owned fields, PUT at the cached resourceVersion.

`mod upstream` in `reconcile.rs` replays release-1.37 vectors by content.

## Phase 2b: endpointslice-mirroring-controller

`controllers/endpointslice_mirroring/` (Go: `endpointslice-mirroring-controller`;
managed-by `endpointslicemirroring-controller.k8s.io`). Reuses endpointslice's Service and
Slice shapes and Tracker. The apiserver seeds `default/kubernetes` with
`skip-mirror: true`. Deviations: subsets repack and endpoints keep key order
(upstream hashes); no Warning events (logged); `targetRef` keeps kind,
namespace, name, uid; updates GET the live slice, replace owned fields and keep
its finalizers; no 15-retry drop.

## Phase 2c: endpoints-controller

`controllers/endpoint/` (Go: `endpoints-controller`). Reads the mirroring
`Endpoints` shape (one per resource). Deviations:
no `last-change-trigger-time`, 15-retry drop or Events; subsets ordered by
value, not hash; updates GET and PUT the live object.

## Phase 3a: replicaset-controller and replicationcontroller-controller

`controllers/replicaset/` serves both kinds, as upstream wraps its ReplicaSet controller for
ReplicationControllers; `replicationcontroller.rs` only names the kind. One `Owner` shape
decodes either (the RC label-map selector and the RS `matchExpressions` selector both become
a `Selector`), the pod template is kept as JSON text, and pods come from the shared Pod cache
with no owner index (a sync scans its namespace). Deviations:

- No Events (creates, deletes and failures are logged and reported in the `ReplicaFailure`
  condition).
- No stale-controller consistency store (`StaleControllerConsistencyReplicaSet`): expectations
  only.
- No resourceVersion short-circuit on pod updates: a relist re-syncs every owner, which is
  level-triggered and idempotent.
- The eviction ranking skips the sidecar restart tie-break (the Pod projection keeps only the
  regular containers' maximum).
- A nil or invalid selector leaves the owner alone; a nil selector would otherwise release pods.
- Status is written as a GET of the live object then a PUT of `/status` (the cache holds only
  the fields read), not a PUT of the cached object.
- Unchanged: expectations (5 min expiry, graceful-delete counted once), slow-start batches,
  burst 500, adoption after a live owner re-read, release on label change, deletion ranking
  with pod-deletion-cost and sibling-ReplicaSet node spreading, `terminatingReplicas`.

## Phase 3b: job-controller

Pure state machine in `controllers/job/logic.rs` (end-state decision, manage plan, finalizer
tracking plan), IO in `job/mod.rs`. Pod tracking is finalizer-driven: a terminal pod's UID is
written to `uncountedTerminatedPods` and flushed, then its finalizer is removed, then the UID
moves to the counters; `expectedRmFinalizers` covers a stale pod cache. The Pod projection
gained completion-index and index-failure annotations, the tracking finalizer, restart sums and
a finish time (708 to 757 B/pod Pss_Anon; budget 896 to 960). Deviations: no Events or metrics,
no `WorkloadWithJob`, no consistency store or finished-job expectations, a live GET of the Job
per sync, no sidecar restart tie-break in pod ranking, the apiserver does not default
`completions` or skip the `backoffLimit` default of 6 when `backoffLimitPerIndex` is set
(`Spec::backoff_limit` compensates).

## Phase 3c: statefulset-controller

`controllers/statefulset/`: pure decisions in `logic.rs` (ordinals, replica gating, rolling
deletes under `partition`/`maxUnavailable` for OrderedReady and Parallel, PVC ownership under
`persistentVolumeClaimRetentionPolicy`, revision choice and history trimming), IO in `mod.rs`.
Pods are named `<set>-<ordinal>` from `ordinals.start` and carry their ControllerRevision's name
in `controller-revision-hash`; revisions carry the hash in `controller.kubernetes.io/hash`. No
Pod projection change (N unchanged). Deviations: no Events, no consistency store; claims come
from a narrowed `narrow::Pvc` informer (0.65 kB, limit 768), so a create racing the cache fails
AlreadyExists and retries; pod `volumes` drift is not repaired; a revision's template is
compared canonically; the current revision is read live for pods below the partition;
ControllerRevision bodies get Go's zero-value structs (`add_value_structs`). Cached set 1.6 kB
(limit 2048), claim templates kept as JSON text.

## Phase 3d: daemonset-controller and cron schedules

DaemonSet deviations: no Events, no StaleControllerConsistency store; `last-applied` dropped
from the cache; a status write is skipped when counts are unchanged; Node `spec.unschedulable`
is honoured only via the unschedulable taint's default toleration; affinity requirement syntax
is not re-validated. Pods are pinned by `metadata.name In [node]` affinity; the cache keeps
that node (`affinity_node`, +16 B/pod). Cached: 1.3 kB (limit 2048); ControllerRevision 0.7 kB
(canonical template only; limit 1536); ReplicaSet about 1.5 kB (limit 2048); CronJob 0.5 kB;
Job 0.6 kB (limit 640).

Cron schedules: `controllers/cronjob/schedule.rs` parses robfig/cron v3's grammar and hands
croner 5 an explicit pattern; the zone-less default is the KCM process's zone
(`TimeZone::system()`, resolved once in `run`). `testdata/robfig_schedule.tsv` gates it; the
`gen:` rows come from `testdata/gen/`. Hours carry a step so croner treats every job as an
interval job: robfig runs a 01:00 job twice on fall-back and skips 02:00 in a gap. Every
pod-termination path of the Job controller removes the tracking finalizer once and counts once
(`Sim` tests in `controllers/job/logic/tests.rs`).

## Phase 2 gate

Met (7 controllers, shared Endpoints informer, `632f318a`,
lima-node-2; Pss_Anon kB): idle 4600 / 3656; 100 pods via watch 4600 / 3792;
restart with 100 pods 5376 / 5936 / 4948. D8 baseline
(2-node): Go-only and `--rust-kcm` each 461/462 passed, same 1 failure
(EmptyDir wrapper; unexplained, one run per config, not in
`kcm-baseline-failures.txt`, `mayor-u5dmb`), 0 KCM restarts.

2-node memory baseline (PR #2369 body, Pss_Anon peak kB, one run per config):
Go KCM 63140 in A (Go only) and 63128 in B (`--rust-kcm`, 7 ported controllers
excluded); `u7s-kcm-rust` 6164 in B.
