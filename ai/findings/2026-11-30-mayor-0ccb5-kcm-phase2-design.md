---
Bead: mayor-0ccb5
date: 2026-11-30
kind: findings (design audit, read-only)
---

# KCM Phase 2 design: endpoint, endpointslice, endpointslice-mirroring

**Answer:** Build one shared, generic per-resource informer registry (Pods,
Services, Nodes, Endpoints, EndpointSlices; option B) as the first Phase 2 PR,
port endpointslice first, then endpoint, then mirroring, and verify with a pure
`desired = f(service, pods, nodes)` function plus an offline differential corpus
rather than a live dual-process shadow. Pull the Pod-cache decision forward from
Phase 3 to Phase 2: Phase 2 adds up to ten informers under per-controller
ownership (about 2 MiB each if the #2336 estimate holds), which alone would
exceed the 8 MiB target, whereas pod-gc's two informers already exist. The
"sharing saves 0.1-0.3 MiB" estimate must be re-measured first; it is
contradicted by the only per-informer datum we have (see Q2).

Upstream sources fetched with `gh api` at release-1.37 into
`temp/research/up/` (gitignored); paths below are repo-relative upstream.

## Q1. Upstream behaviour per controller

Defaults (`pkg/controller/*/config/v1alpha1/defaults.go`): endpoint
`ConcurrentEndpointSyncs=5`; endpointslice `ConcurrentServiceEndpointSyncs=5`,
`MaxEndpointsPerSlice=100`; mirroring `MirroringConcurrentServiceEndpointSyncs=5`,
`MirroringMaxEndpointsPerSubset=1000`. Batch period defaults to 0.

### endpointslice (`pkg/controller/endpointslice/endpointslice_controller.go`, `staging/src/k8s.io/endpointslice/`)

- Inputs: Services (selector, ports, `publishNotReadyAddresses`, `ipFamilies`,
  `clusterIP`, type ExternalName skipped, nil selector skipped, annotations
  `service.kubernetes.io/topology-mode`, `trafficDistribution`, deletionTimestamp);
  Pods matching the selector (labels, deletionTimestamp, phase, `podIPs`, Ready
  condition, `spec.nodeName/hostname/subdomain`, containers' and restartable
  init containers' named ports, for `FindPort`, `utils.go:381`); Nodes (zone
  label, plus allocatable CPU and Ready for topology hints); own slices selected
  by labels `kubernetes.io/service-name` + `endpointslice.kubernetes.io/managed-by
  =endpointslice-controller.k8s.io` (`:393-401`).
- Outputs: slices created with `generateName`, ownerRef to the Service, labels
  copied from the Service, `endpointslice.kubernetes.io/managed-by`; one slice
  set per (address type, port-map). Create, update (full PUT) and delete.
- Pod to endpoint (`utils.go:38-70`): `serving = Ready condition`,
  `terminating = deletionTimestamp != nil`, `ready = publishNotReady ||
  (serving && !terminating)`. Terminating pods are included
  (`ShouldPodBeInEndpoints(pod, true)`, `reconciler.go:~200`); only terminal
  phases and IP-less pods are dropped (`util/controller_utils.go:180`).
- A pod whose Node is missing is skipped and the sync returns an error (retry),
  unless `publishNotReadyAddresses` (`reconciler.go:~213-228`).
- Dual-stack: address types come from `service.Spec.IPFamilies`, with fallbacks
  for empty families (clusterIP family, or both for headless; `utils.go:279`).
  Slices of unsupported address types are deleted. Pod IPs are filtered by family.
- Packing (`reconciler.go:499-640`): keep desired endpoints already present,
  fill modified slices (sorted by length) up to `maxEndpointsPerSlice`, put a
  small remainder into an unchanged slice that fits (`getSliceToFill`), else
  create. Endpoints are drawn with `PopAny()` from a map, so slice names and
  packing are nondeterministic. `finalize` (`:402-470`) converts a create+delete
  pair into an update to cut churn, skips creates when the Service is deleting,
  and swallows `NamespaceTerminating`.
- Placeholder: a Service with no matching pods keeps one empty slice with no
  ports (`reconciler.go:265`); this is what "selector matches no pods"
  asserts.
- `EndpointSliceTracker` (`syncService:~419`) returns `StaleInformerCache` when
  the informer has not yet caught up with the controller's own writes. Without
  it a lagging cache plus `generateName` creates duplicate slices.
- Batching: pod events go through a pod queue keyed by `PodProjectionKey` (diff
  of old vs new pod: labels, hostname/subdomain, readiness, IPs, deletion;
  `controller_utils.go:208`) then `serviceQueue.AddAfter(batch)`. Slice-change
  events enqueue the service with at least 1 s delay
  (`endpointSliceChangeMinSyncDelay`, `:67`). Retry: rate-limited, 15 tries,
  1 s to 1000 s.
- Topology: `TopologyAwareHints` (annotation `Auto`; needs zone labels on all
  nodes and CPU totals, `topologycache.go`) and `trafficDistribution`
  (`PreferClose`, `PreferSameZone`, `PreferSameNode`; `trafficdist.ReconcileHints`,
  `reconciler.go:342`). Only populated when zones exist.

### endpoint (`pkg/controller/endpoint/endpoints_controller.go`)

- Inputs: Services, Pods, Endpoints (own). Output: one `v1.Endpoints` per
  selector Service with label `endpoints.kubernetes.io/managed-by=
  endpoint-controller` (`:73-76`), subsets grouped by port, repacked, ready vs
  `notReadyAddresses`.
- `ShouldPodBeInEndpoints(pod, publishNotReadyAddresses)` (`:410`): terminating
  pods are DROPPED unless `publishNotReadyAddresses` (the opposite of
  endpointslice). Addresses use one pod IP of the Service's primary family
  (`:223-238`); headless without ports yields a port-less subset (`:430`).
- Truncation: more than `maxCapacity=1000` addresses are cut and the annotation
  `endpoints.kubernetes.io/over-capacity: truncated` is set; cleared otherwise
  (`:65-70`, `:499`). Update is skipped when subsets (or their repacked form),
  labels and the annotation are already correct.
- Staleness guard: errors when the cache resourceVersion was already processed
  (`:~466`). Deletes Endpoints when the Service is gone. Skips leader-election
  Endpoints.

### endpointslicemirroring (`pkg/controller/endpointslicemirroring/`)

- Inputs: Endpoints, Services, EndpointSlices. Mirrors an Endpoints only when
  the Service exists with NO selector, the Endpoints lacks label
  `endpointslice.kubernetes.io/skip-mirror=true`, and has no leader-election
  annotation (`controller.go:365-379`, `:325-335`); otherwise deletes mirrored
  slices. Slices carry `managed-by=endpointslicemirroring-controller.k8s.io`.
- One slice per (address type, port-map); Endpoints subset addresses beyond
  `mirroringMaxEndpointsPerSubset` (1000) are skipped with an event
  (`reconciler.go:84-129`); invalid addresses skipped. Labels and annotations are
  copied (minus `last-change-trigger-time`, `last-applied-configuration`,
  `reconciler.go:205`). An unchanged single slice is not rewritten.
- Needs the apiserver `endpointslices/restricted` RBAC verb path; the default
  `kubernetes` Endpoints carries skip-mirror (apiserver-owned; verify it still
  does, because "API Server should have Endpoints and EndpointSlices pointing to
  API Server" is in the baseline).

## Q2. Informer sharing

Facts in the code: `Informer<T>` keeps `Mutex<HashMap<String,T>>` with key-only
`Event` callbacks and no index (`crates/kcm/src/informer.rs:104-150`). Two
gaps for Phase 2 regardless of option: (a) endpointslice and endpoint need the
OLD pod to compute `PodProjectionKey` (label changes must also enqueue the
services the old labels matched); `s.insert()` already returns the old value,
so the event must carry it; (b) there is no namespace index, so "pods matching
Service X" is a full scan, O(services x pods) on startup. Add a per-namespace
map (the key becomes `(ns,name)`).

Memory evidence (per-object): `scripts/conformance/kcm-pod-bytes.txt` measured
3508 B/pod (Pss_Anon delta over 10011 pods) for the hyper+narrow informer;
allocator-only 1845 B. A GcPod (`#2338`) is far smaller; an endpoint-capable
pod (labels map, podIPs, container/sidecar port tuples, Ready bool, hostname,
subdomain, nodeName, ownerRefs for Phase 3) is my estimate 1.0-1.5 KB live;
unmeasured. Fixed cost: the only datum is #2336 review, idle 4.77 to 6.87 MiB
going from 1 to 2 informers/controllers (mayor-rh8y3.6 note), about 2 MiB per
informer. Plausible cause is the LIST page working set that glibc keeps
(page_limit 500, body + lossy String + `Value` triple copy, mayor-oyjd6.9 item 3),
not the structure itself. If so, sharing saves little only after that copy is
fixed; if not fixed, informer count is the dominant fixed cost.

| | A per-controller narrow | B shared, union shape, fan-out | C shared per-resource + per-controller projection |
|---|---|---|---|
| Informers in Phase 2 | 10 (ep 3, eps 4, mirror 3) | 5 (+0 over pod-gc's Pods/Nodes after refactor) | 5, plus a derived index per controller |
| Fixed cost (at 2 MiB/informer, unverified) | +16-20 MiB | +6 MiB | +6 MiB + indexes |
| Per pod | 3 copies x ~0.7-1 KB | 1 copy x ~1.0-1.5 KB | 1 copy + small projection |
| Complexity | lowest, repeats #2338 | one generic `Shared<T>` registry; key fan-out on current_thread (a `Vec<Fn(Event)>` or per-subscriber queue, no locks across tasks) | highest |
| Phase 3 | each of RS, Deployment, Job, STS, DS adds a Pod informer | RS/RC/Job/STS/DS read the same Arc store; union grows by ownerRefs, finalizers, annotations, creationTimestamp, condition transition times | same as B |
| Risk | memory miss | bloat of union (about 100-200 B/pod for fields pod-gc ignores) | over-engineered |

**Recommendation: B**, pulled forward. One `Shared<T>` per resource, stored as
`Arc<T>`, subscribers get `Event{key, old: Option<Arc<T>>}` into their own
workqueue. Phase 3's DaemonSet needs only `nodeName`, ownerRefs, phase and
conditions from pods, so affinity/tolerations never enter the union. Gate: before
locking, run the mayor-rh8y3.6 method (0 vs 1000 pods, 1 vs N informers on the
same VM) to confirm the 2 MiB-per-informer reading; if the cost is the LIST peak,
fix mayor-oyjd6.9 item 3 first (smaller `page_limit`, parse once from bytes).

## Q3. Shadow mode

Rust in dry-run alongside Go breaks "never run Go and Rust copies together" in
letter (not in effect: no dual writes). It needs operator approval (Q6-2).

Mechanics if approved: `--shadow` swaps the write sink for a recorder and binds
a read-only RBAC role, so shadow cannot write structurally. Rust watches the
Go-written slices/Endpoints and, per Service, compares `desired` to actual after
normalisation: ignore names, `resourceVersion`, ordering, trigger-time
annotation and the PopAny packing; compare per (service, address type, port-map)
the SET of endpoints by `targetRef.uid` + conditions, `nodeName`, `zone`,
`hostname`, ports, labels, ownerRef. Report only divergences that persist for
longer than a settle window (10 s), since Go and Rust caches race. Cost: sink
trait, normaliser and diff report, about 300-500 LOC for eps, less for endpoint;
memory of a shadow run is not representative (both caches resident).
Payoff: the full 2-node suite then differentially tests every Service-using
spec (about 20 baseline specs name endpoints; far more use Services).

Cheaper and sufficient first step (the gates' L3): factor the pure function and
replay recorded `(service, pods, nodes, slices)` JSON from a live Go cluster
through it in `cargo test`, with synthetic scenarios (publishNotReady, terminating,
dual-stack where the rig supports it, 250 pods, selector change, port rename).
Deterministic, no runtime harness, no policy exception.

**Recommendation:** pure function plus offline corpus plus L1 plus `--focus`
for all three; add live shadow only for endpointslice (the one with a complex
non-conformance-covered reconcile) and only if the first full-suite run shows
corpus gaps. Skip shadow for mirroring (small; one conformance spec plus the
multi-subset spec).

## Q4. Verification plan

Spec names are from `scripts/conformance/kcm-baseline-specs.txt` and the
release-1.37 `test/e2e/network/{endpoints,endpointslice,endpointslicemirroring}.go`.
Regexes (bracket-escaped):

- endpoint:
  `\[sig-network\] EndpointsController should create Endpoints for Pods matching a Service \[Conformance\]`,
  `\[sig-network\] EndpointsController should create and delete Endpoints for a Service with a selector that matches no pods \[Conformance\]`,
  `\[sig-network\] Endpoints should test the lifecycle of an Endpoint \[Conformance\]`.
- endpointslice: `\[sig-network\] EndpointSlice should create Endpoints and EndpointSlices for Pods matching a Service \[Conformance\]`,
  `... should create and delete EndpointSlices for a Service with a selector that matches no pods \[Conformance\]`,
  `... should support a Service with multiple ports specified in multiple EndpointSlices \[Conformance\]`,
  `... should support a Service with multiple endpoint IPs specified in multiple EndpointSlices \[Conformance\]`
  (API-operations spec is apiserver-only).
- mirroring: `\[sig-network\] EndpointSliceMirroring should mirror a custom Endpoints resource through create update and delete \[Conformance\]`
  (non-conformance `should mirror a custom Endpoint with multiple subsets and same IP address` also runs under `--focus`).
- Service-level consumers (kube-proxy sees slices): `\[sig-network\] Services should serve multiport endpoints from pods \[Conformance\]`,
  `Services should serve endpoints on same port and different protocols`, `Service endpoints latency should not be very high` (latency spec is the one that
  detects a 1 s batching regression), and `API Server should have Endpoints and EndpointSlices pointing to API Server`.
- Not exercisable here: `Topology Hints should distribute endpoints evenly`, `TrafficDistribution` specs
  (need zones, multi-node labels; not in baseline), dual-stack (`IPv6DualStack` feature). Cover by corpus only.

L1 black-box scenarios (mayor-anvu2 style) that conformance does not assert:
terminating pod (serving=true, ready=false vs Endpoints dropping it),
`publishNotReadyAddresses`, over-capacity (1001 addresses to Endpoints; 101 pods
to two slices), headless named `targetPort` mismatch across pods (two port-maps),
selector add/remove (slices <-> mirroring handoff), Service delete, pod label
flip (old service must also resync), namespace terminating, restart of Rust
adopting existing Go-created slices with zero writes (`apiserver_request_total`
`user` label, #2301, must show no PUT/POST/DELETE on an idle cutover).

## Q5. Ordering and client prerequisites

**Order:** PR0 shared informer registry + old-in-event + per-ns index + pod-gc
migrated, with the Phase 2 memory re-measure; PR1 endpointslice (includes the
pure function, tracker, reconciler lib); PR2 endpoint (reuses
`ShouldPodBeInEndpoints`, pod-diff, service lookup); PR3 mirroring. Hints and
`trafficDistribution` after PR1 behind the corpus; a no-zone cluster never
enters that path, so deferral is safe but must be recorded, not dropped.
Separate PRs keep each rollback line in `kcm-ported-controllers.txt`
independent. Do not ship endpointslice without the tracker: stale-cache plus
`generateName` duplicates slices.

**Client work before Phase 2** (writes are now the hot path):
1. Connection reuse for writes: politeia opens a fresh TCP+TLS connection per
   request (mayor-oyjd6.9 item 2); a 100-pod rollout is hundreds of PUTs, each a
   TLS handshake and possibly a getaddrinfo on the blocking pool.
2. Resolve the kubeconfig host once (mayor-oyjd6.9 item 5) instead of relying on
   `max_blocking_threads(1)`, which head-of-line-blocks every controller.
3. Request timeout: politeia checkout `ad8fece` has `REQUEST_TIMEOUT=30 s`
   (`lib.rs:600`) and a per-frame watch idle timeout, so the mayor-oyjd6.8
   suspicion is partly answered; I did not confirm `ad8fece` is the `v0.3.2` tag
   the crate pins. With one serial worker per controller, 30 s per hung call
   stalls a controller; Phase 2 needs concurrent workers (upstream runs 5), so
   spawn N tasks per controller on current_thread.
4. Per-item exponential backoff (workqueue fixed 2 s retry,
   `workqueue.rs:13`; upstream 1 s to 1000 s, 15 tries) because 409 storms are
   expected on slice updates.
5. A PUT with `resourceVersion` and 409 handling, plus batch AddAfter. The
   generic `request(method,path,body)` already allows PUT.
Items 1-4 are prerequisites; 5 belongs to PR1.

## Q6. Risks and open questions

1. **Memory miss is structural, not hypothetical.** Phase 1's pods + nodes +
   cm informers already cost; Phase 2 adds Services, Endpoints, EndpointSlices.
   Slices are the big new object class (a 100-endpoint slice is tens of KB). The
   cache for EndpointSlices could be narrowed to own-managed slices via a
   `labelSelector` (`managed-by`), and Endpoints via the label for the endpoint
   controller; mirroring needs unlabelled Endpoints for selector-less Services.
   Recommendation: label-selected informers, narrow structs, and report Phase 2
   Pss_Anon by informer with the 0-vs-N method before merging PR1. If the 8 MiB
   target cannot hold with Phase 2, re-open the embedded-in-apiserver option
   (state doc threshold: saving at least 4 MiB).
2. **Shadow vs the "never both" rule.** Recommendation: allow read-only shadow
   for endpointslice only, operator to decide; otherwise corpus only.
3. **Write churn at cutover.** Any trivial difference (annotation, ordering)
   rewrites every slice, spiking kube-proxy. Recommendation: the corpus tests
   include "adopt Go output, zero writes" as a property.
4. **Informer cache lag** (tracker). Recommendation: port tracker and the Endpoints
   resourceVersion guard in PR1/PR2; add a stub-apiserver test that serves a stale
   cache and asserts no duplicate create (fails on revert).
5. **Last-change-trigger-time annotation** (`endpoints.kubernetes.io/
   last-change-trigger-time`; it needs pod creation timestamps in the cache and a
   per-service tracker). It feeds the `endpoints_programming_duration` SLI
   only. Recommendation: do not port; document the deviation, and keep it out of
   the equality check.
6. **Topology hints and trafficDistribution.** Recommendation: defer to PR1b,
   corpus-only verification; no zone labels in the rig, so no e2e.
7. **Serial worker on current_thread.** One 30 s hang stalls the controller.
   Recommendation: N worker tasks per controller (5 matches upstream), the
   queue already dedups per key.
8. **RBAC.** Add a Phase 2 ClusterRole (`endpoints`, `endpointslices` verbs,
   `endpointslices/restricted`, `services`/`pods`/`nodes` watch, events
   create) to `scripts/conformance/rust-kcm-rbac.yaml`, pinned as in Phase 1.
   Events: the Rust process has no event recorder; decide whether to emit
   `FailedToUpdateEndpointSlices`-type events. Recommendation: log only.

Top operator decisions: (1) pull the shared Pod/informer registry forward to
Phase 2 (B); (2) shadow policy; (3) accept that Phase 2 may miss 8 MiB and set
the re-measure gate that triggers the embedded alternative.

Not verified: informer memory numbers for Phase 2 shapes, the 2 MiB/informer
attribution, the politeia tag/checkout match, and the `kubernetes` Endpoints
skip-mirror label.
