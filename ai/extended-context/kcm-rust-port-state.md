---
as_of: 2026-11-30
kind: initiative-state
---

# KCM Rust port state

**AS OF 2026-11-30.** Decision record:
`docs/decisions/kcm-rust-port-local-first-separate-process.md`. Phase 0 harness
and trim validation are done; Phase 1 is done and runs on the shared informer
registry. Decision table D1-D8, memory gate, verification protocol and trim validation:
`kcm-rust-port-gates.md`.

## Operator decision (2026-11-25) and what follows

Operator wording and the mapping to D1-D8: `kcm-rust-port-gates.md`. The gates
and phases here are a local verification regime, not a shipping plan.

Ship gate: measured benefit versus the shipped Go KCM and full 2-node
conformance. Until then nothing ships in `install.sh` or releases.

## Numbers (MiB; memory decomposition, branch `871d58e7`)

| Quantity | Value |
|---|---|
| KCM anon, shipped (idle / WordPress / 50-pod burst) | 40.2 / 41.9 / 45.2 |
| KCM anon, trimmed `--controllers` (idle / WordPress) | 31.7 / 33.4 |
| KCM file-backed PSS (73 MiB binary) | 9 loaded, 50 idle |
| Rewrite-only residual after flags | 10-22 |

Targets: u7s-kcm at most 8 MiB Pss_Anon at idle, with 100 stabilized pods and on
restart with 100 pods present (operator, 2026-11-30); Pod cache at most N bytes/pod (provisionally 1024,
unmeasured).

## Phase plan

Order: coverage, then risk, heavy shared-Pod consumers last.

| Phase | Controllers | Why here |
|---|---|---|
| 0 | none: harness, trim validation, client spike | funds later phases |
| 1 | root-ca-cert-publisher, default serviceaccount, ttl-after-finished, pod-gc | small, loud failures, measures Rust fixed cost |
| 2 | endpoint, endpointslice, endpointslice-mirroring | pure function of Service+Pod; registry first |
| 3 | replicaset, replicationcontroller, deployment, then statefulset, daemonset, job, cronjob | core workload; owns the Pod cache decision |
| 4 | resourcequota, disruption, node-ipam; namespace, garbage-collector, node-lifecycle stay Go | race-sensitive, mostly integration-only coverage |
| 5 | PV binder, attach-detach, expand, protection, ephemeral-volume, CSR approving/signing, bootstrap-signer, token-cleaner, resource-claim, HPA if kept | storage and security, thin single-node e2e; CSR signing is on the join path |
| 6 | remove Go KCM (ship-time only) | the 50 MiB binary and Go runtime go |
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
most 5.8 MiB Pss_Anon at 100 pods versus about 45 MiB for the Go KCM.

Memory traps (each cost real MiB):

- The multi-thread tokio runtime costs about 18 MiB of glibc per-thread
  arenas (22.8 MiB idle in Phase 1a); use `current_thread`.
- Blocking-pool DNS threads each cost a 2 MiB arena;
  `max_blocking_threads(1)` caps it, and politeia 0.4 connection reuse
  reduces lookups.
- Restarting into a populated cluster is the worst case: the old main hit
  10.6-11.6 MiB at 100 pods because each LIST page was parsed into a full
  `serde_json::Value` and glibc keeps the high-water mark. Always measure the
  restart-with-100-pods cell, 2+ starts (noise about 1.5 MiB).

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

## Phase 2 decisions (operator, 2026-11-30)

- One informer per resource (list path plus field selector), shared by every
  controller through `Registry` (`crates/kcm/src/registry.rs`); no controller
  owns a private informer. A resource has one cached shape: controllers needing
  different fields share a projection holding the union, and asking for a
  second shape panics at startup.
- Objects are `Arc<T>` in a namespace-partitioned `Store`; a namespace lookup
  is one map hit. Events carry the replaced object (`Applied{old,new}`), so
  endpointslice can resync the Services a pod's old labels matched.
- Fan-out is inline callbacks on the informer task: no threads, no buffers. A
  handler must only queue a key; a slow one stalls that informer's watch. A
  stall past the server's retained history recovers via the 410 relist
  (`slow_consumer_converges` asserts this path); a shorter one resumes from the
  stored resourceVersion. Handlers run with the store unlocked and may read the
  cache. A late subscriber gets the cache replayed.
- Workqueue retries use upstream's `DefaultControllerRateLimiter`: per-item
  exponential 5 ms to 1000 s (reset on success, entry dropped) and a 10 qps /
  100 burst bucket, taking the larger delay.
- Order: endpointslice (with the EndpointSlice tracker), then endpoint, then
  mirroring. Verification is a pure `desired = f(service, pods, nodes)`
  function plus L1 plus `--focus`; replay corpora only for behaviour upstream
  e2e does not assert. Pod, Node and Service projections are the unions of
  pod-gc and endpoint needs.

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

Phase 2 gate, met (7 controllers, shared Endpoints informer, `632f318a`,
lima-node-2; Pss_Anon kB): idle 4600 / 3656; 100 pods via watch 4600 / 3792;
restart with 100 pods 5376 / 5936 / 4948. D8 baseline
(2-node): Go-only and `--rust-kcm` each 461/462 passed, same 1 failure
(EmptyDir wrapper; unexplained, one run per config, not in
`kcm-baseline-failures.txt`, `mayor-u5dmb`), 0 KCM restarts.

## Open and needs-data

- Bytes/pod at scale: unmeasured on the registry.
- Rig: `run-all.sh --rust-kcm` (host rig only) runs u7s-kcm for the names in
  `scripts/conformance/kcm-ported-controllers.txt` and excludes them from Go's
  `--controllers`; run-meta records `kcm_ported_controllers`.
- Embedded-in-apiserver alternative: re-measure each phase end; raise to the
  operator if the estimated saving is at least 4 MiB.
- Wedged-but-alive controller detection: `mayor-n6njd`.
- Nightly multi-node job: `mayor-iv2yg`, deferred until the ship gate.

## Kubelet

Not decided. The Phase 1 audit judged a Rust kubelet not viable absent new
evidence (about 139k LOC, no Rust CRI prior art, loses the conformance-oracle
role). Revisit after `mayor-jedol`; reduced-gate prerequisite `mayor-omxmp`.
Provenance: `900097c6`.
