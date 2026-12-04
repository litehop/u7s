---
as_of: 2026-12-02
kind: initiative-state
---

# KCM Rust port state

**AS OF 2026-12-02.** Decision record:
`docs/decisions/kcm-rust-port-local-first-separate-process.md`. Phases 0-3 are
done. Finished-phase measurements and per-controller deviations:
`kcm-rust-port-history.md`. Decision table D1-D8, memory gate, verification
protocol and trim validation: `kcm-rust-port-gates.md`.

## Operator decision (2026-11-25) and what follows

Wording and the mapping to D1-D8: `kcm-rust-port-gates.md`. Gates and phases
are a local verification regime, not a shipping plan.

Ship gate: measured benefit versus the shipped Go KCM, full 2-node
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
| 3 | replicaset, replicationcontroller, deployment, cronjob, daemonset, job, statefulset (done) | core workload; owns the Pod cache decision |
| 4 | node-ipam, disruption, resourcequota, namespace, garbage-collector, node-lifecycle + taint-eviction (epic `mayor-x65t2`) | race-sensitive, mostly integration-only coverage |
| 5 | PV binder, attach-detach, expand, protection, ephemeral-volume, CSR approving/signing, bootstrap-signer, token-cleaner, resource-claim, HPA if kept | storage and security, thin single-node e2e; CSR signing is on the join path |
| 6 | remove Go KCM (ship-time only) | the 50 MiB binary and Go runtime go |

## Phase 4 (operator decisions 2026-12-02, epic `mayor-x65t2`)

Design: tag `archive/mayor-x65t2.1-findings`. D1 order as the table, after PR0.
D2 (revised 2026-12-03) garbage-collector runs one metadata-only informer per
deletable resource (aggregated discovery, resynced every 30 s, started 8 at a
time), graph in KCM; measured 65 monitors +0.76 MiB Pss_Anon idle, cache plus
graph 357 B/object (N = 448, `tests/bytes_phase4.rs`). D3 quota = ResourceQuota informer,
shared Pod cache, paginated live LISTs, quota math in one crate shared with
apiserver admission. D4 `mayor-lxvxm` lands before disruption. D5 bytes/object
test per new shape (`tests/bytes_phase4.rs`), Pod N re-derived after
tolerations (`mayor-x65t2.9`). D6 this doc. D7 namespace and quota specs lean
on Go until their PRs land.

PR0 plumbing: Node (podCIDR(s), unschedulable, conditions with times, deletion
mark) and Namespace (finalizers, conditions, deletion mark) projections.

node-ipam: an unwired controller is loud (no `spec.podCIDRs`, `_lib.sh` times
out); a wrong allocation after restart (overlap, service-CIDR overlap,
occupation order) is silent and breaks pod networking. L1 tests target that.

## Phase 6 needs more than Phase 4

Phase 4 does not remove Go: the Go KCM stays about 63 MiB Pss_Anon while Rust
adds about 6, so the memory benefit arrives only at removal. Also needed:
taint-eviction (separate from node-lifecycle in 1.37) and 16 Go controllers no
phase lists (default-on state unverified): serviceaccount-token,
csr-signing/approving/cleaner, pv-binder, attach-detach, expander,
pvc/pv-protection, ephemeral-volume, resourceclaim, bootstrap-signer,
token-cleaner, VAC protection, selinux-warning, device-taint-eviction. Go after Phase 4 is an unmeasured guess of 20-40 MiB.

## Memory traps (Phase 1)

- The multi-thread tokio runtime costs about 18 MiB of glibc per-thread
  arenas; use `current_thread`.
- Blocking-pool DNS threads cost a 2 MiB arena each; `max_blocking_threads(1)`.
- Restarting into a populated cluster is the worst case: parsing each LIST page
  into a full `serde_json::Value` left a glibc high-water mark. Always measure
  the restart-with-100-pods cell, 2+ starts (noise about 1.5 MiB). Restart is
  `run-all.sh --stack-only --keep-store`; 100 pods = 10 Deployments x 10 replicas.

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
- Workqueue retries use upstream's `DefaultControllerRateLimiter` (per-item
  exponential 5 ms to 1000 s, 10 qps / 100 burst bucket, the larger delay).
- Verification: a pure `desired = f(...)` function, L1 and `--focus`; replay
  corpora only for behaviour upstream e2e does not assert.

## Measured cells (2026-12-02, VM lima-node-2, Pss_Anon)

- Idle watch (temporary hook in u7s-kcm, reverted, 7 starts, 15 s settle, empty
  selectors): 0 informers 0.36 MiB; the first adds 2.3 MiB once; marginal
  0.05-0.07 MiB per watch; 12 informers 3.2 MiB (one start 4.9); 70 informers
  5.8-7.6 MiB. 65 more watches add 3.25-4.55 MiB, so per-kind GC informers
  (option A, needs at most 0.03) do not fit.
- u7s `kubectl api-resources --verbs=list,watch,delete`: 67 (65 without the two
  `events`), plus one per CRD.
- Restart with 100 pods, 14 controllers: 4584, 5748, 5320 kB (3 starts, 60-70 s
  up); pods created while running: 6300 kB.
- GC graph prototype (`tests/bytes_phase4.rs`): 203 B/object at 390 objects, 234
  at 1470 (N = 300); 0.08 MiB at the 100-pod fixture, 0.33 MiB at 1000 pods.
- Node 1.9 kB (limit 2560), Namespace 0.9 kB (limit 1280).
- MODELED, apiserver side of the feed: one root-shard watch is about 40 KB of
  channel plus up to 512 retained events (about 0.75 MiB); 65 per-type shards
  would be 2.5 MiB of channels. `mayor-x65t2.7` must measure apiserver Pss_Anon
  with the feed attached versus not at 390 and 1470 objects, LIST projection
  CPU, and broadcast lag at 200 ev/s.

## Open

- Measure memory with paired alternating starts (noise 1-2 MiB). Cached sizes
  and limits: `kcm-rust-port-history.md`.
- Pod projection (`narrow::Pod`): labels are packed into one string and
  namespace, node, labels, controller ref and container names are interned
  (`Arc<str>`): 2300 to 757 B/pod Pss_Anon. A new Pod field must be derived or
  interned, never a `String` or `BTreeMap`.
- Rig: `run-all.sh --rust-kcm` (host rig only) runs u7s-kcm for the names in
  `scripts/conformance/kcm-ported-controllers.txt` and excludes them from Go's
  `--controllers`.
- Embedded-in-apiserver alternative: re-measure each phase end; tell the
  operator if the saving is at least 4 MiB.
- Wedged-controller detection: `mayor-n6njd`. Nightly multi-node job:
  `mayor-iv2yg`, deferred until the ship gate.

## Kubelet

Not decided. The Phase 1 audit judged a Rust kubelet not viable absent new
evidence (about 139k LOC, no Rust CRI prior art, loses the conformance-oracle
role). Revisit after `mayor-jedol`; reduced-gate prerequisite `mayor-omxmp`.
