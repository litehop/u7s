# SSA oracle wave (k3s v1.37.3+k3s1)

Bead: mayor-lzetu (also mayor-wmpve, mayor-fe7pd, mayor-onz07, mayor-4y3by, mayor-a6611)

All six beads' premises are confirmed by a real upstream apiserver, with three refinements: onz07's premise is half wrong (Update-op managers do get ` using <apiVersion>`), a6611's non-nullable null is rejected 422 rather than pruned, and fe7pd's `.` rule is "absent in the old Go object" (omitempty-zero or new list item), not pointer-ness alone.

## Method

- Oracle: throwaway Lima VM `u7s-oracle` (stock `template:default`, Ubuntu 26.04 arm64, 2 CPU), k3s `INSTALL_K3S_VERSION=v1.37.3+k3s1`; `kubectl version` Server `v1.37.3+k3s1`. Run 2026-12-11T13:57Z to 14:04Z. VM deleted afterwards.
- Every cell: fresh namespace `c-<cell>`, `kubectl apply --server-side --field-manager=<m>` for Apply managers; `kubectl create|replace|patch --field-manager=<m>` for Update managers; read back with `kubectl get ... -o json --show-managed-fields`. The scripts and raw logs lived in the gitignored `temp/oracle/` of the worker worktree; the tables below quote what is needed.
- managedFields excerpts are `[manager, operation, apiVersion, fieldsV1]`, k3s' own status-controller entries omitted.
- Pitfall found while running: unquoted `y` in kubectl YAML is the boolean `true` (`{x: y}` fails typed-patch validation); all cells that matter used quoted values and were re-run.
- Where u7s behaviour is cited it is from the bead text (lima-node-4 runs), not re-measured here.

## mayor-lzetu: Update that creates `{}` / turns non-empty map into `{}`

Verdict: premise confirmed, and wider than the bead says. Upstream drops an emptied omitempty map from the object AND from every manager, and any manager left empty (Apply or Update) disappears. Both cells (v4, C2) plus the variants below must be fixed together.

| cell | input | oracle result | managedFields |
|---|---|---|---|
| v4a | `kubectl create` ConfigMap `data: {}`, `binaryData: {}` (mgr upd) | `data`, `binaryData`, `labels` all null (absent) | none at all (empty list) |
| v4b | create CM `data:{a:b}`, `labels:{}`, `annotations:{}` | labels/annotations null | `upd Update v1 {"f:data":{".":{},"f:a":{}}}`; no labels/annotations entry |
| v4c | CM exists, merge-patch `{"data":{}}` (mgr upd) | `data` null; kubectl says "patched (no change)" | only `base {"f:immutable":{}}`; upd has no entry |
| v4d | same via JSON-patch `add /data {}` | data null, "no change" | upd no entry |
| v4e | same via `kubectl replace` with `data: {}` | data null | upd no entry |
| v4f | create Deployment with `template.spec.nodeSelector: {}` | nodeSelector null | upd entry has no `f:nodeSelector` |
| C2a | upd creates data{a,b}; app Applies data{c}; upd2 JSON-patch `replace /data {}` | data null | before: `app {"f:data":{"f:c":{}}}`, `upd {"f:data":{".":{},"f:a":{},"f:b":{}}}`; after: EMPTY list (app and upd dropped, upd2 no entry) |
| C2b | same with `metadata.labels` (upd create `{u}`, app Apply `{x}`, upd2 replace `{}`) | labels null | EMPTY list |
| C2c | Update-only create data{a}; upd2 replace `{}` | data null | EMPTY list |
| C2d | upd create, app Apply, `kubectl replace` with `data: {}` (upd2) | data null | EMPTY list |
| C2e | upd create data{a}; the SAME manager upd JSON-patches `{}` | data null | EMPTY list |
| C2f | upd create data{a}; merge-patch `{"data":null}` (upd2) | data null | EMPTY list |

Most likely to change the fix: the emptied-map case removes the Apply manager's entry too (C2a: `app` owned only `f:data.f:c`, gone), so the fix is "store nil, then re-run empty-manager pruning", not only "do not record f:X:{}" for the updater.

## mayor-wmpve: Apply omitting previously applied field leaves `Apply {}`

Verdict: premise confirmed. Upstream removes the manager entry when its set becomes empty, for map members, scalars, empty-map members, and nested Deployment fields.

| cell | input | oracle result | managedFields after |
|---|---|---|---|
| iv2a | m1 applies CM `data:{a:1}`, then CM with no data | data null | EMPTY list (m1 gone) |
| iv2b | m1 applies `labels{x}` + `data{a}`, then only labels | data null, labels kept | `m1 Apply v1 {"f:metadata":{"f:labels":{"f:x":{}}}}` (entry kept, shrunk) |
| iv2c | m1 data{a}, m2 data{b}; m1 re-applies without data | data `{b:2}` | only `m2 {"f:data":{"f:b":{}}}` |
| iv2d | m1 and m2 both `data{a:1}`; m1 omits | data `{a:1}` kept | only `m2 {"f:data":{"f:a":{}}}` |
| iv2e | m1 applies scalar `immutable:false`, then omits | immutable null | EMPTY list |
| iv2f | upd (Update) creates data{a}; m1 Apply data{b}; m1 omits | data `{a:1}` | only `upd Update {"f:data":{".":{},"f:a":{}}}` |
| iv2g | m1 applies `data: {}` (`m1 {"f:data":{}}`), then omits | data null | EMPTY list |
| iv2h | Deployment: m1 selector/template; m2 `minReadySeconds:5`, then m2 omits | minReadySeconds null | m2 entry gone; m1 unchanged |

Most likely to change the fix: iv2g, an Apply that owned only an empty map `f:data:{}` also disappears on omit, so the prune must also catch managers owning only empty-container members.

## mayor-fe7pd: Update-op `.` marker

Verdict: premise confirmed but the rule is not "Go pointer-ness". Observed rule: `.` is recorded on a non-leaf container path of an Update manager when the path is absent in the OLD typed object. With Go reflection that is: nil pointer structs, omitempty-zero (nil/empty) maps and slices, and every container inside a newly created list item (so non-pointer structs such as container `resources` get `.` there). `.` is never recorded for atomic structs/lists (leaf, e.g. `f:selector`, `f:rules`, `f:tls`, `f:requiredDuringSchedulingIgnoredDuringExecution`), for empty containers (leaf `{}`: `f:emptyDir:{}`, `f:resources:{}`, `f:securityContext:{}`), for a required slice without omitempty (`f:containers` has no `.`, `f:volumes`/`f:ports`/`f:volumeMounts` do), or for non-pointer structs on an existing path (`f:spec`, `f:strategy`, `f:template`, `f:metadata`).

Cells (all `kubectl create`, mgr `upd`, except f8):

| cell | `.` present | `.` absent (container with children) |
|---|---|---|
| f1 Deployment (rich) | `f:metadata.f:annotations`, `f:labels`, `strategy.f:rollingUpdate`, `template.metadata.f:annotations/f:labels`, `spec.f:affinity`, `f:affinity.f:nodeAffinity`, `f:securityContext` (ptr), `f:securityContext.f:seLinuxOptions`, container item `k:{"name":"c"}`, `f:lifecycle`, `f:lifecycle.f:preStop`, `f:preStop.f:exec`, `f:livenessProbe`, `f:httpGet`, `f:readinessProbe`, `f:readinessProbe.f:exec`, container `f:resources` (non-ptr, but inside new list item) + `f:limits`/`f:requests`, container `f:securityContext`, `f:capabilities`, `f:ports`, `f:volumeMounts`, `f:volumes`, volume items, `f:configMap` | `f:spec`, `f:strategy`, `f:template`, `f:template.f:metadata`, `f:template.f:spec`, `f:containers`, `f:selector` (atomic), `f:nodeSelector:{}` (atomic map), `f:emptyDir:{}` (empty ptr), `f:requiredDuring...:{}` (atomic), `f:items:{}`, `f:command:{}` |
| f2 StatefulSet | `f:ordinals`, `f:persistentVolumeClaimRetentionPolicy`, `f:updateStrategy.f:rollingUpdate`, `template.metadata.f:labels` | `f:updateStrategy` (non-ptr), `f:volumeClaimTemplates:{}` (atomic) |
| f3 Service | `f:ports`, port item, `f:sessionAffinityConfig`, `f:sessionAffinityConfig.f:clientIP` | `f:selector:{}` |
| f4 Ingress | `f:defaultBackend`, `f:defaultBackend.f:service` | `f:rules:{}`, `f:tls:{}` (atomic lists) |
| f5 PVC | `f:resources.f:requests` (map) | `f:resources` (non-ptr struct on existing path), `f:dataSource:{}`, `f:selector:{}` (atomic) |
| f6 HPA v2 | `f:behavior`, `f:behavior.f:scaleDown`, `f:scaleUp` | `f:metrics:{}`, `f:scaleTargetRef` |
| f7 DaemonSet | `f:updateStrategy.f:rollingUpdate`, `metadata.f:annotations` | `f:updateStrategy` |
| f7 Job | `f:podFailurePolicy`, `f:successPolicy` (ptrs), container item | `f:template`, `f:rules:{}` (atomic) |
| f9 Pod | `f:spec.f:securityContext`, container item, `f:livenessProbe`, `f:httpGet`, container `f:securityContext` | `f:spec`, `f:containers`, `f:resources:{}` |
| f10 CRD | `f:spec.f:conversion` (ptr) | `f:spec`, `f:names` (non-ptr), `f:versions:{}` |
| f8 strategic-patch on existing Deployment (upd2 adds container securityContext+livenessProbe and pod affinity) | `f:affinity`, `f:affinity.f:nodeAffinity`, `f:livenessProbe`, `f:livenessProbe.f:httpGet`, container `f:securityContext` | the existing container item `k:{"name":"c"}` has no `.` (not added), `f:template`, `f:spec` |

Key full lines: f8 `upd2 Update apps/v1 {"f:spec":{"f:template":{"f:spec":{"f:affinity":{".":{},"f:nodeAffinity":{".":{},"f:requiredDuringSchedulingIgnoredDuringExecution":{}}},"f:containers":{"k:{\"name\":\"c\"}":{"f:livenessProbe":{".":{},...},"f:securityContext":{".":{},"f:runAsUser":{}}}}}}}}`; f3 `{"f:spec":{"f:internalTrafficPolicy":{},"f:ports":{".":{},"k:{\"port\":80,\"protocol\":\"TCP\"}":{".":{},...}},"f:selector":{},"f:sessionAffinityConfig":{".":{},"f:clientIP":{".":{},"f:timeoutSeconds":{}}},...}}`.

Go pointer-ness data: `core/v1`, `apps/v1`, `batch/v1`, `autoscaling/v1`, `autoscaling/v2`, `networking/v1` `types.go` at tag `kubernetes-1.37.3` (`gh api repos/kubernetes/api/contents/<grp>/types.go?ref=kubernetes-1.37.3`); 256 pointer-typed non-scalar fields listed in the appendix. Consistent with every oracle cell above: each `.` on a struct-valued path in f1-f10 is on a pointer field, an omitempty map/slice, or inside a new list item. Pointer-ness alone is insufficient: the port also needs omitempty and "is the list item new" (already available from the compare). `Selector *metav1.LabelSelector` etc. are listed but atomic in the schema, so they get no `.`.

Most likely to change the fix: do not look up a pointer-ness table for non-pointer structs inside newly created list items; the `.` there is data-dependent (container `resources`/`f:resources` has `.` when non-empty inside a created container, not when the container pre-exists).

## mayor-onz07: conflict message

Verdict: premise half refuted. Apply-op owners: NO ` using`. Update-op owners: ` using <apiVersion>` IS present, where apiVersion is the owner's own managedFields entry apiVersion, regardless of the version the applier requests. u7s emits ` using` for both and joins per-field lines with newlines; upstream groups by manager.

Message grammar (from `message`, 409, `reason: Conflict`):
- one conflict: `Apply failed with 1 conflict: conflict with "<mgr>"[ using <apiVersion>]: <path>`
- several: `Apply failed with N conflicts: conflicts with "<mgr>"[ using <apiVersion>]:\n- <path>\n- <path>\nconflicts with "<mgr2>":\n- <path>` (managers in sorted order: editor, m1, m3)
- ` using <apiVersion>` only after Update-op managers.
- `details.causes[]`: one per (manager, field): `{"reason":"FieldManagerConflict","message":"conflict with \"<mgr>\"[ using <v>]","field":"<path>"}`; observed cause order was m3, m1, editor (reverse of message order).
- kubectl appends the "Please review the fields above..." help text (client side).

| cell | owner (op @version) -> requester | exact oracle text |
|---|---|---|
| X1 | m1 Apply@v2 -> m2 Apply@v2 maxReplicas | `Apply failed with 1 conflict: conflict with "m1": .spec.maxReplicas` |
| X2 | m1 Apply@v1 -> m2 Apply@v1 | `... conflict with "m1": .spec.targetCPUUtilizationPercentage`; m3 `.spec.maxReplicas`; m4 `.spec.scaleTargetRef` (same shape, no `using`) |
| X3 | m1 Apply@v1 -> m2 Apply@v2 | `conflict with "m1": .spec.targetCPUUtilizationPercentage` (path in the OWNER's version), `.spec.maxReplicas` |
| X4 | m1 Apply@v2 -> m2 Apply@v1 | `conflict with "m1": .spec.metrics` (owner version path), `.spec.maxReplicas` |
| X5 | upd create@v1 -> m2 Apply@v1 | `conflict with "upd" using autoscaling/v1: .spec.targetCPUUtilizationPercentage` |
| X6 | upd create@v1 -> m2 Apply@v2 | `conflict with "upd" using autoscaling/v1: .spec.targetCPUUtilizationPercentage` |
| X7 | upd create@v2 -> m2 Apply@v1 | `conflict with "upd" using autoscaling/v2: .spec.metrics` |
| X8 | upd create@v2 -> m2 Apply@v2 | `conflict with "upd" using autoscaling/v2: .spec.metrics` |
| X9 | m1 Apply@v1, `kubectl patch hpa.v1.autoscaling` (editor) -> m2 Apply | `conflict with "editor" using autoscaling/v2: .spec.maxReplicas` (the patch is recorded at autoscaling/v2) |
| X15 | m1 Apply@v2, `kubectl replace` of a v1 manifest (upd) -> m2 Apply@v2 | `conflict with "upd" using autoscaling/v1: .spec.maxReplicas` (entry `upd Update autoscaling/v1`) |
| X16 | m1 Apply@v1, replace of a v2 manifest (upd) -> m2 Apply@v1 | `conflict with "upd" using autoscaling/v2: .spec.maxReplicas` |
| X10 | m1, m3 Apply@v2 co-own metrics; editor patch maxReplicas; m2 Apply both | `Apply failed with 3 conflicts: conflicts with "editor" using autoscaling/v2:\n- .spec.maxReplicas\nconflicts with "m1":\n- .spec.metrics\nconflicts with "m3":\n- .spec.metrics` |
| X11 | ConfigMap m1 Apply -> m2 Apply data a,b | `Apply failed with 2 conflicts: conflicts with "m1":\n- .data.a\n- .data.b` |
| X12 | upd create / editor patch (CM) -> m2 Apply | `conflict with "upd" using v1: .data.a` ; `conflict with "editor" using v1: .data.a` |
| X13 | Deployment m1 Apply -> m2 Apply (labels, replicas, image) | `Apply failed with 3 conflicts: conflicts with "m1":\n- .metadata.labels.l\n- .spec.replicas\n- .spec.template.spec.containers[name="c"].image` |
| X14 | `--force-conflicts` | no conflict; m2 becomes co-owner and m1 keeps its set |

JSON bodies (raw 409): multi-conflict `{"message":"Apply failed with 3 conflicts: conflicts with \"editor\" using autoscaling/v2:\n- .spec.maxReplicas\nconflicts with \"m1\":\n- .spec.metrics\nconflicts with \"m3\":\n- .spec.metrics","reason":"Conflict","code":409,"details":{"causes":[{"...","message":"conflict with \"m3\"","field":".spec.metrics"},{"message":"conflict with \"m1\"","field":".spec.metrics"},{"message":"conflict with \"editor\" using autoscaling/v2","field":".spec.maxReplicas"}]}}`. Single Apply owner: `message:"Apply failed with 1 conflict: conflict with \"m1\": .spec.maxReplicas"`, cause message `conflict with "m1"`.

u7s today (`crates/apiserver/src/field_manager.rs` `Conflict::into_status`, read not run): always `conflict with "<m>" using <v>: <path>` and `lines.join("\n")` without manager grouping; causes always include ` using`. Wrong for Apply owners (X1-X4, X10-X11, X13) and wrong grouping for N>1 fields from one manager.

Most likely to change the fix: the "using" suffix must be conditional on the owner being an Update-op manager, and the message must group `- path` lines per manager; the bead's "remove using entirely" would regress the Update-op cells (X5-X9, X12, X15).

## mayor-4y3by: built-in omitempty maps/slices emptied by apply

Verdict: premise confirmed and general: every built-in omitempty map or slice applied as `{}`/`[]` is stored absent while the applier keeps ownership of the member as `f:X:{}`. Exception: defaults re-create it (HPA v2 `metrics`). Ownership is unchanged vs u7s.

| cell | input | oracle value | managedFields (applier) |
|---|---|---|---|
| h-nodeselector-emptied | a: nodeSelector `{disk:ssd}`, then `{}` | null | `a ... "f:nodeSelector":{}` kept |
| h-nodeselector-first-apply-empty | a: `{}` first | null | `f:nodeSelector:{}` |
| h-nodeselector-coowned | a and b both `{disk:ssd}`, a applies `{}` | stays `{disk:ssd}`, a gets conflict `conflict with "b": .spec.template.spec.nodeSelector` (atomic map) | a, b both own `f:nodeSelector:{}` |
| h-tolerations-emptied | `[k]` then `[]` | null | `f:tolerations:{}` |
| h-args-env-ports-emptied | `args:[a], env:[..], ports:[..]` then `[]` each | `args`, `env`, `ports` all null | `f:args:{}` kept; env/ports not owned (listType=map items drop) |
| h-resources-limits-emptied | `limits/requests` set then `{}` | resources `{}` (struct kept, maps null) | `f:resources:{"f:limits":{},"f:requests":{}}` |
| h-template-annotations-emptied | template `annotations {x:"y"}` then `{}` | null | `f:annotations:{}` |
| h-cm-annotations-labels-data | CM annotations/labels/data set then `{}` | all three null | `{"f:data":{},"f:metadata":{"f:annotations":{},"f:labels":{}}}` |
| h-service-selector-emptied | selector `{a:b}` then `{}` | null | `f:selector:{}` |
| h-secret-data-emptied | data `{k:..}` then `{}` | null | `f:data:{}` |
| h-secret stringData | `stringData:{k:v}` then `{}` + `data:{}` | `data {k: dg==}` kept (stringData merged into data at first apply), stringData null | `{"f:data":{},"f:stringData":{}}` |
| h-hpa-v2-metrics-emptied | metrics set then `metrics: []` | `metrics` re-defaulted to cpu 80 (default metric re-added) | `f:metrics:{}` kept |
| h-pod-nodeselector, h-job-... | rejected by Pod/Job immutability (not a usable cell) | n/a | n/a |

Most likely to change the fix: u7s stores `{}` for maps AND nothing special for slices; the fix must cover empty slices too (`tolerations`, `args`, `env`, `ports`, `hostAliases`...), not just maps, and must keep `f:X:{}` owned. HPA v2 `metrics: []` needs defaulting to re-add the 80 default after emptying.

## mayor-a6611: null on CRD fields

Verdict: premise confirmed, scope clarified. Nullable null is stored (`key: null`) and owned; non-nullable null is NOT pruned but rejected with 422 (unless the field has a default, then the default is restored and the field stays owned). Built-in scalar null is accepted and owned.

CRD `widgets.oracle.test`, `spec.ns` `{type:string, nullable:true}`, `nn` `{type:string}`:

| cell | input | oracle result | managedFields |
|---|---|---|---|
| n1 | a `{ns:q}` then `{ns:null}` | spec `{ns:null}` (key present) | `a Apply {"f:spec":{"f:ns":{}}}` |
| n2 | a first apply `{ns:null}` | `ns:null` key present | `f:spec.f:ns` owned |
| n9 | a `{ns:null}` then `{ns:z}` | `ns:"z"` | a owns f:ns |
| n15 | a `{ns:null}`, b `{ns:null}` | `ns:null` | both a and b own f:ns (co-owned, no conflict) |
| n7 | b `{ns:q}`, a applies null (no force) | conflict `conflict with "b": .spec.ns`; value stays q | b owns f:ns |
| n8 | same with `--force-conflicts` | `ns:null` | only a owns f:ns |
| n5 | nullable int/bool/object/array/map set (`ni 3, nb true, nobj {x:y}, nlist [a], nmap {k:v}`), then all null | all five keys `null` and present | `{"f:spec":{"f:nb":{},"f:ni":{},"f:nlist":{},"f:nmap":{},"f:nobj":{}}}` (leaf `{}` for the former maps, children dropped) |
| n10 | nullable with default: `ndef:q` then null | `ndef:null` (default NOT re-applied) | a owns f:ndef |
| n3 | non-nullable `nn:x` then `nn:null` | HTTP 422 `spec.nn: Invalid value: "null": spec.nn in body must be of type string: "null"`; object unchanged `nn:x` | a still owns f:nn |
| n4 | non-nullable null as first apply | 422 same text; object not created | none |
| n6 | non-nullable `nnn` int / `obj` object null | 422 `spec.nnn ... must be of type integer: "null"` and `spec.obj ... must be of type object: "null"` | unchanged |
| n6c | child of nullable object null (`nobj:{x:null}`) | 422 `spec.nobj.x ... must be of type string` | unchanged |
| n11 | non-nullable WITH default: `def:q` then `def:null` | `def:"dflt"` (default restored) | a owns f:def |
| n12 | Update: create `ns:q`, `kubectl replace` with `ns:null` | `ns:null` present | `upd Update {"f:spec":{".":{},"f:def":{},"f:ndef":{},"f:ns":{}}}` |
| n13 | merge-patch `{"spec":{"ns":null}}` (delete semantics) | ns removed (absent) | upd2 no entry; upd keeps `f:def`, `f:ndef` only (f:ns removed) |
| n14 | a `{ns:null}`, then a applies `{nn:x}` (omits ns) | ns absent, nn:x | a owns only `f:nn` (ns released) |
| n16 | built-in Deployment `minReadySeconds:4` then `null` | null (absent) | a still owns `f:spec.f:minReadySeconds` |

Most likely to change the fix: do not "prune" non-nullable null; it must be rejected by schema validation after the apply merge (422 with the quoted `"null"` message) and leave the object and ownership unchanged. For nullable, store null key + ownership; the nullable-with-default case must not re-default.

## Appendix: pointer-typed struct fields (k8s.io/api tag kubernetes-1.37.3)

Extraction: for each `types.go`, `type X struct` tracked by awk, fields matching `\t<Name> *<Type> \`json:"..."` excluding scalar pointers (`int/int32/int64/string/bool/float64`, `metav1.Time`, `metav1.MicroTime`, `metav1.Duration`, `resource.Quantity`, `intstr.IntOrString`). Some listed types are string/enum aliases (e.g. `ScalingPolicySelect`, `PullPolicy`) and leaf scalars; atomic structs listed here do not get `.`.

```
StatefulSetUpdateStrategy.RollingUpdate -> RollingUpdateStatefulSetStrategy
StatefulSetSpec.Selector -> metav1.LabelSelector
StatefulSetSpec.PersistentVolumeClaimRetentionPolicy -> StatefulSetPersistentVolumeClaimRetentionPolicy
StatefulSetSpec.Ordinals -> StatefulSetOrdinals
DeploymentSpec.Selector -> metav1.LabelSelector
DeploymentStrategy.RollingUpdate -> RollingUpdateDeployment
DaemonSetUpdateStrategy.RollingUpdate -> RollingUpdateDaemonSet
DaemonSetSpec.Selector -> metav1.LabelSelector
ReplicaSetSpec.Selector -> metav1.LabelSelector
MetricSpec.Object -> ObjectMetricSource
MetricSpec.Pods -> PodsMetricSource
MetricSpec.Resource -> ResourceMetricSource
MetricSpec.ContainerResource -> ContainerResourceMetricSource
MetricSpec.External -> ExternalMetricSource
ObjectMetricSource.Selector -> metav1.LabelSelector
PodsMetricSource.Selector -> metav1.LabelSelector
ExternalMetricSource.MetricSelector -> metav1.LabelSelector
MetricStatus.Object -> ObjectMetricStatus
MetricStatus.Pods -> PodsMetricStatus
MetricStatus.Resource -> ResourceMetricStatus
MetricStatus.ContainerResource -> ContainerResourceMetricStatus
MetricStatus.External -> ExternalMetricStatus
ObjectMetricStatus.Selector -> metav1.LabelSelector
PodsMetricStatus.Selector -> metav1.LabelSelector
ExternalMetricStatus.MetricSelector -> metav1.LabelSelector
HorizontalPodAutoscalerSpec.Behavior -> HorizontalPodAutoscalerBehavior
MetricSpec.Object -> ObjectMetricSource
MetricSpec.Pods -> PodsMetricSource
MetricSpec.Resource -> ResourceMetricSource
MetricSpec.ContainerResource -> ContainerResourceMetricSource
MetricSpec.External -> ExternalMetricSource
HorizontalPodAutoscalerBehavior.ScaleUp -> HPAScalingRules
HorizontalPodAutoscalerBehavior.ScaleDown -> HPAScalingRules
HPAScalingRules.SelectPolicy -> ScalingPolicySelect
MetricIdentifier.Selector -> metav1.LabelSelector
MetricStatus.Object -> ObjectMetricStatus
MetricStatus.Pods -> PodsMetricStatus
MetricStatus.Resource -> ResourceMetricStatus
MetricStatus.ContainerResource -> ContainerResourceMetricStatus
MetricStatus.External -> ExternalMetricStatus
PodFailurePolicyRule.OnExitCodes -> PodFailurePolicyOnExitCodesRequirement
JobSpec.PodFailurePolicy -> PodFailurePolicy
JobSpec.SuccessPolicy -> SuccessPolicy
JobSpec.Selector -> metav1.LabelSelector
JobSpec.CompletionMode -> CompletionMode
JobSpec.PodReplacementPolicy -> PodReplacementPolicy
JobSpec.Scheduling -> JobSchedulingConfiguration
JobSchedulingConfiguration.SchedulingPolicy -> schedulingv1alpha3.WorkloadPodGroupSchedulingPolicy
JobSchedulingConfiguration.SchedulingConstraints -> schedulingv1alpha3.WorkloadPodGroupSchedulingConstraints
JobSchedulingConfiguration.DisruptionMode -> schedulingv1alpha3.WorkloadPodGroupDisruptionMode
JobStatus.UncountedTerminatedPods -> UncountedTerminatedPods
VolumeSource.HostPath -> HostPathVolumeSource
VolumeSource.EmptyDir -> EmptyDirVolumeSource
VolumeSource.GCEPersistentDisk -> GCEPersistentDiskVolumeSource
VolumeSource.AWSElasticBlockStore -> AWSElasticBlockStoreVolumeSource
VolumeSource.GitRepo -> GitRepoVolumeSource
VolumeSource.Secret -> SecretVolumeSource
VolumeSource.NFS -> NFSVolumeSource
VolumeSource.ISCSI -> ISCSIVolumeSource
VolumeSource.Glusterfs -> GlusterfsVolumeSource
VolumeSource.PersistentVolumeClaim -> PersistentVolumeClaimVolumeSource
VolumeSource.RBD -> RBDVolumeSource
VolumeSource.FlexVolume -> FlexVolumeSource
VolumeSource.Cinder -> CinderVolumeSource
VolumeSource.CephFS -> CephFSVolumeSource
VolumeSource.Flocker -> FlockerVolumeSource
VolumeSource.DownwardAPI -> DownwardAPIVolumeSource
VolumeSource.FC -> FCVolumeSource
VolumeSource.AzureFile -> AzureFileVolumeSource
VolumeSource.ConfigMap -> ConfigMapVolumeSource
VolumeSource.VsphereVolume -> VsphereVirtualDiskVolumeSource
VolumeSource.Quobyte -> QuobyteVolumeSource
VolumeSource.AzureDisk -> AzureDiskVolumeSource
VolumeSource.PhotonPersistentDisk -> PhotonPersistentDiskVolumeSource
VolumeSource.Projected -> ProjectedVolumeSource
VolumeSource.PortworxVolume -> PortworxVolumeSource
VolumeSource.ScaleIO -> ScaleIOVolumeSource
VolumeSource.StorageOS -> StorageOSVolumeSource
VolumeSource.CSI -> CSIVolumeSource
VolumeSource.Ephemeral -> EphemeralVolumeSource
VolumeSource.Image -> ImageVolumeSource
PersistentVolumeSource.GCEPersistentDisk -> GCEPersistentDiskVolumeSource
PersistentVolumeSource.AWSElasticBlockStore -> AWSElasticBlockStoreVolumeSource
PersistentVolumeSource.HostPath -> HostPathVolumeSource
PersistentVolumeSource.Glusterfs -> GlusterfsPersistentVolumeSource
PersistentVolumeSource.NFS -> NFSVolumeSource
PersistentVolumeSource.RBD -> RBDPersistentVolumeSource
PersistentVolumeSource.ISCSI -> ISCSIPersistentVolumeSource
PersistentVolumeSource.Cinder -> CinderPersistentVolumeSource
PersistentVolumeSource.CephFS -> CephFSPersistentVolumeSource
PersistentVolumeSource.FC -> FCVolumeSource
PersistentVolumeSource.Flocker -> FlockerVolumeSource
PersistentVolumeSource.FlexVolume -> FlexPersistentVolumeSource
PersistentVolumeSource.AzureFile -> AzureFilePersistentVolumeSource
PersistentVolumeSource.VsphereVolume -> VsphereVirtualDiskVolumeSource
PersistentVolumeSource.Quobyte -> QuobyteVolumeSource
PersistentVolumeSource.AzureDisk -> AzureDiskVolumeSource
PersistentVolumeSource.PhotonPersistentDisk -> PhotonPersistentDiskVolumeSource
PersistentVolumeSource.PortworxVolume -> PortworxVolumeSource
PersistentVolumeSource.ScaleIO -> ScaleIOPersistentVolumeSource
PersistentVolumeSource.Local -> LocalVolumeSource
PersistentVolumeSource.StorageOS -> StorageOSPersistentVolumeSource
PersistentVolumeSource.CSI -> CSIPersistentVolumeSource
PersistentVolumeSpec.ClaimRef -> ObjectReference
PersistentVolumeSpec.VolumeMode -> PersistentVolumeMode
PersistentVolumeSpec.NodeAffinity -> VolumeNodeAffinity
VolumeNodeAffinity.Required -> NodeSelector
PersistentVolumeClaimSpec.Selector -> metav1.LabelSelector
PersistentVolumeClaimSpec.VolumeMode -> PersistentVolumeMode
PersistentVolumeClaimSpec.DataSource -> TypedLocalObjectReference
PersistentVolumeClaimSpec.DataSourceRef -> TypedObjectReference
PersistentVolumeClaimStatus.ModifyVolumeStatus -> ModifyVolumeStatus
PersistentVolumeClaimStatus.HealthStatus -> VolumeHealthStatus
HostPathVolumeSource.Type -> HostPathType
RBDVolumeSource.SecretRef -> LocalObjectReference
RBDPersistentVolumeSource.SecretRef -> SecretReference
CinderVolumeSource.SecretRef -> LocalObjectReference
CinderPersistentVolumeSource.SecretRef -> SecretReference
CephFSVolumeSource.SecretRef -> LocalObjectReference
CephFSPersistentVolumeSource.SecretRef -> SecretReference
FlexPersistentVolumeSource.SecretRef -> SecretReference
FlexVolumeSource.SecretRef -> LocalObjectReference
ISCSIVolumeSource.SecretRef -> LocalObjectReference
ISCSIPersistentVolumeSource.SecretRef -> SecretReference
AzureDiskVolumeSource.CachingMode -> AzureDataDiskCachingMode
AzureDiskVolumeSource.Kind -> AzureDataDiskKind
ScaleIOVolumeSource.SecretRef -> LocalObjectReference
ScaleIOPersistentVolumeSource.SecretRef -> SecretReference
StorageOSVolumeSource.SecretRef -> LocalObjectReference
StorageOSPersistentVolumeSource.SecretRef -> ObjectReference
ClusterTrustBundleProjection.LabelSelector -> metav1.LabelSelector
VolumeProjection.Secret -> SecretProjection
VolumeProjection.DownwardAPI -> DownwardAPIProjection
VolumeProjection.ConfigMap -> ConfigMapProjection
VolumeProjection.ServiceAccountToken -> ServiceAccountTokenProjection
VolumeProjection.ClusterTrustBundle -> ClusterTrustBundleProjection
VolumeProjection.PodCertificate -> PodCertificateProjection
CSIPersistentVolumeSource.ControllerPublishSecretRef -> SecretReference
CSIPersistentVolumeSource.NodeStageSecretRef -> SecretReference
CSIPersistentVolumeSource.NodePublishSecretRef -> SecretReference
CSIPersistentVolumeSource.ControllerExpandSecretRef -> SecretReference
CSIPersistentVolumeSource.NodeExpandSecretRef -> SecretReference
CSIVolumeSource.NodePublishSecretRef -> LocalObjectReference
EphemeralVolumeSource.VolumeClaimTemplate -> PersistentVolumeClaimTemplate
VolumeMount.RecursiveReadOnly -> RecursiveReadOnlyMode
VolumeMount.MountPropagation -> MountPropagationMode
EnvVar.ValueFrom -> EnvVarSource
EnvVarSource.FieldRef -> ObjectFieldSelector
EnvVarSource.ResourceFieldRef -> ResourceFieldSelector
EnvVarSource.ConfigMapKeyRef -> ConfigMapKeySelector
EnvVarSource.SecretKeyRef -> SecretKeySelector
EnvVarSource.FileKeyRef -> FileKeySelector
EnvFromSource.ConfigMapRef -> ConfigMapEnvSource
EnvFromSource.SecretRef -> SecretEnvSource
HTTPGetAction.Protocol -> HTTPProtocol
GRPCAction.Mode -> GRPCProbeMode
Container.RestartPolicy -> ContainerRestartPolicy
Container.LivenessProbe -> Probe
Container.ReadinessProbe -> Probe
Container.StartupProbe -> Probe
Container.Lifecycle -> Lifecycle
Container.SecurityContext -> SecurityContext
ProbeHandler.Exec -> ExecAction
ProbeHandler.HTTPGet -> HTTPGetAction
ProbeHandler.TCPSocket -> TCPSocketAction
ProbeHandler.GRPC -> GRPCAction
LifecycleHandler.Exec -> ExecAction
LifecycleHandler.HTTPGet -> HTTPGetAction
LifecycleHandler.TCPSocket -> TCPSocketAction
LifecycleHandler.Sleep -> SleepAction
Lifecycle.PostStart -> LifecycleHandler
Lifecycle.PreStop -> LifecycleHandler
Lifecycle.StopSignal -> Signal
ContainerState.Waiting -> ContainerStateWaiting
ContainerState.Running -> ContainerStateRunning
ContainerState.Terminated -> ContainerStateTerminated
ContainerStatus.Resources -> ResourceRequirements
ContainerStatus.User -> ContainerUser
ContainerStatus.StopSignal -> Signal
ContainerUser.Linux -> LinuxContainerUser
VolumeMountStatus.RecursiveReadOnly -> RecursiveReadOnlyMode
VolumeMountStatus.VolumeStatus -> VolumeStatus
VolumeStatus.Image -> ImageVolumeStatus
ContainerRestartRule.ExitCodes -> ContainerRestartRuleOnExitCodes
Affinity.NodeAffinity -> NodeAffinity
Affinity.PodAffinity -> PodAffinity
Affinity.PodAntiAffinity -> PodAntiAffinity
PodAffinityTerm.LabelSelector -> metav1.LabelSelector
PodAffinityTerm.NamespaceSelector -> metav1.LabelSelector
NodeAffinity.RequiredDuringSchedulingIgnoredDuringExecution -> NodeSelector
PodSpec.SecurityContext -> PodSecurityContext
PodSpec.Affinity -> Affinity
PodSpec.DNSConfig -> PodDNSConfig
PodSpec.PreemptionPolicy -> PreemptionPolicy
PodSpec.OS -> PodOS
PodSpec.Resources -> ResourceRequirements
PodSpec.SchedulingGroup -> PodSchedulingGroup
TopologySpreadConstraint.LabelSelector -> metav1.LabelSelector
TopologySpreadConstraint.NodeAffinityPolicy -> NodeInclusionPolicy
TopologySpreadConstraint.NodeTaintsPolicy -> NodeInclusionPolicy
PodSecurityContext.SELinuxOptions -> SELinuxOptions
PodSecurityContext.WindowsOptions -> WindowsSecurityContextOptions
PodSecurityContext.SupplementalGroupsPolicy -> SupplementalGroupsPolicy
PodSecurityContext.FSGroupChangePolicy -> PodFSGroupChangePolicy
PodSecurityContext.SeccompProfile -> SeccompProfile
PodSecurityContext.AppArmorProfile -> AppArmorProfile
PodSecurityContext.SELinuxChangePolicy -> PodSELinuxChangePolicy
EphemeralContainerCommon.RestartPolicy -> ContainerRestartPolicy
EphemeralContainerCommon.LivenessProbe -> Probe
EphemeralContainerCommon.ReadinessProbe -> Probe
EphemeralContainerCommon.StartupProbe -> Probe
EphemeralContainerCommon.Lifecycle -> Lifecycle
EphemeralContainerCommon.SecurityContext -> SecurityContext
PodStatus.ExtendedResourceClaimStatus -> PodExtendedResourceClaimStatus
PodStatus.Resources -> ResourceRequirements
ReplicationControllerSpec.Template -> PodTemplateSpec
SessionAffinityConfig.ClientIP -> ClientIPConfig
LoadBalancerIngress.IPMode -> LoadBalancerIPMode
ServiceSpec.SessionAffinityConfig -> SessionAffinityConfig
ServiceSpec.IPFamilyPolicy -> IPFamilyPolicy
ServiceSpec.InternalTrafficPolicy -> ServiceInternalTrafficPolicy
EndpointAddress.TargetRef -> ObjectReference
NodeSpec.ConfigSource -> NodeConfigSource
NodeSpec.PodPreemptionPolicy -> NodePodPreemptionPolicy
NodeConfigSource.ConfigMap -> ConfigMapNodeConfigSource
NodeRuntimeHandler.Features -> NodeRuntimeHandlerFeatures
NodeSystemInfo.Swap -> NodeSwapStatus
NodeConfigStatus.Assigned -> NodeConfigSource
NodeConfigStatus.Active -> NodeConfigSource
NodeConfigStatus.LastKnownGood -> NodeConfigSource
NodeStatus.Config -> NodeConfigStatus
NodeStatus.Features -> NodeFeatures
PodSignature.PodController -> metav1.OwnerReference
Preconditions.UID -> types.UID
Event.Series -> EventSeries
Event.Related -> ObjectReference
ResourceQuotaSpec.ScopeSelector -> ScopeSelector
DownwardAPIVolumeFile.FieldRef -> ObjectFieldSelector
DownwardAPIVolumeFile.ResourceFieldRef -> ResourceFieldSelector
SecurityContext.Capabilities -> Capabilities
SecurityContext.SELinuxOptions -> SELinuxOptions
SecurityContext.WindowsOptions -> WindowsSecurityContextOptions
SecurityContext.ProcMount -> ProcMountType
SecurityContext.SeccompProfile -> SeccompProfile
SecurityContext.AppArmorProfile -> AppArmorProfile
NetworkPolicyPort.Protocol -> v1.Protocol
NetworkPolicyPeer.PodSelector -> metav1.LabelSelector
NetworkPolicyPeer.NamespaceSelector -> metav1.LabelSelector
NetworkPolicyPeer.IPBlock -> IPBlock
IngressSpec.DefaultBackend -> IngressBackend
IngressRuleValue.HTTP -> HTTPIngressRuleValue
HTTPIngressPath.PathType -> PathType
IngressBackend.Service -> IngressServiceBackend
IngressBackend.Resource -> v1.TypedLocalObjectReference
IngressClassSpec.Parameters -> IngressClassParametersReference
IPAddressSpec.ParentRef -> ParentReference
```
