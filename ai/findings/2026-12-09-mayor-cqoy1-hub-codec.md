Bead: mayor-cqoy1

# Hub-and-spoke conversion codec for built-in resources: audit and design

Answer: only two built-in resources need real conversion (HorizontalPodAutoscaler
autoscaling/v1<->v2 and Event core/v1<->events.k8s.io/v1); everything else is single-version
identity, and every read/write path funnels into four seams (read-decode tail, write-encode
head, patch base, admission `RuleMatch`) where one hub codec keyed by `(group, kind, apiVersion)`
can sit.

Upstream sources are release-1.37, cached under `temp/research/r137_*` in the worktree
(gitignored; fetched with `gh api ... ?ref=release-1.37`). Line numbers are at the base commit
`3a185827`.

## 1. Matrix A: resources served at more than one version

Registry (`state.rs:2040-2340`, `build_registry`) and discovery (`handlers/discovery.rs:148-170`
`STATIC_GROUPS`, `:998-1002` `static_group_resources_uncategorized`) were read in full. Every
registered built-in is `v1` except `autoscaling` (`v1` and `v2`, `state.rs:2097-2103`) and
`coordination.k8s.io/v1alpha2` (`leasecandidates`; a different resource from `v1` `leases`, so
not multi-version). The Event kind is the second case: it is served from two groups
(`("", "v1", "events")` and `("events.k8s.io", "v1", "events")`) and shares one row
(`keys.rs:23-29` `is_dual_grouped_events`). Upstream cohabits them the same way
(`r137_default_storage_factory_builder.go:145`
`AddCohabitatingResources(api.Resource("events"), events.Resource("events"))`).

| Resource | Served in u7s | Upstream storage | Schemas differ? | Verdict |
|---|---|---|---|---|
| autoscaling `horizontalpodautoscalers` | `v1`, `v2` | `autoscaling/v2` (priority `SetVersionPriority(v2, v1)`, `r137_autoscaling_install.go:39`; u7s table `storage_versions.rs:83-88` agrees) | Yes, see below | real conversion |
| `events` (core `v1` and `events.k8s.io/v1`) | two groups, one row | core `v1` (cohabiting; u7s `storage_versions.rs:16,122`) | Yes, see below | real conversion |
| `leases` / `leasecandidates` | `v1` / `v1alpha2` | per-resource single version | no (distinct resources) | identity |
| all other built-ins (apps, batch, rbac, ...) | `v1` only | `v1` | n/a | identity |
| `Scale` (autoscaling/v1, synthesized from apps/v1 + RC in `handlers/scale.rs:231-268`) | not stored | none | n/a | no conversion; never persisted |

Upstream still carries `v1beta*`/`v1alpha*` packages for most groups (`pkg/apis/*/v1beta1`
tree listing of release-1.37), but u7s serves none of them, so they are out of scope; the codec
registry must make adding one a table entry.

### HorizontalPodAutoscaler v1 vs v2

Fields (from `r137_autoscaling_v1_types.go`, `r137_autoscaling_v2_types.go`):

- v1 spec: `scaleTargetRef`, `minReplicas`, `maxReplicas`, `targetCPUUtilizationPercentage`.
  v2 spec: `scaleTargetRef`, `minReplicas`, `maxReplicas`, `metrics[]`, `behavior`.
- v1 status: `observedGeneration`, `lastScaleTime`, `currentReplicas`, `desiredReplicas`,
  `currentCPUUtilizationPercentage`. v2 status: same four plus `currentMetrics[]`, `conditions[]`
  (and no CPU percentage).
- v2 `HPAScalingRules.tolerance` exists only in v2/internal (`+featureGate=HPAConfigurableTolerance`,
  `r137_autoscaling_v2_types.go:229-231`, internal `:180-182`).

Upstream quirks (`r137_autoscaling_v1_conversion.go`, `r137_autoscaling_annotations.go`,
`r137_autoscaling_helpers.go`, `r137_autoscaling_v2_conversion.go`):

1. Hub = internal (`pkg/apis/autoscaling`), a type distinct from v2 even though v2 round-trips to
   it with no loss (`v2/conversion.go:26-41` only strips the round-trip annotations).
2. internal -> v1 (`v1/conversion.go:288-381`): first drops any client-supplied round-trip
   annotations (`DropRoundTripHorizontalPodAutoscalerAnnotations`), then
   - the first CPU-utilization `Resource` metric becomes `spec.targetCPUUtilizationPercentage`
     (`:463-480`); all other metrics go into annotation `autoscaling.alpha.kubernetes.io/metrics`
     as JSON of v1 `MetricSpec`s;
   - ALL `status.currentMetrics` go into `autoscaling.alpha.kubernetes.io/current-metrics`
     (always, so raw values survive; the CPU percentage is also set in status, `:509-526`);
   - `spec.behavior` goes into `autoscaling.alpha.kubernetes.io/behavior` as JSON of the INTERNAL
     type (no json tags, so keys are Go field names such as `ScaleUp`), and that includes
     `Tolerance`;
   - `status.conditions` go into `autoscaling.alpha.kubernetes.io/conditions`.
3. v1 -> internal (`:383-461`): a CPU target becomes a one-element `metrics` list (type
   `Utilization`); annotation metrics are prepended; behavior/currentMetrics/conditions are
   restored from annotations (parse errors are silently ignored); if no metrics at all, a default
   CPU metric of `DefaultCPUUtilization=80` is synthesized (`:419-436`); the round-trip
   annotations are then removed.
4. The `scale-up-tolerance` / `scale-down-tolerance` annotation constants are only ever
   STRIPPED (`helpers.go` `DropRoundTrip...`), never written by the 1.37 v1 conversion; tolerance
   survives a v1 round trip only inside the behavior annotation. (This corrects the earlier
   mayor-ih860 note that tolerance is "dropped".)
5. v1 `ObjectMetricSource`/`PodsMetricSource`/`ExternalMetricSource` use the older flat shape
   (`metricName`, `targetValue`, `averageValue`, `target` ref); conversion rules at
   `v1/conversion.go:39-218` (e.g. `Object.targetValue` zero is dropped for `AverageValue`
   targets, `:84-114`).
6. Defaulting is per external version, before conversion (`v1/defaults.go`
   `SetDefaults_HorizontalPodAutoscaler`: `minReplicas=1` only; `v2/defaults.go:71-94`:
   `minReplicas=1`, default CPU metric when `metrics` empty; `:96-` behavior defaults).

u7s today: `defaults.rs:87,2135-2185` `default_hpa` only fills `spec.behavior` rules; it does not
default `minReplicas` or `metrics` (a pre-existing gap vs upstream v2 defaults; out of scope here,
noted for the defaulting split below).

### Event core/v1 vs events.k8s.io/v1

Upstream: no internal Event type under `pkg/apis/events`; the hub is `pkg/apis/core.Event`
(`r137_events_v1_conversion.go:28-55`). Differences (`r137_core_v1_types.go:7930-7995`,
`r137_events_v1_types.go`):

| core/v1 | events.k8s.io/v1 | source |
|---|---|---|
| `involvedObject` | `regarding` | conversion.go:32,50 |
| `message` | `note` | :36,54 |
| `source` | `deprecatedSource` | :33,51 |
| `firstTimestamp` | `deprecatedFirstTimestamp` | :37,55 |
| `lastTimestamp` | `deprecatedLastTimestamp` | :38,56 |
| `count` | `deprecatedCount` | :39,57 |
| `reportingComponent` (Go `ReportingController`) | `reportingController` | json tags: core `:7990`, events v1 `r137_events_v1_types.go:51`; the generated autoConvert maps by Go field name |
| `eventTime` omitempty | `eventTime` required | types |

Same-name in both: `metadata`, `reason`, `type`, `action`, `related`, `series`, `reportingInstance`.
Field-label conversion for selectors is separate (`:60-87`), which u7s mirrors in
`field_selector.rs:183-199,266-272`.

u7s today does NOT convert: `defaults.rs:1020-1040` `translate_event_shape` (called from
`apply_defaults`, `:46`) aliases each pair in place on every read, leaving BOTH name sets in the
response at either group, and its comment claims `reportingController` is not renamed. That is
wrong: core uses `reportingComponent` (json tag above), so an Event written through events.k8s.io
is read through core/v1 with `reportingController` instead of `reportingComponent` (and
`field_selector.rs:82-89` papers over it at selector time only). Both are fixed by real
hub conversion.

Mark: HPA and Event need real conversion; the other registered resources (62 `rm(` registry entries in total, the two Event
entries and two HPA entries included) are identity.

## 2. Matrix B: paths that read or write a stored built-in object

Current convention to be replaced: every read tail is `apply_defaults(group, plural, &mut v)` +
`inject_type_meta(requested version)` over unconverted bytes; every write head stamps the
request's apiVersion over whatever shape arrived (`inject_type_meta` then `store.put`/`commit`).
All objects are `serde_json::Value` (`types.rs:2106-2138` `Object`, JSON bytes in the store).

| # | Path | Site (file:line) | Needs |
|---|---|---|---|
| 1 | GET cluster | `resource.rs:236-325` (decode `:263`, defaults `:275`, stamp `:276`) | decode stored -> hub -> encode requested |
| 2 | GET namespaced | `resource.rs:3262-3340` (`:3290-3292`) | same |
| 3 | LIST cluster / ns | `resource.rs:78`, `:3143`; shared per-item `list_items.rs:177-198` `select` (raw passthrough gate `:174` `needs_parsed_survivor` via `defaults_may_change`) | gate must also test "conversion needed"; convert each survivor |
| 4 | Field selectors | `field_selector.rs:266-287` `kind_fields`, `:439-452` `matches_defaulted`; store-level `store_selector` | selector evaluated on the requested-version object (events already tolerate both shapes by aliasing; post-codec evaluate on converted body) |
| 5 | Table / PartialObjectMetadata | `table.rs build_table` called at `resource.rs:306-318`, `:3318`; POM `watch.rs:266-310` | take the converted object; no extra work (HPA uses generic columns) |
| 6 | Watch live fast path | `watch.rs:200-232` `prepare_fast_live_event` (raw passthrough when `type_meta_already_canonical` `:179`), `:145-170` `prepare_live_event`, call `:1347-1393` | passthrough only when no conversion needed |
| 7 | Watch selector/convert arm | `watch.rs:1395-1500`; pre-parse selector projection `:771`; CR hook `:871` `convert_watched_cr_object` | generalize the CR hook (`cr_fields: Option<CrFieldSelectorContext>`) to a converter that also handles built-ins |
| 8 | Watch DELETED / tombstones | `watch.rs:1546-1640` (convert body then `finish_deleted_event` `:316`), `:454` `build_tombstone_object` (metadata-only, requested apiVersion) | convert last-known body; tombstones need nothing |
| 9 | Watch initial events + bookmarks | initial list `watch.rs:501-548` (`apply_defaults` `:541`), emit `:1262-1290`, snapshot `:1107-1160`; bookmarks `:56,72,1325` carry only requested apiVersion/kind | convert initial items; bookmarks nothing |
| 10 | CREATE cluster | `resource.rs:326-570` (parse `:368`, defaults `:417,:474`, stamp `:488,:560`, put `:504`) | decode at request version -> default -> hub -> storage encode |
| 11 | CREATE namespaced | `resource.rs:3342-3640` (parse `:3384`, defaults `:3454,:3492`, webhooks `:3481,:3494,:3615`, stamp `:3536`, put `:3574`, response `:3628`) | same; webhooks see request-version object; response re-encoded at request version |
| 12 | PUT cluster | `resource.rs:768-1136` (parse `:800`, stored read `:843-870`, defaults `:968`, stamps `:1085,:1110,:1130`, commit `:1114`) | convert incoming to hub; stored decode by its apiVersion; stored status/old object at hub |
| 13 | PUT namespaced | `resource.rs:3849-4367` (parse `:3882`, `GuaranteedUpdate` `:3928`, defaults `:4171`, webhooks `:4221,:4227`, stamps `:4307,:4338,:4365`, pending `:4349`) | same |
| 14 | PATCH (merge / strategic / JSON) | `resource.rs:1524` `do_patch` (base read `:2052-2062`, race re-read `:1786`, defaults `:1616,:1725,:1838,:2380`, webhooks `:1711,:1924,:2480`, stamps `:2543,:2581`), wrappers `:3067`, `:4588`, collection `:4670`; `patch.rs`, `handlers/json_patch.rs` | patch base must be the stored object converted to the REQUEST version (patch paths/merge keys are request-version shaped), then request-version -> hub -> storage; upstream does the same |
| 15 | APPLY (SSA) + managedFields | `resource.rs:1546-1584,:1812,:2186-2194` `plan_apply`; `field_manager.rs:60-66` `Request.api_version`, `:531-588` record, `:687-695,:834-840` entry write | decode applied config at request version -> hub; see Q5 |
| 16 | STATUS get/put/patch | `status.rs:413,422(:452,:483),566(:603),781,804(:873,:906),981,1001(:1058)`, stamps `:553,:562,:741,:750,:966,:977,:1188,:1199`; typed status per `(apiVersion, kind)` `status_dispatch.rs:99-104`; validation `status_validation.rs:34,222` | convert whole body to hub, replace only hub `status`, re-encode; the typed `HorizontalPodAutoscalerStatusV1/V2` check (`types.rs:1812,1840`) stays at the request version, before conversion |
| 17 | SCALE | `scale.rs:231-268` synthesizes autoscaling/v1 Scale from apps/v1 + RC; no HPA subresource scale | none |
| 18 | DELETE | `resource.rs:1168` (read `:1226-1234`), `:4369` (read `:4448-4455`); soft-delete put `:1288`, `:4505`; finalizer-drain `:1397`; hard delete returns `Status` (`:4572`) | admission `oldObject` at matched version (item 21); soft-delete response + stored write go through the same encode |
| 19 | DELETECOLLECTION | `resource.rs:4787` (items read `:4855`), `:4984` (`:5056`) | selector + admission on converted items |
| 20 | Protobuf in/out | decode by apiVersion `proto.rs:877-881` (`decode_hpa_v1/v2_proto_gen`), `:610-612`; encode keyed `(apiVersion, kind)` `content_type.rs:45-51` | none beyond ordering: proto -> Value at request version -> hub; response encoded after conversion so the encoder sees the requested apiVersion |
| 21 | Admission webhooks | `admission.rs:1349` `RuleMatch`, `:1346-1360` `find_served_crd`, `:1370-1410` `match_webhook_rules`, `:1423` `convert_to_version`, `:1456` `conversion_target`, `:1475` `build_webhook_review`, `:3172` `load_old_object_for_admission` (parses stored bytes raw), `:3210`/`:3716` run mutating/validating | `RuleMatch::Equivalent` carries a `CrContext` today (CRD only); needs a built-in variant. HPA v1/v2 equivalence + Event cross-group equivalence. `load_old_object_for_admission` must convert |
| 22 | VAP / MAP | `admission.rs:2265-2330` `match_resource_rules`, `:2340` `policy_objects` (+ convert mutated object back) | same converter seam as 21 |
| 23 | Mutating-webhook result | patch applies to the matched-version object; result must convert back to request version then hub | same seam |
| 24 | Discovery / storage hash | `discovery.rs:148-170,:998-1002`; `storage_versions.rs:83-88` | already encodes storage version v2; reuse as the single storage-version source |
| 25 | Direct writers of Event rows | `cert_expiry.rs:248`, `service_alloc.rs:670`, scheduler/kcm events | write core/v1 (= storage version): identity |
| 26 | GC / ownerRef consumers | kcm `controllers/garbage_collector/discovery.rs:105-152` lists only the preferred version per resource (autoscaling/v2) as PartialObjectMetadata and ignores Events (`:106-108`) | none: ownerReferences live in `metadata`, untouched by the HPA/Event conversions (only v1 view adds annotations) |
| 27 | Storage migration | `handlers/storagemigration.rs` validates SVM objects only; no rewrite machinery was found | no boot/online rewrite exists to extend |
| 28 | migrate crate import | `crates/migrate/src/import.rs` posts objects at their source apiVersion | covered by CREATE (items 10-11) |

Convergence points (the codec sits at these; each is currently duplicated per handler):

- C1 read tail: the `apply_defaults` + `inject_type_meta` pairs at `resource.rs:275-276`,
  `:3291-3292`, `list_items.rs:197`, `watch.rs:161,:541,:1459,:1586`, `field_selector.rs:451`.
- C2 write head: immediately before `obj.to_bytes()` at `resource.rs:504,:1114,:3574,:4349,:2562`
  and the status/soft-delete puts (`status.rs` listed above, `resource.rs:1288,:4505`); the
  `GuaranteedUpdate` already receives `(group, plural, name, kind)`
  (`guaranteed_update.rs`, ctor docs lines 14-20), so its `read`/`commit` is the natural owner of
  stored-bytes <-> hub.
- C3 patch/PUT base: `resource.rs:2052-2062`, `:843-870`, `:3928`.
- C4 admission seam: `admission.rs:1349,:1423,:1456` (`RuleMatch`/`convert_to_version`).

## 3. Design

Hub representation. Everything in u7s is `serde_json::Value`, and typed round-trips lose fields
the structs do not model (documented at `watch.rs:240-250`, `ObjectMeta` lacks `generation`). So:

- Hub = a newtype `Hub(Value)` in hub shape per kind (distinct type from an external-version
  `Value`, so the compiler stops feeding an external body where a hub is required). Metadata,
  unmodeled fields and the rest of the object pass through untouched; only the converted
  `spec`/`status` sections use small serde structs where annotation JSON needs real structure
  (HPA metric specs).
- HPA hub mirrors v2 (including `tolerance`) but is a separate type; v2 spoke is near-identity and
  strips the round-trip annotations as upstream does (`v2/conversion.go:26-41`).
- Event hub mirrors core/v1 (the cohabiting storage version).

Registration. A static table keyed by `(group, kind, apiVersion)` (the same composite key
`status_dispatch.rs:99-104` already uses, for the same reason) holding two function pointers per
external version: `to_hub(Value) -> Result<Hub>` and `from_hub(Hub) -> Value`, plus an optional
`default(Value)` run at the external version before `to_hub`. Storage version comes from the
existing `STORAGE_VERSIONS` table (`storage_versions.rs`); the storage encode is
`from_hub(hub, storage_version)`. Resources absent from the table are identity (no hub, today's
behaviour byte for byte).

Flow:

- write: parse at request version -> `default_<ver>` -> `to_hub` -> hub-level validation/admission
  bookkeeping (see admission) -> `from_hub(storage)` -> stamp storage apiVersion -> put.
- read/list/watch/admission: decode by the row's stored apiVersion -> hub ->
  `from_hub(requested)`; when stored == requested and the kind has no hub-level defaulting, skip
  decode (keeps the raw-bytes watch passthrough for all identity resources).
- patch: stored -> hub -> `from_hub(request version)` -> apply patch -> `to_hub` -> storage.

Defaulting. Upstream defaults at the external version on decode (v1 and v2 defaults differ, see
Matrix A item 6). `apply_defaults(group, plural, &mut Value)` is version-blind today. Plan: keep it
for single-version kinds; for hub kinds, split into per-version functions registered with the
spokes, and keep the version-neutral parts (Event timestamp normalization, `defaults.rs:46-47`) in
the hub-level step. The missing v2 HPA defaults (`minReplicas`, default CPU metric) belong in the
v2 spoke when it is added.

Relation to the CRD path. CRD conversion (`admission.rs:1423` `convert_to_version`, `state.rs:973`
`CrConversionCache`, `handlers/cr.rs convert_cr_to_request_version`) is direct version-to-version
through the CRD's webhook or `None` strategy and has no hub. Keep the internals separate (different
trust model: external webhook vs in-process table; different failure semantics) but share the
three CONSUMPTION seams through one small enum, e.g. `Converter::{Crd(CrContext), Builtin(spokes)}`,
used by `RuleMatch::Equivalent` (`admission.rs:1320`), the watch hook (`watch.rs:871`) and the
handlers. That removes the CRD-only coupling without merging two different mechanisms (Q4).

Legacy rows. Rows carry the last writer's apiVersion (`resource.rs:3536`, `:3574`). Decode by that
stored apiVersion with the normal spoke: a legacy `autoscaling/v1` row decodes through the v1
spoke, a legacy `autoscaling/v2` row through the v2 spoke, and it is rewritten at storage version on
its next write. No boot-time rewrite. Known unrecoverable case: a row where a v1 PATCH merged a v1
body onto a v2-shaped row and stamped v1 (mixed shape); the v1 spoke reads only v1 fields plus
annotations, so v2-only fields in such a row are ignored on read (Q3).

SSA / managedFields. Upstream converts through a hub for SSA too: `versionConverter` converts
object to internal then to the target version (`r137_managedfields_versionconverter.go:56-92`,
`hubGetter` -> internal). u7s `field_manager.rs` stores per-manager path sets keyed to the
manager's apiVersion (`:43,:60-66,:687-695`) and compares them as raw paths, which is only sound
within one version (Q5).

Performance. Identity kinds keep every fast path (`watch.rs:200-232`, `list_items.rs:174`). HPA and
Events pay a parse per event/item, which they already pay today because `defaults_apply` forces the
slow path for both. Event write volume is the only hot spot; identity decode when stored apiVersion
equals the request's keeps the dominant core/v1 case cheap.

## 4. Operator questions

- Q1 Hub representation. Options: (a) newtype over `Value` per kind; (b) fully typed hub structs
  (typed = silent field loss, repo already hit this, see `watch.rs:240-250`); (c) bare `Value` with
  a convention (no compile-time protection). Recommend (a).
- Q2 Scope: include Event core/v1 <-> events.k8s.io/v1 in this codec. Options: (a) HPA only, keep
  the alias hack in `defaults.rs:1020-1040`; (b) both. Recommend (b): same architecture, the alias
  leaks both field-name sets into every response and mis-maps `reportingComponent` /
  `reportingController` today, and Events are the highest-volume object.
- Q3 Legacy and mixed-shape rows. Options: (a) strict decode by stored apiVersion, no heuristics,
  accept that a mixed row loses its non-matching-version fields; (b) tolerant decoder that
  guesses from key presence; (c) one-time boot rewrite or wipe (pre-alpha allows it). Recommend (a):
  no shim, mixed rows are rare and self-heal on next write.
- Q4 CRD path relation. Options: (a) share only the consumption enum, internals separate; (b) one
  trait/registry for both (forces CRD conversion into the hub shape it deliberately lacks);
  (c) fully separate (duplicates the admission/watch plumbing). Recommend (a).
- Q5 SSA managedFields across versions. Options: (a) interim: store entries with the manager's
  apiVersion but compute sets on the HUB-shaped applied config (cross-version conflicts may
  mis-detect or miss); (b) upstream parity: project each manager's set through the converter
  (largest piece of work); (c) reject apply at a non-storage version for hub kinds (breaks
  `kubectl apply --server-side` of v1 HPAs). Recommend (b) as its own bead after the core codec
  lands, with (a) documented as the interim gap.
- Q6 Event cross-group admission equivalence. `matchPolicy: Equivalent` for a core `events` rule
  must match events.k8s.io requests and vice versa (same cohabiting storage). Options: (a) include
  in the admission bead; (b) defer (webhooks on Events are rare). Recommend (a), same seam as HPA.
- Q7 Defaulting fix. The v2 HPA defaults missing today (`minReplicas`, default CPU metric) land
  naturally with the v2 spoke. Options: (a) fix in the codec work (behaviour change: existing HPAs
  gain `minReplicas: 1` on read); (b) keep as-is and file separately. Recommend (a), behind the
  same bead as the v2 spoke.

## 5. Follow-on beads

- mayor-itigc: foundation (hub newtype, registry, HPA spokes + per-version defaults); gates the rest
- mayor-hxizy: read paths (Matrix B rows 1-9)
- mayor-4fxvs: write paths (rows 10-19)
- mayor-zk5n1: admission equivalence/conversion (rows 21-23, closes mayor-ih860 item 2)
- mayor-nm779: Event spokes replacing `translate_event_shape` (needs Q2)
- mayor-w2igc: SSA managedFields across versions (needs Q5)

Order: itigc, then hxizy and 4fxvs, then zk5n1 and nm779, then w2igc. Q1, Q3, Q7 gate itigc.

## 6. What was not verified

- smd's `merge.Updater` internals (how it prunes managed sets after conversion) were not fetched;
  only `versionconverter.go` and `structuredmerge.go` (cached) back the SSA claim.
- No dynamic test: u7s was not run; all u7s claims are from reading source at `3a185827`.
- Discovery per-group resource lists were taken from `static_group_resources_uncategorized` and the
  registry; the registry was read in full, discovery lists for groups other than autoscaling and
  coordination were not enumerated resource by resource.
