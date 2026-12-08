use crate::types::{
    CsiDriverSpec, DaemonSetSpec, DefaultingPodTemplate, DeploymentSpec, HpaBehavior, JobSpec,
    LeaseSpec, PersistentVolumeSpecFields, PersistentVolumeStatusFields, ReplicaSetSpec,
    ReplicationControllerSpec, RoleRefFields, ServiceSpec, StatefulSetSpec, StorageClassFields,
    TemplateLabelsPeek,
};
use serde::Deserialize;

/// Apply upstream-compatible field defaults to a stored object.
///
/// Equivalent to what kube-apiserver does via `scheme.Default()` after decode
/// and before admission. Without this, controllers that expect defaulted fields
/// (e.g. kube-controller-manager reading `spec.strategy.type` on a Deployment)
/// crash with errors like "unexpected deployment strategy type: \"\"".
///
/// All writes are idempotent: existing non-null values are never overwritten.
pub fn apply_defaults(group: &str, plural: &str, obj: &mut serde_json::Value) {
    if crate::int32_range::fails_typed_decode(group, obj) {
        return;
    }
    if let ("apps", "deployments") = (group, plural) {
        default_deployment(obj);
    }
    if let ("apps", "replicasets") = (group, plural) {
        default_replicaset(obj);
    }
    if let ("apps", "statefulsets") = (group, plural) {
        default_statefulset(obj);
    }
    if let ("apps", "daemonsets") = (group, plural) {
        default_daemonset(obj);
    }
    if let ("batch", "jobs") = (group, plural) {
        default_job(obj);
    }
    if let ("batch", "cronjobs") = (group, plural) {
        default_cronjob(obj);
    }
    if let ("", "services") = (group, plural) {
        default_service(obj);
    }
    if let ("", "endpoints") = (group, plural) {
        default_endpoints(obj);
    }
    if plural == "events" && (group.is_empty() || group == "events.k8s.io") {
        translate_event_shape(obj);
        normalize_event_timestamps(obj);
    }
    if let ("", "persistentvolumeclaims") = (group, plural) {
        default_pvc(obj);
    }
    if let ("", "persistentvolumes") = (group, plural) {
        default_pv(obj);
    }
    if let ("", "nodes") = (group, plural) {
        default_node(obj);
    }
    if let ("", "secrets") = (group, plural) {
        default_secret(obj);
    }
    if let ("certificates.k8s.io", "podcertificaterequests") = (group, plural) {
        default_pod_certificate_request(obj);
    }
    if let ("storage.k8s.io", "csidrivers") = (group, plural) {
        default_csidriver(obj);
    }
    if let ("storage.k8s.io", "storageclasses") = (group, plural) {
        default_storageclass(obj);
    }
    if let ("scheduling.k8s.io", "priorityclasses") = (group, plural) {
        if obj["preemptionPolicy"].is_null() {
            obj["preemptionPolicy"] = PREEMPT_LOWER_PRIORITY.into();
        }
    }
    if let ("", "namespaces") = (group, plural) {
        default_namespace(obj);
    }
    if let ("", "limitranges") = (group, plural) {
        default_limitrange(obj);
    }
    if let ("coordination.k8s.io", "leases") = (group, plural) {
        default_lease(obj);
    }
    if let ("", "replicationcontrollers") = (group, plural) {
        default_replicationcontroller(obj);
    }
    if let ("autoscaling", "horizontalpodautoscalers") = (group, plural) {
        default_hpa(obj);
    }
    if group == "rbac.authorization.k8s.io"
        && (plural == "rolebindings" || plural == "clusterrolebindings")
    {
        default_role_ref_api_group(obj);
    }
    if let ("networking.k8s.io", "networkpolicies") = (group, plural) {
        default_networkpolicy(obj);
    }
    if let ("resource.k8s.io", "resourceclaims") = (group, plural) {
        default_resourceclaim(obj);
    }
    if let ("resource.k8s.io", "resourceclaimtemplates") = (group, plural) {
        default_resourceclaimtemplate(obj);
    }

    if is_workload_resource(group, plural)
        || is_endpointslice(group, plural)
        || (group == "resource.k8s.io" && plural == "devicetaintrules")
    {
        initialize_workload_generation(obj);
    }

    // Strip null creationTimestamp from pod template metadata on workloads.
    // KCM's FindNewReplicaSet uses EqualIgnoreHash(RS.spec.template, Deployment.spec.template).
    // Our JSON serialization of ObjectMeta emits "creationTimestamp: null" but KCM omits this
    // field when creating the RS — causing EqualIgnoreHash to see different metadata and return
    // false, so FindNewReplicaSet returns nil and the deployment revision annotation is never set.
    if matches!(
        (group, plural),
        ("apps", "deployments")
            | ("apps", "replicasets")
            | ("apps", "statefulsets")
            | ("apps", "daemonsets")
    ) {
        strip_null_template_metadata(obj);
    }
    // For Jobs the pod template is also at spec.template; strip there too.
    if let ("batch", "jobs") = (group, plural) {
        strip_null_template_metadata(obj);
    }
    // For CronJobs the pod template is nested under spec.jobTemplate.spec.template.
    if let ("batch", "cronjobs") = (group, plural) {
        strip_null_cronjob_template_metadata(obj);
    }
}

/// Whether `apply_defaults` has any arm for this kind. When false it is a no-op on every
/// object, so a stored object is already exactly what a read serves. MUST list every kind
/// `apply_defaults` handles; `kinds_without_defaults_are_untouched_by_apply_defaults` pins it.
pub fn defaults_apply(group: &str, plural: &str) -> bool {
    is_workload_resource(group, plural)
        || is_endpointslice(group, plural)
        || matches!(
            (group, plural),
            ("", "services")
                | ("", "endpoints")
                | ("", "persistentvolumeclaims")
                | ("", "persistentvolumes")
                | ("", "nodes")
                | ("", "secrets")
                | ("", "namespaces")
                | ("", "limitranges")
                | ("", "replicationcontrollers")
                | ("certificates.k8s.io", "podcertificaterequests")
                | ("storage.k8s.io", "csidrivers")
                | ("storage.k8s.io", "storageclasses")
                | ("scheduling.k8s.io", "priorityclasses")
                | ("coordination.k8s.io", "leases")
                | ("autoscaling", "horizontalpodautoscalers")
                | ("networking.k8s.io", "networkpolicies")
                | ("resource.k8s.io", "resourceclaims")
                | ("resource.k8s.io", "resourceclaimtemplates")
                | ("resource.k8s.io", "devicetaintrules")
        )
        || (plural == "events" && (group.is_empty() || group == "events.k8s.io"))
        || (group == "rbac.authorization.k8s.io"
            && (plural == "rolebindings" || plural == "clusterrolebindings"))
}

/// Whether `apply_defaults` could change this stored object, decided without parsing it. A
/// Secret only defaults when `stringData` is present, and the store's serialization writes that
/// key verbatim, so a byte search has no false negatives; every other kind with a defaulting arm
/// is treated as always changing.
pub fn defaults_may_change(group: &str, plural: &str, raw: &[u8]) -> bool {
    match (group, plural) {
        ("", "secrets") => raw.windows(12).any(|w| w == b"\"stringData\""),
        _ => defaults_apply(group, plural),
    }
}

/// Whether `apply_defaults` can rewrite `metadata.labels` for this kind. Only a Job and a
/// ReplicationController do (they inherit the template's labels), so LIST may not match label
/// selectors against its stored bytes.
pub fn defaults_may_alter_labels(group: &str, plural: &str) -> bool {
    matches!(
        (group, plural),
        ("", "replicationcontrollers") | ("batch", "jobs")
    )
}

/// Returns true when the group/plural pair is a workload resource that KCM
/// reconciles via metadata.generation.
///
/// Used to gate generation initialisation and increment so we don't accidentally
/// set generation on non-workload resources (e.g. Services) where it's unused.
///
/// PodDisruptionBudget (policy/poddisruptionbudgets) is included because the
/// disruption controller reads pdb.Generation and writes status.ObservedGeneration.
/// The conformance test `waitForPdbToBeProcessed` polls until ObservedGeneration >=
/// Generation — if Generation is 0 (absent), the wait is a no-op and the test races
/// KCM's reconcile, writing disruptedPods before KCM's informer cache is settled.
/// Real Kubernetes sets Generation=1 at PDB create time (PrepareForCreate strategy).
pub fn is_workload_resource(group: &str, plural: &str) -> bool {
    matches!(
        (group, plural),
        ("apps", "deployments")
            | ("apps", "replicasets")
            | ("apps", "statefulsets")
            | ("apps", "daemonsets")
            | ("batch", "jobs")
            | ("batch", "cronjobs")
            | ("policy", "poddisruptionbudgets")
    )
}

/// Returns true for EndpointSlice, which — unlike the `is_workload_resource` set — tracks
/// `metadata.generation` via bespoke REST-strategy logic upstream
/// (`pkg/registry/discovery/endpointslice/strategy.go`'s `PrepareForUpdate`) instead of a
/// `.spec` comparison: EndpointSlice has no `.spec`, so its generation increments when
/// `endpoints`, `ports`, or `addressType` change (or when labels change).
///
/// KCM's `EndpointSliceTracker.StaleSlices()` reads this field per-UID to detect a stale
/// informer cache; leaving it permanently absent (as the old `is_workload_resource`-only gate
/// did, on the theory that "generation is unused" — true for Services, wrong for
/// EndpointSlice) makes that comparison a no-op (0 is never greater than 0), silently
/// disabling one of its three staleness checks.
pub fn is_endpointslice(group: &str, plural: &str) -> bool {
    matches!((group, plural), ("discovery.k8s.io", "endpointslices"))
}

/// Built-in kinds whose upstream strategy `PrepareForCreate` sets `Generation = 1`
/// (release-1.37 `pkg/registry/**/strategy.go`; HPA via the beta-on `HPAGeneration` gate).
/// Pods are excluded: `create_pod` has its own path (`initialize_pod_generation`).
pub fn sets_generation_on_create(group: &str, plural: &str) -> bool {
    matches!(
        (group, plural),
        ("", "podtemplates")
            | ("", "replicationcontrollers")
            | ("apps", "deployments")
            | ("apps", "replicasets")
            | ("apps", "statefulsets")
            | ("apps", "daemonsets")
            | ("batch", "jobs")
            | ("batch", "cronjobs")
            | ("policy", "poddisruptionbudgets")
            | ("discovery.k8s.io", "endpointslices")
            | ("networking.k8s.io", "ingresses")
            | ("networking.k8s.io", "ingressclasses")
            | ("networking.k8s.io", "networkpolicies")
            | ("autoscaling", "horizontalpodautoscalers")
            | ("scheduling.k8s.io", "priorityclasses")
            | ("flowcontrol.apiserver.k8s.io", "flowschemas")
            | (
                "flowcontrol.apiserver.k8s.io",
                "prioritylevelconfigurations"
            )
            | (
                "admissionregistration.k8s.io",
                "mutatingwebhookconfigurations"
            )
            | (
                "admissionregistration.k8s.io",
                "validatingwebhookconfigurations"
            )
            | ("admissionregistration.k8s.io", "mutatingadmissionpolicies")
            | (
                "admissionregistration.k8s.io",
                "mutatingadmissionpolicybindings"
            )
            | (
                "admissionregistration.k8s.io",
                "validatingadmissionpolicies"
            )
            | (
                "admissionregistration.k8s.io",
                "validatingadmissionpolicybindings"
            )
            | ("resource.k8s.io", "deviceclasses")
            | ("resource.k8s.io", "devicetaintrules")
            | ("resource.k8s.io", "resourceslices")
    )
}

/// Overwrite `metadata.generation` with 1 on a newly created object of a kind for which
/// `sets_generation_on_create`. Unlike `initialize_workload_generation` this must only run on
/// create paths: controllers compare `status.observedGeneration` to `metadata.generation`, so a
/// client-chosen starting value (e.g. 7) would make them wait on generations that never exist.
/// Also stamps the DeviceTaintRule `taint.timeAdded` default: it must happen on writes only, so
/// reads of stored objects never mutate.
pub fn force_generation_on_create(group: &str, plural: &str, obj: &mut serde_json::Value) {
    if sets_generation_on_create(group, plural) {
        obj["metadata"]["generation"] = serde_json::json!(1i64);
    }
    if let ("resource.k8s.io", "devicetaintrules") = (group, plural) {
        super::device_taint_rule::default_taint_time_added(obj);
    }
}

/// Top-level field whose change bumps `metadata.generation` on update, for built-in kinds whose
/// release-1.37 `pkg/registry/**/strategy.go` `PrepareForUpdate` bumps it by comparing a single
/// field. Workloads/PDB, EndpointSlice, DeviceTaintRule, Pods and custom resources track
/// generation through their own paths. PriorityClass has no update-side bump upstream.
pub(super) fn generation_tracked_field(group: &str, plural: &str) -> Option<&'static str> {
    match (group, plural) {
        ("", "podtemplates") => Some("template"),
        (
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations" | "validatingwebhookconfigurations",
        ) => Some("webhooks"),
        ("", "replicationcontrollers")
        | ("networking.k8s.io", "ingresses" | "ingressclasses" | "networkpolicies")
        | ("autoscaling", "horizontalpodautoscalers")
        | ("flowcontrol.apiserver.k8s.io", "flowschemas" | "prioritylevelconfigurations")
        | (
            "admissionregistration.k8s.io",
            "mutatingadmissionpolicies"
            | "mutatingadmissionpolicybindings"
            | "validatingadmissionpolicies"
            | "validatingadmissionpolicybindings",
        )
        | ("resource.k8s.io", "deviceclasses" | "resourceslices")
        | ("storage.k8s.io", "csidrivers") => Some("spec"),
        _ => None,
    }
}

/// Server-owned `metadata.generation` on update for the kinds in `generation_tracked_field`:
/// restore the stored value over whatever the client or a mutating webhook sent (upstream
/// `rest.BeforeUpdate`), then bump it when the tracked field changed (the strategy's
/// `PrepareForUpdate`). Call after mutating webhooks so a webhook cannot overwrite the result.
pub fn prepare_generation_for_update(
    group: &str,
    plural: &str,
    old: &serde_json::Value,
    new: &mut serde_json::Value,
) {
    let Some(field) = generation_tracked_field(group, plural) else {
        return;
    };
    let stored = old["metadata"]["generation"].as_i64().unwrap_or(0);
    let generation = if new[field] != old[field] {
        stored.saturating_add(1)
    } else {
        stored
    };
    if generation == 0 {
        if let Some(meta) = new["metadata"].as_object_mut() {
            meta.remove("generation");
        }
    } else {
        new["metadata"]["generation"] = serde_json::json!(generation);
    }
}

/// Set `metadata.generation = 1` on a newly created workload object if absent or null.
///
/// KCM's deployment controller reads metadata.generation to decide whether to
/// reconcile: if generation is null the controller skips the object entirely,
/// meaning no ReplicaSet is ever created and no pods are ever scheduled.
///
/// Called from apply_defaults so it runs at both create and update time.
/// The idempotency check (`is_null`) means:
///   • create: generation is absent → set to 1
///   • update: generation already ≥ 1 → leave unchanged (increment is separate)
pub fn initialize_workload_generation(obj: &mut serde_json::Value) {
    if obj["metadata"]["generation"].is_null() {
        obj["metadata"]["generation"] = serde_json::json!(1i64);
    }
}

/// Increment `metadata.generation` by 1 when the workload spec has changed.
///
/// Called after PUT and PATCH operations on workload resources. KCM tracks
/// observedGeneration vs generation to detect pending changes; without this
/// increment the controller can't tell that a spec update hasn't been reconciled.
pub fn increment_workload_generation_if_spec_changed(
    obj: &mut serde_json::Value,
    spec_before: &serde_json::Value,
) {
    if obj["spec"] != *spec_before {
        let current = obj["metadata"]["generation"].as_i64().unwrap_or(1);
        // Defense-in-depth: callers restore the stored generation before reaching here, but
        // saturate instead of wrapping/panicking on overflow so a value that somehow arrives
        // near i64::MAX (a bug elsewhere, not a client-controlled path) can't wrap negative and
        // break every consumer's monotonicity assumption.
        obj["metadata"]["generation"] = serde_json::json!(current.saturating_add(1));
    }
}

/// Increment `metadata.generation` for an EndpointSlice when its endpoints, ports,
/// addressType, or labels changed relative to `before`.
///
/// Mirrors upstream's `endpointSliceStrategy.PrepareForUpdate`, which bumps generation
/// whenever anything other than (non-label) metadata changed — EndpointSlice has no
/// `.spec`, so `increment_workload_generation_if_spec_changed` can't be reused here.
pub fn increment_endpointslice_generation_if_changed(
    obj: &mut serde_json::Value,
    before: &serde_json::Value,
) {
    let content_changed = obj["endpoints"] != before["endpoints"]
        || obj["ports"] != before["ports"]
        || obj["addressType"] != before["addressType"];
    let labels_changed = obj["metadata"]["labels"] != before["metadata"]["labels"];
    if content_changed || labels_changed {
        let current = obj["metadata"]["generation"].as_i64().unwrap_or(1);
        obj["metadata"]["generation"] = serde_json::json!(current + 1);
    }
}

/// Set status.phase to "Pending" and spec.volumeMode to "Filesystem" for a newly
/// created PersistentVolumeClaim.
///
/// The real kube-apiserver initializes PVC status.phase to "Pending" at create time.
/// Without this, controllers and conformance tests that check `phase == "Pending"` before
/// the volume is bound will fail — they expect the field to be present immediately.
///
/// spec.volumeMode matches upstream `SetDefaults_PersistentVolumeClaimSpec`
/// (pkg/apis/core/v1/defaults.go), which defaults it to "Filesystem" when the client
/// omits it — nearly every hand-written PVC manifest does. Without this default,
/// kubelet's desired_state_of_world_populator fails with "cannot get volumeMode for
/// volume" and the pod mounting the PVC stays Pending forever.
///
/// Idempotent: if a field is already set it is not overwritten.
fn default_pvc(obj: &mut serde_json::Value) {
    default_pvc_storage_class_from_annotation(obj);
    let mut status: PersistentVolumeStatusFields =
        PersistentVolumeStatusFields::deserialize(std::mem::take(&mut obj["status"]))
            .unwrap_or_default();
    let mut spec: PersistentVolumeSpecFields =
        PersistentVolumeSpecFields::deserialize(std::mem::take(&mut obj["spec"]))
            .unwrap_or_default();
    default_volume_status_and_mode(&mut status, &mut spec);
    obj["status"] =
        serde_json::to_value(&status).expect("PersistentVolumeStatusFields is always serializable");
    obj["spec"] =
        serde_json::to_value(&spec).expect("PersistentVolumeSpecFields is always serializable");
}

/// Promote the deprecated `volume.beta.kubernetes.io/storage-class` annotation into
/// `spec.storageClassName` when the client set only the annotation.
///
/// Upstream's `GetPersistentVolumeClaimClass` (pkg/apis/core/helper/helpers.go)
/// resolves a PVC's storage class from this annotation first, falling back to
/// `spec.storageClassName` — consumed by the real volume-expansion admission
/// plugin. u7s's own equivalent (`reject_disallowed_pvc_resize` in resource.rs)
/// and the storageClassName immutability freeze both read `spec.storageClassName`
/// directly, so a PVC created with only the annotation resolved an empty class and
/// had every resize request wrongly rejected with "only dynamically provisioned pvc
/// can be resized".
///
/// Only fills spec from the annotation, never the reverse: nothing in this codebase
/// reads the annotation directly, so backfilling it from spec would invent behavior
/// no code path consumes. When spec.storageClassName is already set (whether or not
/// it agrees with the annotation), it is left untouched — overwriting a
/// client-authored spec field would defeat the very immutability freeze this fix is
/// meant to restore.
fn default_pvc_storage_class_from_annotation(obj: &mut serde_json::Value) {
    if !obj["spec"]["storageClassName"].is_null() {
        return;
    }
    if let Some(class) =
        obj["metadata"]["annotations"]["volume.beta.kubernetes.io/storage-class"].as_str()
    {
        obj["spec"]["storageClassName"] = serde_json::Value::String(class.to_string());
    }
}

/// The actual reasoning shared by PV and PVC defaulting: `status.phase`
/// defaults to "Pending"; `spec.volumeMode` defaults to "Filesystem".
/// Idempotent: if a field is already set it is not overwritten.
fn default_volume_status_and_mode(
    status: &mut PersistentVolumeStatusFields,
    spec: &mut PersistentVolumeSpecFields,
) {
    if status.phase.is_none() {
        status.phase = Some("Pending".to_string());
    }
    if spec.volume_mode.is_none() {
        spec.volume_mode = Some("Filesystem".to_string());
    }
}

/// Set status.phase to "Pending" and spec.volumeMode to "Filesystem" for a newly
/// created PersistentVolume, matching upstream `SetDefaults_PersistentVolume`
/// (pkg/apis/core/v1/defaults.go).
///
/// Without the volumeMode default, kubelet's desired_state_of_world_populator fails
/// with "cannot get volumeMode for volume: <name>" and the pod mounting a PVC bound
/// to this PV stays Pending forever — the mechanism behind e2e's
/// WaitForPodNotPending timing out for hand-written PV manifests (e.g.
/// e2epv.CreatePVPVC, which omits volumeMode like almost every manifest does).
///
/// Idempotent: if a field is already set it is not overwritten.
fn default_pv(obj: &mut serde_json::Value) {
    let mut status: PersistentVolumeStatusFields =
        PersistentVolumeStatusFields::deserialize(std::mem::take(&mut obj["status"]))
            .unwrap_or_default();
    let mut spec: PersistentVolumeSpecFields =
        PersistentVolumeSpecFields::deserialize(std::mem::take(&mut obj["spec"]))
            .unwrap_or_default();
    default_volume_status_and_mode(&mut status, &mut spec);
    obj["status"] =
        serde_json::to_value(&status).expect("PersistentVolumeStatusFields is always serializable");
    obj["spec"] =
        serde_json::to_value(&spec).expect("PersistentVolumeSpecFields is always serializable");
}

/// Cross-fill `spec.podCIDR` and `spec.podCIDRs` on a Node from each other when only one is
/// set, matching upstream's `Convert_core_NodeSpec_To_v1_NodeSpec` /
/// `Convert_v1_NodeSpec_To_core_NodeSpec` (pkg/apis/core/v1/conversion.go), which sync the two
/// on every read/write: `podCIDR` is the legacy singular field, `podCIDRs` is the list that
/// superseded it.
///
/// KCM's node-ipam-controller always writes both together, so this is a no-op on that path.
/// It matters for any other client that sets only one field directly (kubectl patch/apply, SSA,
/// an e2e helper): without it, the other field stays permanently empty, since both are frozen
/// once non-empty (`validate_node_spec_immutable`).
///
/// Idempotent: if `podCIDRs` is already non-empty it is never overwritten from `podCIDR`, and
/// vice versa — mirrors upstream, which only backfills the side that's still empty.
fn default_node(obj: &mut serde_json::Value) {
    let pod_cidr = obj["spec"]["podCIDR"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    let first_pod_cidr = obj["spec"]["podCIDRs"][0]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    match (pod_cidr, first_pod_cidr) {
        (Some(cidr), None) => {
            obj["spec"]["podCIDRs"] = serde_json::json!([cidr]);
        }
        (None, Some(first)) => {
            obj["spec"]["podCIDR"] = serde_json::json!(first);
        }
        _ => {}
    }
}

/// Default the pointer-typed fields of `CSIDriver.spec`, matching upstream
/// `SetDefaults_CSIDriver` (pkg/apis/storage/v1/defaults.go).
///
/// A real CSI driver's install manifest (helm charts, kustomize bases, the e2e storage
/// test framework's own `deploy.go`) commonly omits some or all of these fields,
/// relying on the apiserver to default them the way every other typed field is defaulted.
/// Without `requiresRepublish` specifically defaulted, a live repro against csi-hostpath
/// showed kubelet's (unmodified upstream) volume manager panicking with a nil-pointer
/// dereference in `csiPlugin.RequiresRemount` (`pkg/volume/csi/csi_plugin.go`, which
/// unconditionally dereferences `*csiDriver.Spec.RequiresRepublish`), crash-looping
/// kubelet on every node running a pod with a CSI volume and permanently blocking that
/// pod (and the whole node's pod churn) from progressing. The other fields default here
/// too because they are the same upstream function's peer fields on the same object,
/// each read the same way by kubelet/kube-controller-manager's CSI code paths.
///
/// Idempotent: if a field is already set it is not overwritten. `seLinuxMount` and
/// `preventPodSchedulingIfMissing` are intentionally not defaulted here — upstream only
/// sets them when their alpha/beta feature gates are enabled, which this codebase does
/// not model.
fn default_csidriver(obj: &mut serde_json::Value) {
    let mut spec: CsiDriverSpec =
        CsiDriverSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    default_csidriver_spec(&mut spec);
    obj["spec"] = serde_json::to_value(&spec).expect("CsiDriverSpec is always serializable");
}

fn default_csidriver_spec(spec: &mut CsiDriverSpec) {
    if spec.attach_required.is_none() {
        spec.attach_required = Some(true);
    }
    if spec.pod_info_on_mount.is_none() {
        spec.pod_info_on_mount = Some(false);
    }
    if spec.storage_capacity.is_none() {
        spec.storage_capacity = Some(false);
    }
    if spec.fs_group_policy.is_none() {
        spec.fs_group_policy = Some("ReadWriteOnceWithFSTypeFSGroupPolicy".to_string());
    }
    if spec
        .volume_lifecycle_modes
        .as_ref()
        .map(|m| m.is_empty())
        .unwrap_or(true)
    {
        spec.volume_lifecycle_modes = Some(vec!["Persistent".to_string()]);
    }
    if spec.requires_republish.is_none() {
        spec.requires_republish = Some(false);
    }
}

/// Default `reclaimPolicy` and `volumeBindingMode` on a StorageClass, matching upstream
/// `SetDefaults_StorageClass` (pkg/apis/storage/v1/defaults.go). Unlike CSIDriver these
/// two fields sit directly on the object, not under `.spec` — StorageClass has no spec
/// wrapper.
///
/// The e2e storage test framework's own StorageClass helper (and most hand-written
/// manifests) omits both fields, relying on apiserver defaulting. Without
/// `reclaimPolicy` defaulted, a live repro against the nfs3 in-tree driver showed the
/// external `nfs-provisioner` sidecar (unmodified upstream,
/// `pkg/volume/provision.go`) panic with a nil-pointer dereference on
/// `*options.StorageClass.ReclaimPolicy`, crashing the provisioner pod every time it
/// tried to provision a volume — so no PV was ever created and the PVC stayed Pending
/// until the test's bind-wait timed out.
///
/// Idempotent: if a field is already set it is not overwritten.
fn default_storageclass(obj: &mut serde_json::Value) {
    let mut fields: StorageClassFields =
        StorageClassFields::deserialize(std::mem::take(obj)).unwrap_or_default();
    if fields.reclaim_policy.is_none() {
        fields.reclaim_policy = Some("Delete".to_string());
    }
    if fields.volume_binding_mode.is_none() {
        fields.volume_binding_mode = Some("Immediate".to_string());
    }
    *obj = serde_json::to_value(&fields).expect("StorageClassFields is always serializable");
}

/// Create-time Namespace preparation shared by POST, SSA apply-create and seeding: appends the
/// `kubernetes` finalizer to `spec.finalizers` when absent, mirroring upstream's
/// `namespaceStrategy.PrepareForCreate`. It must not live in `apply_defaults` (which also runs
/// on reads) because the finalizer is removed over the object's life. Without it, DELETE on a
/// finalizer-less namespace hard-deletes and orphans its content.
///
/// Also stamps `kubernetes.io/metadata.name` (upstream does so in the same PrepareForCreate):
/// namespaceSelectors in webhooks and policies match on it, so a namespace created without it
/// (e.g. by `kubectl apply --server-side`) falls outside every such selector.
pub fn prepare_namespace_for_create(obj: &mut serde_json::Value) -> Result<(), String> {
    if let Some(name) = obj["metadata"]["name"].as_str().map(str::to_owned) {
        let mut labels = match obj["metadata"]["labels"].take() {
            serde_json::Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        labels.insert(
            "kubernetes.io/metadata.name".to_owned(),
            serde_json::Value::String(name),
        );
        obj["metadata"]["labels"] = serde_json::Value::Object(labels);
    }
    let mut spec: crate::types::NamespaceSpec =
        crate::types::NamespaceSpec::deserialize(&obj["spec"]).unwrap_or_default();
    let has_k8s = spec
        .finalizers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .any(|f| f == "kubernetes");
    if !has_k8s {
        spec.finalizers
            .get_or_insert_with(Vec::new)
            .push("kubernetes".to_owned());
        obj["spec"] = serde_json::to_value(spec)
            .map_err(|e| format!("failed to serialize NamespaceSpec: {e}"))?;
    }
    Ok(())
}

/// Set status.phase to "Active" for a newly created Namespace, matching upstream
/// `NamespaceStrategy.PrepareForCreate` (pkg/registry/core/namespace/strategy.go), which
/// the real kube-apiserver runs for both plain `POST` create AND `PATCH`-based
/// server-side-apply create — u7s previously only ran the equivalent of this in the
/// plain-create handler, so an SSA-created (`kubectl apply`) namespace was persisted
/// with `status: {}`. KCM's ServiceAccount controller skips reconciling the `default`
/// ServiceAccount for any namespace whose `status.phase != Active`, so a pod created in
/// such a namespace with the pod-spec default `automountServiceAccountToken: true`
/// sticks in ContainerCreating forever.
///
/// Idempotent: an existing status.phase (e.g. "Terminating", stamped by delete) is
/// never overwritten.
fn default_namespace(obj: &mut serde_json::Value) {
    let mut status: crate::types::NamespaceStatus =
        crate::types::NamespaceStatus::deserialize(std::mem::take(&mut obj["status"]))
            .unwrap_or_default();
    if status.phase.is_none() {
        status.phase = Some(crate::types::NamespacePhase::Active);
    }
    obj["status"] = serde_json::to_value(&status).expect("NamespaceStatus is always serializable");
}

/// Chain `default`/`defaultRequest` from `max`/`min` on each Container-type
/// `spec.limits[]` item, mirroring upstream `SetDefaults_LimitRangeItem`
/// (pkg/apis/core/v1/defaults.go):
///   1. default[key]        <- max[key]        when default[key] is unset
///   2. defaultRequest[key] <- default[key]    when defaultRequest[key] is unset (post step 1)
///   3. defaultRequest[key] <- min[key]        when defaultRequest[key] is still unset
///
/// Without this, a LimitRange that only sets `max.cpu` (a common minimal-governance
/// pattern) injects nothing into pods that omit resources — silently defeating the
/// operator's intent to cap and default CPU usage in the namespace. Only "Container"
/// type items are touched; Pod/PersistentVolumeClaim items have no default/defaultRequest
/// fields upstream.
///
/// Quantity values are copied verbatim (not re-parsed) so the persisted object matches
/// upstream's `DeepCopy` semantics exactly, byte-for-byte.
fn default_limitrange(obj: &mut serde_json::Value) {
    let Some(items) = obj["spec"]["limits"].as_array_mut() else {
        return;
    };
    for item in items {
        let Some(item_obj) = item.as_object_mut() else {
            continue;
        };
        if item_obj.get("type").and_then(|v| v.as_str()) != Some("Container") {
            continue;
        }

        let max = item_obj
            .get("max")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let default_map = item_obj
            .entry("default")
            .or_insert_with(|| serde_json::json!({}));
        if !default_map.is_object() {
            *default_map = serde_json::json!({});
        }
        let default_obj = default_map.as_object_mut().expect("just ensured object");
        for (key, value) in &max {
            default_obj
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        let default_snapshot = default_obj.clone();

        let default_request_map = item_obj
            .entry("defaultRequest")
            .or_insert_with(|| serde_json::json!({}));
        if !default_request_map.is_object() {
            *default_request_map = serde_json::json!({});
        }
        let default_request_obj = default_request_map
            .as_object_mut()
            .expect("just ensured object");
        for (key, value) in &default_snapshot {
            default_request_obj
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }

        let min = item_obj
            .get("min")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let default_request_obj = item_obj
            .get_mut("defaultRequest")
            .and_then(|v| v.as_object_mut())
            .expect("defaultRequest ensured object above");
        for (key, value) in &min {
            default_request_obj
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
}

/// Default `spec.selector`, `spec.replicas`, and top-level `metadata.labels` on a
/// ReplicationController when absent.
///
/// Upstream kube-apiserver defaults RC's `spec.selector` from `spec.template.metadata.labels`
/// at create time when the caller omits it. The conformance helper `newRC` (test/e2e/apps/rc.go)
/// creates RCs without an explicit selector, relying on this defaulting. Without it our apiserver
/// stores an empty selector; the KCM RC controller with an empty selector cannot match the pods it
/// creates (empty set matches nothing) → always sees active=0/desired=N → creates pods without
/// bound (verified: nil-selector RC created 179 pods in 8 s).
///
/// IMPORTANT: RC uses a flat equality-based label selector (`map<string,string>`), NOT the
/// set-based `{matchLabels: {...}}` format used by ReplicaSet/StatefulSet/Deployment.
/// Wrapping in `matchLabels` would produce a JSON structure that KCM cannot parse as an RC
/// selector and would re-introduce the empty-match runaway.
///
/// Idempotent: an existing non-null selector is never overwritten.
///
/// Upstream `SetDefaults_ReplicationController` (pkg/apis/core/v1/defaults.go) also backfills
/// the RC's own top-level `metadata.labels` from the template labels when the RC has none.
/// Without this an RC created with only `spec.template.metadata.labels` set is stored with
/// empty top-level labels, breaking RC self-introspection (`kubectl get rc --show-labels`) and
/// label-selector queries against the RC object itself (e.g. a Service or NetworkPolicy
/// selecting by the RC's own labels).
fn default_replicationcontroller(obj: &mut serde_json::Value) {
    let mut spec: ReplicationControllerSpec =
        ReplicationControllerSpec::deserialize(std::mem::take(&mut obj["spec"]))
            .unwrap_or_default();
    let template_labels: TemplateLabelsPeek =
        TemplateLabelsPeek::deserialize(&spec.rest["template"]).unwrap_or_default();

    // Default spec.selector from template labels when absent.
    // RC selector is a flat map<string,string> — NOT wrapped in matchLabels.
    if spec.selector.is_none() {
        if let Some(labels) = template_labels.metadata.labels.clone() {
            spec.selector = Some(labels);
        }
    }

    // Default spec.replicas to 1 when absent.
    if spec.replicas.is_none() {
        spec.replicas = Some(1);
    }

    obj["spec"] =
        serde_json::to_value(&spec).expect("ReplicationControllerSpec is always serializable");

    // Default the RC's own metadata.labels from the template labels when absent or empty,
    // mirroring upstream's `if len(obj.Labels) == 0 { obj.Labels = labels }`. An existing
    // non-empty label map is never overwritten.
    let has_labels = obj["metadata"]["labels"]
        .as_object()
        .is_some_and(|m| !m.is_empty());
    if !has_labels {
        if let Some(labels) = template_labels.metadata.labels {
            obj["metadata"]["labels"] =
                serde_json::to_value(labels).expect("label map is always serializable");
        }
    }
}

/// Default `spec.leaseTransitions` to `0` on a Lease when absent.
///
/// Real Kubernetes represents leaseTransitions as `*int32` (pointer-to-zero).
/// When omitted by the client the field is null in JSON, but the Lease conformance
/// test reads it back and expects `0`. Without this default, the field stays null
/// and the test fails with "unexpected leaseTransitions: <nil>".
fn default_lease(obj: &mut serde_json::Value) {
    let mut spec: LeaseSpec =
        LeaseSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    if spec.lease_transitions.is_none() {
        spec.lease_transitions = Some(0);
    }
    obj["spec"] = serde_json::to_value(&spec).expect("LeaseSpec is always serializable");
}

/// Default `roleRef.apiGroup` to `"rbac.authorization.k8s.io"` when absent or empty on a
/// RoleBinding or ClusterRoleBinding, matching real Kubernetes'
/// `SetDefaults_RoleBinding`/`SetDefaults_ClusterRoleBinding` (pkg/apis/rbac/v1/defaults.go).
///
/// Clients (including the upstream aggregator conformance test, which builds
/// `RoleRef{APIGroup: ""}` directly and relies on server-side defaulting) commonly omit
/// this field. Without defaulting it here, the stored roleRef.apiGroup stays "", and the
/// RBAC engine's `resolve_role_rules`/`resolve_cluster_role_rules` — which require an exact
/// `"rbac.authorization.k8s.io"` match — silently resolve to zero rules. The binding then
/// never grants anything, no matter how correct its subjects are, and no matter how long it
/// has existed — exactly the permanently-Forbidden failure mode that made the
/// extension-apiserver-authentication-reader RoleBinding never take effect for the sample
/// API server conformance test.
fn default_role_ref_api_group(obj: &mut serde_json::Value) {
    let mut role_ref: RoleRefFields =
        RoleRefFields::deserialize(std::mem::take(&mut obj["roleRef"])).unwrap_or_default();
    if role_ref.api_group.as_deref().is_none_or(str::is_empty) {
        role_ref.api_group = Some("rbac.authorization.k8s.io".to_string());
    }
    obj["roleRef"] = serde_json::to_value(&role_ref).expect("RoleRefFields is always serializable");
}

/// Default `NetworkPolicyPort.protocol` to `"TCP"` when absent on ingress/egress port
/// rules, matching real Kubernetes' `SetDefaults_NetworkPolicyPort`
/// (pkg/apis/networking/v1/defaults.go). Never overwrites an explicit value.
///
/// The vendored `kube-network-policies` v1.1.0 DaemonSet unconditionally dereferences
/// `*policyPort.Protocol` in `evaluatePorts()` with no nil check. Without this default, a
/// NetworkPolicy port rule that omits `protocol` (a valid, upstream-legal shape -- see the
/// `[sig-network] Netpol API ... endport field` conformance test) reaches the engine as
/// `protocol: null`, and the first real packet evaluated against it panics with a
/// nil-pointer dereference. The DaemonSet then CrashLoopBackOffs, and because its own
/// nftables NFQUEUE rule uses `flags bypass`, every packet arriving during the crash
/// window is unconditionally ACCEPTED node-wide -- a fail-open blast radius across every
/// NetworkPolicy on the node, not just the one that omitted `protocol`.
fn default_networkpolicy(obj: &mut serde_json::Value) {
    for direction in ["ingress", "egress"] {
        let Some(rules) = obj["spec"][direction].as_array_mut() else {
            continue;
        };
        for rule in rules.iter_mut() {
            let Some(ports) = rule["ports"].as_array_mut() else {
                continue;
            };
            for port in ports.iter_mut() {
                if port["protocol"].is_null() {
                    port["protocol"] = serde_json::Value::String("TCP".to_string());
                }
            }
        }
    }
}

/// Default `Endpoints.subsets[].ports[].protocol` to `"TCP"` when absent, matching real
/// Kubernetes' `SetDefaults_Endpoints` (pkg/apis/core/v1/defaults.go). Never overwrites an
/// explicit value.
///
/// Without this, a hand-created Endpoints object that omits `protocol` (a valid,
/// upstream-legal shape) is mirrored by the KCM EndpointSlice mirroring controller into a
/// discovery/v1 EndpointSlice with `ports[].protocol: ""` verbatim. kube-proxy's
/// `endpointslicecache.go` does not recognize the empty string as TCP and silently
/// programs no dataplane rule for that port.
fn default_endpoints(obj: &mut serde_json::Value) {
    let Some(subsets) = obj["subsets"].as_array_mut() else {
        return;
    };
    for subset in subsets.iter_mut() {
        let Some(ports) = subset["ports"].as_array_mut() else {
            continue;
        };
        for port in ports.iter_mut() {
            if port["protocol"].is_null() {
                port["protocol"] = serde_json::Value::String("TCP".to_string());
            }
        }
    }
}

/// Apply all Service defaults in the correct order.
///
/// 1. Default spec.type to "ClusterIP" when absent — conformance tests check that a
///    Service with no explicit type comes back as ClusterIP.
/// 2. Default spec.sessionAffinity to "None" — `kubectl describe svc` prints the raw
///    field value, so an absent sessionAffinity renders as an empty "Session Affinity:"
///    line and fails the sig-cli describe conformance test.
/// 3. NodePorts are NOT defaulted here: they come from the cluster-wide allocator in
///    `service_alloc`, since a per-object default cannot avoid other Services' ports.
/// 4. Skip ClusterIP-family defaults for ExternalName — ExternalName services must not
///    have ipFamilies/ipFamilyPolicy/clusterIPs set (they have no cluster IP at all).
fn default_service(obj: &mut serde_json::Value) {
    let mut spec: ServiceSpec =
        ServiceSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    default_service_spec(&mut spec);
    obj["spec"] = serde_json::to_value(&spec).expect("ServiceSpec is always serializable");
}

fn default_service_spec(spec: &mut ServiceSpec) {
    // 1. Default spec.type to "ClusterIP".
    if spec.r#type.is_none() {
        spec.r#type = Some("ClusterIP".to_string());
    }

    // 2. Default spec.sessionAffinity to "None" (matches upstream SetDefaults_Service).
    if spec.session_affinity.is_none() {
        spec.session_affinity = Some("None".to_string());
    }

    // When sessionAffinity is ClientIP, default the timeout to 10800s (3h) unless set.
    if spec.session_affinity.as_deref() == Some("ClientIP") {
        let affinity_cfg = spec
            .session_affinity_config
            .get_or_insert_with(Default::default);
        let client_ip = affinity_cfg.client_ip.get_or_insert_with(Default::default);
        if client_ip.timeout_seconds.is_none() {
            client_ip.timeout_seconds = Some(10800);
        }
    }

    let svc_type = spec
        .r#type
        .clone()
        .unwrap_or_else(|| "ClusterIP".to_string());

    if let Some(ports) = spec.ports.as_mut() {
        for port_entry in ports.iter_mut() {
            let needs_target_port = port_entry.target_port.is_none()
                || port_entry.target_port.as_ref().and_then(|v| v.as_i64()) == Some(0);
            if needs_target_port {
                if let Some(port_num) = port_entry.port {
                    port_entry.target_port = Some(serde_json::Value::Number(port_num.into()));
                }
            }
            if port_entry.protocol.is_none() {
                port_entry.protocol = Some("TCP".to_string());
            }
        }
    }

    // 4. ExternalName services must not have ClusterIP-family fields or NodePorts.
    // When a service changes type to ExternalName (e.g. NodePort → ExternalName),
    // any previously assigned clusterIP, clusterIPs, and nodePort fields must be cleared.
    // Without this, GET after the type-change PATCH still returns the old IP/nodePort.
    if svc_type == "ExternalName" {
        spec.cluster_ip = Some(String::new());
        spec.cluster_ips = Some(vec![]);
        if let Some(ports) = spec.ports.as_mut() {
            for port in ports.iter_mut() {
                port.node_port = Some(serde_json::Value::Number(0.into()));
            }
        }
        return;
    }

    default_service_ip_fields_spec(spec);
}

/// Normalize Event timestamp fields to include microsecond precision.
///
/// client-go's MicroTime codec (used for `eventTime` and `series.lastObservedTime`)
/// and some Event field parsers require fractional seconds:
/// `2017-09-20T13:49:16.000000Z`.
/// Without the `.000000` suffix, client-go raises:
///   `parsing time "…Z" as "…000000Z07:00": cannot parse "Z" as ".000000"`.
///
/// This function normalizes `lastTimestamp`, `firstTimestamp`, `eventTime`, and
/// `series.lastObservedTime` in-place by appending `.000000` to any
/// second-precision RFC3339 string.
///
/// `series.lastObservedTime` must be normalized here because the Kubernetes
/// Event controller patches it via merge-patch; if stored without microsecond
/// precision, client-go sees it as a zero MicroTime on re-read, causing event
/// deduplication to break (every occurrence appears as a new event).
pub fn normalize_event_timestamps(obj: &mut serde_json::Value) {
    for field in &["lastTimestamp", "firstTimestamp", "eventTime"] {
        if let Some(s) = obj[field].as_str() {
            let normalized = crate::util::normalize_rfc3339_to_micro(s);
            obj[*field] = serde_json::Value::String(normalized);
        }
    }
    if let Some(s) = obj["series"]["lastObservedTime"].as_str() {
        let normalized = crate::util::normalize_rfc3339_to_micro(s);
        obj["series"]["lastObservedTime"] = serde_json::Value::String(normalized);
    }
}

/// Translate an Event's fields between the core/v1 shape (`involvedObject`,
/// `message`, `source`, `firstTimestamp`, `lastTimestamp`, `count`) and the
/// events.k8s.io/v1 shape (`regarding`, `note`, `deprecatedSource`,
/// `deprecatedFirstTimestamp`, `deprecatedLastTimestamp`, `deprecatedCount`).
///
/// Matches upstream's `Convert_v1_Event_To_core_Event` /
/// `Convert_core_Event_To_v1_Event` (pkg/apis/events/v1/conversion.go), which
/// rename these fields unconditionally on every read/write regardless of which
/// group the request came through — `reportingController`, `reportingInstance`,
/// `eventTime`, and `series` are NOT renamed by that conversion (both group's
/// Event types carry them under the same names already) and `source` is never
/// backfilled from `reportingController` in the object body (only in field
/// selector matching, see `event_matches_field_selector`) — inventing that
/// mapping here would fabricate data upstream does not produce.
///
/// Each pair is a straight alias: whichever side is set wins and is copied to
/// the side that is absent. Never overwrites a value the client set.
pub fn translate_event_shape(obj: &mut serde_json::Value) {
    alias_event_field(obj, "involvedObject", "regarding");
    alias_event_field(obj, "message", "note");
    alias_event_field(obj, "source", "deprecatedSource");
    alias_event_field(obj, "firstTimestamp", "deprecatedFirstTimestamp");
    alias_event_field(obj, "lastTimestamp", "deprecatedLastTimestamp");
    alias_event_field(obj, "count", "deprecatedCount");
}

fn alias_event_field(obj: &mut serde_json::Value, core_field: &str, events_v1_field: &str) {
    match (
        obj.get(core_field).cloned(),
        obj.get(events_v1_field).cloned(),
    ) {
        (None, Some(v)) => {
            obj[core_field] = v;
        }
        (Some(v), None) => {
            obj[events_v1_field] = v;
        }
        _ => {}
    }
}

/// Set ipFamilies, ipFamilyPolicy, and clusterIPs on a Service if they are absent.
///
/// KCM's endpoints-controller indexes `svc.Spec.IPFamilies[0]` and panics if the
/// slice is nil.  kube-apiserver populates these in write-time defaulting
/// (`initIPFamilyFields`).  We replicate that minimal subset here so that every
/// Service stored in u7s has the fields KCM requires.
///
/// Rules (matching upstream SingleStack defaults):
/// - ipFamilyPolicy → "SingleStack" (always safe for pre-alpha single-stack clusters)
/// - ipFamilies    → ["IPv6"] if clusterIP contains ':', else ["IPv4"]
/// - clusterIPs    → [clusterIP] if clusterIP is non-empty and not "None"
///
/// Only sets fields that are absent or null; never overwrites existing values.
///
/// Must NOT be called for ExternalName services (they have no ClusterIP family).
pub fn default_service_ip_fields(obj: &mut serde_json::Value) {
    let mut spec: ServiceSpec =
        ServiceSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    default_service_ip_fields_spec(&mut spec);
    obj["spec"] = serde_json::to_value(&spec).expect("ServiceSpec is always serializable");
}

fn default_service_ip_fields_spec(spec: &mut ServiceSpec) {
    let cluster_ip = spec.cluster_ip.clone().unwrap_or_default();

    // ipFamilyPolicy
    if spec.ip_family_policy.is_none() {
        spec.ip_family_policy = Some("SingleStack".to_string());
    }

    // ipFamilies
    if spec.ip_families.is_none() {
        let family = if cluster_ip.contains(':') {
            "IPv6"
        } else {
            "IPv4"
        };
        spec.ip_families = Some(vec![family.to_string()]);
    }

    // clusterIPs
    if spec.cluster_ips.is_none() && !cluster_ip.is_empty() && cluster_ip != "None" {
        spec.cluster_ips = Some(vec![cluster_ip]);
    }
}

/// DenyServiceExternalIPs: a Service may not gain a `spec.externalIPs` entry. `old_spec` is
/// the stored `spec` on update (`None` on create); keeping or removing existing entries is
/// allowed so already-stored Services stay editable.
pub(crate) fn deny_service_external_ips(
    old_spec: Option<&serde_json::Value>,
    new_spec: &serde_json::Value,
) -> Result<(), String> {
    let ips = |spec: &serde_json::Value| -> Vec<String> {
        spec["externalIPs"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    let old_ips = old_spec.map(ips).unwrap_or_default();
    if ips(new_spec).iter().all(|ip| old_ips.contains(ip)) {
        Ok(())
    } else {
        Err("Use of external IPs is denied by admission control".to_owned())
    }
}

/// Validate a resource after defaults have been applied. Returns an error string
/// suitable for a 400 Bad Request if required fields are missing.
///
/// Must be called after `apply_defaults` so that fields defaultable from other
/// fields (e.g. spec.selector from template labels) have already been filled in.
pub fn validate_resource(group: &str, plural: &str, obj: &serde_json::Value) -> Result<(), String> {
    if let ("apps", "deployments") = (group, plural) {
        validate_deployment(obj)?;
    }
    if let ("apps", "replicasets") = (group, plural) {
        validate_selector(obj, "ReplicaSet")?;
    }
    if let ("apps", "statefulsets") = (group, plural) {
        validate_selector(obj, "StatefulSet")?;
    }
    if group == "admissionregistration.k8s.io" {
        crate::admission::validate_rule_scopes(plural, obj)?;
    }
    if group == "admissionregistration.k8s.io"
        && (plural == "validatingwebhookconfigurations"
            || plural == "mutatingwebhookconfigurations")
    {
        crate::admission::validate_webhook_timeouts(obj)?;
        crate::admission::validate_webhook_client_configs(obj)?;
        crate::admission::validate_webhook_match_conditions_cel(obj)?;
    }
    if group == "admissionregistration.k8s.io" && plural == "validatingadmissionpolicies" {
        crate::admission::validate_vap_cel(obj)?;
    }
    if group == "admissionregistration.k8s.io" && plural == "mutatingadmissionpolicies" {
        crate::admission::validate_map_cel(obj)?;
    }
    if group.is_empty() && (plural == "configmaps" || plural == "secrets") {
        validate_data_keys(obj, plural)?;
    }
    if group.is_empty() && plural == "secrets" {
        crate::bootstrap_token::validate_secret(obj)?;
    }
    if group == "networking.k8s.io" && plural == "networkpolicies" {
        validate_network_policy_ports(obj)?;
    }
    if group == "batch" && plural == "cronjobs" {
        validate_cronjob_timezone(obj)?;
    }
    if group == "certificates.k8s.io" && plural == "clustertrustbundles" {
        super::certificates::validate_cluster_trust_bundle_spec(obj).map_err(|e| e.1.message)?;
    }
    if group == "certificates.k8s.io" && plural == "podcertificaterequests" {
        super::certificates::validate_pod_certificate_request_spec(obj).map_err(|e| e.1.message)?;
    }
    if group == "storagemigration.k8s.io" && plural == "storageversionmigrations" {
        super::storagemigration::validate_spec(obj)?;
    }
    if group == "resource.k8s.io" && plural == "devicetaintrules" {
        super::device_taint_rule::validate_device_taint_rule(obj)?;
    }
    Ok(())
}

const EVENT_REPORTING_INSTANCE_LENGTH_LIMIT: usize = 128;
const EVENT_ACTION_LENGTH_LIMIT: usize = 128;
const EVENT_REASON_LENGTH_LIMIT: usize = 128;
const EVENT_NOTE_LENGTH_LIMIT: usize = 1024;

/// Upstream `ValidateEventCreate`/`ValidateEventUpdate`. `group` stands in for upstream's request
/// version: only core/v1 and events.k8s.io/v1 are served, and only events.k8s.io/v1 gets the
/// strict checks (core/v1 and events.k8s.io/v1beta1 stop after `legacyValidateEvent`).
///
/// A timestamp counts as set whenever it is present and non-null: upstream compares the decoded
/// value with `time.Time{}`, and `MicroTime`/`Time.UnmarshalJSON` return `pt.Local()`, which
/// never equals the zero struct (its location pointer is non-nil) even for year 0001. Only an
/// absent field or JSON `null` decodes to the zero time.
fn validate_event(
    group: &str,
    old: Option<&serde_json::Value>,
    obj: &serde_json::Value,
) -> Vec<crate::status::FieldError> {
    use crate::status::FieldError;
    let mut errs = legacy_validate_event(group, obj);
    if group.is_empty() {
        return errs;
    }
    match old {
        None => {
            validate_event_series(obj, &mut errs);
            if obj["eventTime"].is_null() {
                errs.push(FieldError::required("eventTime", ""));
            }
            let ty = obj["type"].as_str().unwrap_or("");
            if ty != "Normal" && ty != "Warning" {
                errs.push(FieldError::invalid(
                    "type",
                    "\"\"",
                    format!("has invalid value: {ty}"),
                ));
            }
            let unset = |field: &str| FieldError::invalid(field, "\"\"", "needs to be unset");
            if !obj["firstTimestamp"].is_null() {
                errs.push(unset("firstTimestamp"));
            }
            if !obj["lastTimestamp"].is_null() {
                errs.push(unset("lastTimestamp"));
            }
            if obj["count"].as_i64().unwrap_or(0) != 0 {
                errs.push(unset("count"));
            }
            let source = |k: &str| obj["source"][k].as_str().unwrap_or("");
            if !source("component").is_empty() || !source("host").is_empty() {
                errs.push(unset("source"));
            }
        }
        Some(old) => {
            if old["series"] != obj["series"] {
                validate_event_series(obj, &mut errs);
            }
            // `reason` is listed twice upstream; both errors are emitted.
            for field in [
                "involvedObject",
                "reason",
                "message",
                "source",
                "firstTimestamp",
                "lastTimestamp",
                "count",
                "reason",
                "type",
            ] {
                push_if_immutable_changed(&mut errs, field, &old[field], &obj[field]);
            }
            let micros = |v: &serde_json::Value| {
                v.as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.timestamp_micros())
            };
            let (new_t, old_t) = (&obj["eventTime"], &old["eventTime"]);
            let same_time = match (micros(new_t), micros(old_t)) {
                (Some(a), Some(b)) => a == b,
                _ => new_t == old_t,
            };
            if !same_time {
                errs.push(immutable_error("eventTime", new_t));
            }
            for field in ["action", "related"] {
                push_if_immutable_changed(&mut errs, field, &old[field], &obj[field]);
            }
            for (field, old_v, new_v) in [
                (
                    "reportingController",
                    event_controller(old),
                    event_controller(obj),
                ),
                (
                    "reportingInstance",
                    &old["reportingInstance"],
                    &obj["reportingInstance"],
                ),
            ] {
                push_if_immutable_changed(&mut errs, field, old_v, new_v);
            }
        }
    }
    errs
}

fn event_controller(obj: &serde_json::Value) -> &serde_json::Value {
    if obj["reportingController"].is_null() {
        &obj["reportingComponent"]
    } else {
        &obj["reportingController"]
    }
}

fn immutable_error(field: &str, new: &serde_json::Value) -> crate::status::FieldError {
    crate::status::FieldError::invalid(field, new, "field is immutable")
}

fn push_if_immutable_changed(
    errs: &mut Vec<crate::status::FieldError>,
    field: &str,
    old: &serde_json::Value,
    new: &serde_json::Value,
) {
    // Absent, null, "", {} and 0 all decode to the Go zero value.
    let zero = |v: &serde_json::Value| {
        v.is_null()
            || v.as_str() == Some("")
            || v.as_i64() == Some(0)
            || v.as_object().is_some_and(|o| o.is_empty())
    };
    if old != new && !(zero(old) && zero(new)) {
        errs.push(immutable_error(field, new));
    }
}

fn validate_event_series(obj: &serde_json::Value, errs: &mut Vec<crate::status::FieldError>) {
    use crate::status::FieldError;
    let series = &obj["series"];
    if series.is_null() {
        return;
    }
    if series["count"].as_i64().unwrap_or(0) < 2 {
        errs.push(FieldError::invalid(
            "series.count",
            "\"\"",
            "should be at least 2",
        ));
    }
    if series["lastObservedTime"].is_null() {
        errs.push(FieldError::required("series.lastObservedTime", ""));
    }
}

/// Upstream `legacyValidateEvent`: runs on create and update for both groups. `note` is aliased
/// to `message` by `translate_event_shape`. Lengths count bytes (Go `len`). An Event is "new"
/// (stricter reporting-field checks) when `eventTime` is set.
fn legacy_validate_event(group: &str, obj: &serde_json::Value) -> Vec<crate::status::FieldError> {
    use crate::status::FieldError;
    let mut errs = Vec::new();
    let ns = obj["metadata"]["namespace"].as_str().unwrap_or("");
    let involved_ns = obj["involvedObject"]["namespace"].as_str().unwrap_or("");
    let ns_mismatch = || {
        FieldError::invalid(
            "involvedObject.namespace",
            format!("{involved_ns:?}"),
            "does not match event.namespace",
        )
    };
    if obj["eventTime"].is_null() {
        if involved_ns.is_empty() {
            if !ns.is_empty() && ns != "default" {
                errs.push(ns_mismatch());
            }
        } else if ns != involved_ns {
            errs.push(ns_mismatch());
        }
        return errs;
    }
    if involved_ns.is_empty() && ns != "default" && ns != "kube-system" {
        errs.push(ns_mismatch());
    }
    let controller_field = if group.is_empty() {
        "reportingComponent"
    } else {
        "reportingController"
    };
    let controller = event_controller(obj).as_str().unwrap_or("");
    if controller.is_empty() {
        errs.push(FieldError::required(controller_field, ""));
    }
    for m in crate::cel_runtime::format::Format::QualifiedName.validate(controller) {
        errs.push(FieldError::invalid(
            controller_field,
            format!("{controller:?}"),
            m,
        ));
    }
    let too_long = |field: &str, limit: usize| {
        FieldError::invalid(
            field,
            "\"\"",
            format!("can have at most {limit} characters"),
        )
    };
    for (field, limit, required) in [
        (
            "reportingInstance",
            EVENT_REPORTING_INSTANCE_LENGTH_LIMIT,
            true,
        ),
        ("action", EVENT_ACTION_LENGTH_LIMIT, true),
        ("reason", EVENT_REASON_LENGTH_LIMIT, true),
        ("message", EVENT_NOTE_LENGTH_LIMIT, false),
    ] {
        let v = obj[field].as_str().unwrap_or("");
        if required && v.is_empty() {
            errs.push(FieldError::required(field, ""));
        }
        if v.len() > limit {
            errs.push(too_long(field, limit));
        }
    }
    errs
}

fn batch_invalid(
    kind: &str,
    obj: &serde_json::Value,
    errs: &[crate::status::FieldError],
) -> Result<(), crate::status::StatusError> {
    if errs.is_empty() {
        return Ok(());
    }
    let name = obj["metadata"]["name"].as_str().unwrap_or_default();
    Err(crate::status::Status::invalid_fields(
        "batch", kind, name, errs,
    ))
}

fn job_invalid(
    obj: &serde_json::Value,
    errs: &[crate::status::FieldError],
) -> Result<(), crate::status::StatusError> {
    batch_invalid("Job", obj, errs)
}

/// `validate_resource` mapped to a 422. Jobs return one Status aggregating every field
/// error, with a `details.causes` entry each, like upstream's `field.ErrorList`.
pub fn validate_resource_or_invalid(
    group: &str,
    plural: &str,
    obj: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    if (group, plural) == ("batch", "jobs") {
        return job_invalid(obj, &super::job_validation::validate_job(obj));
    }
    validate_resource(group, plural, obj).map_err(crate::status::Status::unprocessable_entity)?;
    event_invalid(group, plural, None, obj)?;
    if (group, plural) == ("batch", "cronjobs") {
        return batch_invalid(
            "CronJob",
            obj,
            &super::job_validation::validate_cronjob_job_template(obj),
        );
    }
    Ok(())
}

type UpdateValidator = fn(
    &str,
    &str,
    &serde_json::Value,
    &serde_json::Value,
) -> Result<(), crate::status::StatusError>;

/// The kinds whose main-resource update validation compares against the stored object. The
/// single table behind both the dispatch in `validate_resource_update_or_invalid` and the
/// callers' decision to load the stored object, so a kind cannot gain a validator without
/// the stored object being supplied to it.
fn update_validator(group: &str, plural: &str) -> Option<UpdateValidator> {
    match (group, plural) {
        ("batch", "jobs") => Some(|_, _, old, new| {
            job_invalid(new, &super::job_validation::validate_job_update(old, new))
        }),
        ("" | "events.k8s.io", "events") => Some(|group, plural, old, new| {
            validate_resource(group, plural, new)
                .map_err(crate::status::Status::unprocessable_entity)?;
            event_invalid(group, plural, Some(old), new)
        }),
        _ => None,
    }
}

pub(crate) fn update_validation_needs_old_object(group: &str, plural: &str) -> bool {
    update_validator(group, plural).is_some()
}

/// `validate_resource_or_invalid` for a main-resource update, where the stored object is
/// known: a Job additionally enforces `ValidateJobUpdate`'s immutability rules.
pub fn validate_resource_update_or_invalid(
    group: &str,
    plural: &str,
    old: Option<&serde_json::Value>,
    new: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    match (update_validator(group, plural), old) {
        (Some(validate), Some(old)) => validate(group, plural, old, new),
        _ => validate_resource_or_invalid(group, plural, new),
    }
}

fn event_invalid(
    group: &str,
    plural: &str,
    old: Option<&serde_json::Value>,
    obj: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    if plural != "events" || !(group.is_empty() || group == "events.k8s.io") {
        return Ok(());
    }
    let errs = validate_event(group, old, obj);
    if errs.is_empty() {
        return Ok(());
    }
    let name = obj["metadata"]["name"].as_str().unwrap_or_default();
    Err(crate::status::Status::invalid_fields(
        group, "Event", name, &errs,
    ))
}

const HIGHEST_USER_DEFINABLE_PRIORITY: i64 = 1_000_000_000;
const PREEMPT_LOWER_PRIORITY: &str = "PreemptLowerPriority";

/// Upstream `ValidatePriorityClass`, create only: `system-` names are reserved for the two
/// built-in classes (exact value, not globalDefault); every other class is capped at one
/// billion so user classes can never outrank system-critical pods. `preemptionPolicy` must be
/// a known policy.
pub(crate) fn validate_priority_class(obj: &serde_json::Value) -> Result<(), String> {
    let name = obj["metadata"]["name"].as_str().unwrap_or_default();
    let value = obj["value"].as_i64().unwrap_or(0);
    if name.starts_with("system-") {
        let expected = match name {
            "system-node-critical" => super::pods::SYSTEM_NODE_CRITICAL_VALUE,
            "system-cluster-critical" => super::pods::SYSTEM_CLUSTER_CRITICAL_VALUE,
            _ => {
                return Err(format!(
                    "metadata.name: Forbidden: priority class names with 'system-' prefix are \
                     reserved for system use only. error: {name} is not a known system priority class"
                ))
            }
        };
        if value != i64::from(expected) {
            return Err(format!(
                "metadata.name: Forbidden: priority class names with 'system-' prefix are \
                 reserved for system use only. error: value of {name} PriorityClass must be {expected}"
            ));
        }
        if obj["globalDefault"].as_bool() == Some(true) {
            return Err(format!(
                "metadata.name: Forbidden: priority class names with 'system-' prefix are \
                 reserved for system use only. error: globalDefault of {name} PriorityClass must be false"
            ));
        }
    } else if value > HIGHEST_USER_DEFINABLE_PRIORITY {
        return Err(format!(
            "value: Forbidden: maximum allowed value of a user defined priority is {HIGHEST_USER_DEFINABLE_PRIORITY}"
        ));
    }
    match obj["preemptionPolicy"].as_str() {
        None | Some(PREEMPT_LOWER_PRIORITY | "Never") => {}
        Some("") => return Err("preemptionPolicy: Required value".to_string()),
        Some(other) => {
            return Err(format!(
                "preemptionPolicy: Unsupported value: \"{other}\": supported values: \"{PREEMPT_LOWER_PRIORITY}\", \"Never\""
            ))
        }
    }
    Ok(())
}

/// Upstream `ValidatePriorityClassUpdate`: only `value` and `preemptionPolicy` are checked, and
/// both are immutable. A stored class without `preemptionPolicy` counts as the default.
pub(crate) fn validate_priority_class_update(
    old: &serde_json::Value,
    new: &serde_json::Value,
) -> Result<(), String> {
    if new["value"].as_i64().unwrap_or(0) != old["value"].as_i64().unwrap_or(0) {
        return Err("value: Forbidden: may not be changed in an update.".to_string());
    }
    let policy = |o: &serde_json::Value| -> String {
        o["preemptionPolicy"]
            .as_str()
            .unwrap_or(PREEMPT_LOWER_PRIORITY)
            .to_string()
    };
    let new_policy = policy(new);
    if new_policy != policy(old) {
        return Err(format!(
            "preemptionPolicy: Invalid value: \"{new_policy}\": field is immutable"
        ));
    }
    Ok(())
}

/// Validates CronJob `spec.timeZone` resolves to a real IANA time zone at admission.
///
/// Upstream (`pkg/apis/batch/validation/validation.go`'s `validateCronJobSpec`) rejects
/// a `spec.timeZone` that doesn't resolve via `time.LoadLocation` — e.g. a typo'd or
/// nonexistent zone. Conformance test `[sig-apps] CronJob should support timezone`
/// (test/e2e/apps/cronjob.go:351-358) posts `spec.timeZone: "bad-time-zone"` and asserts
/// the CREATE call itself returns `apierrors.IsInvalid`. Without this check u7s accepted
/// the CREATE silently — the cronjob controller only surfaced the problem later as an
/// UnknownTimeZone warning Event on the object, which the conformance test never looks
/// for; it only checks the CREATE response.
fn validate_cronjob_timezone(obj: &serde_json::Value) -> Result<(), String> {
    let Some(tz) = obj["spec"]["timeZone"].as_str() else {
        return Ok(());
    };
    if tz.parse::<chrono_tz::Tz>().is_err() {
        return Err(format!(
            "spec.timeZone: Invalid value: \"{tz}\": unknown time zone {tz}"
        ));
    }
    Ok(())
}

/// Upstream `certificates.MinMaxExpirationSeconds` (1 hour) and
/// `certificates.MaxMaxExpirationSeconds` (91 days) — the bounds a non-Kubernetes signer
/// may issue a pod certificate for.
///
/// `pub(crate)` because `handlers::certificates` reuses the exact same bounds when
/// validating `PodCertificateRequest.spec.maxExpirationSeconds` directly — one constant
/// per bound instead of two copies that could silently drift apart.
pub(crate) const MIN_MAX_EXPIRATION_SECONDS: i64 = 3600;
pub(crate) const MAX_MAX_EXPIRATION_SECONDS: i64 = 91 * 24 * 60 * 60;
/// Upstream `certificates.KubernetesMaxMaxExpirationSeconds` (24 hours) — the tighter
/// upper bound for signers under the `kubernetes.io` (or `*.kubernetes.io`) namespace.
pub(crate) const KUBERNETES_MAX_MAX_EXPIRATION_SECONDS: i64 = 24 * 60 * 60;

/// Mirrors upstream's `IsKubernetesSignerName` (pkg/apis/core/validation/names.go):
/// a signer is a "Kubernetes signer" if its domain segment is exactly `kubernetes.io`
/// or ends with `.kubernetes.io`.
pub(crate) fn is_kubernetes_signer_name(signer_name: &str) -> bool {
    let host = signer_name.split('/').next().unwrap_or("");
    host == "kubernetes.io" || host.ends_with(".kubernetes.io")
}

/// Validates `spec.volumes[].projected.sources[].podCertificate.maxExpirationSeconds` at
/// Pod admission time.
///
/// Upstream (`pkg/apis/core/validation/validation.go`) enforces this bound on the Pod
/// spec itself, not just on the `PodCertificateRequest` object kubelet later creates from
/// it — a Pod requesting an out-of-range duration must be rejected at CREATE, before it is
/// ever scheduled. Without this check u7s accepts the Pod, and the out-of-range request
/// only surfaces later (or never) at the signer, far from the client that created the Pod.
/// Conformance: `[sig-auth] ServiceAccounts should fail pod startup when
/// MaxExpirationSeconds exceeds/is less than` (test/e2e/auth/projected_podcertificate.go)
/// expects Pod creation itself to fail with this exact message substring.
///
/// `pub(crate)` and called directly from `handlers::pods::create_pod`, NOT wired through
/// `validate_resource` above: Pod create/replace/patch have their own dedicated handlers
/// (registered as literal routes, like `handlers::certificates`'s ClusterTrustBundle) that
/// never call the generic `validate_resource` — wiring it in here would be dead code.
pub(crate) fn validate_pod_certificate_projections(obj: &serde_json::Value) -> Result<(), String> {
    let Some(volumes) = obj["spec"]["volumes"].as_array() else {
        return Ok(());
    };
    for volume in volumes {
        let Some(sources) = volume["projected"]["sources"].as_array() else {
            continue;
        };
        for source in sources {
            let pod_cert = &source["podCertificate"];
            if pod_cert.is_null() {
                continue;
            }
            let Some(max_expiration_seconds) = pod_cert["maxExpirationSeconds"].as_i64() else {
                continue;
            };
            if max_expiration_seconds < MIN_MAX_EXPIRATION_SECONDS {
                return Err(format!(
                    "spec.volumes[].projected.sources[].podCertificate.maxExpirationSeconds: \
                     Invalid value: {max_expiration_seconds}: if provided, maxExpirationSeconds must be >= {MIN_MAX_EXPIRATION_SECONDS}"
                ));
            }
            let signer_name = pod_cert["signerName"].as_str().unwrap_or("");
            let max_max = if is_kubernetes_signer_name(signer_name) {
                KUBERNETES_MAX_MAX_EXPIRATION_SECONDS
            } else {
                MAX_MAX_EXPIRATION_SECONDS
            };
            if max_expiration_seconds > max_max {
                return Err(format!(
                    "spec.volumes[].projected.sources[].podCertificate.maxExpirationSeconds: \
                     Invalid value: {max_expiration_seconds}: if provided, maxExpirationSeconds must be <= {max_max}"
                ));
            }
        }
    }
    Ok(())
}

/// Validates NetworkPolicy `spec.{ingress,egress}[].ports[].endPort` at admission.
///
/// Upstream (`pkg/apis/networking/validation/validation.go`'s
/// `ValidateNetworkPolicyPort`) treats `endPort` as the upper bound of a numeric port
/// range and rejects it in three cases: `port` absent, `port` a named (string) port
/// (a range only makes sense for numeric ports), and `endPort` numerically less than
/// `port`. Conformance test `[sig-network] Netpol API should support creating
/// NetworkPolicy API with endport field` posts all three shapes in turn and expects
/// each to be rejected. Without these checks u7s silently stores an invalid
/// NetworkPolicy that specifies no actual port restriction (or an inverted range),
/// masking a user's misconfiguration instead of rejecting it up front.
fn validate_network_policy_ports(obj: &serde_json::Value) -> Result<(), String> {
    for direction in ["ingress", "egress"] {
        let Some(rules) = obj["spec"][direction].as_array() else {
            continue;
        };
        for (i, rule) in rules.iter().enumerate() {
            let Some(ports) = rule["ports"].as_array() else {
                continue;
            };
            for (j, port) in ports.iter().enumerate() {
                let end_port = &port["endPort"];
                if end_port.is_null() {
                    continue;
                }
                if port["port"].is_null() {
                    return Err(format!(
                        "spec.{direction}[{i}].ports[{j}].endPort: Invalid value: {end_port}: \
                         may not be specified when `port` is not specified"
                    ));
                }
                if port["port"].is_string() {
                    return Err(format!(
                        "spec.{direction}[{i}].ports[{j}].endPort: Invalid value: {end_port}: \
                         may not be specified when `port` is non-numeric"
                    ));
                }
                if let (Some(p), Some(ep)) = (port["port"].as_i64(), end_port.as_i64()) {
                    if ep < p {
                        return Err(format!(
                            "spec.{direction}[{i}].ports[{j}].endPort: Invalid value: {end_port}: \
                             must be greater than or equal to `port`"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Upstream's generated PodCertificateRequest defaulting (certificates/v1 and v1beta1):
/// `spec.maxExpirationSeconds` is 86400 when omitted. Kubelet copies a pod's unset
/// `maxExpirationSeconds` verbatim into the request, so without this default every
/// podCertificate volume that leaves it out is rejected as "must be set" and its pod never
/// starts.
///
/// Also drops `pkixPublicKey`/`proofOfPossession`: they exist only in v1beta1's spec, and the
/// v1 type upstream decodes into has no such fields, so JSON and protobuf (which skips the
/// tags) must agree on storing neither.
fn default_pod_certificate_request(obj: &mut serde_json::Value) {
    if let Some(spec) = obj["spec"].as_object_mut() {
        spec.remove("pkixPublicKey");
        spec.remove("proofOfPossession");
        if spec.get("maxExpirationSeconds").is_none_or(|v| v.is_null()) {
            spec.insert("maxExpirationSeconds".into(), 86400.into());
        }
    }
}

/// Merges `Secret.stringData` (the write-only plaintext convenience map clients like
/// `kubectl create secret generic --from-literal=...` send) into `Secret.data`
/// (base64-encoded, the only field ever returned by GET) and clears `stringData` —
/// mirroring upstream's `Convert_v1_Secret_To_core_Secret`
/// (`pkg/apis/core/v1/conversion.go`: "StringData overwrites Data", i.e. a stringData
/// entry wins over a data entry for the same key). Without this merge, a Secret created
/// with only `stringData` persists with no usable `data` at all — any `secretKeyRef`
/// volume/env mount referencing it fails with "couldn't find key", even though
/// `kubectl get -o yaml` shows the value sitting right there under `stringData`.
fn default_secret(obj: &mut serde_json::Value) {
    let Some(obj_map) = obj.as_object_mut() else {
        return;
    };
    let Some(string_data) = obj_map.remove("stringData") else {
        return;
    };
    let Some(string_data) = string_data.as_object() else {
        return;
    };
    if string_data.is_empty() {
        return;
    }
    let data = obj_map
        .entry("data")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if !data.is_object() {
        *data = serde_json::Value::Object(serde_json::Map::new());
    }
    let data_map = data
        .as_object_mut()
        .expect("just normalized to an object above");
    for (key, value) in string_data {
        if let Some(s) = value.as_str() {
            data_map.insert(
                key.clone(),
                serde_json::Value::String(base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    s.as_bytes(),
                )),
            );
        }
    }
}

fn validate_data_keys(obj: &serde_json::Value, plural: &str) -> Result<(), String> {
    let kind = if plural == "configmaps" {
        "ConfigMap"
    } else {
        "Secret"
    };
    for field in &["data", "binaryData"] {
        if let Some(map) = obj[field].as_object() {
            if map.contains_key("") {
                return Err(format!(
                    "{kind}.{field}: Invalid value: \"\": a valid config key must consist of alphanumeric characters, '-', '_' or '.'"
                ));
            }
        }
    }
    Ok(())
}

fn validate_deployment(obj: &serde_json::Value) -> Result<(), String> {
    if obj["spec"]["selector"].is_null() {
        return Err(
            "Deployment.spec.selector is required and could not be defaulted \
             (spec.template.metadata.labels is also missing)"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_selector(obj: &serde_json::Value, kind: &str) -> Result<(), String> {
    if obj["spec"]["selector"].is_null() {
        return Err(format!("{kind}.spec.selector is required"));
    }
    Ok(())
}

/// Default `selector` to `{matchLabels: <template labels>}` when absent, by peeking
/// (read-only) at the pod template's `metadata.labels`. Shared by ReplicaSet,
/// StatefulSet, and Deployment — all three use the same set-based selector shape,
/// unlike ReplicationController's flat equality selector (see `default_replicationcontroller`).
fn default_selector_from_template_labels(
    selector: &mut Option<serde_json::Value>,
    template: &serde_json::Value,
) {
    if selector.is_none() {
        let peek: TemplateLabelsPeek =
            TemplateLabelsPeek::deserialize(template).unwrap_or_default();
        if let Some(labels) = peek.metadata.labels {
            *selector = Some(serde_json::json!({ "matchLabels": labels }));
        }
    }
}

fn default_replicaset(obj: &mut serde_json::Value) {
    let mut spec: ReplicaSetSpec =
        ReplicaSetSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    // spec.selector defaults to matchLabels from spec.template.metadata.labels.
    // Real kube-apiserver rejects ReplicaSets without spec.selector. Without
    // defaulting, validate_resource rejects objects that omit selector when
    // template labels are present (conformance pattern used by workload tests).
    default_selector_from_template_labels(&mut spec.selector, &spec.rest["template"]);

    if spec.replicas.is_none() {
        spec.replicas = Some(1);
    }
    obj["spec"] = serde_json::to_value(&spec).expect("ReplicaSetSpec is always serializable");
}

fn default_statefulset(obj: &mut serde_json::Value) {
    let mut spec: StatefulSetSpec =
        StatefulSetSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    // spec.selector defaults to matchLabels from spec.template.metadata.labels.
    // Real kube-apiserver rejects StatefulSets without spec.selector. Without
    // defaulting, validate_resource rejects objects that omit selector when
    // template labels are present (conformance pattern used by workload tests).
    default_selector_from_template_labels(&mut spec.selector, &spec.rest["template"]);

    if spec.replicas.is_none() {
        spec.replicas = Some(1);
    }
    if spec.pod_management_policy.is_none() {
        spec.pod_management_policy = Some("OrderedReady".to_string());
    }
    let strategy = spec.update_strategy.get_or_insert_with(Default::default);
    if strategy.r#type.is_none() {
        strategy.r#type = Some("RollingUpdate".to_string());
    }
    if strategy.r#type.as_deref() == Some("RollingUpdate") {
        let rolling_update = strategy.rolling_update.get_or_insert_with(Default::default);
        if rolling_update.partition.is_none() {
            rolling_update.partition = Some(0);
        }
    }
    if spec.revision_history_limit.is_none() {
        spec.revision_history_limit = Some(10);
    }
    obj["spec"] = serde_json::to_value(&spec).expect("StatefulSetSpec is always serializable");
}

fn default_daemonset(obj: &mut serde_json::Value) {
    let mut spec: DaemonSetSpec =
        DaemonSetSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();
    let strategy = spec.update_strategy.get_or_insert_with(Default::default);
    if strategy.r#type.is_none() {
        strategy.r#type = Some("RollingUpdate".to_string());
    }
    if strategy.r#type.as_deref() == Some("RollingUpdate") {
        let rolling_update = strategy.rolling_update.get_or_insert_with(Default::default);
        if rolling_update.max_unavailable.is_none() {
            rolling_update.max_unavailable = Some(serde_json::Value::Number(1.into()));
        }
        if rolling_update.max_surge.is_none() {
            rolling_update.max_surge = Some(serde_json::Value::Number(0.into()));
        }
    }
    if spec.revision_history_limit.is_none() {
        spec.revision_history_limit = Some(10);
    }
    obj["spec"] = serde_json::to_value(&spec).expect("DaemonSetSpec is always serializable");
}

/// Remove null-valued fields from `spec.template.metadata` on workload objects.
///
/// Our JSON serialization of `ObjectMeta` always emits `"creationTimestamp": null`.
/// KCM omits this field when creating a ReplicaSet from a Deployment template.
/// `EqualIgnoreHash` (used by `FindNewReplicaSet`) does a deep equality check on
/// the pod template: Deployment template has `creationTimestamp: null`, RS template
/// does not → templates are unequal → `FindNewReplicaSet` returns nil → the
/// deployment revision annotation is never set and reconciliation stalls.
///
/// Only strips keys whose value is `null`; non-null fields are left untouched.
/// Only operates on `spec.template.metadata`; no other part of the object is changed.
fn strip_null_template_metadata(obj: &mut serde_json::Value) {
    if let Some(meta) = obj["spec"]["template"]["metadata"].as_object_mut() {
        meta.retain(|_, v| !v.is_null());
    }
}

fn default_pod_template(template: &mut serde_json::Value) {
    let mut typed: DefaultingPodTemplate =
        DefaultingPodTemplate::deserialize(std::mem::take(template)).unwrap_or_default();
    default_pod_template_fields(&mut typed);
    *template = serde_json::to_value(&typed).expect("DefaultingPodTemplate is always serializable");
}

fn default_pod_template_fields(template: &mut DefaultingPodTemplate) {
    if template.metadata.labels.is_none() {
        template.metadata.labels = Some(serde_json::Map::new());
    }
    if template.metadata.annotations.is_none() {
        template.metadata.annotations = Some(serde_json::Map::new());
    }
    if template.spec.enable_service_links.is_none() {
        template.spec.enable_service_links = Some(true);
    }
}

fn default_job(obj: &mut serde_json::Value) {
    let mut spec: JobSpec =
        JobSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();

    let mut template: DefaultingPodTemplate =
        DefaultingPodTemplate::deserialize(std::mem::take(&mut spec.rest["template"]))
            .unwrap_or_default();
    default_pod_template_fields(&mut template);

    // Mirrors upstream SetDefaults_Job: a Job that sets neither completions nor
    // parallelism is a single-pod Job (1/1); setting only one leaves the other alone
    // except that parallelism always ends up non-nil.
    let completions_unset = spec.rest["completions"].is_null();
    if completions_unset && spec.parallelism.is_none() {
        spec.rest["completions"] = serde_json::json!(1);
    }
    if spec.parallelism.is_none() {
        spec.parallelism = Some(1);
    }
    if spec.backoff_limit.is_none() {
        spec.backoff_limit = Some(if spec.backoff_limit_per_index.is_some() {
            i32::MAX
        } else {
            6
        });
    }
    if spec.rest["completionMode"].is_null() {
        spec.rest["completionMode"] = serde_json::json!("NonIndexed");
    }
    if spec.rest["suspend"].is_null() {
        spec.rest["suspend"] = serde_json::json!(false);
    }
    if spec.rest["podReplacementPolicy"].is_null() {
        let policy = if spec.rest["podFailurePolicy"].is_null() {
            "TerminatingOrFailed"
        } else {
            "Failed"
        };
        spec.rest["podReplacementPolicy"] = serde_json::json!(policy);
    }
    if spec.manual_selector.is_none() {
        spec.manual_selector = Some(false);
    }
    let rules = spec
        .rest
        .get_mut("podFailurePolicy")
        .and_then(|p| p.get_mut("rules"))
        .and_then(serde_json::Value::as_array_mut);
    for pattern in rules
        .into_iter()
        .flatten()
        .filter_map(|r| r.get_mut("onPodConditions")?.as_array_mut())
        .flatten()
        .filter_map(serde_json::Value::as_object_mut)
    {
        if pattern.get("status").is_none_or(serde_json::Value::is_null) {
            pattern.insert("status".to_owned(), serde_json::json!("True"));
        }
    }

    // Generate selector and inject controller-uid/job-name labels into the pod template
    // when the client did not supply a selector and did not opt in to manualSelector.
    //
    // Upstream kube-apiserver does this in pkg/registry/batch/job/strategy.go
    // (generateSelector). Without it, spec.template.metadata.labels is empty and
    // KCM's RealPodControl.createPods returns "unable to create pods, no labels",
    // so Job pods are never created and every Job conformance test times out.
    //
    // Guard: idempotent on GET/LIST/WATCH paths (selector already populated after create).
    let manual_selector = spec.manual_selector == Some(true);
    if spec.selector.is_none() && !manual_selector {
        let uid = obj["metadata"]["uid"].as_str().unwrap_or("").to_string();
        let name = obj["metadata"]["name"].as_str().unwrap_or("").to_string();
        // Only generate when uid is present (create path always has uid via stamp_metadata).
        if !uid.is_empty() {
            // Inject 4 labels into the pod template (prefixed + legacy, matching upstream).
            let labels = template
                .metadata
                .labels
                .get_or_insert_with(Default::default);
            labels.insert(
                "batch.kubernetes.io/controller-uid".to_string(),
                serde_json::Value::String(uid.clone()),
            );
            labels.insert(
                "batch.kubernetes.io/job-name".to_string(),
                serde_json::Value::String(name.clone()),
            );
            labels.insert(
                "controller-uid".to_string(),
                serde_json::Value::String(uid.clone()),
            );
            labels.insert("job-name".to_string(), serde_json::Value::String(name));

            // Set spec.selector.matchLabels to the prefixed controller-uid label.
            spec.selector = Some(serde_json::json!({
                "matchLabels": {
                    "batch.kubernetes.io/controller-uid": uid
                }
            }));
        }
    }

    let job_labels_empty = obj["metadata"]["labels"]
        .as_object()
        .is_none_or(|l| l.is_empty());
    if job_labels_empty {
        if let Some(labels) = template.metadata.labels.as_ref().filter(|l| !l.is_empty()) {
            obj["metadata"]["labels"] = serde_json::Value::Object(labels.clone());
        }
    }

    spec.rest["template"] =
        serde_json::to_value(&template).expect("DefaultingPodTemplate is always serializable");
    obj["spec"] = serde_json::to_value(&spec).expect("JobSpec is always serializable");
}

fn default_cronjob(obj: &mut serde_json::Value) {
    default_pod_template(&mut obj["spec"]["jobTemplate"]["spec"]["template"]);
}

fn strip_null_cronjob_template_metadata(obj: &mut serde_json::Value) {
    if let Some(meta) = obj["spec"]["jobTemplate"]["spec"]["template"]["metadata"].as_object_mut() {
        meta.retain(|_, v| !v.is_null());
    }
}

fn default_deployment(obj: &mut serde_json::Value) {
    let mut spec: DeploymentSpec =
        DeploymentSpec::deserialize(std::mem::take(&mut obj["spec"])).unwrap_or_default();

    // spec.selector defaults to matchLabels from spec.template.metadata.labels.
    // Upstream kube-apiserver rejects Deployments without spec.selector; u7s stores
    // them as-is, so the KCM deployment-controller hits a nil selector and panics.
    default_selector_from_template_labels(&mut spec.selector, &spec.rest["template"]);

    // spec.replicas defaults to 1
    if spec.replicas.is_none() {
        spec.replicas = Some(1);
    }

    // spec.revisionHistoryLimit defaults to 10
    if spec.revision_history_limit.is_none() {
        spec.revision_history_limit = Some(10);
    }

    // spec.progressDeadlineSeconds defaults to 600
    if spec.progress_deadline_seconds.is_none() {
        spec.progress_deadline_seconds = Some(600);
    }

    // spec.strategy.type defaults to "RollingUpdate"
    let strategy = spec.strategy.get_or_insert_with(Default::default);
    if strategy.r#type.is_none() {
        strategy.r#type = Some("RollingUpdate".to_string());
    }

    // spec.strategy.rollingUpdate defaults only when strategy type is RollingUpdate.
    if strategy.r#type.as_deref() == Some("RollingUpdate") {
        let rolling_update = strategy.rolling_update.get_or_insert_with(Default::default);
        if rolling_update.max_surge.is_none() {
            rolling_update.max_surge = Some(serde_json::Value::String("25%".to_string()));
        }
        if rolling_update.max_unavailable.is_none() {
            rolling_update.max_unavailable = Some(serde_json::Value::String("25%".to_string()));
        }
    }

    obj["spec"] = serde_json::to_value(&spec).expect("DeploymentSpec is always serializable");
}

/// Default `spec.behavior.scaleUp`/`scaleDown` scaling rules on a HorizontalPodAutoscaler,
/// matching upstream `SetDefaults_HorizontalPodAutoscalerBehavior`
/// (pkg/apis/autoscaling/v2/defaults.go).
///
/// Vendored kube-controller-manager's `stabilizeRecommendationWithBehaviors`
/// (pkg/controller/podautoscaler/horizontal.go) unconditionally dereferences
/// `*Behavior.ScaleUp.StabilizationWindowSeconds` once `spec.behavior != nil`, relying entirely
/// on the apiserver to have already defaulted it — there is no runtime nil-guard for ScaleUp
/// (unlike ScaleDown, which kcm patches up itself). Without this defaulting, an HPA created
/// with e.g. `behavior.scaleUp = {tolerance: "20m"}` and no explicit `stabilizationWindowSeconds`
/// stores exactly that shape, and kcm nil-derefs and crashes the entire controller-manager
/// process the first time it reconciles that HPA.
///
/// Per-field overlay (matches upstream `copyHPAScalingRules`): only fields the caller left
/// unset get a default; fields the caller set are left untouched. `scaleDown`'s
/// `stabilizationWindowSeconds` is intentionally never defaulted here — upstream's own default
/// leaves it nil too ("we cannot rewrite the command line option from here"); kcm initializes it
/// itself at reconcile time via `maybeInitScaleDownStabilizationWindow`.
///
/// Idempotent: only null/absent fields are defaulted, so re-running on update never clobbers a
/// value the client (or a previous defaulting pass) already set.
fn default_hpa(obj: &mut serde_json::Value) {
    if !obj["spec"]["behavior"].is_object() {
        return;
    }

    let mut behavior: HpaBehavior =
        HpaBehavior::deserialize(std::mem::take(&mut obj["spec"]["behavior"])).unwrap_or_default();
    default_hpa_behavior(&mut behavior);
    obj["spec"]["behavior"] =
        serde_json::to_value(&behavior).expect("HpaBehavior is always serializable");
}

fn default_hpa_behavior(behavior: &mut HpaBehavior) {
    if let Some(scale_up) = behavior.scale_up.as_mut() {
        if scale_up.stabilization_window_seconds.is_none() {
            scale_up.stabilization_window_seconds = Some(0);
        }
        if scale_up.select_policy.is_none() {
            scale_up.select_policy = Some("Max".to_string());
        }
        if scale_up.policies.is_none() {
            scale_up.policies = Some(serde_json::json!([
                { "type": "Pods", "value": 4, "periodSeconds": 15 },
                { "type": "Percent", "value": 100, "periodSeconds": 15 }
            ]));
        }
    }

    if let Some(scale_down) = behavior.scale_down.as_mut() {
        if scale_down.select_policy.is_none() {
            scale_down.select_policy = Some("Max".to_string());
        }
        if scale_down.policies.is_none() {
            scale_down.policies = Some(serde_json::json!([
                { "type": "Percent", "value": 100, "periodSeconds": 15 }
            ]));
        }
    }
}

/// Default `spec.devices.requests[].exactly.count` to 1 on a ResourceClaim, matching upstream
/// `SetDefaults_ExactDeviceRequest` (pkg/apis/resource/v1/defaults.go): "If AllocationMode is
/// not specified, the default mode is ExactCount. If the mode is ExactCount and count is not
/// specified, the default count is one."
///
/// A ResourceClaim created via the typed Go client with `Exactly.DeviceClassName` set and
/// `Count` left at its Go zero value serializes with `count` omitted; u7s's generic JSON store
/// round-trips that as `count: 0`/absent instead of applying the upstream default. Any consumer
/// that reads this field and assumes upstream defaulting occurred (e.g. a future DRA scheduler
/// plugin) would treat the request as asking for zero devices and silently allocate nothing.
///
/// Idempotent: an explicit non-zero count is never overwritten.
fn default_resourceclaim(obj: &mut serde_json::Value) {
    default_exact_device_request_counts(&mut obj["spec"]["devices"]["requests"]);
}

/// Same defaulting as `default_resourceclaim`, applied to a ResourceClaimTemplate's embedded
/// claim spec (`spec.spec.devices.requests[]`). Upstream's `SetObjectDefaults_ResourceClaimTemplate`
/// (zz_generated.defaults.go) runs the identical `SetDefaults_ExactDeviceRequest` over the
/// template's nested spec, since the ResourceClaim created from a template inherits its
/// `spec.devices.requests` verbatim.
fn default_resourceclaimtemplate(obj: &mut serde_json::Value) {
    default_exact_device_request_counts(&mut obj["spec"]["spec"]["devices"]["requests"]);
}

/// Walk `requests[]` and default each `exactly.count` to 1 when it is absent, null, or 0 —
/// the Go zero value for the `int64` `Count` field, indistinguishable on the wire from "omitted".
///
/// Only defaults when `allocationMode` is absent or `"ExactCount"`: upstream's own guard ties
/// the count default to that mode (`Count` is documented as "used only when the count mode is
/// ExactCount"), so a request explicitly using `"All"` mode must not get a bogus count=1.
///
/// A `DeviceRequest` entry without an `exactly` object (e.g. `firstAvailable` subrequests) is
/// left untouched — this defaulting is specific to `ExactDeviceRequest`.
fn default_exact_device_request_counts(requests: &mut serde_json::Value) {
    let Some(requests) = requests.as_array_mut() else {
        return;
    };
    for request in requests {
        let Some(request_obj) = request.as_object_mut() else {
            continue;
        };
        let Some(exactly) = request_obj
            .get_mut("exactly")
            .and_then(|v| v.as_object_mut())
        else {
            continue;
        };
        let allocation_mode = exactly
            .get("allocationMode")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !allocation_mode.is_empty() && allocation_mode != "ExactCount" {
            continue;
        }
        let has_nonzero_count = exactly
            .get("count")
            .and_then(|v| v.as_i64())
            .is_some_and(|c| c != 0);
        if !has_nonzero_count {
            exactly.insert("count".to_string(), serde_json::json!(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tenant who could mint `system-*` or >1e9 classes could outrank kube-system pods and
    /// preempt them; only the two exact built-ins may use the reserved range.
    #[test]
    fn priority_class_reserved_names_and_values_follow_upstream() {
        let pc = |name: &str, value: i64, gd: bool| serde_json::json!({"metadata": {"name": name}, "value": value, "globalDefault": gd});
        let check = |o| validate_priority_class(&o);
        assert!(check(pc("system-node-critical", 2_000_001_000, false)).is_ok());
        assert!(check(pc("system-cluster-critical", 2_000_000_000, false)).is_ok());
        assert!(
            check(pc("system-mine", 5, false)).is_err(),
            "unknown system- name"
        );
        assert!(
            check(pc("system-node-critical", 5, false)).is_err(),
            "wrong value"
        );
        assert!(check(pc("system-node-critical", 2_000_001_000, true)).is_err());
        assert!(
            check(pc("mine", 1_000_000_001, false)).is_err(),
            "above user max"
        );
        assert!(check(pc("mine", 1_000_000_000, false)).is_ok());
    }

    /// Update validates only the two immutables: re-running the create-only `system-`/1e9 rules
    /// would block editing a class on a field upstream leaves writable, and a stored class
    /// without preemptionPolicy must not look "changed" once the default is filled in.
    #[test]
    fn priority_class_update_checks_only_value_and_preemption_policy() {
        let old = serde_json::json!({"metadata": {"name": "system-node-critical"}, "value": 2_000_001_000_i64});
        let mut new = old.clone();
        new["globalDefault"] = true.into();
        new["preemptionPolicy"] = PREEMPT_LOWER_PRIORITY.into();
        assert!(validate_priority_class_update(&old, &new).is_ok());
        new["preemptionPolicy"] = "Never".into();
        assert!(validate_priority_class_update(&old, &new).is_err());
        new["preemptionPolicy"] = PREEMPT_LOWER_PRIORITY.into();
        new["value"] = 1.into();
        assert!(validate_priority_class_update(&old, &new).is_err());
    }

    #[test]
    fn priority_class_create_rejects_unknown_preemption_policy() {
        let pc = |p: &str| serde_json::json!({"metadata": {"name": "x"}, "value": 1, "preemptionPolicy": p});
        assert!(validate_priority_class(&pc("Never")).is_ok());
        assert!(validate_priority_class(&pc("PreemptLowerPriority")).is_ok());
        assert!(validate_priority_class(&pc("Foo")).is_err());
        assert_eq!(
            validate_priority_class(&pc("")).unwrap_err(),
            "preemptionPolicy: Required value"
        );
    }

    /// Adding an externalIP is denied, but keeping or removing stored ones is allowed so a
    /// Service that predates the plugin stays editable (upstream isSubset semantics).
    #[test]
    fn deny_service_external_ips_allows_only_subsets_of_stored_ips() {
        let spec = |ips: &[&str]| serde_json::json!({ "externalIPs": ips });
        let stored = spec(&["1.1.1.1", "2.2.2.2"]);
        assert!(deny_service_external_ips(None, &spec(&[])).is_ok());
        assert!(deny_service_external_ips(None, &spec(&["1.1.1.1"])).is_err());
        assert!(deny_service_external_ips(Some(&stored), &spec(&["2.2.2.2"])).is_ok());
        assert!(deny_service_external_ips(Some(&stored), &spec(&["1.1.1.1", "3.3.3.3"])).is_err());
    }

    /// A float replicas fails typed decode; defaulting must not replace the spec with an empty
    /// one, or the client gets a misleading "selector is required" instead of the decode 400.
    #[test]
    fn defaulting_keeps_a_body_whose_int32_field_is_a_float() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1", "kind": "Deployment", "metadata": { "name": "t" },
            "spec": { "replicas": 1.5, "selector": { "matchLabels": { "a": "b" } }, "template": {} }
        });
        apply_defaults("apps", "deployments", &mut obj);
        assert_eq!(obj["spec"]["selector"]["matchLabels"]["a"], "b");
        assert_eq!(obj["spec"]["replicas"], 1.5);
    }

    /// Deployment with no strategy/replicas must have all 6 defaults applied.
    /// This is the bug that caused kcm to crash: "unexpected deployment strategy type: \"\"".
    /// If apply_defaults is not called, these fields are absent and controllers fail.
    #[test]
    fn deployment_defaults_applied() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {}
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["spec"]["replicas"],
            serde_json::Value::Number(1.into()),
            "spec.replicas must default to 1"
        );
        assert_eq!(
            obj["spec"]["revisionHistoryLimit"],
            serde_json::Value::Number(10.into()),
            "spec.revisionHistoryLimit must default to 10"
        );
        assert_eq!(
            obj["spec"]["progressDeadlineSeconds"],
            serde_json::Value::Number(600.into()),
            "spec.progressDeadlineSeconds must default to 600"
        );
        assert_eq!(
            obj["spec"]["strategy"]["type"], "RollingUpdate",
            "spec.strategy.type must default to RollingUpdate"
        );
        assert_eq!(
            obj["spec"]["strategy"]["rollingUpdate"]["maxSurge"], "25%",
            "spec.strategy.rollingUpdate.maxSurge must default to 25%"
        );
        assert_eq!(
            obj["spec"]["strategy"]["rollingUpdate"]["maxUnavailable"], "25%",
            "spec.strategy.rollingUpdate.maxUnavailable must default to 25%"
        );
    }

    /// Existing values must not be overwritten — apply_defaults is idempotent.
    /// If this test fails after reverting the idempotency guards, controllers that
    /// set Recreate strategy would silently have it overwritten to RollingUpdate.
    #[test]
    fn deployment_defaults_idempotent() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test" },
            "spec": {
                "replicas": 3,
                "strategy": { "type": "Recreate" }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["spec"]["replicas"],
            serde_json::Value::Number(3.into()),
            "spec.replicas must not be overwritten when already set"
        );
        assert_eq!(
            obj["spec"]["strategy"]["type"], "Recreate",
            "spec.strategy.type must not be overwritten when already set"
        );
        // Recreate strategy: rollingUpdate sub-object must not be injected
        assert!(
            obj["spec"]["strategy"]["rollingUpdate"].is_null(),
            "rollingUpdate must not be added when strategy is Recreate"
        );
    }

    /// Deployment without spec.selector must have it defaulted from template labels.
    ///
    /// Upstream kube-apiserver rejects Deployments without spec.selector; u7s doesn't
    /// validate this. The KCM deployment-controller calls CloneSelectorAndAddLabel on
    /// spec.selector and panics with a nil-pointer dereference, killing the entire KCM
    /// process (including the serviceaccount-controller). This causes all new namespaces
    /// to never get a default ServiceAccount, breaking sonobuoy job tests.
    #[test]
    fn deployment_without_selector_gets_default_from_template_labels() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "app": "test", "version": "v1" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "app": "test", "version": "v1" } }),
            "spec.selector must be defaulted from template labels — nil selector panics the KCM deployment-controller"
        );
    }

    /// A Deployment with neither spec.selector nor template labels must be rejected.
    ///
    /// Upstream kube-apiserver returns 422 for this case. Without rejection, u7s stores
    /// the object, KCM reads it, CloneSelectorAndAddLabel(nil) panics, and the entire
    /// KCM process dies — taking the serviceaccount-controller with it.
    #[test]
    fn deployment_without_selector_or_labels_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "bad", "namespace": "test" },
            "spec": {
                "template": { "spec": { "containers": [] } }
            }
        });

        let result = validate_resource("apps", "deployments", &obj);
        assert!(
            result.is_err(),
            "Deployment with no selector and no template labels must be rejected — \
             nil selector panics KCM deployment-controller"
        );
        assert!(
            result.unwrap_err().contains("spec.selector"),
            "error message must mention spec.selector"
        );
    }

    /// A Deployment with an explicit spec.selector must pass validation.
    #[test]
    fn deployment_with_valid_selector_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "ok", "namespace": "test" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": { "spec": { "containers": [] } }
            }
        });

        assert!(
            validate_resource("apps", "deployments", &obj).is_ok(),
            "Deployment with explicit spec.selector must pass validation"
        );
    }

    /// apply_defaults + validate_resource must succeed for Deployments with template labels.
    ///
    /// Verifies the full write-path pipeline: selector is defaulted from template labels,
    /// then validation confirms the selector is present.
    #[test]
    fn deployment_selector_defaulted_then_passes_validation() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "app": "test" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);
        assert!(
            validate_resource("apps", "deployments", &obj).is_ok(),
            "Deployment with template labels must pass validation after selector is defaulted"
        );
    }

    /// Existing spec.selector must not be overwritten.
    ///
    /// A Deployment may use a selector that's a strict subset of the template labels.
    /// Overwriting it would break the controller's ability to identify owned ReplicaSets.
    #[test]
    fn deployment_existing_selector_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test" },
            "spec": {
                "selector": { "matchLabels": { "app": "my-app" } },
                "template": {
                    "metadata": { "labels": { "app": "my-app", "extra": "label" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "app": "my-app" } }),
            "existing spec.selector must not be overwritten — changing it breaks ReplicaSet ownership"
        );
    }

    /// Unknown resources must be passed through unchanged.
    /// If apply_defaults modifies unknown resources, it would corrupt arbitrary objects.
    #[test]
    fn unknown_resource_noop() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": { "name": "test" },
            "data": { "key": "value" }
        });
        let original = obj.clone();

        apply_defaults("", "configmaps", &mut obj);

        assert_eq!(obj, original, "unknown resources must not be modified");
    }

    // ---------------------------------------------------------------------------
    // Service IP field defaulting
    // ---------------------------------------------------------------------------

    /// Service with clusterIP set must get ipFamilies=["IPv4"], ipFamilyPolicy="SingleStack",
    /// and clusterIPs=[clusterIP].
    ///
    /// Without these defaults, KCM's endpoints-controller panics at IPFamilies[0]
    /// (index into nil slice).  This test fails if default_service_ip_fields is removed
    /// or if it stops populating the required fields.
    #[test]
    fn service_ipv4_cluster_ip_gets_defaults() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "my-svc", "namespace": "default" },
            "spec": { "clusterIP": "10.96.0.1" }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ipFamilyPolicy"], "SingleStack",
            "ipFamilyPolicy must default to SingleStack"
        );
        assert_eq!(
            obj["spec"]["ipFamilies"],
            serde_json::json!(["IPv4"]),
            "ipFamilies must default to [IPv4] for an IPv4 clusterIP"
        );
        assert_eq!(
            obj["spec"]["clusterIPs"],
            serde_json::json!(["10.96.0.1"]),
            "clusterIPs must default to [clusterIP]"
        );
    }

    /// Headless Service (clusterIP="None") must get ipFamilies=["IPv4"] but no clusterIPs.
    ///
    /// "None" is a sentinel value meaning headless; it must not appear in clusterIPs.
    #[test]
    fn service_headless_gets_ip_family_but_no_cluster_ips() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "headless", "namespace": "default" },
            "spec": { "clusterIP": "None" }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ipFamilyPolicy"], "SingleStack",
            "ipFamilyPolicy must default to SingleStack for headless service"
        );
        assert_eq!(
            obj["spec"]["ipFamilies"],
            serde_json::json!(["IPv4"]),
            "ipFamilies must default to [IPv4] for headless service"
        );
        assert!(
            obj["spec"]["clusterIPs"].is_null(),
            "clusterIPs must not be set for headless service (clusterIP=None)"
        );
    }

    /// IPv6 Service must get ipFamilies=["IPv6"].
    #[test]
    fn service_ipv6_cluster_ip_gets_ipv6_family() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "ipv6-svc", "namespace": "default" },
            "spec": { "clusterIP": "fd00::1" }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ipFamilies"],
            serde_json::json!(["IPv6"]),
            "ipFamilies must be [IPv6] for an IPv6 clusterIP (contains ':')"
        );
        assert_eq!(
            obj["spec"]["clusterIPs"],
            serde_json::json!(["fd00::1"]),
            "clusterIPs must be set to [clusterIP] for IPv6"
        );
    }

    /// Service with no clusterIP must still get ipFamilies=["IPv4"] and ipFamilyPolicy.
    #[test]
    fn service_no_cluster_ip_gets_ipv4_defaults() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "no-ip-svc", "namespace": "default" },
            "spec": { "selector": { "app": "foo" } }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(obj["spec"]["ipFamilyPolicy"], "SingleStack");
        assert_eq!(obj["spec"]["ipFamilies"], serde_json::json!(["IPv4"]));
        assert!(
            obj["spec"]["clusterIPs"].is_null(),
            "clusterIPs must not be set when clusterIP is absent"
        );
    }

    /// Existing Service fields must not be overwritten (idempotency).
    ///
    /// If idempotency breaks, a DualStack Service would have its ipFamilies
    /// overwritten to SingleStack on every update.
    #[test]
    fn service_existing_fields_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "dual-svc", "namespace": "default" },
            "spec": {
                "clusterIP": "10.96.0.1",
                "ipFamilyPolicy": "PreferDualStack",
                "ipFamilies": ["IPv4", "IPv6"],
                "clusterIPs": ["10.96.0.1", "fd00::1"]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ipFamilyPolicy"], "PreferDualStack",
            "existing ipFamilyPolicy must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["ipFamilies"],
            serde_json::json!(["IPv4", "IPv6"]),
            "existing ipFamilies must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["clusterIPs"],
            serde_json::json!(["10.96.0.1", "fd00::1"]),
            "existing clusterIPs must not be overwritten"
        );
    }

    // ---------------------------------------------------------------------------
    // Service port protocol defaulting
    // ---------------------------------------------------------------------------

    /// Service port with no protocol must have protocol defaulted to TCP.
    ///
    /// The endpointslice controller (KCM) reads svc.Spec.Ports[i].Protocol to fill
    /// the EndpointSlice port's Protocol field.  When Protocol is absent the slice port
    /// comes back as protocol:"" and the conformance assertion
    /// `len(endpointSlice.Ports) == len(svc.Spec.Ports)` fails because the controller
    /// drops zero-value ports.  Reverting this default will cause named-targetPort
    /// EndpointSlice tests to fail with empty slice ports.
    #[test]
    fn service_port_protocol_defaults_to_tcp_when_omitted() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "svc", "namespace": "default" },
            "spec": {
                "ports": [{ "name": "http", "port": 80, "targetPort": "example-name" }]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ports"][0]["protocol"], "TCP",
            "spec.ports[].protocol must default to TCP — absent protocol causes \
             endpointslice controller to emit protocol:'' and the slice port is dropped"
        );
    }

    /// Service port with explicit protocol must not be overwritten.
    ///
    /// A port with protocol: UDP must stay UDP; silently overwriting it to TCP would
    /// break UDP services (their EndpointSlices would advertise TCP).
    #[test]
    fn service_port_existing_protocol_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "svc", "namespace": "default" },
            "spec": {
                "ports": [{ "name": "dns", "port": 53, "protocol": "UDP" }]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ports"][0]["protocol"], "UDP",
            "existing spec.ports[].protocol must not be overwritten — changing UDP to TCP \
             breaks UDP services"
        );
    }

    // ---------------------------------------------------------------------------
    // Endpoints subset port protocol defaulting
    // ---------------------------------------------------------------------------

    /// A hand-created Endpoints subset port with no protocol must have protocol
    /// defaulted to TCP on the Endpoints object itself, at admission time.
    ///
    /// This asserts on the Endpoints object (not the mirrored EndpointSlice) because
    /// the endpointslicemirroring controller is the real upstream kube-controller-manager
    /// binary running against this apiserver, not code in this repo — the only layer we
    /// control is defaulting the source Endpoints object before KCM ever reads it, exactly
    /// matching upstream's own `SetDefaults_Endpoints`
    /// (pkg/apis/core/v1/defaults.go), which runs at decode time in kube-apiserver itself.
    /// Without this default, the mirroring controller copies `protocol: ""` verbatim into
    /// the mirrored EndpointSlice, and kube-proxy's `endpointslicecache.go` does not treat
    /// the empty string as TCP — it silently programs no dataplane rule for that port, so a
    /// client-facing curl to the Service ClusterIP gets connection refused.
    #[test]
    fn endpoints_subset_port_protocol_defaults_to_tcp_when_omitted() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Endpoints",
            "metadata": { "name": "custom-endpoints", "namespace": "default" },
            "subsets": [{
                "addresses": [{ "ip": "10.0.0.1" }],
                "ports": [{ "name": "http", "port": 80 }]
            }]
        });

        apply_defaults("", "endpoints", &mut obj);

        assert_eq!(
            obj["subsets"][0]["ports"][0]["protocol"], "TCP",
            "subsets[].ports[].protocol must default to TCP — absent protocol is mirrored \
             verbatim as protocol:'' into the EndpointSlice, which kube-proxy silently \
             drops instead of programming a dataplane rule for"
        );
    }

    /// An Endpoints subset port with an explicit protocol must not be overwritten.
    ///
    /// A port with protocol: UDP must stay UDP; silently overwriting it to TCP would
    /// break UDP services relying on a hand-created Endpoints object (e.g. headless
    /// services fronting an external UDP backend).
    #[test]
    fn endpoints_subset_port_existing_protocol_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Endpoints",
            "metadata": { "name": "custom-endpoints", "namespace": "default" },
            "subsets": [{
                "addresses": [{ "ip": "10.0.0.1" }],
                "ports": [{ "name": "dns", "port": 53, "protocol": "UDP" }]
            }]
        });

        apply_defaults("", "endpoints", &mut obj);

        assert_eq!(
            obj["subsets"][0]["ports"][0]["protocol"], "UDP",
            "existing subsets[].ports[].protocol must not be overwritten — changing UDP to \
             TCP breaks UDP services"
        );
    }

    // ---------------------------------------------------------------------------
    // Event timestamp normalization
    // ---------------------------------------------------------------------------

    /// Event timestamps without microseconds must be normalized to include `.000000`.
    ///
    /// client-go's MicroTime codec uses format `2006-01-02T15:04:05.000000Z07:00`
    /// and fails to parse `2017-09-20T13:49:16Z` with:
    ///   `cannot parse "Z" as ".000000"`
    /// If this normalization is removed, conformance Event lifecycle tests will fail.
    #[test]
    fn event_timestamps_normalized_to_microsecond_precision() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "lastTimestamp": "2017-09-20T13:49:16Z",
            "firstTimestamp": "2017-09-20T13:49:10Z",
            "eventTime": "2017-09-20T13:49:16Z"
        });

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj["lastTimestamp"], "2017-09-20T13:49:16.000000Z",
            "lastTimestamp must have .000000 suffix so client-go MicroTime parses it"
        );
        assert_eq!(
            obj["firstTimestamp"], "2017-09-20T13:49:10.000000Z",
            "firstTimestamp must have .000000 suffix so client-go MicroTime parses it"
        );
        assert_eq!(
            obj["eventTime"], "2017-09-20T13:49:16.000000Z",
            "eventTime must have .000000 suffix so client-go MicroTime parses it"
        );
    }

    /// Already-precise timestamps must not be modified (idempotent).
    ///
    /// If already-precise timestamps were overwritten, sub-microsecond precision
    /// from client-go (e.g. `.123456`) would be silently truncated.
    #[test]
    fn event_timestamps_already_precise_are_unchanged() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "lastTimestamp": "2017-09-20T13:49:16.123456Z",
            "firstTimestamp": "2017-09-20T13:49:10.000001Z",
            "eventTime": "2017-09-20T13:49:16.999999Z"
        });

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj["lastTimestamp"], "2017-09-20T13:49:16.123456Z",
            "existing sub-second precision must not be overwritten"
        );
        assert_eq!(
            obj["firstTimestamp"], "2017-09-20T13:49:10.000001Z",
            "existing sub-second precision must not be overwritten"
        );
        assert_eq!(
            obj["eventTime"], "2017-09-20T13:49:16.999999Z",
            "existing sub-second precision must not be overwritten"
        );
    }

    /// events.k8s.io/v1 Event eventTime without microseconds must be normalized.
    ///
    /// client-go sends eventTime in RFC3339 second precision (e.g. "2024-01-15T10:00:00Z").
    /// Without normalization to microsecond precision, client-go's MicroTime codec parses
    /// it as the zero time (0001-01-01T00:00:00Z), making every event appear to have no time.
    /// This test fails when the group check in apply_defaults excludes "events.k8s.io".
    #[test]
    fn events_k8s_io_v1_event_time_normalized_to_microsecond_precision() {
        let mut obj = serde_json::json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "eventTime": "2024-01-15T10:00:00Z",
            "action": "Started",
            "reason": "TestReason"
        });

        apply_defaults("events.k8s.io", "events", &mut obj);

        assert_eq!(
            obj["eventTime"], "2024-01-15T10:00:00.000000Z",
            "eventTime must have .000000 suffix so client-go MicroTime parses it; \
             without normalization events.k8s.io/v1 events show 0001-01-01 as their timestamp"
        );
    }

    /// events.k8s.io/v1 Event with already-precise eventTime must not be modified.
    #[test]
    fn events_k8s_io_v1_event_time_already_precise_is_unchanged() {
        let mut obj = serde_json::json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "eventTime": "2024-01-15T10:00:00.123456Z"
        });

        apply_defaults("events.k8s.io", "events", &mut obj);

        assert_eq!(
            obj["eventTime"], "2024-01-15T10:00:00.123456Z",
            "already-precise eventTime must not be overwritten"
        );
    }

    // ---------------------------------------------------------------------------
    // ReplicaSet defaults
    // ---------------------------------------------------------------------------

    /// A ReplicaSet with no spec.replicas must have it defaulted to 1.
    ///
    /// KCM's replicaset-controller dereferences *rs.Spec.Replicas unconditionally.
    /// Nil causes a nil-pointer panic that kills the entire KCM process.
    #[test]
    fn replicaset_replicas_defaults_to_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {}
            }
        });

        apply_defaults("apps", "replicasets", &mut obj);

        assert_eq!(
            obj["spec"]["replicas"],
            serde_json::Value::Number(1.into()),
            "spec.replicas must default to 1 — nil replicas panics KCM replicaset-controller"
        );
    }

    /// Existing spec.replicas on a ReplicaSet must not be overwritten.
    #[test]
    fn replicaset_existing_replicas_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": { "replicas": 3 }
        });

        apply_defaults("apps", "replicasets", &mut obj);

        assert_eq!(
            obj["spec"]["replicas"],
            serde_json::Value::Number(3.into()),
            "existing spec.replicas must not be overwritten"
        );
    }

    /// ReplicaSet without spec.selector must have it defaulted from template labels.
    ///
    /// Conformance workload tests create ReplicaSets without spec.selector, relying
    /// on the apiserver to default it from spec.template.metadata.labels (matching
    /// real kube behavior). Without this default, validate_resource rejects the
    /// object with 'spec.selector is required', blocking all RS-based workload tests.
    #[test]
    fn replicaset_without_selector_gets_default_from_template_labels() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "app": "test", "version": "v1" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "replicasets", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "app": "test", "version": "v1" } }),
            "spec.selector must be defaulted from template labels — missing selector causes \
             validate_resource to reject the object with 'spec.selector is required'"
        );
    }

    /// ReplicaSet: existing spec.selector must not be overwritten.
    ///
    /// A ReplicaSet may specify a selector that is a strict subset of template labels.
    /// Overwriting it would change which Pods the RS considers owned.
    #[test]
    fn replicaset_existing_selector_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "my-app" } },
                "template": {
                    "metadata": { "labels": { "app": "my-app", "extra": "label" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "replicasets", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "app": "my-app" } }),
            "existing spec.selector must not be overwritten — changing it breaks Pod ownership"
        );
    }

    /// ReplicaSet with template labels passes validation after selector is defaulted.
    ///
    /// Verifies the full write-path pipeline: selector is defaulted then validation passes.
    #[test]
    fn replicaset_selector_defaulted_then_passes_validation() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "ReplicaSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "app": "test" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "replicasets", &mut obj);
        assert!(
            validate_resource("apps", "replicasets", &obj).is_ok(),
            "ReplicaSet with template labels must pass validation after selector is defaulted"
        );
    }

    // ---------------------------------------------------------------------------
    // StatefulSet defaults
    // ---------------------------------------------------------------------------

    /// A StatefulSet with no spec fields must have all four defaults applied.
    ///
    /// KCM's statefulset-controller dereferences *ss.Spec.Replicas and indexes
    /// UpdateStrategy fields without nil checks.
    #[test]
    fn statefulset_defaults_applied() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {}
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert_eq!(
            obj["spec"]["replicas"],
            serde_json::Value::Number(1.into()),
            "spec.replicas must default to 1"
        );
        assert_eq!(
            obj["spec"]["podManagementPolicy"], "OrderedReady",
            "spec.podManagementPolicy must default to OrderedReady"
        );
        assert_eq!(
            obj["spec"]["updateStrategy"]["type"], "RollingUpdate",
            "spec.updateStrategy.type must default to RollingUpdate"
        );
        assert_eq!(
            obj["spec"]["revisionHistoryLimit"],
            serde_json::Value::Number(10.into()),
            "spec.revisionHistoryLimit must default to 10"
        );
    }

    /// StatefulSet without spec.selector must have it defaulted from template labels.
    ///
    /// Conformance workload tests create StatefulSets without spec.selector, relying
    /// on the apiserver to default it from spec.template.metadata.labels (matching
    /// real kube behavior). Without this default, validate_resource rejects the
    /// object with 'spec.selector is required', blocking all SS-based workload tests.
    #[test]
    fn statefulset_without_selector_gets_default_from_template_labels() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "app": "test", "tier": "db" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "app": "test", "tier": "db" } }),
            "spec.selector must be defaulted from template labels — missing selector causes \
             validate_resource to reject the object with 'spec.selector is required'"
        );
    }

    /// StatefulSet: existing spec.selector must not be overwritten.
    ///
    /// A StatefulSet may specify a selector that is a strict subset of template labels.
    /// Overwriting it would change which Pods the SS considers owned.
    #[test]
    fn statefulset_existing_selector_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "my-db" } },
                "template": {
                    "metadata": { "labels": { "app": "my-db", "extra": "label" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "app": "my-db" } }),
            "existing spec.selector must not be overwritten — changing it breaks Pod ownership"
        );
    }

    /// StatefulSet with template labels passes validation after selector is defaulted.
    ///
    /// Verifies the full write-path pipeline: selector is defaulted then validation passes.
    #[test]
    fn statefulset_selector_defaulted_then_passes_validation() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "app": "test" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);
        assert!(
            validate_resource("apps", "statefulsets", &obj).is_ok(),
            "StatefulSet with template labels must pass validation after selector is defaulted"
        );
    }

    /// Existing StatefulSet fields must not be overwritten.
    #[test]
    fn statefulset_existing_values_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "replicas": 5,
                "podManagementPolicy": "Parallel",
                "updateStrategy": { "type": "OnDelete" },
                "revisionHistoryLimit": 3
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert_eq!(obj["spec"]["replicas"], serde_json::Value::Number(5.into()));
        assert_eq!(obj["spec"]["podManagementPolicy"], "Parallel");
        assert_eq!(obj["spec"]["updateStrategy"]["type"], "OnDelete");
        assert_eq!(
            obj["spec"]["revisionHistoryLimit"],
            serde_json::Value::Number(3.into())
        );
    }

    /// StatefulSet with RollingUpdate strategy must have rollingUpdate.partition defaulted to 0.
    ///
    /// The e2e Scale() function reads ss.Spec.UpdateStrategy.RollingUpdate.Partition and
    /// nil-derefs when RollingUpdate is nil, causing a PANIC in AfterEach. Real kube-apiserver
    /// always injects partition=0 via its defaulting admission plugin. Without this default,
    /// any e2e test that calls Scale() on a StatefulSet will PANIC and abort the test process.
    #[test]
    fn rollingupdate_partition_default_prevents_nil_deref_in_scale() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {}
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert_eq!(
            obj["spec"]["updateStrategy"]["rollingUpdate"]["partition"],
            serde_json::Value::Number(0.into()),
            "spec.updateStrategy.rollingUpdate.partition must default to 0 — \
             Scale() nil-derefs RollingUpdate when the field is absent, \
             causing a PANIC that aborts the test process"
        );
    }

    /// StatefulSet with OnDelete strategy must NOT get rollingUpdate.partition injected.
    ///
    /// partition only applies to RollingUpdate; injecting it for OnDelete would be wrong.
    #[test]
    fn statefulset_ondelete_strategy_does_not_get_rolling_update_partition() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "updateStrategy": { "type": "OnDelete" }
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert!(
            obj["spec"]["updateStrategy"]["rollingUpdate"].is_null(),
            "rollingUpdate must not be injected for OnDelete strategy — \
             OnDelete has no rolling-update semantics"
        );
    }

    /// Existing rollingUpdate.partition on a StatefulSet must not be overwritten.
    ///
    /// A canary update sets partition=N to hold back pods. Overwriting it to 0
    /// would release all pods at once, defeating the canary rollout strategy.
    #[test]
    fn statefulset_existing_rolling_update_partition_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "updateStrategy": {
                    "type": "RollingUpdate",
                    "rollingUpdate": { "partition": 3 }
                }
            }
        });

        apply_defaults("apps", "statefulsets", &mut obj);

        assert_eq!(
            obj["spec"]["updateStrategy"]["rollingUpdate"]["partition"],
            serde_json::Value::Number(3.into()),
            "existing partition must not be overwritten — resetting a canary partition \
             to 0 would release all pods at once, defeating the staged rollout"
        );
    }

    // ---------------------------------------------------------------------------
    // ReplicationController defaults
    // ---------------------------------------------------------------------------

    /// A nil RC selector must default to the template labels; otherwise the RC controller
    /// cannot match its own pods and creates them without bound (conformance RC runaway).
    ///
    /// The conformance helper `newRC` (test/e2e/apps/rc.go) creates an RC with spec.selector=nil,
    /// relying on this defaulting. Without it the apiserver stores an empty selector; KCM sees
    /// active=0 forever and created 179 pods in 8 s on the live stack before the node saturated.
    ///
    /// RC selector is a FLAT map (not matchLabels) — wrapping would break KCM's selector parse.
    #[test]
    fn rc_selector_defaults_from_template_labels_else_kcm_runaway() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ReplicationController",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "name": "my-hostname-basic" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("", "replicationcontrollers", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "name": "my-hostname-basic" }),
            "spec.selector must be a flat map defaulted from template labels — \
             an empty RC selector causes KCM to see active=0 forever and create \
             pods without bound (conformance RC runaway)"
        );
        // Must NOT be wrapped in matchLabels (RC uses equality-based selector).
        assert!(
            obj["spec"]["selector"]["matchLabels"].is_null(),
            "RC selector must be flat, not wrapped in matchLabels — \
             matchLabels wrapping makes KCM fail to parse the selector as an RC equality selector"
        );
    }

    /// RC spec.replicas must default to 1 when absent.
    ///
    /// KCM's RC controller dereferences *rc.Spec.Replicas; nil causes a nil-pointer panic.
    #[test]
    fn rc_replicas_defaults_to_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ReplicationController",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "app": "test" },
                "template": {}
            }
        });

        apply_defaults("", "replicationcontrollers", &mut obj);

        assert_eq!(
            obj["spec"]["replicas"],
            serde_json::Value::Number(1.into()),
            "spec.replicas must default to 1 — nil replicas panics KCM RC controller"
        );
    }

    /// An existing RC spec.selector must not be overwritten.
    ///
    /// Overwriting a user-supplied selector would change which pods the RC considers owned,
    /// causing it to orphan existing pods and create new ones — effectively a runaway.
    #[test]
    fn rc_existing_selector_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ReplicationController",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "app": "my-explicit-selector" },
                "template": {
                    "metadata": { "labels": { "app": "my-explicit-selector", "extra": "label" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("", "replicationcontrollers", &mut obj);

        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "app": "my-explicit-selector" }),
            "existing RC spec.selector must not be overwritten — \
             changing it would cause the RC controller to orphan owned pods"
        );
    }

    /// An RC with no top-level metadata.labels must have them backfilled from the template
    /// labels, matching upstream `SetDefaults_ReplicationController`'s `obj.Labels = labels`.
    ///
    /// Without this, `kubectl get rc --show-labels` and any Service or NetworkPolicy
    /// selecting the RC object itself by label find nothing, even though real
    /// kube-apiserver would have populated the labels.
    #[test]
    fn rc_metadata_labels_defaults_from_template_labels() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ReplicationController",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "metadata": { "labels": { "name": "my-hostname-basic" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("", "replicationcontrollers", &mut obj);

        assert_eq!(
            obj["metadata"]["labels"],
            serde_json::json!({ "name": "my-hostname-basic" }),
            "RC's own metadata.labels must be backfilled from template labels — \
             otherwise `kubectl get rc --show-labels` and label-selector queries \
             against the RC object itself find nothing"
        );
    }

    /// An RC with explicit top-level metadata.labels must not have them overwritten by the
    /// template labels, matching upstream's `if len(obj.Labels) == 0` guard.
    ///
    /// Clobbering user-supplied labels would break any Service or NetworkPolicy already
    /// selecting the RC by those labels.
    #[test]
    fn rc_existing_metadata_labels_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ReplicationController",
            "metadata": {
                "name": "test",
                "namespace": "default",
                "labels": { "app": "my-explicit-label" }
            },
            "spec": {
                "template": {
                    "metadata": { "labels": { "name": "my-hostname-basic" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("", "replicationcontrollers", &mut obj);

        assert_eq!(
            obj["metadata"]["labels"],
            serde_json::json!({ "app": "my-explicit-label" }),
            "existing RC metadata.labels must not be overwritten — \
             clobbering them would break selectors already matching the RC by its labels"
        );
    }

    // ---------------------------------------------------------------------------
    // DaemonSet defaults
    // ---------------------------------------------------------------------------

    /// A DaemonSet with no updateStrategy must have type, maxUnavailable, and maxSurge defaulted.
    #[test]
    fn daemonset_defaults_applied() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "DaemonSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {}
        });

        apply_defaults("apps", "daemonsets", &mut obj);

        assert_eq!(
            obj["spec"]["updateStrategy"]["type"], "RollingUpdate",
            "spec.updateStrategy.type must default to RollingUpdate"
        );
        assert_eq!(
            obj["spec"]["updateStrategy"]["rollingUpdate"]["maxUnavailable"],
            serde_json::Value::Number(1.into()),
            "rollingUpdate.maxUnavailable must default to 1"
        );
        assert_eq!(
            obj["spec"]["updateStrategy"]["rollingUpdate"]["maxSurge"],
            serde_json::Value::Number(0.into()),
            "rollingUpdate.maxSurge must default to 0"
        );
        assert_eq!(
            obj["spec"]["revisionHistoryLimit"],
            serde_json::Value::Number(10.into()),
            "spec.revisionHistoryLimit must default to 10"
        );
    }

    /// Existing DaemonSet updateStrategy must not be overwritten.
    #[test]
    fn daemonset_existing_values_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "DaemonSet",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "updateStrategy": { "type": "OnDelete" },
                "revisionHistoryLimit": 5
            }
        });

        apply_defaults("apps", "daemonsets", &mut obj);

        assert_eq!(obj["spec"]["updateStrategy"]["type"], "OnDelete");
        assert!(
            obj["spec"]["updateStrategy"]["rollingUpdate"].is_null(),
            "rollingUpdate must not be injected for OnDelete strategy"
        );
        assert_eq!(
            obj["spec"]["revisionHistoryLimit"],
            serde_json::Value::Number(5.into())
        );
    }

    /// series.lastObservedTime without microseconds must be normalized.
    ///
    /// The Kubernetes Event controller PATCHes series.lastObservedTime via merge-patch.
    /// If the timestamp is stored without microsecond precision (e.g. "2024-01-01T00:00:01Z"),
    /// client-go's MicroTime codec fails to parse it on re-read with
    ///   "cannot parse Z as .000000"
    /// and treats it as a zero MicroTime.  This makes every event occurrence appear as a
    /// new event (deduplication breaks) — exactly what core_events.go:144 detects.
    #[test]
    fn event_series_last_observed_time_normalized_to_microsecond_precision() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "series": {
                "count": 5,
                "lastObservedTime": "2024-01-01T00:00:01Z"
            }
        });

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj["series"]["lastObservedTime"], "2024-01-01T00:00:01.000000Z",
            "series.lastObservedTime must have .000000 suffix so client-go MicroTime \
             can parse it; without this the Event controller sees a zero lastObservedTime \
             and treats every occurrence as a new event (deduplication breaks)"
        );
        assert_eq!(
            obj["series"]["count"], 5,
            "series.count must be unchanged by timestamp normalization"
        );
    }

    /// series.lastObservedTime with microsecond precision must not be modified.
    ///
    /// Idempotent: already-precise values must survive repeated apply_defaults calls.
    #[test]
    fn event_series_last_observed_time_already_precise_is_unchanged() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "series": {
                "count": 3,
                "lastObservedTime": "2024-01-01T00:00:01.123456Z"
            }
        });

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj["series"]["lastObservedTime"], "2024-01-01T00:00:01.123456Z",
            "already-precise series.lastObservedTime must not be overwritten"
        );
    }

    /// Events with no dual-shape fields at all (no timestamps, message/note,
    /// involvedObject/regarding, source/deprecatedSource, count/deprecatedCount) must not be
    /// modified. Prevents panics when optional fields are absent.
    #[test]
    fn event_without_timestamps_is_unchanged() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "reason": "Started"
        });
        let original = obj.clone();

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj, original,
            "Event without timestamp fields must not be modified"
        );
    }

    // ---------------------------------------------------------------------------
    // Event core/v1 <-> events.k8s.io/v1 field-shape translation
    // ---------------------------------------------------------------------------

    /// An Event created via events.k8s.io/v1 (which sets `regarding`/`note`, never the
    /// core/v1-only `involvedObject`/`message`) must be readable via core/v1 with the
    /// core/v1 field names populated — matching upstream's Convert_v1_Event_To_core_Event.
    ///
    /// Without this, a core/v1 client (e.g. `kubectl get events`, or the sig-instrumentation
    /// Events API conformance test's coreClient) sees an empty involvedObject/message for
    /// any Event written via client-go's newer EventsV1 recorder.
    #[test]
    fn events_k8s_io_event_readable_via_core_v1_shape() {
        let mut obj = serde_json::json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "regarding": { "kind": "Pod", "namespace": "default", "name": "my-pod" },
            "note": "This is my-event",
            "reportingController": "test-controller",
            "reportingInstance": "test-node"
        });

        apply_defaults("events.k8s.io", "events", &mut obj);

        assert_eq!(
            obj["involvedObject"]["name"], "my-pod",
            "involvedObject must be populated from regarding — a core/v1 client reading an \
             events.k8s.io/v1-written Event must still see which object the event is about"
        );
        assert_eq!(
            obj["message"], "This is my-event",
            "message must be populated from note — a core/v1 client must see the same \
             human-readable description an events.k8s.io/v1 client wrote"
        );
    }

    /// The reverse direction: an Event created via core/v1 (which sets `involvedObject`/
    /// `message`, never `regarding`/`note`) must be readable via events.k8s.io/v1 with its
    /// field names populated — matching upstream's Convert_core_Event_To_v1_Event.
    #[test]
    fn core_v1_event_readable_via_events_k8s_io_shape() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "involvedObject": { "kind": "Pod", "namespace": "default", "name": "my-pod" },
            "message": "This is my-event"
        });

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj["regarding"]["name"], "my-pod",
            "regarding must be populated from involvedObject — an events.k8s.io/v1 client \
             reading a core/v1-written Event must still see which object the event is about"
        );
        assert_eq!(
            obj["note"], "This is my-event",
            "note must be populated from message — an events.k8s.io/v1 client must see the \
             same human-readable description a core/v1 client wrote"
        );
    }

    /// translate_event_shape must never invent a `source` from `reportingController` in the
    /// object body — upstream's Convert_v1_Event_To_core_Event maps `source` from the
    /// separate `deprecatedSource` field only, never from `reportingController`. Fabricating
    /// that mapping here would make an Event's `source` differ from what real kube-apiserver
    /// would ever produce for the same input.
    ///
    /// (The `source=` field *selector* still matches via `reportingController` as a
    /// selector-only fallback — see `event_matches_field_selector` in handlers/pods.rs — but
    /// that must not be confused with populating the field in the served object body.)
    #[test]
    fn translate_event_shape_does_not_fabricate_source_from_reporting_controller() {
        let mut obj = serde_json::json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "reportingController": "test-controller",
            "reportingInstance": "test-node"
        });

        apply_defaults("events.k8s.io", "events", &mut obj);

        assert!(
            obj.get("source").is_none(),
            "source must stay absent unless deprecatedSource was explicitly set — upstream \
             never backfills source from reportingController in the object body"
        );
    }

    /// Existing dual-shape values must never be overwritten by translation — idempotent
    /// across repeated apply_defaults calls (e.g. GET then PATCH then GET again).
    #[test]
    fn translate_event_shape_does_not_overwrite_existing_values() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-event", "namespace": "default" },
            "involvedObject": { "name": "core-pod" },
            "regarding": { "name": "events-pod" },
            "message": "core message",
            "note": "events note"
        });

        apply_defaults("", "events", &mut obj);

        assert_eq!(
            obj["involvedObject"]["name"], "core-pod",
            "an explicitly-set involvedObject must not be overwritten by regarding"
        );
        assert_eq!(
            obj["regarding"]["name"], "events-pod",
            "an explicitly-set regarding must not be overwritten by involvedObject"
        );
        assert_eq!(obj["message"], "core message");
        assert_eq!(obj["note"], "events note");
    }

    // ---------------------------------------------------------------------------
    // Regression tests: spec.type defaulting
    // ---------------------------------------------------------------------------

    /// A Service with no spec.type must have spec.type defaulted to "ClusterIP".
    ///
    /// Sonobuoy conformance tests create Services without a type and assert the
    /// response carries type=ClusterIP. Without this default, the field comes back
    /// empty and the tests fail with "unexpected Spec.Type () for service, expected ClusterIP".
    #[test]
    fn service_without_type_defaults_to_cluster_ip() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "my-svc", "namespace": "default" },
            "spec": { "selector": { "app": "foo" }, "ports": [{ "port": 80 }] }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["type"], "ClusterIP",
            "spec.type must default to ClusterIP — sonobuoy checks the field and fails if empty"
        );
    }

    /// An existing spec.type must not be overwritten by defaulting.
    ///
    /// If idempotency breaks here, a NodePort service would be silently downgraded
    /// to ClusterIP on every read, breaking external traffic routing.
    #[test]
    fn service_existing_type_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "np-svc", "namespace": "default" },
            "spec": {
                "type": "NodePort",
                "ports": [{ "port": 80, "nodePort": 31000 }]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["type"], "NodePort",
            "existing spec.type must not be overwritten — changing NodePort to ClusterIP breaks external access"
        );
        // NodePort must not be re-allocated when already set.
        assert_eq!(
            obj["spec"]["ports"][0]["nodePort"], 31000,
            "existing nodePort must not be overwritten"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: NodePort allocation
    // ---------------------------------------------------------------------------

    /// ClusterIP service must NOT get a nodePort injected.
    ///
    /// ClusterIP services have no node-level port mapping. Injecting a nodePort
    /// would confuse clients and waste ports from the NodePort range.
    #[test]
    fn clusterip_service_does_not_get_node_port() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "ci-svc", "namespace": "default" },
            "spec": {
                "type": "ClusterIP",
                "ports": [{ "port": 80 }]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert!(
            obj["spec"]["ports"][0]["nodePort"].is_null(),
            "ClusterIP service must not have a nodePort — injecting one wastes ports and confuses clients"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: ExternalName ClusterIP
    // ---------------------------------------------------------------------------

    /// An ExternalName service must NOT get ipFamilies, ipFamilyPolicy, or clusterIPs.
    ///
    /// ExternalName services resolve to an external DNS name; they have no ClusterIP.
    /// Conformance tests fail with "unexpected Spec.ClusterIP (10.96.x.x) for ExternalName service"
    /// if we apply ClusterIP-family defaults to ExternalName.
    #[test]
    fn external_name_service_gets_no_ip_family_defaults() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "ext-svc", "namespace": "default" },
            "spec": {
                "type": "ExternalName",
                "externalName": "example.com"
            }
        });

        apply_defaults("", "services", &mut obj);

        assert!(
            obj["spec"]["ipFamilyPolicy"].is_null(),
            "ExternalName service must not have ipFamilyPolicy — it has no cluster IP"
        );
        assert!(
            obj["spec"]["ipFamilies"].is_null(),
            "ExternalName service must not have ipFamilies — it has no cluster IP"
        );
        assert_eq!(
            obj["spec"]["clusterIPs"],
            serde_json::json!([]),
            "ExternalName service must have clusterIPs cleared to [] — it has no cluster IP"
        );
        assert_eq!(
            obj["spec"]["clusterIP"],
            serde_json::Value::String(String::new()),
            "ExternalName service must have clusterIP cleared to empty string — it has no cluster IP"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: PVC status.phase defaulting
    // ---------------------------------------------------------------------------

    /// A PVC created without status.phase must have it initialized to "Pending".
    ///
    /// The real kube-apiserver initializes PVC status.phase to "Pending" on create.
    /// Without this default, controllers and conformance tests that check
    /// `phase == "Pending"` before binding will fail — they expect the field immediately
    /// after create. If this test fails after reverting the fix, phase will be absent
    /// and those controller checks will fail.
    #[test]
    fn pvc_status_phase_defaults_to_pending() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": { "name": "my-pvc", "namespace": "default" },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": { "requests": { "storage": "1Gi" } }
            }
        });

        apply_defaults("", "persistentvolumeclaims", &mut obj);

        assert_eq!(
            obj["status"]["phase"], "Pending",
            "status.phase must be initialized to Pending on create — \
             controllers that check phase == Pending before binding will fail if absent"
        );
    }

    /// A PVC whose status.phase is already set must not have it overwritten.
    ///
    /// apply_defaults must be idempotent: a Bound PVC that goes through the write
    /// path again (e.g. on update) must not have its phase reset to Pending.
    #[test]
    fn pvc_existing_status_phase_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": { "name": "my-pvc", "namespace": "default" },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": { "requests": { "storage": "1Gi" } }
            },
            "status": { "phase": "Bound" }
        });

        apply_defaults("", "persistentvolumeclaims", &mut obj);

        assert_eq!(
            obj["status"]["phase"], "Bound",
            "existing status.phase must not be overwritten — resetting Bound to Pending \
             would break controllers that track binding state"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: PV/PVC spec.volumeMode defaulting
    // ---------------------------------------------------------------------------

    /// A PVC created without spec.volumeMode must have it defaulted to "Filesystem".
    ///
    /// kubelet cannot mount a PV/PVC without volumeMode set — this default protects
    /// nearly every hand-written manifest from FailedMount. Without it, kubelet's
    /// desired_state_of_world_populator rejects the volume with "cannot get
    /// volumeMode for volume", and the pod mounting it stays Pending forever.
    #[test]
    fn pvc_volume_mode_defaults_to_filesystem() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": { "name": "my-pvc", "namespace": "default" },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": { "requests": { "storage": "1Gi" } }
            }
        });

        apply_defaults("", "persistentvolumeclaims", &mut obj);

        assert_eq!(
            obj["spec"]["volumeMode"], "Filesystem",
            "spec.volumeMode must default to Filesystem — kubelet cannot mount a PVC \
             without volumeMode set, and the pod mounting it stays Pending forever"
        );
    }

    /// A PVC whose spec.volumeMode is already set must not have it overwritten.
    ///
    /// A raw-block PVC (volumeMode: Block) silently defaulted to Filesystem would
    /// fail to mount as a block device.
    #[test]
    fn pvc_existing_volume_mode_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": { "name": "my-pvc", "namespace": "default" },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": { "requests": { "storage": "1Gi" } },
                "volumeMode": "Block"
            }
        });

        apply_defaults("", "persistentvolumeclaims", &mut obj);

        assert_eq!(
            obj["spec"]["volumeMode"], "Block",
            "existing spec.volumeMode must not be overwritten — a raw-block PVC \
             defaulted to Filesystem would fail to mount as a block device"
        );
    }

    /// A PV created without spec.volumeMode must have it defaulted to "Filesystem",
    /// and status.phase defaulted to "Pending" (matching upstream
    /// SetDefaults_PersistentVolume).
    ///
    /// kubelet cannot mount a PV/PVC without volumeMode set — this default protects
    /// nearly every hand-written manifest from FailedMount. Before this fix,
    /// apply_defaults had zero dispatch arm for persistentvolumes, so this field was
    /// never defaulted; kubelet's desired_state_of_world_populator failed with
    /// "cannot get volumeMode for volume", leaving the mounting pod Pending forever.
    #[test]
    fn pv_volume_mode_defaults_to_filesystem() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": { "name": "my-pv" },
            "spec": {
                "capacity": { "storage": "1Gi" },
                "accessModes": ["ReadWriteOnce"],
                "local": { "path": "/mnt/data" }
            }
        });

        apply_defaults("", "persistentvolumes", &mut obj);

        assert_eq!(
            obj["spec"]["volumeMode"], "Filesystem",
            "spec.volumeMode must default to Filesystem — kubelet cannot mount a PV \
             without volumeMode set, and the pod mounting it stays Pending forever"
        );
        assert_eq!(
            obj["status"]["phase"], "Pending",
            "status.phase must default to Pending on create, matching upstream \
             SetDefaults_PersistentVolume"
        );
    }

    /// A PV whose spec.volumeMode and status.phase are already set must not have
    /// them overwritten.
    #[test]
    fn pv_existing_volume_mode_and_phase_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": { "name": "my-pv" },
            "spec": {
                "capacity": { "storage": "1Gi" },
                "accessModes": ["ReadWriteOnce"],
                "local": { "path": "/mnt/data" },
                "volumeMode": "Block"
            },
            "status": { "phase": "Bound" }
        });

        apply_defaults("", "persistentvolumes", &mut obj);

        assert_eq!(
            obj["spec"]["volumeMode"], "Block",
            "existing spec.volumeMode must not be overwritten"
        );
        assert_eq!(
            obj["status"]["phase"], "Bound",
            "existing status.phase must not be overwritten — resetting Bound to \
             Pending would break controllers that track binding state"
        );
    }

    /// A CSIDriver whose manifest omits spec.requiresRepublish (as most real-world
    /// installs do, relying on apiserver defaulting) must have it defaulted to false,
    /// along with the rest of upstream `SetDefaults_CSIDriver`'s pointer-typed fields.
    ///
    /// Before this fix, apply_defaults had zero dispatch arm for csidrivers, so
    /// requiresRepublish stayed null. A live repro against csi-hostpath showed this
    /// crash kubelet: `pkg/volume/csi/csi_plugin.go`'s `RequiresRemount` unconditionally
    /// dereferences `*csiDriver.Spec.RequiresRepublish`, so a nil value SIGSEGVs the
    /// whole kubelet process (goroutine panic, `status=2/INVALIDARGUMENT` exit) every
    /// time it processes a pod using that CSI volume — crash-looping kubelet and
    /// blocking every pod on the node, not just the one using the CSI volume.
    #[test]
    fn csidriver_pointer_fields_default_when_absent() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSIDriver",
            "metadata": { "name": "csi-hostpath.example.com" },
            "spec": {}
        });

        apply_defaults("storage.k8s.io", "csidrivers", &mut obj);

        assert_eq!(
            obj["spec"]["requiresRepublish"],
            serde_json::Value::Bool(false),
            "spec.requiresRepublish must default to false — left null, kubelet's \
             csiPlugin.RequiresRemount panics on an unconditional pointer dereference \
             and crash-loops"
        );
        assert_eq!(
            obj["spec"]["attachRequired"],
            serde_json::Value::Bool(true),
            "spec.attachRequired must default to true, matching upstream SetDefaults_CSIDriver"
        );
        assert_eq!(
            obj["spec"]["podInfoOnMount"],
            serde_json::Value::Bool(false),
            "spec.podInfoOnMount must default to false, matching upstream SetDefaults_CSIDriver"
        );
        assert_eq!(
            obj["spec"]["storageCapacity"],
            serde_json::Value::Bool(false),
            "spec.storageCapacity must default to false, matching upstream SetDefaults_CSIDriver"
        );
        assert_eq!(
            obj["spec"]["fsGroupPolicy"], "ReadWriteOnceWithFSTypeFSGroupPolicy",
            "spec.fsGroupPolicy must default to ReadWriteOnceWithFSTypeFSGroupPolicy, \
             matching upstream SetDefaults_CSIDriver"
        );
        assert_eq!(
            obj["spec"]["volumeLifecycleModes"],
            serde_json::json!(["Persistent"]),
            "spec.volumeLifecycleModes must default to [\"Persistent\"], matching upstream \
             SetDefaults_CSIDriver"
        );
    }

    /// A CSIDriver with explicit values for these fields must not have them overwritten.
    #[test]
    fn csidriver_existing_pointer_fields_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSIDriver",
            "metadata": { "name": "csi-hostpath.example.com" },
            "spec": {
                "requiresRepublish": true,
                "attachRequired": false,
                "podInfoOnMount": true,
                "storageCapacity": true,
                "fsGroupPolicy": "None",
                "volumeLifecycleModes": ["Ephemeral"]
            }
        });

        apply_defaults("storage.k8s.io", "csidrivers", &mut obj);

        assert_eq!(
            obj["spec"]["requiresRepublish"],
            serde_json::Value::Bool(true),
            "existing spec.requiresRepublish must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["attachRequired"],
            serde_json::Value::Bool(false),
            "existing spec.attachRequired must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["fsGroupPolicy"], "None",
            "existing spec.fsGroupPolicy must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["volumeLifecycleModes"],
            serde_json::json!(["Ephemeral"]),
            "existing non-empty spec.volumeLifecycleModes must not be overwritten"
        );
    }

    /// A StorageClass whose manifest omits reclaimPolicy/volumeBindingMode (as the e2e
    /// storage test framework's own helper and most hand-written manifests do) must have
    /// both defaulted.
    ///
    /// Before this fix, apply_defaults had zero dispatch arm for storageclasses, so
    /// reclaimPolicy stayed null. A live repro against the nfs3 in-tree driver showed
    /// this crash the external `nfs-provisioner` sidecar (unmodified upstream,
    /// `pkg/volume/provision.go`) with a nil-pointer dereference on
    /// `*options.StorageClass.ReclaimPolicy` on every single provision attempt — no PV
    /// was ever created, and every PVC using that StorageClass stayed Pending until the
    /// test's bind-wait timed out.
    #[test]
    fn storageclass_reclaim_policy_and_binding_mode_default_when_absent() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "StorageClass",
            "metadata": { "name": "nfs3-sc" },
            "provisioner": "example.com/nfs"
        });

        apply_defaults("storage.k8s.io", "storageclasses", &mut obj);

        assert_eq!(
            obj["reclaimPolicy"], "Delete",
            "reclaimPolicy must default to Delete — left null, the nfs-provisioner \
             sidecar (and any other external provisioner following the same upstream \
             library) panics on an unconditional pointer dereference and crashes \
             instead of ever creating a PV"
        );
        assert_eq!(
            obj["volumeBindingMode"], "Immediate",
            "volumeBindingMode must default to Immediate, matching upstream \
             SetDefaults_StorageClass"
        );
    }

    /// A StorageClass with explicit reclaimPolicy/volumeBindingMode must not have them
    /// overwritten.
    #[test]
    fn storageclass_existing_reclaim_policy_and_binding_mode_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "StorageClass",
            "metadata": { "name": "nfs3-sc" },
            "provisioner": "example.com/nfs",
            "reclaimPolicy": "Retain",
            "volumeBindingMode": "WaitForFirstConsumer"
        });

        apply_defaults("storage.k8s.io", "storageclasses", &mut obj);

        assert_eq!(
            obj["reclaimPolicy"], "Retain",
            "existing reclaimPolicy must not be overwritten"
        );
        assert_eq!(
            obj["volumeBindingMode"], "WaitForFirstConsumer",
            "existing volumeBindingMode must not be overwritten"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: NodePort clearing on ExternalName transition
    // ---------------------------------------------------------------------------

    /// A service patched from NodePort to ExternalName must have nodePort zeroed on all ports.
    ///
    /// Conformance test [sig-network] Services should be able to change the type from NodePort
    /// to ExternalName checks that ports[].nodePort == 0 after the type transition.
    /// Without clearing, GET returns the old nodePort value and the conformance test fails
    /// with "expected nodePort to be 0".
    ///
    /// This test fails on revert: removing the nodePort clearing from default_service means
    /// nodePort=30000 is retained after the type change.
    #[test]
    fn nodeport_to_external_name_clears_node_ports() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "svc", "namespace": "default"},
            "spec": {
                "type": "ExternalName",
                "externalName": "example.com",
                "clusterIP": "10.96.0.8",
                "clusterIPs": ["10.96.0.8"],
                "ports": [{"port": 80, "protocol": "TCP", "nodePort": 30000}]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["ports"][0]["nodePort"],
            serde_json::Value::Number(0.into()),
            "nodePort must be 0 after type transitions to ExternalName — conformance test \
             [sig-network] Services should be able to change the type from NodePort to \
             ExternalName checks nodePort==0 and fails if the old value is retained"
        );
    }

    /// ExternalName service must get spec.type defaulted correctly when type is explicit.
    ///
    /// spec.type="ExternalName" is preserved (not overwritten to ClusterIP).
    #[test]
    fn external_name_type_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "ext2", "namespace": "default" },
            "spec": {
                "type": "ExternalName",
                "externalName": "db.example.com"
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["type"], "ExternalName",
            "spec.type=ExternalName must not be overwritten to ClusterIP"
        );
    }

    /// A Service patched from NodePort to ExternalName must have clusterIP and clusterIPs cleared.
    ///
    /// When a NodePort service (with an allocated clusterIP) is PATCHed to type=ExternalName,
    /// the conformance test expects GET to return an empty clusterIP.
    /// Without clearing, GET returns the old allocated IP and the test fails with
    /// "unexpected Spec.ClusterIP (10.96.x.x) for ExternalName service, expected empty".
    #[test]
    fn service_type_change_to_external_name_clears_cluster_ip() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "svc", "namespace": "default" },
            "spec": {
                "type": "ExternalName",
                "externalName": "db.example.com",
                "clusterIP": "10.96.0.8",
                "clusterIPs": ["10.96.0.8"],
                "ipFamilies": ["IPv4"],
                "ipFamilyPolicy": "SingleStack"
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["clusterIP"],
            serde_json::Value::String(String::new()),
            "clusterIP must be cleared when type changes to ExternalName — \
             conformance test fails with 'unexpected Spec.ClusterIP' if old IP is retained"
        );
        assert_eq!(
            obj["spec"]["clusterIPs"],
            serde_json::json!([]),
            "clusterIPs must be cleared when type changes to ExternalName — \
             retaining old IPs would leave stale routing entries for a service with no cluster IP"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: workload metadata.generation initialisation
    // ---------------------------------------------------------------------------

    /// A newly created Deployment must have metadata.generation=1 set by apply_defaults.
    ///
    /// KCM's deployment controller reads metadata.generation to decide whether to
    /// reconcile. If generation is null the controller skips the Deployment entirely,
    /// meaning no ReplicaSet is ever created and no pods are ever scheduled.
    /// Removing the initialize_workload_generation call from apply_defaults must make
    /// this test fail, proving it is a true regression guard.
    #[test]
    fn deployment_create_sets_generation_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test-dep", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {
                    "metadata": { "labels": { "app": "test" } },
                    "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "metadata.generation must be 1 on create — KCM skips Deployments with null generation, \
             causing ReplicaSets and pods to never be created"
        );
    }

    /// metadata.generation must not be overwritten when already set on a Deployment.
    ///
    /// apply_defaults runs at both create and update time. A Deployment that already
    /// has generation=3 (after spec changes) must not be reset to 1 on each defaults pass.
    #[test]
    fn deployment_existing_generation_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test-dep", "namespace": "default", "generation": 3 },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {
                    "metadata": { "labels": { "app": "test" } },
                    "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["metadata"]["generation"], 3,
            "existing metadata.generation must not be overwritten — resetting a running \
             Deployment's generation would confuse KCM's observedGeneration tracking"
        );
    }

    /// StatefulSet, ReplicaSet, DaemonSet, Job, CronJob, and PodDisruptionBudget must also get generation=1.
    ///
    /// All workload resources managed by KCM use generation for reconciliation gating.
    /// Missing generation on any of these causes the same skip-reconcile bug as Deployments.
    /// PDB in particular: the disruption conformance test `waitForPdbToBeProcessed` polls
    /// until status.observedGeneration >= metadata.generation — if generation is absent (0),
    /// the check passes immediately without KCM ever reconciling, causing a race where
    /// disruptedPods written by the test is overwritten by KCM before the test reads it back.
    #[test]
    fn all_workload_kinds_get_generation_1() {
        let cases = [
            ("apps", "statefulsets"),
            ("apps", "replicasets"),
            ("apps", "daemonsets"),
            ("batch", "jobs"),
            ("batch", "cronjobs"),
            ("policy", "poddisruptionbudgets"),
        ];

        for (group, plural) in cases {
            let mut obj = serde_json::json!({
                "metadata": { "name": "test", "namespace": "default" },
                "spec": {}
            });

            apply_defaults(group, plural, &mut obj);

            assert_eq!(
                obj["metadata"]["generation"], 1,
                "metadata.generation must be 1 after apply_defaults for {group}/{plural} — \
                 KCM skips workload resources with null generation"
            );
        }
    }

    /// PodDisruptionBudget must get metadata.generation=1 on creation.
    ///
    /// The disruption controller conformance test `waitForPdbToBeProcessed` polls until
    /// status.observedGeneration >= metadata.generation. Without generation=1, the check
    /// is `0 >= 0` which returns immediately without KCM reconciling — the test then writes
    /// disruptedPods and immediately reads it back, but KCM may concurrently reconcile
    /// from a stale cache (without disruptedPods) and overwrite the entry, causing a flaky
    /// FAIL. Real Kubernetes sets Generation=1 in PrepareForCreate (policy/poddisruptionbudget
    /// strategy), so the test waits for a real KCM reconcile before proceeding.
    ///
    /// This test fails if is_workload_resource no longer includes ("policy", "poddisruptionbudgets").
    #[test]
    fn pdb_create_sets_generation_1_to_anchor_kcm_reconcile_guard() {
        let mut obj = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": { "name": "foo", "namespace": "default" },
            "spec": {
                "minAvailable": 1,
                "selector": { "matchLabels": { "foo": "bar" } }
            }
        });

        apply_defaults("policy", "poddisruptionbudgets", &mut obj);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "PodDisruptionBudget must have metadata.generation=1 after creation — without it, \
             waitForPdbToBeProcessed (which checks observedGeneration >= generation) is a no-op \
             (0 >= 0 always true), removing the barrier that ensures KCM has reconciled before \
             the conformance test writes disruptedPods; this causes a race where KCM clears the \
             entry from a stale cache, making the test flaky"
        );
    }

    /// Non-workload resources must NOT have metadata.generation set by apply_defaults.
    ///
    /// Generation is a workload-controller concept; setting it on Services or PVCs
    /// would be a spurious field that could confuse controllers.
    #[test]
    fn non_workload_resources_do_not_get_generation() {
        let cases = [
            ("", "services"),
            ("", "persistentvolumeclaims"),
            ("", "events"),
        ];

        for (group, plural) in cases {
            let mut obj = serde_json::json!({
                "metadata": { "name": "test", "namespace": "default" },
                "spec": {}
            });

            apply_defaults(group, plural, &mut obj);

            assert!(
                obj["metadata"]["generation"].is_null(),
                "metadata.generation must not be set for {group}/{plural} — \
                 generation is only meaningful for workload resources reconciled by KCM"
            );
        }
    }

    /// Every kind upstream's PrepareForCreate gives Generation = 1 must have a client-chosen
    /// value overwritten on create, and kinds upstream leaves alone must keep theirs.
    /// A stale starting generation makes controllers wait for observedGeneration to reach
    /// a value that never arrives.
    #[test]
    fn force_generation_on_create_overwrites_client_value_for_tracked_kinds_only() {
        let tracked = [
            ("", "podtemplates"),
            ("", "replicationcontrollers"),
            ("apps", "deployments"),
            ("apps", "replicasets"),
            ("apps", "statefulsets"),
            ("apps", "daemonsets"),
            ("batch", "jobs"),
            ("batch", "cronjobs"),
            ("policy", "poddisruptionbudgets"),
            ("discovery.k8s.io", "endpointslices"),
            ("networking.k8s.io", "ingresses"),
            ("networking.k8s.io", "ingressclasses"),
            ("networking.k8s.io", "networkpolicies"),
            ("autoscaling", "horizontalpodautoscalers"),
            ("scheduling.k8s.io", "priorityclasses"),
            ("flowcontrol.apiserver.k8s.io", "flowschemas"),
            (
                "flowcontrol.apiserver.k8s.io",
                "prioritylevelconfigurations",
            ),
            (
                "admissionregistration.k8s.io",
                "mutatingwebhookconfigurations",
            ),
            (
                "admissionregistration.k8s.io",
                "validatingwebhookconfigurations",
            ),
            ("admissionregistration.k8s.io", "mutatingadmissionpolicies"),
            (
                "admissionregistration.k8s.io",
                "mutatingadmissionpolicybindings",
            ),
            (
                "admissionregistration.k8s.io",
                "validatingadmissionpolicies",
            ),
            (
                "admissionregistration.k8s.io",
                "validatingadmissionpolicybindings",
            ),
            ("resource.k8s.io", "deviceclasses"),
            ("resource.k8s.io", "devicetaintrules"),
            ("resource.k8s.io", "resourceslices"),
        ];
        for (group, plural) in tracked {
            let mut obj = serde_json::json!({ "metadata": { "generation": 7 } });
            force_generation_on_create(group, plural, &mut obj);
            assert_eq!(
                obj["metadata"]["generation"], 1,
                "{group}/{plural}: upstream sets Generation = 1 on create"
            );
        }
        for (group, plural) in [("", "configmaps"), ("", "services"), ("", "namespaces")] {
            let mut obj = serde_json::json!({ "metadata": { "generation": 7 } });
            force_generation_on_create(group, plural, &mut obj);
            assert_eq!(
                obj["metadata"]["generation"], 7,
                "{group}/{plural}: upstream does not touch generation on create"
            );
        }
    }

    /// Each kind's update must bump generation exactly when upstream's PrepareForUpdate field
    /// changes (spec; webhooks for webhook configs; template for PodTemplate), and must put the
    /// stored generation back over whatever the client sent. A kind that never bumps leaves
    /// controllers (and `kubectl wait --for=jsonpath` users) unable to see spec changes; one
    /// that trusts the client lets a PUT rewind or inflate it.
    #[test]
    fn prepare_generation_for_update_bumps_per_upstream_field_and_restores_stored() {
        let cases: &[(&str, &str, &str)] = &[
            ("", "podtemplates", "template"),
            ("", "replicationcontrollers", "spec"),
            ("networking.k8s.io", "ingresses", "spec"),
            ("networking.k8s.io", "ingressclasses", "spec"),
            ("networking.k8s.io", "networkpolicies", "spec"),
            ("autoscaling", "horizontalpodautoscalers", "spec"),
            ("flowcontrol.apiserver.k8s.io", "flowschemas", "spec"),
            (
                "flowcontrol.apiserver.k8s.io",
                "prioritylevelconfigurations",
                "spec",
            ),
            (
                "admissionregistration.k8s.io",
                "mutatingwebhookconfigurations",
                "webhooks",
            ),
            (
                "admissionregistration.k8s.io",
                "validatingwebhookconfigurations",
                "webhooks",
            ),
            (
                "admissionregistration.k8s.io",
                "validatingadmissionpolicies",
                "spec",
            ),
            (
                "admissionregistration.k8s.io",
                "validatingadmissionpolicybindings",
                "spec",
            ),
            (
                "admissionregistration.k8s.io",
                "mutatingadmissionpolicies",
                "spec",
            ),
            (
                "admissionregistration.k8s.io",
                "mutatingadmissionpolicybindings",
                "spec",
            ),
            ("resource.k8s.io", "deviceclasses", "spec"),
            ("resource.k8s.io", "resourceslices", "spec"),
            ("storage.k8s.io", "csidrivers", "spec"),
        ];
        for (group, plural, field) in cases {
            let old = serde_json::json!({
                "metadata": { "generation": 4 }, *field: { "v": 1 }, "status": { "s": 1 }
            });

            let mut changed = serde_json::json!({
                "metadata": { "generation": 1 }, *field: { "v": 2 }
            });
            prepare_generation_for_update(group, plural, &old, &mut changed);
            assert_eq!(
                changed["metadata"]["generation"], 5,
                "{group}/{plural}: {field} change must bump the STORED generation, not the client's"
            );

            let mut same = serde_json::json!({
                "metadata": { "generation": 99 }, *field: { "v": 1 }, "status": { "s": 2 }
            });
            prepare_generation_for_update(group, plural, &old, &mut same);
            assert_eq!(
                same["metadata"]["generation"], 4,
                "{group}/{plural}: unchanged {field} (status-only change) must not bump and a \
                 client-chosen generation must be discarded"
            );

            let mut omitted = serde_json::json!({ "metadata": {}, *field: { "v": 1 } });
            prepare_generation_for_update(group, plural, &old, &mut omitted);
            assert_eq!(
                omitted["metadata"]["generation"], 4,
                "{group}/{plural}: a PUT omitting generation must get the stored value back"
            );
        }
    }

    /// CSIDriver has no generation on create upstream, so its first spec change yields 1;
    /// PriorityClass/ConfigMap have no update-side tracking and must be left alone.
    #[test]
    fn prepare_generation_for_update_matches_upstream_edge_kinds() {
        let old = serde_json::json!({ "metadata": {}, "spec": { "v": 1 } });
        let mut new = serde_json::json!({ "metadata": {}, "spec": { "v": 2 } });
        prepare_generation_for_update("storage.k8s.io", "csidrivers", &old, &mut new);
        assert_eq!(new["metadata"]["generation"], 1);

        for (group, plural) in [("scheduling.k8s.io", "priorityclasses"), ("", "configmaps")] {
            let old = serde_json::json!({ "metadata": { "generation": 3 }, "spec": { "v": 1 } });
            let mut new =
                serde_json::json!({ "metadata": { "generation": 8 }, "spec": { "v": 2 } });
            prepare_generation_for_update(group, plural, &old, &mut new);
            assert_eq!(
                new["metadata"]["generation"], 8,
                "{group}/{plural}: upstream has no generation tracking on update, so the body \
                 must be left untouched"
            );
        }
    }

    /// increment_workload_generation_if_spec_changed must bump generation when spec changes.
    ///
    /// KCM tracks observedGeneration vs generation to detect spec updates that need
    /// reconciliation. Without increment, KCM can't tell a spec change happened.
    #[test]
    fn workload_generation_incremented_on_spec_change() {
        let spec_before = serde_json::json!({ "replicas": 1 });
        let mut obj = serde_json::json!({
            "metadata": { "name": "test", "generation": 1 },
            "spec": { "replicas": 3 }
        });

        increment_workload_generation_if_spec_changed(&mut obj, &spec_before);

        assert_eq!(
            obj["metadata"]["generation"], 2,
            "generation must increment from 1 to 2 when spec changes — KCM uses \
             generation vs observedGeneration to detect pending reconciliation"
        );
    }

    /// increment_workload_generation_if_spec_changed must not change generation when spec is unchanged.
    ///
    /// A metadata-only patch (e.g. adding a label) must not increment generation.
    /// Unnecessary increments would cause spurious KCM reconcile loops.
    #[test]
    fn workload_generation_not_incremented_on_unchanged_spec() {
        let spec = serde_json::json!({ "replicas": 1 });
        let mut obj = serde_json::json!({
            "metadata": { "name": "test", "generation": 1 },
            "spec": { "replicas": 1 }
        });

        increment_workload_generation_if_spec_changed(&mut obj, &spec);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "generation must not increment when spec is unchanged — spurious increments \
             cause unnecessary KCM reconcile loops"
        );
    }

    /// EndpointSlice must get metadata.generation=1 on creation, like real kube-apiserver's
    /// endpointSliceStrategy.PrepareForCreate.
    ///
    /// KCM's EndpointSliceTracker.StaleSlices() compares this field per-UID to detect a stale
    /// informer cache. Leaving it permanently absent makes that comparison a no-op (0 is never
    /// greater than 0), silently disabling one of the tracker's three staleness checks.
    #[test]
    fn endpointslice_create_sets_generation_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": { "name": "svc-abcde", "namespace": "default" },
            "addressType": "IPv4",
            "endpoints": [],
            "ports": []
        });

        apply_defaults("discovery.k8s.io", "endpointslices", &mut obj);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "EndpointSlice must have metadata.generation=1 after creation, matching real \
             kube-apiserver — a permanently-absent generation defeats StaleSlices()'s \
             per-UID generation comparison"
        );
    }

    /// increment_endpointslice_generation_if_changed must bump generation when endpoints change.
    ///
    /// This is the actual content mutation the EndpointSlice controller performs when a second
    /// pod becomes Ready: the slice already exists, and its endpoints array grows. Real
    /// kube-apiserver's endpointSliceStrategy.PrepareForUpdate increments generation for this;
    /// without it, KCM's EndpointSliceTracker can't distinguish "informer has today's content"
    /// from "informer has yesterday's content" once a Service has multiple EndpointSlice UIDs.
    #[test]
    fn endpointslice_generation_incremented_when_endpoints_change() {
        let before = serde_json::json!({
            "endpoints": [{"addresses": ["10.0.0.1"]}],
            "ports": [{"port": 80}],
            "addressType": "IPv4",
            "metadata": { "labels": {} }
        });
        let mut obj = serde_json::json!({
            "metadata": { "name": "svc-abcde", "generation": 1, "labels": {} },
            "endpoints": [{"addresses": ["10.0.0.1"]}, {"addresses": ["10.0.0.2"]}],
            "ports": [{"port": 80}],
            "addressType": "IPv4"
        });

        increment_endpointslice_generation_if_changed(&mut obj, &before);

        assert_eq!(
            obj["metadata"]["generation"], 2,
            "generation must increment from 1 to 2 when endpoints change — this is exactly \
             the second-write case (a second pod becoming Ready) that KCM's \
             EndpointSliceTracker must be able to detect via generation"
        );
    }

    /// increment_endpointslice_generation_if_changed must not change generation for a no-op
    /// resync (identical endpoints/ports/addressType/labels).
    #[test]
    fn endpointslice_generation_not_incremented_when_content_unchanged() {
        let before = serde_json::json!({
            "endpoints": [{"addresses": ["10.0.0.1"]}],
            "ports": [{"port": 80}],
            "addressType": "IPv4",
            "metadata": { "labels": {} }
        });
        let mut obj = serde_json::json!({
            "metadata": { "name": "svc-abcde", "generation": 1, "labels": {} },
            "endpoints": [{"addresses": ["10.0.0.1"]}],
            "ports": [{"port": 80}],
            "addressType": "IPv4"
        });

        increment_endpointslice_generation_if_changed(&mut obj, &before);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "generation must not increment on a no-op resync — spurious increments would make \
             KCM's own tracker updates look like external changes"
        );
    }

    /// increment_endpointslice_generation_if_changed must bump generation on a labels-only
    /// change, matching upstream's separate Labels comparison (EndpointSlice has no `.spec`,
    /// so label changes can't be caught by a spec-equality check).
    #[test]
    fn endpointslice_generation_incremented_on_label_only_change() {
        let before = serde_json::json!({
            "endpoints": [],
            "ports": [],
            "addressType": "IPv4",
            "metadata": { "labels": { "app": "old" } }
        });
        let mut obj = serde_json::json!({
            "metadata": { "name": "svc-abcde", "generation": 1, "labels": { "app": "new" } },
            "endpoints": [],
            "ports": [],
            "addressType": "IPv4"
        });

        increment_endpointslice_generation_if_changed(&mut obj, &before);

        assert_eq!(
            obj["metadata"]["generation"], 2,
            "generation must increment when only labels change — EndpointSlice has no .spec, \
             so a labels-only change must be tracked separately from endpoints/ports content"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: null creationTimestamp stripped from pod template metadata
    // ---------------------------------------------------------------------------

    /// Deployment pod template metadata must not contain "creationTimestamp: null" after
    /// apply_defaults.
    ///
    /// KCM's FindNewReplicaSet uses EqualIgnoreHash(RS.spec.template, Deployment.spec.template).
    /// Our JSON serialization of ObjectMeta always emits "creationTimestamp: null", but KCM
    /// omits this field when creating the RS.  The deep-equality check sees different metadata
    /// → returns false → FindNewReplicaSet returns nil → deployment revision annotation is
    /// never set and the Deployment stays permanently unreconciled.
    ///
    /// This test MUST FAIL if strip_null_template_metadata is removed from apply_defaults.
    #[test]
    fn deployment_template_metadata_null_creation_timestamp_stripped() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {
                    "metadata": {
                        "creationTimestamp": null,
                        "labels": { "app": "test" }
                    },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert!(
            obj["spec"]["template"]["metadata"]["creationTimestamp"].is_null(),
            "creationTimestamp key must be absent from stored template metadata — \
             its presence (as null) causes KCM's EqualIgnoreHash to see different \
             metadata between the Deployment and RS templates, making FindNewReplicaSet \
             return nil and leaving the deployment permanently unreconciled"
        );
        // The key must be absent, not merely null-valued.
        assert!(
            !obj["spec"]["template"]["metadata"]
                .as_object()
                .unwrap()
                .contains_key("creationTimestamp"),
            "creationTimestamp must be fully removed from template metadata, not left as null — \
             serde_json represents absent keys and null values differently; EqualIgnoreHash \
             treats an absent key as different from a null key"
        );
        // Non-null fields must survive.
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"],
            serde_json::json!({ "app": "test" }),
            "non-null template metadata fields must not be stripped"
        );
    }

    /// ReplicaSet, StatefulSet, and DaemonSet also strip null creationTimestamp.
    ///
    /// All four apps workload kinds have pod templates that KCM hashes for ownership
    /// checks. A null creationTimestamp in any of them causes the same EqualIgnoreHash
    /// mismatch as in Deployments.
    #[test]
    fn all_apps_workloads_strip_null_creation_timestamp_from_template() {
        let cases = [
            ("apps", "deployments"),
            ("apps", "replicasets"),
            ("apps", "statefulsets"),
            ("apps", "daemonsets"),
        ];

        for (group, plural) in cases {
            let mut obj = serde_json::json!({
                "metadata": { "name": "test", "namespace": "default" },
                "spec": {
                    "selector": { "matchLabels": { "app": "test" } },
                    "template": {
                        "metadata": {
                            "creationTimestamp": null,
                            "labels": { "app": "test" }
                        }
                    }
                }
            });

            apply_defaults(group, plural, &mut obj);

            assert!(
                !obj["spec"]["template"]["metadata"]
                    .as_object()
                    .unwrap()
                    .contains_key("creationTimestamp"),
                "creationTimestamp must be stripped from {group}/{plural} template metadata — \
                 EqualIgnoreHash mismatch would leave the workload permanently unreconciled"
            );
        }
    }

    /// Service port without targetPort must default targetPort to equal port.
    /// Without this, admission webhook_url() falls back to svc_port and may tunnel
    /// to the wrong container port, causing connection refused.
    #[test]
    fn service_port_defaults_target_port_when_absent() {
        let mut svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc"},
            "spec": {
                "type": "ClusterIP",
                "ports": [{"port": 8443, "protocol": "TCP"}]
            }
        });
        default_service(&mut svc);
        assert_eq!(
            svc["spec"]["ports"][0]["targetPort"], 8443,
            "targetPort must default to port when absent — without this, \
             admission webhook_url() tunnels to the wrong container port"
        );
    }

    /// An explicit targetPort must not be overwritten by defaulting.
    ///
    /// Service ports that explicitly map port 8443 to container port 8444 must
    /// retain the targetPort=8444 value; overwriting it would route traffic to
    /// the wrong container port.
    #[test]
    fn service_port_explicit_target_port_preserved() {
        let mut svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc"},
            "spec": {
                "type": "ClusterIP",
                "ports": [{"port": 8443, "targetPort": 8444, "protocol": "TCP"}]
            }
        });
        default_service(&mut svc);
        assert_eq!(
            svc["spec"]["ports"][0]["targetPort"], 8444,
            "explicit targetPort must not be overwritten by defaulting"
        );
    }

    /// A port with targetPort=0 must be defaulted to the port number.
    ///
    /// Kubernetes client-go serializes an omitted IntOrString targetPort as 0.
    /// Without this, the EndpointSlice controller copies port=0 into the slice,
    /// breaking connectivity to StatefulSet pods (conformance: statefulset tests hang).
    #[test]
    fn service_port_zero_target_port_defaults_to_port() {
        let mut svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc"},
            "spec": {
                "type": "ClusterIP",
                "ports": [{"port": 80, "targetPort": 0, "protocol": "TCP"}]
            }
        });
        default_service(&mut svc);
        assert_eq!(
            svc["spec"]["ports"][0]["targetPort"], 80,
            "targetPort=0 must be defaulted to port — client-go omits targetPort as 0, \
             EndpointSlice controller copies it verbatim and pods become unreachable"
        );
    }

    /// A Service created without spec.sessionAffinity must default to "None".
    ///
    /// kubectl describe svc prints the raw field value; an absent sessionAffinity
    /// renders as an empty "Session Affinity:" line, failing the sig-cli
    /// "kubectl describe" conformance test which asserts the value is "None".
    #[test]
    fn service_defaults_session_affinity_to_none_when_absent() {
        let mut svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc"},
            "spec": {
                "type": "ClusterIP",
                "ports": [{"port": 80, "protocol": "TCP"}]
            }
        });
        default_service(&mut svc);
        assert_eq!(
            svc["spec"]["sessionAffinity"], "None",
            "sessionAffinity must default to \"None\" — otherwise kubectl describe svc \
             prints an empty Session Affinity line and the sig-cli describe conformance \
             test fails"
        );
    }

    /// An explicit sessionAffinity must not be overwritten by defaulting.
    #[test]
    fn service_explicit_session_affinity_preserved() {
        let mut svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc"},
            "spec": {
                "type": "ClusterIP",
                "sessionAffinity": "ClientIP",
                "ports": [{"port": 80, "protocol": "TCP"}]
            }
        });
        default_service(&mut svc);
        assert_eq!(
            svc["spec"]["sessionAffinity"], "ClientIP",
            "explicit sessionAffinity must not be overwritten by defaulting"
        );
    }

    /// A ClientIP-affinity Service without an explicit timeout must default to 10800s.
    ///
    /// Matches upstream SetDefaults_Service: clients that request ClientIP affinity
    /// but omit the timeout rely on the 3-hour default; without it the field is
    /// absent and session stickiness has no defined duration.
    #[test]
    fn service_client_ip_session_affinity_defaults_timeout_seconds() {
        let mut svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc"},
            "spec": {
                "type": "ClusterIP",
                "sessionAffinity": "ClientIP",
                "ports": [{"port": 80, "protocol": "TCP"}]
            }
        });
        default_service(&mut svc);
        assert_eq!(
            svc["spec"]["sessionAffinityConfig"]["clientIP"]["timeoutSeconds"], 10800,
            "ClientIP sessionAffinityConfig.clientIP.timeoutSeconds must default to 10800s \
             (upstream SetDefaults_Service) — without it, session stickiness duration is \
             undefined for clients that didn't set it explicitly"
        );
    }

    /// Template metadata without creationTimestamp must pass through unchanged.
    ///
    /// Ensures strip_null_template_metadata is a no-op when the field is absent,
    /// so existing Deployments that never had null creationTimestamp are unaffected.
    #[test]
    fn template_metadata_without_null_creation_timestamp_unchanged() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "selector": { "matchLabels": { "app": "test" } },
                "template": {
                    "metadata": { "labels": { "app": "test" } }
                }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"],
            serde_json::json!({ "app": "test" }),
            "labels must be preserved when no null keys are present"
        );
        assert!(
            !obj["spec"]["template"]["metadata"]
                .as_object()
                .unwrap()
                .contains_key("creationTimestamp"),
            "creationTimestamp must not appear when it was never in the input"
        );
    }

    /// A ValidatingWebhookConfiguration with an empty matchConditions expression must be
    /// rejected. The conformance test POSTs a webhook configuration with an invalid CEL
    /// expression and expects a 422 — without this check the apiserver returns 200 OK.
    #[test]
    fn validating_webhook_configuration_rejects_empty_cel_expression() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "matchConditions": [{"name": "check", "expression": ""}]
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_err(),
            "ValidatingWebhookConfiguration with empty matchConditions expression must be rejected; \
             without this check the apiserver returns 200 OK and the conformance test fails"
        );
    }

    /// create/PUT/PATCH all converge on validate_resource, so an uncompilable VAP expression
    /// (which could otherwise be absorbed at admission by `|| true`) is rejected at write time.
    #[test]
    fn validating_admission_policy_with_uncompilable_cel_is_rejected_at_write_time() {
        let policy =
            |expr: &str| serde_json::json!({"spec": {"validations": [{"expression": expr}]}});
        let check = |expr: &str| {
            validate_resource(
                "admissionregistration.k8s.io",
                "validatingadmissionpolicies",
                &policy(expr),
            )
        };
        assert!(check("(1 + ) || true").is_err());
        assert!(check("object.spec.x != 'bad'").is_ok());
    }

    /// A ValidatingWebhookConfiguration with a valid CEL expression must be accepted.
    #[test]
    fn validating_webhook_configuration_accepts_valid_cel_expression() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "clientConfig": {"url": "https://h.example.com/x"},
                "matchConditions": [{"name": "check", "expression": "object.metadata.name == \"test\""}]
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_ok(),
            "ValidatingWebhookConfiguration with a valid CEL expression must pass validation"
        );
    }

    /// A MutatingWebhookConfiguration with an empty matchConditions expression must be
    /// rejected for the same reason as the validating variant.
    #[test]
    fn mutating_webhook_configuration_rejects_empty_cel_expression() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "matchConditions": [{"name": "check", "expression": ""}]
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_err(),
            "MutatingWebhookConfiguration with empty matchConditions expression must be rejected"
        );
    }

    /// A MutatingWebhookConfiguration with a valid CEL expression must be accepted.
    /// Rejecting a valid expression would block legitimate webhook configurations.
    #[test]
    fn mutating_webhook_configuration_accepts_valid_cel_expression() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "clientConfig": {"url": "https://h.example.com/x"},
                "matchConditions": [{"name": "check", "expression": "object.metadata.name == \"test\""}]
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_ok(),
            "MutatingWebhookConfiguration with a valid CEL expression must pass validation; \
             invalid CEL in a mutating webhook must be rejected at admission-config time, not silently stored"
        );
    }

    /// A MutatingWebhookConfiguration with the exact expression used by the conformance test
    /// must be rejected. The conformance test uses "... [] bad expression" which tokenizes to
    /// non-empty tokens but starts with Dot — not a valid CEL primary start.
    #[test]
    fn mutating_webhook_configuration_rejects_conformance_test_invalid_expression() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "matchConditions": [{"name": "invalid-expression-1", "expression": "... [] bad expression"}]
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_err(),
            "MutatingWebhookConfiguration with '... [] bad expression' must be rejected; \
             the conformance test 'should reject mutating webhook configurations with invalid match conditions' \
             POSTs this exact expression and expects 422, not 200"
        );
    }

    /// A ValidatingWebhookConfiguration with the exact expression used by the conformance test
    /// must be rejected. Matches the 'should reject validating webhook configurations with invalid
    /// match conditions' conformance test.
    #[test]
    fn validating_webhook_configuration_rejects_conformance_test_invalid_expression() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "matchConditions": [{"name": "invalid-expression-1", "expression": "... [] bad expression"}]
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_err(),
            "ValidatingWebhookConfiguration with '... [] bad expression' must be rejected; \
             the conformance test 'should reject validating webhook configurations with invalid match conditions' \
             POSTs this exact expression and expects 422, not 200"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: ConfigMap/Secret empty data key rejection
    // ---------------------------------------------------------------------------

    /// A ConfigMap with an empty string key in data must be rejected with a validation error.
    ///
    /// Kubernetes conformance test [sig-node] ConfigMap should fail to create ConfigMap with
    /// empty key posts data: {"": "value"} and expects HTTP 422. Without this check our
    /// apiserver returns 200 and stores an object that kubectl and conformance tests reject.
    ///
    /// This test fails on revert: removing validate_data_keys makes validate_resource return
    /// Ok(()) for the empty-key ConfigMap, and the test panics on the unwrap_err().
    #[test]
    fn configmap_with_empty_data_key_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "bad", "namespace": "default"},
            "data": {"": "value"}
        });
        let result = validate_resource("", "configmaps", &obj);
        assert!(
            result.is_err(),
            "ConfigMap with empty string data key must be rejected — conformance test \
             [sig-node] ConfigMap should fail to create ConfigMap with empty key expects 422"
        );
        assert!(
            result.unwrap_err().contains("ConfigMap.data"),
            "error must reference ConfigMap.data"
        );
    }

    /// A ConfigMap with valid data keys must pass validation.
    ///
    /// Ensures the empty-key check does not regress on valid ConfigMaps.
    #[test]
    fn configmap_with_valid_data_keys_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "ok", "namespace": "default"},
            "data": {"key": "value", "another-key": "v2"}
        });
        assert!(
            validate_resource("", "configmaps", &obj).is_ok(),
            "ConfigMap with valid data keys must pass validation"
        );
    }

    /// A Secret with an empty string key in data must be rejected.
    ///
    /// Same rule as ConfigMap: empty keys are invalid in Kubernetes API semantics.
    /// If the check is removed, secrets with invalid keys are accepted and stored,
    /// breaking clients that iterate over data keys.
    #[test]
    fn secret_with_empty_data_key_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "bad", "namespace": "default"},
            "data": {"": "dmFsdWU="}
        });
        let result = validate_resource("", "secrets", &obj);
        assert!(
            result.is_err(),
            "Secret with empty string data key must be rejected — empty keys are invalid \
             in Kubernetes API; storing them breaks clients that iterate over secret data"
        );
        assert!(
            result.unwrap_err().contains("Secret.data"),
            "error must reference Secret.data"
        );
    }

    /// A bootstrap-token Secret whose name does not match its token-id must be rejected at
    /// the API: the authenticator only looks up `bootstrap-token-<id>`, so a mis-named one
    /// would look like a live join token while authenticating nobody.
    #[test]
    fn validate_resource_rejects_misnamed_bootstrap_token_secret() {
        let obj = serde_json::json!({
            "kind": "Secret",
            "metadata": {"name": "bootstrap-token-zzzzzz", "namespace": "kube-system"},
            "type": "bootstrap.kubernetes.io/token",
            "data": {"token-id": "YWJjZGVm", "token-secret": "MDEyMzQ1Njc4OWFiY2RlZg=="}
        });
        assert!(validate_resource("", "secrets", &obj).is_err());
    }

    /// An over-30s webhook timeout would let one slow webhook stall every matching API
    /// request, so the shared create/update/patch validation entry point must reject it
    /// for both webhook configuration kinds.
    #[test]
    fn validate_resource_rejects_webhook_timeout_over_30s_which_would_stall_api_requests() {
        for (plural, kind) in [
            (
                "validatingwebhookconfigurations",
                "ValidatingWebhookConfiguration",
            ),
            (
                "mutatingwebhookconfigurations",
                "MutatingWebhookConfiguration",
            ),
        ] {
            let obj = serde_json::json!({
                "kind": kind,
                "metadata": {"name": "slow"},
                "webhooks": [{"name": "w.example.com", "timeoutSeconds": 31}]
            });
            let err = validate_resource("admissionregistration.k8s.io", plural, &obj)
                .expect_err("timeoutSeconds 31 must be rejected");
            assert!(
                err.contains("webhooks[0].timeoutSeconds") && err.contains("between 1 and 30"),
                "{plural}: unexpected message: {err}"
            );
        }
    }

    /// An unknown rule scope on any admissionregistration kind must be rejected on the shared
    /// create/update/patch entry point; stored, the rule would match nothing with no feedback
    /// to the author.
    #[test]
    fn validate_resource_rejects_unknown_rule_scope_for_every_admissionregistration_kind() {
        let rule = |s: &str| serde_json::json!({"apiGroups": ["*"], "apiVersions": ["*"], "resources": ["*"], "scope": s});
        let mc =
            |f: &str| serde_json::json!({"spec": {"matchConstraints": {(f): [rule("Bogus")]}}});
        let mr =
            |f: &str, s: &str| serde_json::json!({"spec": {"matchResources": {(f): [rule(s)]}}});
        let cases = [
            (
                "validatingwebhookconfigurations",
                serde_json::json!({"webhooks": [{"name": "a.example.com"}, {"name": "b.example.com", "rules": [rule("*"), rule("Bogus")]}]}),
                "webhooks[1].rules[1].scope",
            ),
            (
                "mutatingwebhookconfigurations",
                serde_json::json!({"webhooks": [{"name": "a.example.com", "rules": [rule("Bogus")]}]}),
                "webhooks[0].rules[0].scope",
            ),
            (
                "validatingadmissionpolicies",
                mc("resourceRules"),
                "spec.matchConstraints.resourceRules[0].scope",
            ),
            (
                "validatingadmissionpolicies",
                mc("excludeResourceRules"),
                "spec.matchConstraints.excludeResourceRules[0].scope",
            ),
            (
                "mutatingadmissionpolicies",
                mc("resourceRules"),
                "spec.matchConstraints.resourceRules[0].scope",
            ),
            (
                "mutatingadmissionpolicies",
                mc("excludeResourceRules"),
                "spec.matchConstraints.excludeResourceRules[0].scope",
            ),
            (
                "validatingadmissionpolicybindings",
                mr("resourceRules", "bogus"),
                "spec.matchResources.resourceRules[0].scope",
            ),
            (
                "mutatingadmissionpolicybindings",
                mr("excludeResourceRules", ""),
                "spec.matchResources.excludeResourceRules[0].scope",
            ),
        ];
        for (plural, obj, path) in cases {
            let err = validate_resource("admissionregistration.k8s.io", plural, &obj)
                .expect_err("unknown scope must be rejected");
            assert!(
                err.starts_with(path)
                    && err.contains("supported values: \"*\", \"Cluster\", \"Namespaced\""),
                "{plural}: unexpected message: {err}"
            );
        }
        for s in ["*", "Cluster", "Namespaced"] {
            let obj = mr("resourceRules", s);
            assert!(
                validate_resource(
                    "admissionregistration.k8s.io",
                    "validatingadmissionpolicybindings",
                    &obj
                )
                .is_ok(),
                "{s} must be accepted"
            );
        }
    }

    // ---------------------------------------------------------------------------
    // Regression tests: NetworkPolicy endPort-without-port rejection
    // ---------------------------------------------------------------------------

    /// A NetworkPolicy ingress port with `endPort` set but `port` unset must be rejected.
    ///
    /// Conformance test [sig-network] Netpol API should support creating NetworkPolicy
    /// API with endport field posts exactly this shape and expects HTTP 422 (upstream
    /// `ValidateNetworkPolicyPort` rejects it: `endPort` names a range's upper bound and
    /// is meaningless without a starting `port`). Without this check u7s stores the
    /// NetworkPolicy anyway, silently accepting a rule that restricts no actual port —
    /// this test fails on revert since validate_resource would then return Ok(()).
    #[test]
    fn network_policy_ingress_endport_without_port_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "bad", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "ingress": [{"ports": [{"endPort": 8080}]}]
            }
        });
        let result = validate_resource("networking.k8s.io", "networkpolicies", &obj);
        assert!(
            result.is_err(),
            "NetworkPolicy with endPort set but port unset must be rejected"
        );
        let msg = result.unwrap_err();
        assert!(
            msg.contains("spec.ingress[0].ports[0].endPort"),
            "error must point at the offending ingress port: {msg}"
        );
    }

    /// Same rejection applies to egress ports, not just ingress.
    ///
    /// The upstream check runs identically for both directions; a fix scoped only to
    /// ingress would leave egress silently accepting the same invalid shape.
    #[test]
    fn network_policy_egress_endport_without_port_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "bad", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "egress": [{"ports": [{"endPort": 9090}]}]
            }
        });
        let result = validate_resource("networking.k8s.io", "networkpolicies", &obj);
        assert!(
            result.is_err(),
            "NetworkPolicy egress port with endPort set but port unset must be rejected"
        );
        assert!(
            result
                .unwrap_err()
                .contains("spec.egress[0].ports[0].endPort"),
            "error must point at the offending egress port"
        );
    }

    /// A NetworkPolicy with both `port` and `endPort` set (a valid range) must pass.
    ///
    /// Ensures the endPort check does not regress the common, valid port-range case.
    #[test]
    fn network_policy_port_range_with_both_fields_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "ok", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "ingress": [{"ports": [{"port": 8000, "endPort": 9000}]}]
            }
        });
        assert!(
            validate_resource("networking.k8s.io", "networkpolicies", &obj).is_ok(),
            "NetworkPolicy with both port and endPort set must pass validation"
        );
    }

    /// A NetworkPolicy port with `endPort` set alongside a named (string) `port` must
    /// be rejected.
    ///
    /// Upstream `ValidateNetworkPolicyPort` only allows `endPort` to widen a numeric
    /// port into a range; a named port (e.g. `serve-80`) has no numeric successor for
    /// `endPort` to bound. Conformance test [sig-network] Netpol API should support
    /// creating NetworkPolicy API with endport field posts exactly this shape as its
    /// second assertion and expects it rejected. This test fails on revert since
    /// validate_resource would then silently accept `endPort` on a named port.
    #[test]
    fn network_policy_endport_with_named_port_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "bad", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "egress": [{"ports": [{"port": "serve-80", "endPort": 20000}]}]
            }
        });
        let result = validate_resource("networking.k8s.io", "networkpolicies", &obj);
        assert!(
            result.is_err(),
            "NetworkPolicy with endPort set alongside a named port must be rejected"
        );
        let msg = result.unwrap_err();
        assert!(
            msg.contains("spec.egress[0].ports[0].endPort") && msg.contains("non-numeric"),
            "error must point at the offending port and explain why: {msg}"
        );
    }

    /// A NetworkPolicy port with a numeric `endPort` smaller than `port` must be
    /// rejected.
    ///
    /// `endPort` names the upper bound of a range starting at `port`; an `endPort`
    /// below `port` describes an empty (inverted) range, which upstream treats as a
    /// user error rather than silently accepting a rule that matches nothing.
    /// Conformance test [sig-network] Netpol API should support creating
    /// NetworkPolicy API with endport field posts exactly this shape as its third
    /// assertion and expects it rejected. This test fails on revert since
    /// validate_resource would then silently accept the inverted range.
    #[test]
    fn network_policy_endport_less_than_port_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "bad", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "egress": [{"ports": [{"port": 30000, "endPort": 20000}]}]
            }
        });
        let result = validate_resource("networking.k8s.io", "networkpolicies", &obj);
        assert!(
            result.is_err(),
            "NetworkPolicy with endPort less than port must be rejected"
        );
        let msg = result.unwrap_err();
        assert!(
            msg.contains("spec.egress[0].ports[0].endPort")
                && msg.contains("greater than or equal to"),
            "error must point at the offending port and explain why: {msg}"
        );
    }

    /// A CronJob with a nonexistent `spec.timeZone` must be rejected at CREATE.
    ///
    /// Conformance test `[sig-apps] CronJob should support timezone`
    /// (test/e2e/apps/cronjob.go:351-358) posts `spec.timeZone: "bad-time-zone"` and
    /// asserts the CREATE call itself returns `apierrors.IsInvalid`. Without this check
    /// u7s stored the CronJob anyway (the cronjob controller only posts an
    /// UnknownTimeZone warning Event later, which the test never checks) — this test
    /// fails on revert since validate_resource would then return Ok(()).
    #[test]
    fn cronjob_invalid_timezone_rejected() {
        let obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "bad", "namespace": "default"},
            "spec": {
                "schedule": "*/1 * * * *",
                "timeZone": "bad-time-zone",
                "jobTemplate": {"spec": {"template": {"spec": {"containers": [], "restartPolicy": "OnFailure"}}}}
            }
        });
        let result = validate_resource("batch", "cronjobs", &obj);
        assert!(
            result.is_err(),
            "CronJob with an unresolvable spec.timeZone must be rejected"
        );
        let msg = result.unwrap_err();
        assert!(
            msg.contains("spec.timeZone") && msg.contains("bad-time-zone"),
            "error must name the field and the offending value: {msg}"
        );
    }

    /// A CronJob with a real IANA `spec.timeZone` must pass validation.
    ///
    /// Ensures the new timezone check does not regress the common, valid case —
    /// conformance also exercises legitimate zones like "America/New_York" elsewhere.
    #[test]
    fn cronjob_valid_timezone_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "ok", "namespace": "default"},
            "spec": {
                "schedule": "*/1 * * * *",
                "timeZone": "America/New_York",
                "jobTemplate": {"spec": {"template": {"spec": {"containers": [], "restartPolicy": "OnFailure"}}}}
            }
        });
        assert!(
            validate_resource("batch", "cronjobs", &obj).is_ok(),
            "CronJob with a valid IANA timeZone must pass validation"
        );
    }

    /// A CronJob with no `spec.timeZone` at all must pass validation.
    ///
    /// `timeZone` is optional upstream; absence must not be misread as an invalid
    /// value by the new check.
    #[test]
    fn cronjob_absent_timezone_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": "ok", "namespace": "default"},
            "spec": {
                "schedule": "*/1 * * * *",
                "jobTemplate": {"spec": {"template": {"spec": {"containers": [], "restartPolicy": "OnFailure"}}}}
            }
        });
        assert!(
            validate_resource("batch", "cronjobs", &obj).is_ok(),
            "CronJob with no spec.timeZone must pass validation"
        );
    }

    /// A NetworkPolicy ingress port rule with no `protocol` must have it defaulted to TCP.
    ///
    /// The vendored `kube-network-policies` v1.1.0 DaemonSet dereferences
    /// `*policyPort.Protocol` with no nil check in its packet-evaluation engine; a port
    /// rule that omits `protocol` (the exact shape upstream's own "endport field"
    /// conformance test constructs) reaches it as `protocol: null` and panics with a
    /// nil-pointer dereference, crash-looping the DaemonSet. Because its nftables NFQUEUE
    /// rule uses `flags bypass`, every packet during the resulting crash-loop window is
    /// accepted node-wide regardless of policy. Reverting this default reopens that
    /// fail-open window.
    #[test]
    fn network_policy_port_protocol_defaults_to_tcp_when_omitted() {
        let mut obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "np", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "ingress": [{"ports": [{"port": 81}]}]
            }
        });

        apply_defaults("networking.k8s.io", "networkpolicies", &mut obj);

        assert_eq!(
            obj["spec"]["ingress"][0]["ports"][0]["protocol"], "TCP",
            "spec.ingress[].ports[].protocol must default to TCP -- absent protocol \
             crashes the vendored kube-network-policies engine on the first evaluated packet"
        );
    }

    /// A NetworkPolicy port rule with an explicit protocol must not be overwritten.
    ///
    /// A UDP rule silently rewritten to TCP would stop matching UDP traffic, breaking the
    /// policy it was written to enforce.
    #[test]
    fn network_policy_port_existing_protocol_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "networking.k8s.io/v1",
            "kind": "NetworkPolicy",
            "metadata": {"name": "np", "namespace": "default"},
            "spec": {
                "podSelector": {},
                "egress": [{"ports": [{"port": 53, "protocol": "UDP"}]}]
            }
        });

        apply_defaults("networking.k8s.io", "networkpolicies", &mut obj);

        assert_eq!(
            obj["spec"]["egress"][0]["ports"][0]["protocol"], "UDP",
            "an explicit UDP protocol must survive defaulting -- overwriting it to TCP \
             would silently stop the policy from matching the UDP traffic it targets"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: Pod spec podCertificate maxExpirationSeconds bounds
    // ---------------------------------------------------------------------------

    fn pod_with_pod_certificate_max_expiration(seconds: i64) -> serde_json::Value {
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default"},
            "spec": {
                "containers": [{"name": "c", "image": "busybox"}],
                "volumes": [{
                    "name": "certs",
                    "projected": {
                        "sources": [{
                            "podCertificate": {
                                "signerName": "example.com/signer",
                                "keyType": "ED25519",
                                "maxExpirationSeconds": seconds,
                                "credentialBundlePath": "bundle.pem"
                            }
                        }]
                    }
                }]
            }
        })
    }

    /// Conformance `[sig-auth] ... should fail pod startup when MaxExpirationSeconds is
    /// less than minimum (1h)` creates a Pod with `maxExpirationSeconds: 3599` and expects
    /// Pod CREATE itself to fail with an error containing "maxExpirationSeconds must be >=
    /// 3600" -- upstream enforces this at the Pod spec level, not just later on the
    /// PodCertificateRequest kubelet derives from it. Without this check u7s accepts the
    /// Pod and the invalid request only surfaces (if ever) deep inside a signer.
    #[test]
    fn pod_certificate_max_expiration_below_minimum_rejected() {
        let obj = pod_with_pod_certificate_max_expiration(3599);
        let result = validate_pod_certificate_projections(&obj);
        assert!(
            result.is_err(),
            "maxExpirationSeconds below the 3600s minimum must be rejected"
        );
        assert!(
            result
                .unwrap_err()
                .contains("maxExpirationSeconds must be >= 3600"),
            "error message must match upstream's exact wording, which conformance asserts on"
        );
    }

    /// Same bound, upper end: `should fail pod startup when MaxExpirationSeconds exceeds
    /// maximum (91d)` uses `91*24*60*60 + 1` seconds and expects the same CREATE-time
    /// rejection, with the message naming the signer-appropriate ceiling (91 days for a
    /// non-kubernetes.io signer).
    #[test]
    fn pod_certificate_max_expiration_above_maximum_rejected() {
        let obj = pod_with_pod_certificate_max_expiration(91 * 24 * 60 * 60 + 1);
        let result = validate_pod_certificate_projections(&obj);
        assert!(
            result.is_err(),
            "maxExpirationSeconds above the 91-day maximum must be rejected"
        );
        assert!(
            result
                .unwrap_err()
                .contains("maxExpirationSeconds must be <= 7862400"),
            "error message must name the exact upstream ceiling (91 days in seconds)"
        );
    }

    /// A `kubernetes.io`-namespaced signer is held to a tighter 24h ceiling than the
    /// generic 91-day one -- a request for 25h must be rejected even though it would be
    /// fine for any other signer, mirroring upstream's `IsKubernetesSignerName` branch.
    #[test]
    fn pod_certificate_max_expiration_kubernetes_signer_uses_24h_ceiling() {
        let mut obj = pod_with_pod_certificate_max_expiration(25 * 60 * 60);
        obj["spec"]["volumes"][0]["projected"]["sources"][0]["podCertificate"]["signerName"] =
            serde_json::Value::String("kubernetes.io/kube-apiserver-client".to_string());
        let result = validate_pod_certificate_projections(&obj);
        assert!(
            result.is_err(),
            "a kubernetes.io signer must reject a 25h request -- its ceiling is 24h, not 91d"
        );
        assert!(
            result.unwrap_err().contains("maxExpirationSeconds must be <= 86400"),
            "error must cite the Kubernetes-signer ceiling (24h in seconds), not the generic 91d one"
        );
    }

    /// A value within bounds (1 hour, the exact minimum) must pass -- the boundary itself
    /// is valid, only values strictly below it are rejected.
    #[test]
    fn pod_certificate_max_expiration_at_minimum_boundary_passes() {
        let obj = pod_with_pod_certificate_max_expiration(3600);
        assert!(
            validate_pod_certificate_projections(&obj).is_ok(),
            "exactly 3600 seconds (the minimum) must be accepted, not rejected"
        );
    }

    /// A Pod with no podCertificate projected source at all (the overwhelming common case)
    /// must never be affected by this check.
    #[test]
    fn pod_without_pod_certificate_volume_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default"},
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}
        });
        assert!(
            validate_pod_certificate_projections(&obj).is_ok(),
            "a Pod with no volumes at all must not be rejected by podCertificate bounds checking"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: Lease spec.leaseTransitions defaulting
    // ---------------------------------------------------------------------------

    /// A Lease created without spec.leaseTransitions must have it defaulted to 0.
    ///
    /// Real Kubernetes uses *int32 for this field (pointer-to-zero). The Lease
    /// conformance test reads it back and expects 0; without this default the field
    /// is null and the test fails with "unexpected leaseTransitions: <nil>".
    /// Reverting default_lease makes this test fail.
    #[test]
    fn lease_transitions_defaults_to_zero() {
        let mut obj = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "my-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node1", "leaseDurationSeconds": 40 }
        });

        apply_defaults("coordination.k8s.io", "leases", &mut obj);

        assert_eq!(
            obj["spec"]["leaseTransitions"],
            serde_json::Value::Number(0.into()),
            "spec.leaseTransitions must default to 0 — the Lease conformance test \
             reads it back and fails when the field is null"
        );
    }

    /// An existing spec.leaseTransitions must not be overwritten.
    ///
    /// A Lease that has been renewed multiple times carries a non-zero
    /// leaseTransitions count. Overwriting it to 0 would break holder-identity
    /// tracking used by the node lease controller.
    #[test]
    fn lease_transitions_existing_value_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "my-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node1", "leaseDurationSeconds": 40, "leaseTransitions": 5 }
        });

        apply_defaults("coordination.k8s.io", "leases", &mut obj);

        assert_eq!(
            obj["spec"]["leaseTransitions"],
            serde_json::Value::Number(5.into()),
            "existing spec.leaseTransitions must not be overwritten — \
             resetting the transition count breaks holder-identity tracking"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: RoleBinding/ClusterRoleBinding roleRef.apiGroup defaulting
    // ---------------------------------------------------------------------------

    /// A RoleBinding created with `roleRef.apiGroup: ""` (as the upstream aggregator
    /// conformance test's RoleBinding object literally does, relying on server-side
    /// defaulting) must have apiGroup defaulted to "rbac.authorization.k8s.io".
    ///
    /// Without this, the stored roleRef.apiGroup stays "", and the RBAC engine's
    /// resolve_role_rules — which requires an exact "rbac.authorization.k8s.io" match —
    /// silently resolves to zero rules. The binding then grants nothing no matter how
    /// long it has existed, which is exactly why the sample-apiserver's
    /// extension-apiserver-authentication-reader RoleBinding never took effect and its
    /// pod crash-looped for the whole conformance test timeout.
    #[test]
    fn rolebinding_empty_role_ref_api_group_defaults_to_rbac_group() {
        let mut obj = serde_json::json!({
            "metadata": { "name": "wardler-auth-reader", "namespace": "kube-system" },
            "subjects": [{ "kind": "ServiceAccount", "name": "default", "namespace": "aggregator-1" }],
            "roleRef": { "apiGroup": "", "kind": "Role", "name": "extension-apiserver-authentication-reader" }
        });

        apply_defaults("rbac.authorization.k8s.io", "rolebindings", &mut obj);

        assert_eq!(
            obj["roleRef"]["apiGroup"], "rbac.authorization.k8s.io",
            "empty roleRef.apiGroup must default to \"rbac.authorization.k8s.io\" — \
             leaving it empty means the RBAC engine treats the binding as referencing no \
             role at all, denying access forever regardless of RoleBinding timing"
        );
    }

    /// A ClusterRoleBinding with `roleRef.apiGroup` absent entirely (not present in the
    /// JSON body at all, not merely empty) must also get the default applied.
    #[test]
    fn clusterrolebinding_missing_role_ref_api_group_defaults_to_rbac_group() {
        let mut obj = serde_json::json!({
            "metadata": { "name": "wardler-auth-delegator" },
            "subjects": [{ "kind": "ServiceAccount", "name": "sample-apiserver", "namespace": "aggregator-1" }],
            "roleRef": { "kind": "ClusterRole", "name": "system:auth-delegator" }
        });

        apply_defaults("rbac.authorization.k8s.io", "clusterrolebindings", &mut obj);

        assert_eq!(
            obj["roleRef"]["apiGroup"], "rbac.authorization.k8s.io",
            "absent roleRef.apiGroup must default to \"rbac.authorization.k8s.io\", \
             matching real Kubernetes' SetDefaults_ClusterRoleBinding"
        );
    }

    /// An explicit, correct roleRef.apiGroup must not be overwritten.
    #[test]
    fn rolebinding_explicit_role_ref_api_group_preserved() {
        let mut obj = serde_json::json!({
            "metadata": { "name": "custom-binding", "namespace": "default" },
            "roleRef": { "apiGroup": "rbac.authorization.k8s.io", "kind": "Role", "name": "custom-role" }
        });

        apply_defaults("rbac.authorization.k8s.io", "rolebindings", &mut obj);

        assert_eq!(
            obj["roleRef"]["apiGroup"], "rbac.authorization.k8s.io",
            "an already-correct roleRef.apiGroup must be preserved unchanged"
        );
    }

    /// A non-RBAC-group resource with a similarly-shaped `roleRef.apiGroup` field must
    /// not be touched — the defaulting must be scoped to rolebindings/clusterrolebindings.
    #[test]
    fn non_rbac_resource_role_ref_untouched() {
        let mut obj = serde_json::json!({
            "roleRef": { "apiGroup": "" }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["roleRef"]["apiGroup"], "",
            "defaulting must only apply to rbac.authorization.k8s.io rolebindings/\
             clusterrolebindings, not incidentally-similar fields on other resources"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: Job/CronJob defaulting and pod template labels
    // ---------------------------------------------------------------------------

    /// A Job with no spec.template.metadata.labels must have them defaulted to {}.
    ///
    /// KCM's job_controller merges "job-name" and "job-uid" into spec.template.metadata.labels
    /// at job_controller.go:1067. If the map is nil (null in JSON) it panics with a nil pointer
    /// dereference, killing the entire KCM process — so no default ServiceAccounts are created
    /// in any subsequent test namespace, causing 168 cascading [BeforeEach] failures.
    #[test]
    fn job_pod_template_labels_defaults_to_empty_map() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": {
                    "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
                }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"],
            serde_json::json!({}),
            "spec.template.metadata.labels must default to {{}} — nil map panics KCM \
             job_controller at job_controller.go:1067, killing the entire KCM process"
        );
    }

    /// A Job must have spec.backoffLimit defaulted to 6.
    ///
    /// Kubernetes default is 6 retries before marking the Job as failed. Without this
    /// default, the field is null and clients reading it get nil instead of the expected integer.
    #[test]
    fn job_backoff_limit_defaults_to_6() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": { "spec": { "containers": [] } }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["backoffLimit"],
            serde_json::Value::Number(6.into()),
            "spec.backoffLimit must default to 6 — Kubernetes default for job retry limit"
        );
    }

    /// A per-index Job with no explicit backoffLimit must be effectively unbounded overall;
    /// stamping 6 would fail the whole Job after 7 total failures across indexes, even though
    /// each index has its own retry budget.
    #[test]
    fn job_with_backoff_limit_per_index_does_not_cap_total_failures_at_6() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "completionMode": "Indexed",
                "completions": 3,
                "backoffLimitPerIndex": 1,
                "template": { "spec": { "containers": [] } }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["backoffLimit"],
            i32::MAX,
            "backoffLimit must default to MaxInt32 when backoffLimitPerIndex is set"
        );
        assert_eq!(obj["spec"]["backoffLimitPerIndex"], 1);
    }

    /// A Job must have spec.parallelism defaulted to 1.
    #[test]
    fn job_parallelism_defaults_to_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": { "spec": { "containers": [] } }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["parallelism"],
            serde_json::Value::Number(1.into()),
            "spec.parallelism must default to 1"
        );
    }

    fn defaulted_job(spec: serde_json::Value) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": spec,
        });
        obj["spec"]["template"] =
            serde_json::json!({ "spec": { "restartPolicy": "Never", "containers": [] } });
        apply_defaults("batch", "jobs", &mut obj);
        obj
    }

    /// A bare Job is a single-pod Job; leaving completions nil makes it a work-queue Job
    /// that never reports Complete on its own.
    #[test]
    fn job_without_completions_or_parallelism_defaults_both_to_1() {
        let obj = defaulted_job(serde_json::json!({}));
        assert_eq!(obj["spec"]["completions"], 1);
        assert_eq!(obj["spec"]["parallelism"], 1);
    }

    /// Setting only parallelism is the work-queue pattern: completions must stay nil.
    #[test]
    fn job_with_only_parallelism_keeps_completions_unset() {
        let obj = defaulted_job(serde_json::json!({ "parallelism": 3 }));
        assert!(
            obj["spec"]["completions"].is_null(),
            "work-queue Job must not gain completions"
        );
        assert_eq!(obj["spec"]["parallelism"], 3);
    }

    /// Setting only completions defaults parallelism to 1, not to completions.
    #[test]
    fn job_with_only_completions_defaults_parallelism_to_1() {
        let obj = defaulted_job(serde_json::json!({ "completions": 5 }));
        assert_eq!(obj["spec"]["completions"], 5);
        assert_eq!(obj["spec"]["parallelism"], 1);
    }

    /// completionMode, suspend and manualSelector default so `kubectl get job -o yaml` matches
    /// upstream and clients/controllers never see nil where upstream guarantees a value.
    #[test]
    fn job_defaults_completion_mode_suspend_and_manual_selector() {
        let obj = defaulted_job(serde_json::json!({}));
        assert_eq!(obj["spec"]["completionMode"], "NonIndexed");
        assert_eq!(obj["spec"]["suspend"], false);
        assert_eq!(obj["spec"]["manualSelector"], false);
    }

    /// An explicit suspend=true must survive defaulting or a suspended Job would start pods.
    #[test]
    fn job_defaulting_keeps_explicit_suspend_and_completion_mode() {
        let obj = defaulted_job(serde_json::json!({
            "suspend": true, "completionMode": "Indexed", "completions": 2
        }));
        assert_eq!(obj["spec"]["suspend"], true);
        assert_eq!(obj["spec"]["completionMode"], "Indexed");
    }

    /// With a podFailurePolicy, pods must be replaced only once Failed so failure-policy
    /// rules see the final pod status; without one, replacement is eager.
    #[test]
    fn job_pod_replacement_policy_depends_on_pod_failure_policy() {
        let plain = defaulted_job(serde_json::json!({}));
        assert_eq!(plain["spec"]["podReplacementPolicy"], "TerminatingOrFailed");
        let with_policy = defaulted_job(serde_json::json!({
            "podFailurePolicy": { "rules": [{ "action": "Ignore", "onExitCodes": { "operator": "In", "values": [1] } }] }
        }));
        assert_eq!(with_policy["spec"]["podReplacementPolicy"], "Failed");
        let explicit = defaulted_job(serde_json::json!({ "podReplacementPolicy": "Failed" }));
        assert_eq!(explicit["spec"]["podReplacementPolicy"], "Failed");
    }

    /// onPodConditions patterns without a status mean "True" upstream; a nil status would
    /// make the rule never match.
    #[test]
    fn job_pod_failure_policy_condition_status_defaults_to_true() {
        let obj = defaulted_job(serde_json::json!({
            "podFailurePolicy": { "rules": [
                { "action": "Ignore", "onPodConditions": [{ "type": "DisruptionTarget" }, { "type": "X", "status": "False" }] }
            ] }
        }));
        let pats = &obj["spec"]["podFailurePolicy"]["rules"][0]["onPodConditions"];
        assert_eq!(pats[0]["status"], "True");
        assert_eq!(pats[1]["status"], "False");
    }

    /// Upstream copies the pod template labels onto a Job that has none, so
    /// `kubectl get job -l` finds it.
    #[test]
    fn job_without_labels_inherits_pod_template_labels() {
        let tmpl = serde_json::json!({
            "metadata": { "labels": { "app": "x" } }, "spec": { "containers": [] }
        });
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": { "template": tmpl }
        });
        apply_defaults("batch", "jobs", &mut obj);
        assert_eq!(obj["metadata"]["labels"]["app"], "x");

        let mut own = serde_json::json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": { "name": "test", "namespace": "default", "labels": { "mine": "1" } },
            "spec": { "template": tmpl }
        });
        apply_defaults("batch", "jobs", &mut own);
        assert!(
            own["metadata"]["labels"]["app"].is_null(),
            "existing Job labels must win"
        );
    }

    fn job_validation(spec: serde_json::Value) -> Result<(), String> {
        let obj = defaulted_job(spec);
        let errs = super::super::job_validation::validate_job(&obj);
        if errs.is_empty() {
            Ok(())
        } else {
            Err(errs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", "))
        }
    }

    /// backoffLimitPerIndex without Indexed mode would be silently ignored by the controller.
    #[test]
    fn job_backoff_limit_per_index_requires_indexed_mode() {
        let err = job_validation(serde_json::json!({ "backoffLimitPerIndex": 1 })).unwrap_err();
        assert!(
            err.contains("spec.backoffLimitPerIndex")
                && err.contains("requires indexed completion mode"),
            "{err}"
        );
        let err = job_validation(serde_json::json!({
            "completionMode": "NonIndexed", "backoffLimitPerIndex": 1, "maxFailedIndexes": 1
        }))
        .unwrap_err();
        assert!(err.contains("requires indexed completion mode"), "{err}");
        assert!(job_validation(serde_json::json!({
            "completionMode": "Indexed", "completions": 3, "backoffLimitPerIndex": 1
        }))
        .is_ok());
    }

    #[test]
    fn job_indexed_mode_requires_completions_and_bounded_parallelism() {
        let err =
            job_validation(serde_json::json!({ "completionMode": "Indexed", "parallelism": 2 }))
                .unwrap_err();
        assert!(err.contains("spec.completions: Required value"), "{err}");
        let err = job_validation(serde_json::json!({
            "completionMode": "Indexed", "completions": 5, "parallelism": 100001
        }))
        .unwrap_err();
        assert!(err.contains("spec.parallelism"), "{err}");
    }

    #[test]
    fn job_max_failed_indexes_rules() {
        let err = job_validation(serde_json::json!({
            "completionMode": "Indexed", "completions": 3, "maxFailedIndexes": 1
        }))
        .unwrap_err();
        assert!(
            err.contains("backoffLimitPerIndex: Required value"),
            "{err}"
        );
        let err = job_validation(serde_json::json!({
            "completionMode": "Indexed", "completions": 3, "backoffLimitPerIndex": 1, "maxFailedIndexes": 4
        }))
        .unwrap_err();
        assert!(err.contains("less than or equal to completions"), "{err}");
        let err = job_validation(serde_json::json!({
            "completionMode": "Indexed", "completions": 100001, "backoffLimitPerIndex": 1
        }))
        .unwrap_err();
        assert!(
            err.contains("spec.maxFailedIndexes: Required value"),
            "{err}"
        );
    }

    #[test]
    fn job_rejects_negative_counters_and_unknown_completion_mode() {
        for field in [
            "parallelism",
            "completions",
            "backoffLimit",
            "activeDeadlineSeconds",
        ] {
            let err = job_validation(serde_json::json!({ field: -1 })).unwrap_err();
            assert!(
                err.starts_with(&format!("spec.{field}: Invalid value: -1")),
                "{err}"
            );
        }
        let err = job_validation(serde_json::json!({ "completionMode": "Bogus" })).unwrap_err();
        assert!(
            err.contains("spec.completionMode: Unsupported value"),
            "{err}"
        );
    }

    #[test]
    fn job_pod_replacement_policy_validation() {
        let err =
            job_validation(serde_json::json!({ "podReplacementPolicy": "Nope" })).unwrap_err();
        assert!(err.contains("spec.podReplacementPolicy"), "{err}");
        let err = job_validation(serde_json::json!({
            "podReplacementPolicy": "TerminatingOrFailed",
            "podFailurePolicy": { "rules": [{ "action": "Ignore", "onExitCodes": { "operator": "In", "values": [1] } }] }
        }))
        .unwrap_err();
        assert!(err.contains("supported values: \"Failed\""), "{err}");
    }

    /// A manualSelector Job without a selector would match no pods and orphan its own.
    #[test]
    fn job_manual_selector_requires_selector() {
        let err = job_validation(serde_json::json!({ "manualSelector": true })).unwrap_err();
        assert!(err.contains("spec.selector: Required value"), "{err}");
    }

    /// Existing Job spec fields must not be overwritten (idempotency).
    #[test]
    fn job_existing_spec_fields_not_overwritten() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "backoffLimit": 3,
                "parallelism": 4,
                "template": {
                    "metadata": { "labels": { "app": "my-job" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["backoffLimit"],
            serde_json::Value::Number(3.into()),
            "existing spec.backoffLimit must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["parallelism"],
            serde_json::Value::Number(4.into()),
            "existing spec.parallelism must not be overwritten"
        );
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"],
            serde_json::json!({ "app": "my-job" }),
            "existing template labels must not be overwritten"
        );
    }

    /// A Job must have spec.template.spec.enableServiceLinks defaulted to true.
    ///
    /// Pod spec enableServiceLinks defaults to true in upstream Kubernetes. Without this
    /// default, conformance tests reading pod.spec.enableServiceLinks get nil instead of true.
    #[test]
    fn job_pod_template_enable_service_links_defaults_to_true() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "template": { "spec": { "containers": [] } }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["template"]["spec"]["enableServiceLinks"],
            serde_json::Value::Bool(true),
            "spec.template.spec.enableServiceLinks must default to true — \
             conformance tests read this field and fail when it is nil"
        );
    }

    /// A Job must get metadata.generation=1 set by apply_defaults.
    ///
    /// KCM's job controller uses generation to gate reconciliation; null generation
    /// means the job is never reconciled and pods are never scheduled.
    #[test]
    fn job_create_sets_generation_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": { "template": { "spec": { "containers": [] } } }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "metadata.generation must be 1 on Job create — KCM job controller skips \
             Jobs with null generation, causing pods to never be scheduled"
        );
    }

    /// A CronJob must have its nested pod template labels defaulted to {}.
    ///
    /// CronJobs create Jobs whose pod template is nested at
    /// spec.jobTemplate.spec.template. Without labels defaulted here, KCM's
    /// job_controller nil-panics when merging job-name/job-uid labels.
    #[test]
    fn cronjob_pod_template_labels_defaults_to_empty_map() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "schedule": "* * * * *",
                "jobTemplate": {
                    "spec": {
                        "template": {
                            "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
                        }
                    }
                }
            }
        });

        apply_defaults("batch", "cronjobs", &mut obj);

        assert_eq!(
            obj["spec"]["jobTemplate"]["spec"]["template"]["metadata"]["labels"],
            serde_json::json!({}),
            "spec.jobTemplate.spec.template.metadata.labels must default to {{}} — \
             KCM job_controller nil-panics on a null labels map when the CronJob spawns a Job"
        );
    }

    /// A CronJob must get metadata.generation=1 set by apply_defaults.
    #[test]
    fn cronjob_create_sets_generation_1() {
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "schedule": "* * * * *",
                "jobTemplate": { "spec": { "template": { "spec": { "containers": [] } } } }
            }
        });

        apply_defaults("batch", "cronjobs", &mut obj);

        assert_eq!(
            obj["metadata"]["generation"], 1,
            "metadata.generation must be 1 on CronJob create — KCM cronjob controller \
             skips CronJobs with null generation"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: Job selector + controller-uid/job-name label generation
    // ---------------------------------------------------------------------------

    /// A Job without spec.selector and without manualSelector must get auto-generated
    /// selector and controller-uid/job-name labels injected into the pod template.
    ///
    /// KCM's RealPodControl.createPods returns "unable to create pods, no labels" when
    /// len(pod.Labels) == 0. The pod is built from job.spec.template.metadata.labels.
    /// Without the selector/label generation step (upstream generateSelector in
    /// pkg/registry/batch/job/strategy.go), every Job conformance test times out because
    /// KCM never creates pods. This test MUST FAIL if the uid-guarded generation block in
    /// default_job is removed.
    #[test]
    fn job_without_selector_gets_generated_selector_and_labels() {
        let uid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let name = "my-job";
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": name, "namespace": "default", "uid": uid },
            "spec": {
                "template": {
                    "spec": { "containers": [{ "name": "c", "image": "busybox" }] }
                }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"]["batch.kubernetes.io/controller-uid"],
            uid,
            "batch.kubernetes.io/controller-uid label must be injected into pod template — \
             KCM RealPodControl.createPods errors 'unable to create pods, no labels' when \
             this label is absent, so Job pods are never created and every Job conformance test times out"
        );
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"]["batch.kubernetes.io/job-name"], name,
            "batch.kubernetes.io/job-name label must be injected into pod template — \
             KCM uses this label to identify pods belonging to the Job"
        );
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"]["controller-uid"],
            uid,
            "legacy controller-uid label must be injected for compatibility with older KCM versions"
        );
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"]["job-name"], name,
            "legacy job-name label must be injected for compatibility with older KCM versions"
        );
        assert_eq!(
            obj["spec"]["selector"]["matchLabels"]["batch.kubernetes.io/controller-uid"], uid,
            "spec.selector.matchLabels must contain batch.kubernetes.io/controller-uid — \
             without the selector, KCM cannot identify which pods belong to the Job"
        );
    }

    /// A Job with manualSelector: true must NOT have selector or labels auto-generated.
    ///
    /// When manualSelector is true the user owns the selector and label set.
    /// Overwriting them would cause the Job controller to match the wrong pods.
    #[test]
    fn job_with_manual_selector_does_not_get_generated_labels() {
        let uid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "my-job", "namespace": "default", "uid": uid },
            "spec": {
                "manualSelector": true,
                "selector": { "matchLabels": { "custom": "label" } },
                "template": {
                    "metadata": { "labels": { "custom": "label" } },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert!(
            obj["spec"]["template"]["metadata"]["labels"]["batch.kubernetes.io/controller-uid"]
                .is_null(),
            "batch.kubernetes.io/controller-uid must NOT be injected when manualSelector=true — \
             user owns the selector and label set; overwriting breaks pod ownership"
        );
        assert_eq!(
            obj["spec"]["selector"],
            serde_json::json!({ "matchLabels": { "custom": "label" } }),
            "existing spec.selector must be preserved when manualSelector=true"
        );
    }

    /// A Job that already has spec.selector set must not have it overwritten.
    ///
    /// apply_defaults is called on GET/LIST/WATCH paths in addition to create.
    /// A Job that was already stored with the generated selector must not have
    /// the selector or labels regenerated on subsequent reads (idempotency).
    #[test]
    fn job_with_existing_selector_is_not_modified() {
        let uid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "my-job", "namespace": "default", "uid": uid },
            "spec": {
                "selector": { "matchLabels": { "batch.kubernetes.io/controller-uid": uid } },
                "template": {
                    "metadata": {
                        "labels": {
                            "batch.kubernetes.io/controller-uid": uid,
                            "batch.kubernetes.io/job-name": "my-job"
                        }
                    },
                    "spec": { "containers": [] }
                }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["selector"]["matchLabels"]["batch.kubernetes.io/controller-uid"], uid,
            "existing spec.selector must be preserved — apply_defaults is idempotent on \
             GET/LIST paths; overwriting would corrupt already-stored Jobs"
        );
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"]["batch.kubernetes.io/controller-uid"],
            uid,
            "existing controller-uid label must not be overwritten on re-apply"
        );
    }

    /// A webhook configuration without matchConditions must still be accepted.
    #[test]
    fn webhook_configuration_without_match_conditions_passes_validation() {
        let obj = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "test"},
            "webhooks": [{
                "name": "test.example.com",
                "clientConfig": {"url": "https://example.com/webhook"}
            }]
        });
        let result = validate_resource(
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
            &obj,
        );
        assert!(
            result.is_ok(),
            "ValidatingWebhookConfiguration without matchConditions must pass validation"
        );
    }

    // ---------------------------------------------------------------------------
    // HorizontalPodAutoscaler behavior defaulting
    // ---------------------------------------------------------------------------

    /// An HPA with no spec.behavior at all must be left untouched.
    ///
    /// Upstream only runs behavior defaulting when spec.behavior is non-nil; if u7s
    /// invented a spec.behavior block for every HPA it would diverge from what most
    /// HPAs (which never set behavior) actually look like on real Kubernetes.
    #[test]
    fn hpa_without_behavior_is_untouched() {
        let mut obj = serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "scaleTargetRef": { "kind": "Deployment", "name": "consumer" },
                "minReplicas": 10,
                "maxReplicas": 12
            }
        });
        let original = obj.clone();

        apply_defaults("autoscaling", "horizontalpodautoscalers", &mut obj);

        assert_eq!(
            obj, original,
            "spec.behavior must not be invented out of thin air when the caller never set it"
        );
    }

    /// An HPA with an empty scaleUp object must be fully defaulted.
    ///
    /// empty scaleUp must be fully defaulted or vendored kcm nil-derefs at
    /// horizontal.go:1213 (kubernetes/kubernetes#107038 reproduces).
    #[test]
    fn hpa_empty_scale_up_gets_fully_defaulted() {
        let mut obj = serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "scaleTargetRef": { "kind": "Deployment", "name": "consumer" },
                "minReplicas": 10,
                "maxReplicas": 12,
                "behavior": { "scaleUp": {} }
            }
        });

        apply_defaults("autoscaling", "horizontalpodautoscalers", &mut obj);

        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["stabilizationWindowSeconds"], 0,
            "empty scaleUp must be fully defaulted or vendored kcm nil-derefs at \
             horizontal.go:1213 (kubernetes/kubernetes#107038 reproduces)"
        );
        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["selectPolicy"], "Max",
            "empty scaleUp must be fully defaulted or vendored kcm nil-derefs at \
             horizontal.go:1213 (kubernetes/kubernetes#107038 reproduces)"
        );
        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["policies"],
            serde_json::json!([
                { "type": "Pods", "value": 4, "periodSeconds": 15 },
                { "type": "Percent", "value": 100, "periodSeconds": 15 }
            ]),
            "empty scaleUp must be fully defaulted or vendored kcm nil-derefs at \
             horizontal.go:1213 (kubernetes/kubernetes#107038 reproduces)"
        );
    }

    /// An HPA with scaleUp = {tolerance: "20m"} (the exact shape the failing
    /// HPAConfigurableTolerance e2e test constructs) must get tolerance preserved and
    /// every other scaleUp field defaulted.
    ///
    /// Defaulting must be per-field, not object-level: a caller who sets only one field
    /// (tolerance) must not lose the field-level default for stabilizationWindowSeconds
    /// that this whole fix exists to guarantee.
    #[test]
    fn hpa_scale_up_with_only_tolerance_set_keeps_tolerance_and_defaults_rest() {
        let mut obj = serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "scaleTargetRef": { "kind": "Deployment", "name": "consumer" },
                "minReplicas": 10,
                "maxReplicas": 12,
                "behavior": { "scaleUp": { "tolerance": "20m" } }
            }
        });

        apply_defaults("autoscaling", "horizontalpodautoscalers", &mut obj);

        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["tolerance"], "20m",
            "caller-set tolerance must survive defaulting — overwriting it would silently \
             change the e2e test's requested scale-up tolerance"
        );
        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["stabilizationWindowSeconds"], 0,
            "stabilizationWindowSeconds must still be defaulted per-field even though the \
             caller only set tolerance — this exact shape is what crashed kcm at \
             horizontal.go:1213"
        );
        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["selectPolicy"], "Max",
            "selectPolicy must be defaulted per-field alongside tolerance"
        );
    }

    /// An HPA with an empty scaleDown object must get selectPolicy/policies defaulted,
    /// but stabilizationWindowSeconds must stay absent.
    ///
    /// Upstream intentionally never defaults scaleDown.stabilizationWindowSeconds at the
    /// apiserver ("we cannot rewrite the command line option from here") — kcm defaults it
    /// itself at reconcile time. If u7s defaulted it here too, that value would silently
    /// override whatever --horizontal-pod-autoscaler-downscale-stabilization flag kcm was
    /// started with.
    #[test]
    fn hpa_empty_scale_down_defaults_policy_but_not_stabilization_window() {
        let mut obj = serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "scaleTargetRef": { "kind": "Deployment", "name": "consumer" },
                "minReplicas": 10,
                "maxReplicas": 12,
                "behavior": { "scaleDown": {} }
            }
        });

        apply_defaults("autoscaling", "horizontalpodautoscalers", &mut obj);

        assert_eq!(
            obj["spec"]["behavior"]["scaleDown"]["selectPolicy"], "Max",
            "empty scaleDown must get selectPolicy defaulted, matching upstream \
             defaultHPAScaleDownRules"
        );
        assert_eq!(
            obj["spec"]["behavior"]["scaleDown"]["policies"],
            serde_json::json!([{ "type": "Percent", "value": 100, "periodSeconds": 15 }]),
            "empty scaleDown must get the default Percent policy, matching upstream \
             defaultHPAScaleDownRules"
        );
        assert!(
            obj["spec"]["behavior"]["scaleDown"]["stabilizationWindowSeconds"].is_null(),
            "scaleDown.stabilizationWindowSeconds must stay absent — upstream leaves it \
             for kcm's own maybeInitScaleDownStabilizationWindow runtime default, and \
             defaulting it here would silently override the --horizontal-pod-autoscaler- \
             downscale-stabilization flag kcm was started with"
        );
    }

    /// A caller-set scaleUp.stabilizationWindowSeconds must survive a second apply_defaults
    /// call unchanged.
    ///
    /// apply_defaults runs on every write (create AND update). If re-running it clobbered
    /// an already-defaulted or caller-set value back to the default, a user's explicit
    /// stabilization window would silently reset to 0 on the very next PATCH/PUT.
    #[test]
    fn hpa_scale_up_stabilization_window_survives_second_apply_defaults_call() {
        let mut obj = serde_json::json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": { "name": "test", "namespace": "default" },
            "spec": {
                "scaleTargetRef": { "kind": "Deployment", "name": "consumer" },
                "minReplicas": 10,
                "maxReplicas": 12,
                "behavior": { "scaleUp": { "stabilizationWindowSeconds": 60 } }
            }
        });

        apply_defaults("autoscaling", "horizontalpodautoscalers", &mut obj);
        apply_defaults("autoscaling", "horizontalpodautoscalers", &mut obj);

        assert_eq!(
            obj["spec"]["behavior"]["scaleUp"]["stabilizationWindowSeconds"], 60,
            "caller-set stabilizationWindowSeconds must not be overwritten on a repeat \
             apply_defaults call (e.g. a subsequent update) — that would silently reset a \
             user's explicit scale-up stabilization window back to 0"
        );
    }

    /// A LimitRange item that sets only `max.cpu` is a common minimal-governance pattern
    /// (cap CPU without also restating a default). Upstream chains `default <- max` and
    /// then `defaultRequest <- default`, so both a limit and a request get injected into
    /// pods that omit resources. Without this chain, u7s injects nothing and silently
    /// defeats the operator's governance intent.
    #[test]
    fn limitrange_only_max_chains_default_and_default_request() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "LimitRange",
            "metadata": { "name": "cpu-cap", "namespace": "default" },
            "spec": { "limits": [{ "type": "Container", "max": { "cpu": "1" } }] }
        });

        apply_defaults("", "limitranges", &mut obj);

        assert_eq!(
            obj["spec"]["limits"][0]["default"]["cpu"],
            serde_json::json!("1"),
            "default.cpu must be backfilled from max.cpu when default is unset"
        );
        assert_eq!(
            obj["spec"]["limits"][0]["defaultRequest"]["cpu"],
            serde_json::json!("1"),
            "defaultRequest.cpu must chain from the just-filled default.cpu"
        );
    }

    /// A LimitRange item that sets only `min.memory` must backfill `defaultRequest.memory`
    /// from `min` (request only — there is no `max` to derive a limit from). Confirms the
    /// third step of the chain runs independently of the first two.
    #[test]
    fn limitrange_only_min_backfills_default_request_not_limit() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "LimitRange",
            "metadata": { "name": "mem-floor", "namespace": "default" },
            "spec": { "limits": [{ "type": "Container", "min": { "memory": "64Mi" } }] }
        });

        apply_defaults("", "limitranges", &mut obj);

        assert_eq!(
            obj["spec"]["limits"][0]["defaultRequest"]["memory"],
            serde_json::json!("64Mi"),
            "defaultRequest.memory must be backfilled from min.memory when no default/max exists"
        );
        assert!(
            obj["spec"]["limits"][0]["default"]
                .as_object()
                .is_some_and(|m| !m.contains_key("memory")),
            "default.memory must NOT be set — min only floors requests, it never implies a limit"
        );
    }

    /// Explicit `default`/`defaultRequest` values must never be overwritten by the max/min
    /// chain — an operator who states both an explicit default and a max expects the
    /// explicit default to win, matching upstream's `if _, exists := ...; !exists` guard.
    #[test]
    fn limitrange_explicit_default_not_overwritten_by_max() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "LimitRange",
            "metadata": { "name": "explicit", "namespace": "default" },
            "spec": { "limits": [{
                "type": "Container",
                "default": { "cpu": "200m" },
                "max": { "cpu": "1" }
            }] }
        });

        apply_defaults("", "limitranges", &mut obj);

        assert_eq!(
            obj["spec"]["limits"][0]["default"]["cpu"],
            serde_json::json!("200m"),
            "explicit default.cpu must not be overwritten by max.cpu"
        );
        assert_eq!(
            obj["spec"]["limits"][0]["defaultRequest"]["cpu"],
            serde_json::json!("200m"),
            "defaultRequest.cpu must chain from the explicit default (200m), not from max (1)"
        );
    }

    /// Non-Container item types (e.g. Pod, PersistentVolumeClaim) have no
    /// default/defaultRequest fields upstream — the chain must only touch Container items.
    #[test]
    fn limitrange_pod_type_item_untouched() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "LimitRange",
            "metadata": { "name": "pod-max", "namespace": "default" },
            "spec": { "limits": [{ "type": "Pod", "max": { "cpu": "2" } }] }
        });

        apply_defaults("", "limitranges", &mut obj);

        assert!(
            obj["spec"]["limits"][0]["default"].is_null(),
            "Pod-type LimitRange items must not gain a default field — only Container items chain"
        );
    }
}

/// Regression tests for the typed-struct migration itself.
///
/// These tests exist independently of the behavioral tests above: they exist to
/// verify the *migration's own safety property* — that fields a `default_X`
/// function does not know about survive a defaulting pass unchanged (the
/// `rest: Value` catch-all). PR #1024 shipped because a
/// Value-tree-based defaulting path had no structural guarantee that an
/// unlisted-but-real field would survive; a struct with a named field for
/// every reasoned-about value and `rest` for everything else makes that class
/// of silent field loss structurally impossible to reintroduce here.
#[cfg(test)]
mod typed_struct_migration_tests {
    use super::*;
    use crate::types::{CsiDriverSpec, HpaBehavior, HpaScalingRules};

    /// CSIDriver defaulting must preserve a spec field this codebase intentionally
    /// does not model (`seLinuxMount`, gated upstream behind an alpha feature flag —
    /// see the doc comment on `default_csidriver`) alongside applying its own defaults.
    /// If `CsiDriverSpec`'s `rest` flatten were removed or misconfigured, this field
    /// would silently vanish on the very first write after create.
    #[test]
    fn csidriver_defaulting_preserves_unmodeled_spec_field() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSIDriver",
            "metadata": { "name": "csi.example.com" },
            "spec": { "seLinuxMount": true }
        });

        apply_defaults("storage.k8s.io", "csidrivers", &mut obj);

        assert_eq!(
            obj["spec"]["seLinuxMount"], true,
            "seLinuxMount is not reasoned about by default_csidriver but must survive \
             the defaulting pass via CsiDriverSpec::rest — losing it would silently \
             disable a field the client explicitly set"
        );
        assert_eq!(
            obj["spec"]["attachRequired"], true,
            "known fields must still be defaulted alongside the passthrough field"
        );
    }

    /// Directly exercises the typed core function (no JSON round-trip) to prove the
    /// struct's own field defaulting logic is correct independent of serde wiring.
    #[test]
    fn csidriver_spec_fields_default_reads_and_writes_round_trip_on_the_struct_itself() {
        let mut spec = CsiDriverSpec::default();
        default_csidriver_spec(&mut spec);

        assert_eq!(spec.attach_required, Some(true));
        assert_eq!(spec.pod_info_on_mount, Some(false));
        assert_eq!(spec.storage_capacity, Some(false));
        assert_eq!(
            spec.fs_group_policy.as_deref(),
            Some("ReadWriteOnceWithFSTypeFSGroupPolicy")
        );
        assert_eq!(
            spec.volume_lifecycle_modes.as_deref(),
            Some(["Persistent".to_string()].as_slice())
        );
        assert_eq!(spec.requires_republish, Some(false));
    }

    /// StorageClass defaulting must preserve top-level fields it never reasons about
    /// (`allowVolumeExpansion`, `mountOptions`, `parameters`) — these sit at the same
    /// level as `reclaimPolicy`/`volumeBindingMode` (StorageClass has no `.spec`
    /// wrapper), so a struct missing its `rest` flatten would drop them entirely.
    #[test]
    fn storageclass_defaulting_preserves_unreasoned_top_level_fields() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "StorageClass",
            "metadata": { "name": "custom-sc" },
            "provisioner": "example.com/driver",
            "allowVolumeExpansion": true,
            "mountOptions": ["debug"],
            "parameters": { "type": "gp3" }
        });

        apply_defaults("storage.k8s.io", "storageclasses", &mut obj);

        assert_eq!(
            obj["reclaimPolicy"], "Delete",
            "reclaimPolicy must still be defaulted"
        );
        assert_eq!(
            obj["allowVolumeExpansion"], true,
            "allowVolumeExpansion must survive — StorageClassFields does not name this field"
        );
        assert_eq!(
            obj["mountOptions"],
            serde_json::json!(["debug"]),
            "mountOptions must survive via StorageClassFields::rest"
        );
        assert_eq!(
            obj["parameters"]["type"], "gp3",
            "parameters must survive via StorageClassFields::rest"
        );
        assert_eq!(
            obj["provisioner"], "example.com/driver",
            "provisioner must survive — it is a top-level field StorageClassFields does not name"
        );
    }

    /// PVC defaulting must preserve spec/status fields it never reasons about
    /// (`storageClassName`, `accessModes`, `capacity`) alongside `status.phase`/
    /// `spec.volumeMode` defaulting.
    #[test]
    fn pvc_defaulting_preserves_unreasoned_spec_and_status_fields() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": { "name": "data", "namespace": "default" },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "storageClassName": "fast-ssd",
                "resources": { "requests": { "storage": "5Gi" } }
            },
            "status": {
                "capacity": { "storage": "5Gi" },
                "accessModes": ["ReadWriteOnce"]
            }
        });

        apply_defaults("", "persistentvolumeclaims", &mut obj);

        assert_eq!(
            obj["status"]["phase"], "Pending",
            "phase must still be defaulted"
        );
        assert_eq!(
            obj["spec"]["volumeMode"], "Filesystem",
            "volumeMode must still be defaulted"
        );
        assert_eq!(
            obj["spec"]["storageClassName"], "fast-ssd",
            "storageClassName must survive — PersistentVolumeSpecFields only names volumeMode"
        );
        assert_eq!(
            obj["spec"]["resources"]["requests"]["storage"], "5Gi",
            "resources must survive via PersistentVolumeSpecFields::rest"
        );
        assert_eq!(
            obj["status"]["capacity"]["storage"], "5Gi",
            "status.capacity must survive via PersistentVolumeStatusFields::rest"
        );
    }

    /// Service defaulting must preserve a spec-level field it never reasons about
    /// (`externalTrafficPolicy`) and a per-port field it never reasons about
    /// (`appProtocol`, `name`) alongside type/sessionAffinity/targetPort/protocol
    /// defaulting.
    #[test]
    fn service_defaulting_preserves_unreasoned_spec_and_port_fields() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": "web", "namespace": "default" },
            "spec": {
                "externalTrafficPolicy": "Local",
                "selector": { "app": "web" },
                "ports": [{ "name": "https", "port": 443, "appProtocol": "https" }]
            }
        });

        apply_defaults("", "services", &mut obj);

        assert_eq!(
            obj["spec"]["type"], "ClusterIP",
            "type must still be defaulted"
        );
        assert_eq!(
            obj["spec"]["externalTrafficPolicy"], "Local",
            "externalTrafficPolicy must survive — ServiceSpec does not name this field"
        );
        assert_eq!(
            obj["spec"]["selector"]["app"], "web",
            "selector must survive via ServiceSpec::rest"
        );
        assert_eq!(
            obj["spec"]["ports"][0]["name"], "https",
            "port name must survive — ServicePort does not name this field"
        );
        assert_eq!(
            obj["spec"]["ports"][0]["appProtocol"], "https",
            "appProtocol must survive via ServicePort::rest"
        );
        assert_eq!(
            obj["spec"]["ports"][0]["targetPort"], 443,
            "targetPort must still be defaulted from port"
        );
    }

    /// Deployment defaulting must preserve spec fields it never reasons about
    /// (`paused`, `minReadySeconds`) and a strategy.rollingUpdate field it never
    /// reasons about, alongside selector/replicas/strategy defaulting.
    #[test]
    fn deployment_defaulting_preserves_unreasoned_spec_and_strategy_fields() {
        let mut obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "web" },
            "spec": {
                "paused": true,
                "minReadySeconds": 5,
                "selector": { "matchLabels": { "app": "web" } },
                "template": {},
                "strategy": { "rollingUpdate": { "maxSurge": 1 } }
            }
        });

        apply_defaults("apps", "deployments", &mut obj);

        assert_eq!(
            obj["spec"]["strategy"]["type"], "RollingUpdate",
            "strategy.type must still default"
        );
        assert_eq!(
            obj["spec"]["paused"], true,
            "paused must survive — DeploymentSpec does not name this field"
        );
        assert_eq!(
            obj["spec"]["minReadySeconds"], 5,
            "minReadySeconds must survive via DeploymentSpec::rest"
        );
        assert_eq!(
            obj["spec"]["strategy"]["rollingUpdate"]["maxSurge"], 1,
            "an explicit maxSurge must not be overwritten by the 25% default"
        );
        assert_eq!(
            obj["spec"]["strategy"]["rollingUpdate"]["maxUnavailable"], "25%",
            "maxUnavailable must still be defaulted per-field, independent of maxSurge"
        );
    }

    /// Job defaulting must preserve pod template fields it never reasons about
    /// (`containers`, `restartPolicy`) alongside the label-injection and
    /// backoffLimit/parallelism defaulting.
    #[test]
    fn job_defaulting_preserves_unreasoned_pod_template_fields() {
        let uid = "11111111-2222-3333-4444-555555555555";
        let mut obj = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "my-job", "namespace": "default", "uid": uid },
            "spec": {
                "template": {
                    "spec": {
                        "restartPolicy": "Never",
                        "containers": [{ "name": "c", "image": "busybox" }]
                    }
                }
            }
        });

        apply_defaults("batch", "jobs", &mut obj);

        assert_eq!(
            obj["spec"]["backoffLimit"], 6,
            "backoffLimit must still be defaulted"
        );
        assert_eq!(
            obj["spec"]["template"]["spec"]["restartPolicy"], "Never",
            "restartPolicy must survive — DefaultingPodTemplateSpec does not name this field"
        );
        assert_eq!(
            obj["spec"]["template"]["spec"]["containers"][0]["image"], "busybox",
            "containers must survive via DefaultingPodTemplateSpec::rest — losing them \
             would silently empty every Job's pod template"
        );
        assert_eq!(
            obj["spec"]["template"]["metadata"]["labels"]["batch.kubernetes.io/controller-uid"],
            uid,
            "label injection must still happen on the same template object whose \
             unreasoned fields were preserved"
        );
    }

    /// HorizontalPodAutoscaler behavior defaulting must preserve a field on
    /// `scaleUp` it never reasons about (`tolerance`) alongside
    /// stabilizationWindowSeconds/selectPolicy/policies defaulting. Exercises the
    /// typed core function directly, independent of JSON wiring.
    #[test]
    fn hpa_behavior_fields_preserve_unreasoned_tolerance_field() {
        let mut behavior = HpaBehavior {
            scale_up: Some(HpaScalingRules {
                stabilization_window_seconds: None,
                select_policy: None,
                policies: None,
                rest: serde_json::json!({ "tolerance": "20m" }),
            }),
            scale_down: None,
            rest: serde_json::Value::Object(Default::default()),
        };

        default_hpa_behavior(&mut behavior);

        let scale_up = behavior.scale_up.unwrap();
        assert_eq!(scale_up.stabilization_window_seconds, Some(0));
        assert_eq!(scale_up.select_policy.as_deref(), Some("Max"));
        assert!(scale_up.policies.is_some());
        assert_eq!(
            scale_up.rest["tolerance"], "20m",
            "tolerance must survive on the struct itself via HpaScalingRules::rest"
        );
    }

    /// A CSIDriver with `spec` entirely absent must still get every pointer-typed
    /// field defaulted — matching the existing Value-tree behavior, where indexing
    /// into a missing `spec` autovivifies it to `{}` before the field checks run.
    /// This is the "missing field" contract the typed struct must preserve: an
    /// absent `spec` is not a rejection path here (validation, if any, happens
    /// elsewhere in the request pipeline), it is treated identically to `spec: {}`.
    #[test]
    fn csidriver_with_spec_entirely_absent_still_gets_full_defaults() {
        let mut obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSIDriver",
            "metadata": { "name": "csi.example.com" }
        });

        apply_defaults("storage.k8s.io", "csidrivers", &mut obj);

        assert_eq!(
            obj["spec"]["attachRequired"], true,
            "an entirely absent spec must be treated as an empty object, not skipped — \
             CsiDriverSpec::default() plus unwrap_or_default() must reproduce the same \
             autovivify-then-default behavior the raw Value indexing had"
        );
        assert_eq!(obj["spec"]["requiresRepublish"], false);
    }

    /// RoleBinding defaulting must preserve `roleRef.kind`/`roleRef.name` — fields
    /// `RoleRefFields` does not name — alongside the `apiGroup` default.
    #[test]
    fn role_ref_defaulting_preserves_kind_and_name() {
        let mut obj = serde_json::json!({
            "metadata": { "name": "b", "namespace": "default" },
            "roleRef": { "kind": "Role", "name": "my-role" }
        });

        apply_defaults("rbac.authorization.k8s.io", "rolebindings", &mut obj);

        assert_eq!(obj["roleRef"]["apiGroup"], "rbac.authorization.k8s.io");
        assert_eq!(
            obj["roleRef"]["kind"], "Role",
            "roleRef.kind must survive — RoleRefFields only names apiGroup"
        );
        assert_eq!(
            obj["roleRef"]["name"], "my-role",
            "roleRef.name must survive via RoleRefFields::rest"
        );
    }

    // ---------------------------------------------------------------------------
    // ResourceClaim / ResourceClaimTemplate DeviceRequest.Exactly.Count defaulting
    // ---------------------------------------------------------------------------

    /// Upstream's `SetDefaults_ExactDeviceRequest` sets `count=1` for ExactCount mode when
    /// count is not specified. If this default is not applied, a claim created via the typed
    /// Go client (whose `Count` field defaults to its Go zero value, 0, when unset) round-trips
    /// through u7s with `count: 0` — a future DRA scheduler reading this field would treat the
    /// request as asking for zero devices and silently allocate nothing.
    #[test]
    fn resourceclaim_omitted_count_defaults_to_one() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaim",
            "metadata": { "name": "claim", "namespace": "default" },
            "spec": {
                "devices": {
                    "requests": [
                        { "name": "req-0", "exactly": { "deviceClassName": "gpu.example.com" } }
                    ]
                }
            }
        });

        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);

        assert_eq!(
            obj["spec"]["devices"]["requests"][0]["exactly"]["count"],
            serde_json::Value::Number(1.into()),
            "exactly.count must default to 1 when omitted, per upstream ExactCount semantics"
        );
    }

    /// A count the user explicitly set (e.g. requesting 5 identical devices) must survive —
    /// overwriting it would silently change how many devices the claim asks for.
    #[test]
    fn resourceclaim_explicit_nonzero_count_is_preserved() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaim",
            "metadata": { "name": "claim", "namespace": "default" },
            "spec": {
                "devices": {
                    "requests": [
                        {
                            "name": "req-0",
                            "exactly": { "deviceClassName": "gpu.example.com", "count": 5 }
                        }
                    ]
                }
            }
        });

        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);

        assert_eq!(
            obj["spec"]["devices"]["requests"][0]["exactly"]["count"],
            serde_json::Value::Number(5.into()),
            "an explicit count must never be overwritten by defaulting"
        );
    }

    /// `count: 0` on the wire is indistinguishable from "omitted" (Go's int64 zero value), so
    /// upstream defaults it to 1 exactly like the absent case. Treating 0 as a deliberate
    /// zero-device request would be wrong — a claim can't be satisfied by allocating nothing.
    #[test]
    fn resourceclaim_explicit_zero_count_is_treated_as_omitted() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaim",
            "metadata": { "name": "claim", "namespace": "default" },
            "spec": {
                "devices": {
                    "requests": [
                        {
                            "name": "req-0",
                            "exactly": { "deviceClassName": "gpu.example.com", "count": 0 }
                        }
                    ]
                }
            }
        });

        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);

        assert_eq!(
            obj["spec"]["devices"]["requests"][0]["exactly"]["count"],
            serde_json::Value::Number(1.into()),
            "count=0 is the Go zero value for an unset field, not a real request for zero \
             devices — it must default to 1 the same as an absent count"
        );
    }

    /// A `firstAvailable` subrequest list has no `exactly` object at all. Defaulting must skip
    /// such entries instead of panicking or fabricating an `exactly` object that was never there.
    #[test]
    fn resourceclaim_request_without_exactly_is_left_untouched() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaim",
            "metadata": { "name": "claim", "namespace": "default" },
            "spec": {
                "devices": {
                    "requests": [
                        {
                            "name": "req-0",
                            "firstAvailable": [
                                { "name": "sub-0", "deviceClassName": "gpu.example.com" }
                            ]
                        }
                    ]
                }
            }
        });
        let before = obj.clone();

        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);

        assert_eq!(
            obj, before,
            "a request without an `exactly` object must not be modified — there is no \
             ExactDeviceRequest.Count field to default"
        );
    }

    /// A request whose `allocationMode` is explicitly `"All"` must not get a bogus count=1.
    /// Upstream's `Count` field doc states it "is used only when the count mode is ExactCount";
    /// stamping a count onto an All-mode request would misrepresent a request for every
    /// matching device as a request for exactly one.
    #[test]
    fn resourceclaim_all_mode_request_does_not_get_count_defaulted() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaim",
            "metadata": { "name": "claim", "namespace": "default" },
            "spec": {
                "devices": {
                    "requests": [
                        {
                            "name": "req-0",
                            "exactly": {
                                "deviceClassName": "gpu.example.com",
                                "allocationMode": "All"
                            }
                        }
                    ]
                }
            }
        });

        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);

        assert!(
            obj["spec"]["devices"]["requests"][0]["exactly"]["count"].is_null(),
            "count must stay unset for allocationMode=All — that mode ignores count entirely"
        );
    }

    /// Applying the default twice must be a no-op the second time — apply_defaults runs on
    /// every create AND every update, so a stored count=1 must never be perturbed on re-save.
    #[test]
    fn resourceclaim_count_defaulting_is_idempotent() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaim",
            "metadata": { "name": "claim", "namespace": "default" },
            "spec": {
                "devices": {
                    "requests": [
                        { "name": "req-0", "exactly": { "deviceClassName": "gpu.example.com" } }
                    ]
                }
            }
        });

        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);
        let after_first = obj.clone();
        apply_defaults("resource.k8s.io", "resourceclaims", &mut obj);

        assert_eq!(
            obj, after_first,
            "running the default twice (create then update) must not change the object further"
        );
    }

    /// ResourceClaimTemplate embeds a full ResourceClaim spec under `spec.spec`; upstream's
    /// `SetObjectDefaults_ResourceClaimTemplate` runs the identical ExactCount defaulting there,
    /// since a ResourceClaim created from the template inherits `spec.devices.requests` as-is.
    #[test]
    fn resourceclaimtemplate_omitted_count_defaults_to_one() {
        let mut obj = serde_json::json!({
            "apiVersion": "resource.k8s.io/v1",
            "kind": "ResourceClaimTemplate",
            "metadata": { "name": "tmpl", "namespace": "default" },
            "spec": {
                "spec": {
                    "devices": {
                        "requests": [
                            { "name": "req-0", "exactly": { "deviceClassName": "gpu.example.com" } }
                        ]
                    }
                }
            }
        });

        apply_defaults("resource.k8s.io", "resourceclaimtemplates", &mut obj);

        assert_eq!(
            obj["spec"]["spec"]["devices"]["requests"][0]["exactly"]["count"],
            serde_json::Value::Number(1.into()),
            "ResourceClaimTemplate's embedded claim spec must get the same count=1 default \
             as a standalone ResourceClaim, since the created claim inherits this spec verbatim"
        );
    }

    /// The Deployment controller matches a Deployment's template against ReplicaSets it
    /// created by structural equality, so any pod-template defaulting or serialization applied
    /// to one kind and not the other makes every Deployment create duplicate ReplicaSets. The
    /// template carries a representative of every field class (pointer and plain scalars,
    /// pointer and plain structs, empty slices and maps) and goes through defaulting and the
    /// real store's put/get.
    #[tokio::test]
    async fn workload_kinds_store_identical_pod_templates_or_deployments_create_duplicate_replicasets(
    ) {
        use u7s_store::{SqliteStore, Store};
        let template = serde_json::json!({
            "metadata": { "labels": { "app": "t" }, "annotations": {} },
            "spec": {
                "containers": [{
                    "name": "c", "image": "i", "args": [""], "env": [], "tty": false,
                    "resources": {}, "securityContext": {},
                    "ports": [{ "containerPort": 80, "hostPort": 0 }],
                    "livenessProbe": {
                        "httpGet": { "port": 80 }, "terminationGracePeriodSeconds": 0
                    }
                }],
                "initContainers": [],
                "terminationGracePeriodSeconds": 0,
                "automountServiceAccountToken": false,
                "hostNetwork": false,
                "priority": 0,
                "runtimeClassName": "",
                "securityContext": {},
                "resources": {},
                "nodeSelector": {},
                "tolerations": [{ "key": "k", "tolerationSeconds": 0 }],
                "topologySpreadConstraints": [{
                    "maxSkew": 1, "topologyKey": "k",
                    "whenUnsatisfiable": "DoNotSchedule", "minDomains": 0
                }],
                "dnsConfig": { "options": [{ "name": "n", "value": "" }] },
                "affinity": { "nodeAffinity": {} },
                "volumes": [
                    { "name": "e", "emptyDir": {} },
                    { "name": "s", "secret": { "secretName": "x", "defaultMode": 0 } },
                    { "name": "f", "fc": { "lun": 0 } }
                ]
            }
        });
        let store = SqliteStore::new(":memory:").unwrap();
        let mut stored = Vec::new();
        for (plural, kind) in [
            ("deployments", "Deployment"),
            ("replicasets", "ReplicaSet"),
            ("statefulsets", "StatefulSet"),
            ("daemonsets", "DaemonSet"),
        ] {
            let mut obj = serde_json::json!({
                "apiVersion": "apps/v1",
                "kind": kind,
                "metadata": { "name": "t", "namespace": "default" },
                "spec": { "template": template.clone() }
            });
            apply_defaults("apps", plural, &mut obj);
            let key = format!("/registry/{plural}/default/t");
            store
                .put(key.clone(), serde_json::to_vec(&obj).unwrap().into(), None)
                .await
                .unwrap();
            let got = store.get(key).await.unwrap().unwrap();
            let back: serde_json::Value = serde_json::from_slice(&got.value).unwrap();
            stored.push((kind, back["spec"]["template"].clone()));
        }
        for (kind, t) in &stored {
            assert_eq!(
                t, &template,
                "{kind} must store the pod template exactly as sent"
            );
        }
    }

    fn event_with_message(
        group: &str,
        message: String,
        event_time: Option<&str>,
    ) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "metadata": { "name": "ev", "namespace": "default" },
            "involvedObject": { "kind": "Pod", "name": "p", "namespace": "default" },
            "reportingController": "c",
            "reportingInstance": "i",
            "action": "a",
            "reason": "r",
            "type": "Normal",
        });
        let field = if group.is_empty() { "message" } else { "note" };
        obj[field] = serde_json::Value::String(message);
        if let Some(t) = event_time {
            obj["eventTime"] = serde_json::Value::String(t.to_owned());
        }
        apply_defaults(group, "events", &mut obj);
        obj
    }

    /// A message over 1024 bytes must be a 422 on both Event groups, or a client can store
    /// arbitrarily large messages that every watcher then receives; exactly 1024 stays valid.
    #[test]
    fn event_message_over_1024_bytes_is_rejected_on_both_groups_but_1024_is_accepted() {
        let t = Some("2026-01-01T00:00:00.000000Z");
        for group in ["", "events.k8s.io"] {
            let ok = event_with_message(group, "x".repeat(1024), t);
            validate_resource_or_invalid(group, "events", &ok)
                .unwrap_or_else(|_| panic!("{group:?}: 1024-byte message must be accepted"));

            let bad = event_with_message(group, "x".repeat(1025), t);
            let err = validate_resource_or_invalid(group, "events", &bad)
                .expect_err("1025-byte message must be rejected");
            assert_eq!(err.0, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
            assert!(
                err.1
                    .message
                    .contains("message: Invalid value: \"\": can have at most 1024 characters"),
                "{group:?}: {}",
                err.1.message
            );
        }
    }

    /// The limit counts bytes like Go `len`: 513 two-byte characters (1026 bytes) is too long
    /// even though it is far under 1024 characters.
    #[test]
    fn event_message_limit_counts_bytes_not_characters() {
        let t = Some("2026-01-01T00:00:00.000000Z");
        let bad = event_with_message("", "é".repeat(513), t);
        assert!(validate_resource_or_invalid("", "events", &bad).is_err());
        let ok = event_with_message("", "é".repeat(512), t);
        assert!(validate_resource_or_invalid("", "events", &ok).is_ok());
    }

    /// Upstream only applies the limit to events with eventTime set; rejecting legacy
    /// (eventTime-less) core/v1 events would break clients upstream accepts.
    #[test]
    fn event_message_limit_is_not_enforced_without_event_time() {
        let obj = event_with_message("", "x".repeat(2000), None);
        assert!(validate_resource_or_invalid("", "events", &obj).is_ok());
    }

    const ZERO_MICRO_TIME: &str = "0001-01-01T00:00:00.000000Z";
    const SET_TIME: &str = "2026-01-01T00:00:00.000000Z";

    fn matrix_event(group: &str, event_time: Option<&str>) -> serde_json::Value {
        event_with_message(group, "hello".to_owned(), event_time)
    }

    /// Cells: (group, verb, eventTime of the request) -> accepted. Upstream dispatches strict
    /// validation on the request version, and decodes any eventTime string (even year 0001)
    /// to a non-zero `time.Time`. If this regresses, events.k8s.io/v1 clients can create
    /// time-less Events that every consumer then mis-orders, or lose valid year-0001 stamps.
    #[test]
    fn event_validation_matrix_matches_upstream_by_group_verb_and_event_time() {
        let existing = |group| matrix_event(group, Some(SET_TIME));
        // (group, eventTime, create accepted, update-from-set-eventTime accepted)
        let cells: [(&str, Option<&str>, bool, bool); 6] = [
            ("", None, true, true),
            ("", Some(ZERO_MICRO_TIME), true, true),
            ("", Some(SET_TIME), true, true),
            ("events.k8s.io", None, false, false),
            ("events.k8s.io", Some(ZERO_MICRO_TIME), true, false),
            ("events.k8s.io", Some(SET_TIME), true, true),
        ];
        for (group, t, create_ok, update_ok) in cells {
            let obj = matrix_event(group, t);
            let created = validate_resource_or_invalid(group, "events", &obj);
            assert_eq!(
                created.is_ok(),
                create_ok,
                "create {group:?} eventTime={t:?}"
            );
            let old = existing(group);
            let updated = validate_resource_update_or_invalid(group, "events", Some(&old), &obj);
            assert_eq!(
                updated.is_ok(),
                update_ok,
                "update {group:?} eventTime={t:?}"
            );
        }
    }

    /// The PATCH/SSA callers load the stored object only when this says so; a kind whose
    /// update outcome differs from its create outcome but is missing here would silently get
    /// create validation, letting immutable fields change. The event cell below is such a
    /// kind: the zero eventTime is valid on create but rejected on update, so it can only be
    /// rejected if the validator is dispatched with the stored object.
    #[test]
    fn kinds_whose_update_differs_from_create_are_flagged_as_needing_the_stored_object() {
        let old = matrix_event("events.k8s.io", Some(SET_TIME));
        let new = matrix_event("events.k8s.io", Some(ZERO_MICRO_TIME));
        let differs = validate_resource_or_invalid("events.k8s.io", "events", &new).is_ok()
            && validate_resource_update_or_invalid("events.k8s.io", "events", Some(&old), &new)
                .is_err();
        assert!(differs, "fixture must exercise an update-only rule");
        assert!(update_validation_needs_old_object(
            "events.k8s.io",
            "events"
        ));
        assert!(update_validation_needs_old_object("", "events"));
        assert!(update_validation_needs_old_object("batch", "jobs"));
        assert!(!update_validation_needs_old_object("", "pods"));
    }

    fn event_errs(
        group: &str,
        old: Option<&serde_json::Value>,
        obj: &serde_json::Value,
    ) -> Vec<String> {
        validate_event(group, old, obj)
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn events_v1_create_without_event_time_is_required_error_but_core_v1_is_accepted() {
        let errs = event_errs("events.k8s.io", None, &matrix_event("events.k8s.io", None));
        assert_eq!(errs, ["eventTime: Required value"]);
        assert!(event_errs("", None, &matrix_event("", None)).is_empty());
    }

    #[test]
    fn events_v1_create_rejects_deprecated_fields_bad_type_and_bad_series() {
        let mut obj = matrix_event("events.k8s.io", Some(SET_TIME));
        obj["type"] = "Bogus".into();
        obj["deprecatedFirstTimestamp"] = SET_TIME.into();
        obj["deprecatedLastTimestamp"] = SET_TIME.into();
        obj["deprecatedCount"] = 3.into();
        obj["deprecatedSource"] = serde_json::json!({"component": "c"});
        obj["series"] = serde_json::json!({"count": 1});
        apply_defaults("events.k8s.io", "events", &mut obj);
        let errs = event_errs("events.k8s.io", None, &obj);
        for want in [
            "series.count: Invalid value: \"\": should be at least 2",
            "series.lastObservedTime: Required value",
            "type: Invalid value: \"\": has invalid value: Bogus",
            "firstTimestamp: Invalid value: \"\": needs to be unset",
            "lastTimestamp: Invalid value: \"\": needs to be unset",
            "count: Invalid value: \"\": needs to be unset",
            "source: Invalid value: \"\": needs to be unset",
        ] {
            assert!(
                errs.iter().any(|e| e == want),
                "missing {want:?} in {errs:?}"
            );
        }
    }

    /// core/v1 stays lenient (no strict checks) so legacy clients keep working.
    #[test]
    fn core_v1_create_keeps_legacy_fields_accepted() {
        let mut obj = matrix_event("", None);
        obj["type"] = "Bogus".into();
        obj["count"] = 3.into();
        obj["firstTimestamp"] = SET_TIME.into();
        assert!(event_errs("", None, &obj).is_empty());
    }

    #[test]
    fn events_v1_update_makes_reporting_fields_and_series_immutable() {
        let old = matrix_event("events.k8s.io", Some(SET_TIME));
        let mut new = old.clone();
        new["reportingInstance"] = "other".into();
        new["action"] = "other".into();
        new["type"] = "Warning".into();
        new["series"] = serde_json::json!({"count": 1});
        let errs = event_errs("events.k8s.io", Some(&old), &new);
        for want in [
            "series.count: Invalid value: \"\": should be at least 2",
            "reportingInstance: Invalid value: \"other\": field is immutable",
            "action: Invalid value: \"other\": field is immutable",
            "type: Invalid value: \"Warning\": field is immutable",
        ] {
            assert!(
                errs.iter().any(|e| e == want),
                "missing {want:?} in {errs:?}"
            );
        }
    }

    /// Sub-microsecond eventTime changes are tolerated upstream (truncating clients).
    #[test]
    fn events_v1_update_tolerates_sub_microsecond_event_time_change() {
        let old = matrix_event("events.k8s.io", Some(SET_TIME));
        let mut new = old.clone();
        new["eventTime"] = "2026-01-01T00:00:00.000000999Z".into();
        assert!(event_errs("events.k8s.io", Some(&old), &new).is_empty());
    }

    /// Upstream's `legacyValidateEvent` on a "new" Event (eventTime set): core/v1 names the
    /// controller field `reportingComponent`.
    #[test]
    fn new_event_requires_reporting_fields_with_group_specific_controller_name() {
        for (group, name) in [
            ("", "reportingComponent"),
            ("events.k8s.io", "reportingController"),
        ] {
            let mut obj = matrix_event(group, Some(SET_TIME));
            obj.as_object_mut().unwrap().remove("reportingController");
            obj.as_object_mut().unwrap().remove("reportingInstance");
            obj.as_object_mut().unwrap().remove("action");
            obj.as_object_mut().unwrap().remove("reason");
            let errs = event_errs(group, None, &obj);
            for want in [name, "reportingInstance", "action", "reason"] {
                assert!(
                    errs.iter().any(|e| e == &format!("{want}: Required value")),
                    "{group:?}: missing {want} in {errs:?}"
                );
            }
        }
    }
}
