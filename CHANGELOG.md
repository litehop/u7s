# Changelog

User-visible changes to u7s releases. Pre-releases (snapshots) are not listed
individually; their changes land in the next release's section. Each minor
release ends with a `### Benchmark` line linking its stamped
[capacity benchmark](docs/capacity.md) (date, git SHA, VM shape).

## [Unreleased]

### Added

- `u7s-kcm` runs `certificatesigningrequest-cleaner-controller` and
  `podcertificaterequest-cleaner-controller`, as upstream: finished or abandoned
  CertificateSigningRequests and stale PodCertificateRequests are deleted.
- `u7s-kcm` serves the kube-controller-manager secure port (`--secure-port`, default 10257):
  `/healthz` open, `/metrics` behind delegated authentication and authorization
  (`--authentication-kubeconfig`, `--authorization-kubeconfig`, the
  `extension-apiserver-authentication` ConfigMap), with the HPA controller's seven
  `horizontal_pod_autoscaler_controller_*` metrics.
- `u7s-kcm` runs `kube-apiserver-serving-clustertrustbundle-publisher-controller`, publishing
  the root CA as the `kubernetes.io/kube-apiserver-serving` ClusterTrustBundle and removing
  stale bundles of that signer.

### Breaking

- PersistentVolume, PersistentVolumeClaim and VolumeAttachment objects are
  now validated like upstream: unknown access modes, reclaim policies and
  volume modes, capacity keys other than `storage`, non-positive quantities,
  malformed names, class names and selectors, and invalid volume source
  fields are rejected with 422 instead of being stored.
- FlowSchema, PriorityLevelConfiguration and APIService writes that upstream rejects
  with a 422 are refused: bad `matchingPrecedence`, missing priority level, malformed
  rules and subjects, impossible queuing, edits to the mandatory `exempt` and
  `catch-all` objects, and an APIService whose name is not `version.group` or whose
  priorities are out of range.
- Creating or updating a Service now fails with 422 where v0.5.0 silently accepted it: a
  `nodePort` on a `ClusterIP` Service, a `healthCheckNodePort` unless the Service is a
  `LoadBalancer` with `externalTrafficPolicy: Local`, and an `externalTrafficPolicy` on a Service
  that is not externally accessible. v0.5.0 stripped these; upstream rejects them.
- Deployments, ReplicaSets, StatefulSets, Jobs and CronJobs whose pod template has a container
  without a `name` or `image`, DaemonSets whose selector is empty or does not match the template
  labels, and pod updates that add or remove containers are now rejected with 422, matching
  upstream.
- Creating or updating a `LoadBalancer` Service whose `spec.loadBalancerClass` is not a qualified
  name (e.g. contains spaces or more than one `/`) now fails with 422, matching upstream.
- A Service's `status` written through PUT, PATCH or server-side apply on the main resource,
  which worked in v0.5.0, is now ignored; write it through `services/status`.

### Fixed

- Service now has a `status` subresource: PUT, PATCH and server-side apply of a Service keep
  the stored `status` (e.g. a load balancer's `status.loadBalancer.ingress`), and only
  `services/status` writes change it, as upstream.
- Creating a Service (POST or server-side apply) now discards any client-supplied `status`, as
  upstream does; previously a `status.loadBalancer` was persisted.
- The Rust kube-controller-manager replays a 429 or 5xx after the `Retry-After`
  response header, as client-go does, instead of reading the delay from the
  Status body.
- Server-side apply drops a manager whose fieldset becomes empty (an applier that
  omits its last field, or an Update that empties a map), and a non-apply write
  that sets an empty `data`, `labels`, `annotations` or `nodeSelector` map stores
  it absent, matching upstream.
- A Service type change now drops every field upstream's `dropTypeDependentFields` drops
  (`healthCheckNodePort`, `allocateLoadBalancerNodePorts`, `loadBalancerClass`,
  `externalTrafficPolicy`, `nodePort`s) only when the request left it unchanged, and releases the
  freed ports; a changed value is rejected (422) instead of silently wiped.

## [0.5.0] - 2026-12-11

### Breaking

- Node names longer than 63 characters, accepted by v0.4.5 through v0.4.7,
  are no longer supported, matching upstream's hostname-label limit.
  `install.sh` refuses them and such Nodes fail apiserver label validation.
  Re-join affected nodes with a `--node-name` of 63 characters or fewer
  before upgrading. (#2205, #2197)
- 12 kube-controller-manager controllers are disabled by default:
  `certificatesigningrequest-cleaner`, `persistentvolume-expander`,
  `resourceclaim`, `device-taint-eviction`, `ttl`,
  `legacy-serviceaccount-token-cleaner`, `validatingadmissionpolicy-status`,
  `storage-version-migrator`, `storageversion-garbage-collector`,
  `kube-apiserver-serving-clustertrustbundle-publisher`,
  `podcertificaterequest-cleaner`, `podgroup-protection`. Re-enable one with
  `install.sh --enable-controller <name>` (or `U7S_ENABLE_CONTROLLERS`); see
  `docs/install.md`. (#2539, #2547)
- The apiserver serves TLS 1.3 only; TLS 1.2 clients are rejected.
  (#2469)
- CEL expressions nested deeper than 96 levels are rejected, in CRD rules
  (was 250) and admission policies (was 128). (#2260)
- An empty or wildcard `--apiserver-cert-extra-sans` entry fails startup, and
  the serving cert no longer includes `host.lima.internal`. Add the name with
  `--apiserver-cert-extra-sans` if clients use it. (#2247, #2232)
- The scheduler ignores pods whose `spec.schedulerName` is neither empty nor
  `default-scheduler`. (#2242)
- Client-signer CSR certificates contain the leaf only; the signing
  intermediate is no longer appended. kubelet-serving certificates keep it.
  Verifiers outside the apiserver that trust only the root must be given the
  intermediate. (#2506)
- The node authorizer denies by default: a client authenticating as a node can
  read only resources tied to that node's own pods (plus the static set of
  services, endpoints, events, CSRs and a few others). Grant anything else
  through RBAC bound to a non-node identity. (#2498, #2495, #2492, #2328)
- Pod, ReplicationController, PodTemplate and DaemonSet objects without a spec
  are rejected with 422 on create, update and patch; previously they were
  accepted. Stored spec-less objects now fail every update, including
  finalizer removal. Delete them or add a spec before upgrading. (#2642)
- `events.k8s.io/v1` Events are validated strictly: `eventTime` is required,
  `count` and `source` are rejected, and `type` must be `Normal` or `Warning`.
  Clients that omit `eventTime` or send the rejected fields now get 422.
  (#2524)
- Kubelet mirror pods whose volumes name only a volume without a type are
  rejected with 403 "unknown volume type", and creating a mirror pod for a
  missing Node returns 404 (was 403). (#2538)
- DELETE, DeleteCollection and eviction of an unscheduled pod or one in phase
  Failed/Succeeded hard-delete it with grace 0, overriding an explicit
  `gracePeriodSeconds` above 0. Eviction of an unhealthy unscheduled pod no
  longer gets a PDB 429. (#2404)
- Service, Ingress, IngressClass and IPAddress objects missing required spec
  fields are rejected with 422 (was accepted). (#2645)
- Service, Ingress, IngressClass and IPAddress validation now matches upstream
  (port names and numbers, DNS names, paths, IPs/CIDRs); objects upstream
  rejects are rejected with 422.
- PersistentVolume, PersistentVolumeClaim and VolumeAttachment objects missing
  required spec fields are rejected with 422 (was accepted). (#2648)

### Added

- Workers refresh their CA bundle hourly through `u7s-ca-refresh`. (#2405)
- `--pki-key-algorithm ml-dsa-65` selects ML-DSA-65 certificates; ECDSA P-256
  stays the default. (#2467)
- The apiserver repairs leaked Service IPs and nodePorts every 3 minutes and
  reports conflicts as Events. (#2543)
- `apiserver_request_total` has a bounded `user` label, and per-identity and
  per-IP open-connection gauges are exported. (#2301, #2468)
- `docs/upgrading.md`: single upgrade guide plus a verified backup and
  restore procedure. (#2193, #2199)

### Changed

- The bundled beep LoadBalancer is now v0.9.0. (#2610)
  - Its redirected-return packet mark is now `0x00003000` (was `0xbeeb0001`),
    clear of kube-proxy, Cilium, Calico and Tailscale marks. This is
    defensive: no released beep overlapped kube-proxy's `0x4000`/`0x8000`, so
    existing clusters were unaffected.
  - The CONFIG map pin is recreated on first start (16 to 96 bytes).
  - The `FRONT_MISSES` map pin is recreated on first start (2 to 4 slots), so
    its counters reset.
  - Egress now drops a backend's oversized TCP and UDP reply fragments bound
    for external clients instead of leaking them with the pod's source
    address. Keep replies within the pod MTU.
- Kubernetes target is 1.37.3 (was 1.37.1). (#2277)
- The apiserver prefers the hybrid X25519MLKEM768 group; classical key
  exchange is still accepted. (#2469, #2202)
- Request bodies are capped at 3 MiB (was 4 MiB) with a 6 MiB in-flight
  total, and over-limit bodies get a 413 Status. (#2235, #2527)
- Proxied requests time out after 60 s waiting for upstream headers, which
  upstream does not do. (#2243)
- Per-kubelet watch cap is 128 (was 64); system and addon watches use a
  reserved pool so tenants cannot starve kube-proxy or CoreDNS. (#2372, #2611)
- The scheduler binds and preempts by pod UID. (#2295, #2311)
- `kubectl get` Table output carries upstream's printer columns and AGE
  formatting for every built-in kind. (#2617, #2628, #2630, #2632)
- Resource categories, error Statuses (AlreadyExists, Conflict, 410 Expired,
  Accept-negotiated encoding, 413 text), Event limits and discovery ETags match
  upstream. (#2529, #2504, #2541, #2513, #2514, #2536, #2530)
- HorizontalPodAutoscalers are stored once at `autoscaling/v2` and served
  at v1 and v2 through version conversion. Existing HPAs gain
  `minReplicas: 1` and the default CPU metric on read, and v1 reads carry
  conversion annotations. (#2563, #2566, #2567, #2576)

### Fixed

- Writes: PUT, PATCH, SSA, DELETE and eviction no longer resurrect deleted
  objects or overwrite concurrent writes, and honour preconditions,
  `gracePeriodSeconds` and immutable metadata (422). (#2204, #2215, #2297,
  #2298, #2322, #2302, #2440)
- JSON patch works on `scale` and `pods/status`; merge-patch `null` deletes
  the key; no field is served or stored as an autovivified `null`.
  `/scale` accepts null and removed `replicas` on every target and patch
  shape, and a null `replicas` reads as 0. kube-controller-manager no longer
  writes null fields, and ResourceQuota status omits empty `hard`/`used`.
  (#2226, #2229, #2329, #2638, #2643, #2629, #2619, #2636, #2641)
- Server-side apply prunes dropped fields and handles atomic structures and
  CRD map keys like upstream. (#2601, #2606, #2609, #2618, #2626)
- Validation parity for labels, Jobs, CRDs (including `nullable`),
  namespaces, status writes and webhook configs;
  every stored object gets a `uid` and `creationTimestamp`. (#2197, #2415,
  #2424, #2392, #2551, #2533, #2474)
- Watch and LIST: no lost objects on `rv=0` watches or selector-scoped
  replay, upstream Status bodies for malformed resourceVersions, and
  consistent pagination and selectors for custom resources. An empty
  `resourceVersion=` is treated as unset. Custom-resource defaulting handles
  explicit nulls like upstream: defaulted, pruned or kept when `nullable`.
  (#2278, #2531, #2350, #2367, #2382, #2355, #2544)
- ResourceQuota covers PVC storage on create and resize and
  VolumeAttributesClass. (#2584, #2589)
- `install.sh`: a changed `--pod-mtu` rolls flannel, worker upgrade verifies
  the full certificate chain, a pre-keyring `sa.key` is detected with its
  remedy. (#2200, #2293, #2234)

### Security

- Node authorizer denies by default and scopes ServiceAccounts, PV-referenced
  Secrets, VolumeAttachments, ResourceClaims and PodCertificateRequests to the
  node's own pods; kubelets may use generic ephemeral-volume PVCs. (#2498,
  #2495, #2492, #2328)
- Tokens bound to a deleted Secret or Node are revoked. (#2522)
- `pods/resize` is subject to quota and LimitRange; APIService backends no
  longer follow redirects; a client certificate with an empty CN no longer
  authenticates; ClusterTrustBundle writes require `attest`. (#2385, #2393)
- Join-token secrets are 16 characters over `[a-z0-9]`, about 83 bits (were
  64), as they key the cluster-info signature. (#2600)
- install.sh writes kubelet config and systemd units mode 0600. (#2381)
- Bounded memory for HTTP/2 pre-admission, request bodies, proxied uploads,
  regex compilation and CRD patterns. (#2477, #2422, #2286, #2289, #2528)

## [0.4.7] - 2026-11-18

### Changed

- The apiserver records the store's on-disk format and refuses to start on a
  store written by a newer u7s. Downgrades are not supported. (#2182)

### Fixed

- StatefulSet pods were deleted and recreated every ~30 s (`collisionCount`
  climbing without bound) when the pod template contained `<`, `>` or `&`,
  for example a shell command with a redirect. ControllerRevisions are now
  served with the same JSON escaping the controllers compare against.
  `kubectl api-resources` and `kubectl get controllerrevisions` now list
  `controllerrevisions`, which were previously reported as not served.
  (#2184)

## [0.4.6] - 2026-11-18

### Added

- Pod MTU is now derived from the NIC MTU minus the Geneve overhead of the
  bundled beep load balancer (74 bytes on an IPv4 underlay, 94 on IPv6 or
  dual-stack; 1460 gives 1386, 1500 gives 1426). Without this, full-size pod
  packets through the load balancer depended on IP fragmentation.
  `--pod-mtu <N>` or `U7S_POD_MTU` overrides it (minimum 1280, not above the
  NIC MTU; refused with `--join`). An explicit value is saved and reused on
  later `install.sh` re-runs. The MTU is cluster-wide: a worker with a smaller
  NIC than the control plane needs the control plane installed with a fitting
  `--pod-mtu`. Changing it on an existing install takes effect only after
  restarting flannel (`kubectl -n kube-flannel delete pod -l app=flannel`),
  and then only for pods created afterwards. (#2177)

### Changed

- flannel images are pulled from docker.io (pinned by digest) instead of
  ghcr.io, so IPv6-only nodes can pull them. (#2177)
- `install.sh` downloads now share one overall deadline. Slow links that keep
  making progress are no longer aborted, and a dead mirror fails in about 90 s
  instead of about 210 s. (#2175)
