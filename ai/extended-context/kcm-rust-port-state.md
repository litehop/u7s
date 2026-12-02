---
as_of: 2026-12-01
kind: initiative-state
---

# KCM Rust port state

**AS OF 2026-12-01.** Decision record:
`docs/decisions/kcm-rust-port-local-first-separate-process.md`. Phase 0 harness
and trim validation are done; Phases 1 and 2 are done and run on the shared
informer registry. Finished-phase measurements and per-controller deviations:
`kcm-rust-port-history.md`. Decision table D1-D8, memory gate, verification
protocol and trim validation: `kcm-rust-port-gates.md`.

## Operator decision (2026-11-25) and what follows

Operator wording and the mapping to D1-D8: `kcm-rust-port-gates.md`. The gates
and phases here are a local verification regime, not a shipping plan.

Ship gate: measured benefit versus the shipped Go KCM and full 2-node
conformance, plus three independent audits of the ship candidate: security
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
restart with 100 pods present (operator, 2026-11-30); Pod cache at most N = 896
bytes/pod (`scripts/conformance/kcm-pod-bytes.txt`): 1.25 x 708 B/pod Pss_Anon,
measured in-process on glibc (aarch64 VM) by decoding 1000 pods through the LIST
path. `tests/bytes_per_pod.rs` enforces N.

## Phase plan

Order: coverage, then risk, heavy shared-Pod consumers last.

| Phase | Controllers | Why here |
|---|---|---|
| 0 | none: harness, trim validation, client spike | funds later phases |
| 1 | root-ca-cert-publisher, default serviceaccount, ttl-after-finished, pod-gc | small, loud failures, measures Rust fixed cost |
| 2 | endpoint, endpointslice, endpointslice-mirroring | pure function of Service+Pod; registry first |
| 3 | replicaset, replicationcontroller, deployment, cronjob, daemonset, job and statefulset (all done; epic `mayor-x3pt9`) | core workload; owns the Pod cache decision |
| 4 | resourcequota, disruption, node-ipam, then namespace, garbage-collector, node-lifecycle | race-sensitive, mostly integration-only coverage; the last three are required for Phase 6 |
| 5 | PV binder, attach-detach, expand, protection, ephemeral-volume, CSR approving/signing, bootstrap-signer, token-cleaner, resource-claim, HPA if kept | storage and security, thin single-node e2e; CSR signing is on the join path |
| 6 | remove Go KCM (ship-time only) | the 50 MiB binary and Go runtime go |

Decision 2026-12-01: namespace, garbage-collector and node-lifecycle are ported
before Phase 6. With the 7 Phase 1-2 controllers excluded the Go KCM stays at
about 63 MiB Pss_Anon while Rust adds about 6 MiB; the ship-gate memory benefit
only arrives when Go is removed.

## Memory traps (Phase 1)

- The multi-thread tokio runtime costs about 18 MiB of glibc per-thread
  arenas; use `current_thread`.
- Blocking-pool DNS threads each cost a 2 MiB arena;
  `max_blocking_threads(1)` caps it.
- Restarting into a populated cluster is the worst case: parsing each LIST page
  into a full `serde_json::Value` left a glibc high-water mark. Always measure
  the restart-with-100-pods cell, 2+ starts (noise about 1.5 MiB). Restart is
  `run-all.sh --stack-only --keep-store`; 100 pods = 10 Deployments x 10
  replicas across 10 namespaces, quiet for 60 s.

## Phase 2 decisions (operator, 2026-11-30)

- One informer per resource (list path plus field selector), shared by every
  controller through `Registry` (`crates/kcm/src/registry.rs`); no controller
  owns a private informer. A resource has one cached shape: controllers needing
  different fields share a projection holding the union, and asking for a
  second shape panics at startup.
- Objects are `Arc<T>` in a namespace-partitioned `Store`. Events carry the
  replaced object (`Applied{old,new}`), so endpointslice can resync the
  Services a pod's old labels matched.
- Fan-out is inline callbacks on the informer task: no threads, no buffers. A
  handler must only queue a key; a slow one stalls that informer's watch. A
  stall past the server's retained history recovers via the 410 relist
  (`slow_consumer_converges`). A late subscriber gets the cache replayed.
- Workqueue retries use upstream's `DefaultControllerRateLimiter`: per-item
  exponential 5 ms to 1000 s and a 10 qps / 100 burst bucket, taking the larger
  delay.
- Verification is a pure `desired = f(service, pods, nodes)` function plus L1
  plus `--focus`; replay corpora only for behaviour upstream e2e does not
  assert.

## Open and needs-data

- Informer cost: each added informer with its controller (ReplicaSet, RC,
  Deployment, CronJob) costs at most 0.12 MiB Pss_Anon, below the 0.25 MiB gate;
  the settled `u7s-kcm` with all eleven controllers sits at 5064 kB idle (before
  daemonset); with job, 4556 kB idle and 4560 kB after 3 Jobs and 8 pods
  (lima-node-3, one start).
  Start-to-start noise is 1-2 MiB (bimodal LIST decode transients), so measure
  paired alternating starts. Cached: ReplicaSet about 1.5 kB (test limit 2048),
  CronJob 0.5 kB, Job 0.6 kB (limit 640), DaemonSet 1.3 kB (limit 2048),
  ControllerRevision 0.7 kB (canonical template only; limit 1536); Jobs and
  CronJobs share one `narrow::Job` with ttl-after-finished.
- Job deviations: no Events, no metrics, no `WorkloadWithJob`, no consistency
  store or finished-job expectations; each sync GETs the live Job instead of
  trusting the cache; the sidecar restart tie-break in pod ranking is skipped.
  Every pod-termination path removes the tracking finalizer once and counts once
  (`Sim` tests in `controllers/job/logic/tests.rs`).
- StatefulSet deviations: no Events, no consistency store; claims (PVCs) are read live per
  pod per sync, not cached (a PVC informer would fix a shape the Phase 5 binder needs);
  pod `volumes` drift (`storageMatches`) is not repaired, as the API forbids editing them;
  Recreate strategy and the semantic-comparison cache are not ported; a revision's
  template is compared canonically, and the current revision's template is read live when
  a pod below the partition is created. ControllerRevision bodies get Go's zero-value
  structs from the template table's `ValueStruct` classes (`add_value_structs`), for
  DaemonSet and StatefulSet alike.
- DaemonSet deviations: no Events, no StaleControllerConsistency store;
  `last-applied` dropped from the cache; a status write is skipped when counts
  are unchanged; Node `spec.unschedulable` is honoured only via the unschedulable
  taint's default toleration; affinity requirement syntax is not re-validated.
  Pods are pinned by `metadata.name In [node]` affinity; the cache keeps that
  node (`affinity_node`, +16 B/pod).
- Pod projection (`narrow::Pod`) is cached per pod, so labels are packed into one
  string and namespace, node, labels, controller ref and container names are
  interned (`Arc<str>`): 2300 to 757 B/pod Pss_Anon (708 before the Job fields:
  annotations, finalizer, restart and finish times). A new Pod field must be
  derived or interned, never a `String` or `BTreeMap`; the next savings are the
  pod uid (36 B), the Store's duplicated name key and podIPs.
- Cron schedules: `controllers/cronjob/schedule.rs` parses robfig/cron v3's
  grammar and hands croner 5 an explicit pattern; the zone-less default is the
  KCM process's zone (`TimeZone::system()`, resolved once in `run`).
  `testdata/robfig_schedule.tsv` gates it; the `gen:` rows come from
  `testdata/gen/`. Hours carry a step so croner treats every job as an interval
  job: robfig runs a 01:00 job twice on fall-back and skips 02:00 in a gap.
- Rig: `run-all.sh --rust-kcm` (host rig only) runs u7s-kcm for the names in
  `scripts/conformance/kcm-ported-controllers.txt` and excludes them from Go's
  `--controllers`.
- Embedded-in-apiserver alternative: re-measure each phase end; raise to the
  operator if the estimated saving is at least 4 MiB.
- Wedged-but-alive controller detection: `mayor-n6njd`.
- Nightly multi-node job: `mayor-iv2yg`, deferred until the ship gate.

## Kubelet

Not decided. The Phase 1 audit judged a Rust kubelet not viable absent new
evidence (about 139k LOC, no Rust CRI prior art, loses the conformance-oracle
role). Revisit after `mayor-jedol`; reduced-gate prerequisite `mayor-omxmp`.
Provenance: `900097c6`.
