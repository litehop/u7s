---
as_of: 2026-12-02
kind: initiative-state
---

# KCM Rust port state

**AS OF 2026-12-04.** Decision record:
`docs/decisions/kcm-rust-port-local-first-separate-process.md`. Phase 4 memory and
conformance gates passed (gate below); projection P not evaluated, so the gates
doc's continue-condition is pending. Finished-phase measurements and per-controller deviations:
`kcm-rust-port-history.md`. Decision table D1-D8, memory gate, verification
protocol and trim validation: `kcm-rust-port-gates.md`.

## Operator decision (2026-11-25) and what follows

Wording and D1-D8 mapping: `kcm-rust-port-gates.md`. Gates and phases are local verification, not a shipping plan.

Ship gate: measured benefit versus shipped Go KCM, full 2-node
conformance, plus three audits of the ship candidate: security
(red-team, apiserver method of `mayor-s851y`), performance (Pss_Anon, CPU) and
code quality (epic `mayor-rq5k7`). Until then nothing ships in `install.sh` or
releases.

## Numbers (MiB; memory decomposition, branch `871d58e7`)

| Quantity | Value |
|---|---|
| KCM anon, shipped (idle / WordPress / 50-pod burst) | 40.2 / 41.9 / 45.2 |
| KCM anon, trimmed `--controllers` (idle / WordPress) | 31.7 / 33.4 |
| KCM file-backed PSS (73 MiB binary) | 9 loaded, 50 idle |
| Rewrite-only residual after flags | 10-22 |

Targets: u7s-kcm at most 8 MiB Pss_Anon at idle, with 100 stabilized pods and on
restart with 100 pods present (operator, 2026-11-30); Pod cache at most N = 960
bytes/pod (`scripts/conformance/kcm-pod-bytes.txt`), enforced by
`tests/bytes_per_pod.rs`. A 2026-12-04 re-measure after toleration interning read
335 / 407 / 560 B/pod at 1k / 5k / 10k pods (aarch64 VM, in-process Pss delta,
allocator count 610) but x86_64 CI read 710 at 5k, so N = 704 failed
`test-coverage` and 960 stays; derive any new N from x86_64.

## Phase plan

Order: coverage, then risk, heavy shared-Pod consumers last.

| Phase | Controllers | Why here |
|---|---|---|
| 0 | none: harness, trim validation, client spike | funds later phases |
| 1 | root-ca-cert-publisher, default serviceaccount, ttl-after-finished, pod-gc | small, loud failures, measures Rust fixed cost |
| 2 | endpoint, endpointslice, endpointslice-mirroring | pure function of Service+Pod; registry first |
| 3 | replicaset, replicationcontroller, deployment, cronjob, daemonset, job, statefulset (done) | core workload; owns the Pod cache decision |
| 4 | node-ipam, disruption, resourcequota, namespace, garbage-collector, node-lifecycle + taint-eviction (epic `mayor-x65t2`) | race-sensitive, mostly integration-only coverage |
| 5 | PV binder, attach-detach, expand, protection, ephemeral-volume, CSR approving/signing, bootstrap-signer, token-cleaner (these four done: the join path), resource-claim, HPA if kept | storage and security, thin single-node e2e |
| 6 | remove Go KCM (ship-time only) | the 50 MiB binary and Go runtime go |

## Phase 5 storage controllers (2026-12-05)

Ported in `u7s-kcm`: persistentvolume-protection, persistentvolumeclaim-protection,
volumeattributesclass-protection, ephemeral-volume, persistentvolume-binder,
persistentvolume-attach-detach. Subset ported: CSI and external provisioners only. Not ported:
in-tree provisioners, deleters and recyclers (a request is reported as a Failed volume), CSI
migration, `PersistentVolumeClaimUnusedSinceTime`, inline CSI volumes. Cached shapes stay lean
and objects are re-read live before a write.

## Phase 4 (operator decisions 2026-12-02, epic `mayor-x65t2`)

Design: tag `archive/mayor-x65t2.1-findings`. Garbage-collector runs one
metadata-only informer per deletable resource (resynced every 30 s, started 8 at
a time), graph in KCM: 65 monitors +0.76 MiB Pss_Anon idle, 357 B/object (N=448).
Quota math lives in one crate shared with apiserver admission. Bytes/object test
per new shape: `tests/bytes_phase4.rs`.

node-ipam: an unwired controller is loud (no `spec.podCIDRs`); a wrong allocation
after restart (overlap, occupation order) is silent and breaks pod networking.
A cluster with no Ready node never evicts; eviction needs two nodes.

## Phase 4 gate (2026-12-04, `mayor-x65t2.10`)

Memory, install mode, lima-node-2, 5 interleaved R/H/T runs, Pss_Anon MiB medians
(KCM-side = Go + Rust; H = 21 ported controllers in `u7s-kcm`): idle R 42.4 / H 30.1
/ T 34.0; WordPress 46.1 / 32.2 / 34.9; burst 47.0 / 34.0 / 38.0. Total gate PASS
(H-R about -13), apiserver growth at most 1.8, cumulative cap H <= T PASS, 0 restarts
(`docs/benchmarks/2026-12-04-247ff3be-lima-kcm-mem`). Projection P not evaluated
(`kcm-memory-projection.sh` does not exist); `u7s-kcm` alone against the 8 MiB
target was not re-measured. 2-node `--rust-kcm`: parallel 459/460, disruptive 2/2
(Go baseline 460/460); the failure (in-place resize, fresh pod `cpu.max`
`2000 200000`, expected `1000 100000`) is kubelet/CRI-O side and passed on rerun. Harness: `scripts/bench/kcm-mem-ab.sh --modes "R H T"`.

## Phase 6 needs more than Phase 4

Phase 4 does not remove Go: the Go KCM stays about 63 MiB Pss_Anon while Rust
adds about 6, so the memory benefit arrives only at removal. Phase 6 needs only
the controllers u7s uses, per audit mayor-x65t2.23 (operator 2026-12-04). Go
after Phase 4: unmeasured guess, 20-40 MiB.

## Memory traps (Phase 1)

- The multi-thread tokio runtime costs about 18 MiB of glibc per-thread
  arenas; use `current_thread`.
- Blocking-pool DNS threads cost a 2 MiB arena each; `max_blocking_threads(1)`.
- Restarting into a populated cluster is the worst case: parsing each LIST page
  into a full `serde_json::Value` left a glibc high-water mark. Always measure
  the restart-with-100-pods cell, 2+ starts (noise about 1.5 MiB). Restart is
  `run-all.sh --stack-only --keep-store`; 100 pods = 10 Deployments x 10 replicas.

## HPA divergence from upstream (operator decision D1, 2026-12-10)

The HPA lists its target's pods live by selector at each reconcile
(`controllers/hpa/clients/pods.rs`) instead of reading a pod lister as upstream does. The
shared pod projection omits requests, Ready times and `startTime`; extending it would charge
every cluster, while a live LIST costs only where an HPA exists. Results are the same; the
price is one LIST per HPA per sync.

## Phase 2 decisions (operator, 2026-11-30)

- One informer per resource (list path plus field selector), shared by every
  controller through `Registry` (`crates/kcm/src/registry.rs`); no controller
  owns a private informer. A resource has one cached shape: controllers needing
  different fields share a projection holding the union, and asking for a
  second shape panics at startup.
- Objects are `Arc<T>` in a namespace-partitioned `Store`; events carry the
  replaced object (`Applied{old,new}`) so endpointslice can resync the Services
  a pod's old labels matched.
- Fan-out is inline callbacks on the informer task: no threads, no buffers. A
  handler must only queue a key; a slow one stalls that watch, and a stall past
  retained history recovers via the 410 relist. A late subscriber gets the
  cache replayed.
- Workqueue retries use upstream's `DefaultControllerRateLimiter`.

## Measured cells (2026-12-02, VM lima-node-2, Pss_Anon)

- Idle watch (7 starts): 0 informers 0.36 MiB; the first adds 2.3 MiB once;
  marginal 0.05-0.07 MiB per watch; 70 informers 5.8-7.6 MiB, so per-kind GC
  informers do not fit. u7s serves 67 list/watch/delete resources plus one per CRD.
- Restart with 100 pods, 14 controllers: 4584, 5748, 5320 kB (3 starts).
- GC graph prototype: 203 B/object at 390 objects, 234 at 1470 (N = 300).
- Node 1.9 kB (limit 2560), Namespace 0.9 kB (limit 1280).
- Apiserver feed for GC: per-feed LIST projection CPU and broadcast lag at 200 ev/s
  are unmeasured.

## Open

- Measure memory with paired alternating starts (noise 1-2 MiB). Sizes: `kcm-rust-port-history.md`.
- Pod projection (`narrow::Pod`): labels are packed into one string and
  namespace, node, labels, controller ref and container names are interned
  (`Arc<str>`): 2300 to 757 B/pod Pss_Anon. A new Pod field must be derived or
  interned, never a `String` or `BTreeMap`.
- Rig: `run-all.sh --rust-kcm` (host rig only) runs u7s-kcm for the names in
  `scripts/conformance/kcm-ported-controllers.txt`, excludes them from Go's
  `--controllers`, and passes `--use-service-account-credentials=true` (per-controller
  SA tokens under the seeded `system:controller:*` roles, as Go); `rust-kcm-rbac.yaml` is gone.
- Embedded-in-apiserver alternative: re-measure each phase end; tell operator if saving >= 4 MiB.
- Wedged-controller detection: `mayor-n6njd`. Nightly multi-node job: `mayor-iv2yg`.

## Kubelet

Not decided. The Phase 1 audit judged a Rust kubelet not viable absent new
evidence (about 139k LOC, no Rust CRI prior art, loses the conformance-oracle
role). Revisit after `mayor-jedol`; reduced-gate prerequisite `mayor-omxmp`.
