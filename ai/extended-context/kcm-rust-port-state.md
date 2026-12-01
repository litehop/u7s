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
bytes/pod (`scripts/conformance/kcm-pod-bytes.txt`): 1.25 x 708 B/pod Pss_Anon, measured in-process
on glibc (aarch64 VM) by decoding 1000 pods through the LIST path; 10000 pods gave 685; the
allocator count is 501-530 (a lower bound). `tests/bytes_per_pod.rs` enforces N on both.

## Phase plan

Order: coverage, then risk, heavy shared-Pod consumers last.

| Phase | Controllers | Why here |
|---|---|---|
| 0 | none: harness, trim validation, client spike | funds later phases |
| 1 | root-ca-cert-publisher, default serviceaccount, ttl-after-finished, pod-gc | small, loud failures, measures Rust fixed cost |
| 2 | endpoint, endpointslice, endpointslice-mirroring | pure function of Service+Pod; registry first |
| 3 | replicaset, replicationcontroller and deployment (done), then statefulset, daemonset, job, cronjob (epic `mayor-x3pt9`) | core workload; owns the Pod cache decision |
| 4 | resourcequota, disruption, node-ipam, then namespace, garbage-collector, node-lifecycle | race-sensitive, mostly integration-only coverage; the last three are required for Phase 6 |
| 5 | PV binder, attach-detach, expand, protection, ephemeral-volume, CSR approving/signing, bootstrap-signer, token-cleaner, resource-claim, HPA if kept | storage and security, thin single-node e2e; CSR signing is on the join path |
| 6 | remove Go KCM (ship-time only) | the 50 MiB binary and Go runtime go |

Decision 2026-12-01: namespace, garbage-collector and node-lifecycle are ported
before Phase 6. The 2-node baseline (Phase 2 gate) kept the Go KCM at about 63 MiB
Pss_Anon with the 7 ported controllers excluded while Rust added about 6 MiB
(PR #2369 body: Go KCM Pss_Anon peak 63140 kB Go-only versus 63128 kB with
`--rust-kcm`; `u7s-kcm-rust` 6164 kB); the ship-gate memory benefit only arrives
when Go is removed.

## Memory traps (Phase 1)

Each cost real MiB. Seven controllers (root-ca, serviceaccount,
ttl-after-finished, pod-gc, endpointslice, endpointslice-mirroring, endpoints)
run in `u7s-kcm`: at most 5.8 MiB Pss_Anon at 100 pods versus about 45 MiB for
the Go KCM.

- The multi-thread tokio runtime costs about 18 MiB of glibc per-thread
  arenas (22.8 MiB idle in Phase 1a); use `current_thread`.
- Blocking-pool DNS threads each cost a 2 MiB arena;
  `max_blocking_threads(1)` caps it, and politeia 0.4 connection reuse
  reduces lookups.
- Restarting into a populated cluster is the worst case: the old main hit
  10.6-11.6 MiB at 100 pods because each LIST page was parsed into a full
  `serde_json::Value` and glibc keeps the high-water mark. Always measure the
  restart-with-100-pods cell, 2+ starts (noise about 1.5 MiB). Restart is
  `run-all.sh --stack-only --keep-store`; 100 pods = 10 Deployments x 10
  replicas across 10 namespaces, quiet for 60 s. Per-pod cost is too small to
  see at 100 pods; re-measure at thousands once Phase 3 widens the Pod
  projection.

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

## Open and needs-data

- Per-informer fixed cost: a ReplicaSet informer started in a settled `u7s-kcm` adds
  12-16 kB Pss_Anon with 0 objects and 12-68 kB with 21 objects (4 starts each, before
  and after read in the same process; start-to-start noise is 1-2 MiB, so cross-start
  deltas cannot resolve it). Gate was 0.25 MiB; Phase 3's about 9 informers fit.
  The ReplicaSet and RC informers with their controllers add at most 0.12 MiB per informer
  (start-to-start Pss_Anon is bimodal, about 2.95 or 4.7 MiB, from LIST decode transients).
  The settled `u7s-kcm` with all nine controllers: 5520 kB idle and with 100 pods Running.
  Pod cost: 712 B/pod at 1000 pods, 685 at 10000, so N = 896 holds. A cached ReplicaSet with its template text costs about 1 kB.
  Deployment (Phase 3b): the Deployment informer and controller add at most 0.12 MiB
  (pod-gc + RS + RC versus the same plus deployment, 6 alternating starts each, 25 s,
  lima-node-2: low mode 3186 to 3305 kB, high mode 4827 to 4914 kB). The Pod projection is
  unchanged, so N = 896 holds (allocator 538 B/pod on macOS at 5000 pods). The shared
  ReplicaSet shape now also carries labels, annotations, creation time, resourceVersion and
  controller kind/name for the Deployment controller; a cached ReplicaSet measures 994 B
  allocator (test limit 2048).
- Pod projection (`narrow::Pod`) is cached per pod, so labels are packed into one string and
  namespace, node, labels, controller ref and container names are interned (`Arc<str>`),
  with phase, conditions and times derived at decode: 2300 to 708 B/pod Pss_Anon. A new
  Pod field must be derived or interned, never a `String` or `BTreeMap`; the next
  savings are the pod uid (36 B), the Store's duplicated name key and podIPs.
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
