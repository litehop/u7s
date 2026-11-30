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

Operator: no high-risk KCM operations; start small with a scalable design;
verify locally; deliver to releases or `install.sh` only once verification
shows a performance benefit and conformance parity, and not soon. The mapping
below is the mayor's reading of it. The gates and phases below are the local
verification regime, not a shipping plan.

Ship gate: measured benefit versus the shipped Go KCM and full 2-node
conformance. Until then nothing ships in `install.sh` or releases.

## Numbers (MiB; memory decomposition, branch `871d58e7`)

| Quantity | Value |
|---|---|
| KCM anon, shipped (idle / WordPress / 50-pod burst) | 40.2 / 41.9 / 45.2 |
| KCM anon, trimmed `--controllers` (idle / WordPress) | 31.7 / 33.4 |
| KCM file-backed PSS (73 MiB binary) | 9 loaded, 50 idle |
| Run-to-run noise | about 3 |
| Rewrite-only residual after flags | 10-22 |

Targets: u7s-kcm at most 8 MiB Pss_Anon at idle and with 100 stabilized pods
(operator, 2026-11-30); Pod cache at most N bytes/pod (provisionally 1024,
unmeasured).

## Phase plan

Order is by coverage (breakage is loud) and risk (stateless, small,
deterministic), with the heavy shared-Pod consumers last so the duplicate Go
Pod cache lives as short a time as possible.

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

- 2026-11-28, three stages, SHA f85b2873, lima-node-4, 3 interleaved runs:
  PASS, R−T idle / WordPress / 50-pod burst 9.57 / 10.46 / 8.28 MiB; R
  42.81 / 45.22 / 45.99 vs T 33.24 / 34.76 / 37.71. Artefact
  `docs/benchmarks/2026-11-28-f85b2873-lima-kcm-mem`. Burst: 3 samples after
  a 60 s settle; 871d58e7 took 20 after a 45 s warm-up, so its 45.2 is not
  comparable.
- The 35.99 cap is WordPress-only; T WordPress 34.76 is under it.
- 2026-11-27, two stages, SHA 474d89af: R−T 8.12 / 9.14, R 42.99 / 45.13 vs T
  34.87 / 35.99.
- Client stack: C (hardened).
- #2284 adds seat pools.


## Phase 1 outcome (2026-11-30)

All four controllers run in `u7s-kcm` (host rig, `--rust-kcm`), each with
black-box L1 tests and its upstream e2e specs. Fixed cost history, Pss_Anon
idle: 22.8 MiB (Phase 1a, eight 2 MiB per-thread glibc arenas from tokio's
worker-per-vCPU default) -> current_thread runtime plus one blocking thread ->
10.5 MiB with 100 pods (private informers, each LIST page held three times:
body, lossy `String`, `Value`).

Registry PR, lima-node, same VM, builds swapped back to back, Pss_Anon kB,
2 process starts per cell (3 identical samples each), 1 thread:

| Build | Idle | 0 to 100 pods via watch | Restart with 100 pods present |
|---|---|---|---|
| main (`f6d5a5aa`) | 5228 / 5496 | 5228 / 5556 | 11900 / 10848 |
| registry | 3360 / 4988 | 3432 / 5020 | 3964 / 3564 |

The restart cell is the one that matters: main's `decode_page` builds a
`Value` tree per LIST page and glibc keeps the high-water mark; the registry
parses pages straight into narrow objects. Start-to-start idle spread (glibc
layout) is about 1.6 MiB on the registry. Restart is `run-all.sh --stack-only
--keep-store`, which restarts the whole stack with the pods kept.

100 pods = 10 Deployments x 10 pause replicas across 10 namespaces, Running
and quiet for 60 s. Both are under the 8 MiB gate. The per-pod cost is now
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
- Relist rule: only a 410 ERROR frame, an HTTP 410 or an undecodable event
  relists; clean EOF, idle timeout and other errors resume from the stored
  resourceVersion.
- Workqueue retries use upstream's `DefaultControllerRateLimiter`: per-item
  exponential 5 ms to 1000 s (reset on success, entry dropped) and a 10 qps /
  100 burst bucket, taking the larger delay.
- Order: endpointslice (with the EndpointSlice tracker), then endpoint, then
  mirroring. Verification is a pure `desired = f(service, pods, nodes)`
  function plus L1 plus `--focus`; replay corpora only for behaviour upstream
  e2e does not assert. Pod, Node and Service projections are the unions of
  pod-gc and endpoint needs.

## Phase 2a: endpointslice-controller

`controllers/endpointslice/` ports upstream's controller and reconciler (release-1.37) onto the
registry: Services, Pods, Nodes and EndpointSlices. Pod and Node are the shared projections in
`narrow.rs`. Differences from upstream:

- Endpoints are packed in key order, not `PopAny` order, so plans are deterministic.
- One serial worker, not five; the retry budget (15 tries) is not enforced.
- No `last-change-trigger-time` annotation; `topology-mode: Auto` allocates no hints (what
  upstream produces without zones). `trafficDistribution` hints are ported.
- Slice updates are full PUTs of the cached projection: fields outside it (managedFields) are not
  echoed back; the apiserver keeps creationTimestamp (checked live).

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
evidence: about 139k non-test LOC, no Rust prior art for the real CRI path,
and it would forfeit the unmodified-kubelet conformance-oracle role. Revisit
after the capacity benchmark data (`mayor-jedol`); the reduced-gate
conformance prerequisite is `mayor-omxmp`. Provenance: commit
`900097c6`.
