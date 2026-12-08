use bytes::Bytes;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// API wire types — v1 discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct ServerAddressByClientCIDR {
    #[serde(rename = "clientCIDR")]
    pub client_cidr: &'static str,
    #[serde(rename = "serverAddress")]
    pub server_address: String,
}

/// Wire representation of `/api` response.
#[derive(Debug, Serialize)]
pub struct APIVersions {
    pub kind: &'static str,
    #[serde(rename = "apiVersion")]
    pub api_version: &'static str,
    pub versions: &'static [&'static str],
    #[serde(rename = "serverAddressByClientCIDRs")]
    pub server_address_by_client_cidrs: Vec<ServerAddressByClientCIDR>,
}

impl APIVersions {
    pub fn v1(server_address: String) -> Self {
        APIVersions {
            kind: "APIVersions",
            api_version: "v1",
            versions: &["v1"],
            server_address_by_client_cidrs: vec![ServerAddressByClientCIDR {
                client_cidr: "0.0.0.0/0",
                server_address,
            }],
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ApiResource {
    pub name: &'static str,
    #[serde(rename = "singularName")]
    pub singular_name: &'static str,
    pub namespaced: bool,
    pub kind: &'static str,
    pub verbs: &'static [&'static str],
    #[serde(rename = "shortNames", skip_serializing_if = "Option::is_none")]
    pub short_names: Option<&'static [&'static str]>,
}

/// Wire representation of `/api/v1` response.
#[derive(Debug, Serialize)]
pub struct ApiResourceList {
    pub kind: &'static str,
    #[serde(rename = "apiVersion")]
    pub api_version: &'static str,
    #[serde(rename = "groupVersion")]
    pub group_version: &'static str,
    pub resources: &'static [ApiResource],
}

static CORE_VERBS: &[&str] = &[
    "create",
    "delete",
    "deletecollection",
    "get",
    "list",
    "patch",
    "update",
    "watch",
];
static PODS_SHORT_NAMES: &[&str] = &["po"];
static NODES_SHORT_NAMES: &[&str] = &["no"];
static SERVICES_SHORT_NAMES: &[&str] = &["svc"];
static ENDPOINTS_SHORT_NAMES: &[&str] = &["ep"];
static NAMESPACES_SHORT_NAMES: &[&str] = &["ns"];
static SERVICE_ACCOUNTS_SHORT_NAMES: &[&str] = &["sa"];
static CONFIG_MAPS_SHORT_NAMES: &[&str] = &["cm"];
static PVC_SHORT_NAMES: &[&str] = &["pvc"];
static PV_SHORT_NAMES: &[&str] = &["pv"];
static RC_SHORT_NAMES: &[&str] = &["rc"];
static RESOURCE_QUOTAS_SHORT_NAMES: &[&str] = &["quota"];
static LIMIT_RANGES_SHORT_NAMES: &[&str] = &["limits"];

static V1_RESOURCES: &[ApiResource] = &[
    ApiResource {
        name: "configmaps",
        singular_name: "configmap",
        namespaced: true,
        kind: "ConfigMap",
        verbs: CORE_VERBS,
        short_names: Some(CONFIG_MAPS_SHORT_NAMES),
    },
    ApiResource {
        name: "endpoints",
        singular_name: "endpoints",
        namespaced: true,
        kind: "Endpoints",
        verbs: CORE_VERBS,
        short_names: Some(ENDPOINTS_SHORT_NAMES),
    },
    ApiResource {
        name: "events",
        singular_name: "event",
        namespaced: true,
        kind: "Event",
        verbs: CORE_VERBS,
        short_names: None,
    },
    ApiResource {
        name: "limitranges",
        singular_name: "limitrange",
        namespaced: true,
        kind: "LimitRange",
        verbs: CORE_VERBS,
        short_names: Some(LIMIT_RANGES_SHORT_NAMES),
    },
    ApiResource {
        name: "namespaces",
        singular_name: "namespace",
        namespaced: false,
        kind: "Namespace",
        verbs: CORE_VERBS,
        short_names: Some(NAMESPACES_SHORT_NAMES),
    },
    ApiResource {
        name: "nodes",
        singular_name: "node",
        namespaced: false,
        kind: "Node",
        verbs: CORE_VERBS,
        short_names: Some(NODES_SHORT_NAMES),
    },
    ApiResource {
        name: "persistentvolumeclaims",
        singular_name: "persistentvolumeclaim",
        namespaced: true,
        kind: "PersistentVolumeClaim",
        verbs: CORE_VERBS,
        short_names: Some(PVC_SHORT_NAMES),
    },
    ApiResource {
        name: "persistentvolumes",
        singular_name: "persistentvolume",
        namespaced: false,
        kind: "PersistentVolume",
        verbs: CORE_VERBS,
        short_names: Some(PV_SHORT_NAMES),
    },
    ApiResource {
        name: "pods",
        singular_name: "pod",
        namespaced: true,
        kind: "Pod",
        verbs: CORE_VERBS,
        short_names: Some(PODS_SHORT_NAMES),
    },
    ApiResource {
        name: "pods/binding",
        singular_name: "",
        namespaced: true,
        kind: "Binding",
        verbs: &["create"],
        short_names: None,
    },
    ApiResource {
        name: "pods/ephemeralcontainers",
        singular_name: "",
        namespaced: true,
        kind: "EphemeralContainers",
        verbs: &["get", "patch", "update"],
        short_names: None,
    },
    ApiResource {
        name: "pods/eviction",
        singular_name: "",
        namespaced: true,
        kind: "Eviction",
        verbs: &["create"],
        short_names: None,
    },
    ApiResource {
        name: "pods/log",
        singular_name: "",
        namespaced: true,
        kind: "Pod",
        verbs: &["get"],
        short_names: None,
    },
    ApiResource {
        name: "pods/resize",
        singular_name: "",
        namespaced: true,
        kind: "PodResizeBody",
        verbs: &["get", "patch", "update"],
        short_names: None,
    },
    ApiResource {
        name: "pods/status",
        singular_name: "",
        namespaced: true,
        kind: "Pod",
        verbs: &["get", "patch", "update"],
        short_names: None,
    },
    ApiResource {
        name: "podtemplates",
        singular_name: "podtemplate",
        namespaced: true,
        kind: "PodTemplate",
        verbs: CORE_VERBS,
        short_names: None,
    },
    ApiResource {
        name: "replicationcontrollers",
        singular_name: "replicationcontroller",
        namespaced: true,
        kind: "ReplicationController",
        verbs: CORE_VERBS,
        short_names: Some(RC_SHORT_NAMES),
    },
    ApiResource {
        name: "resourcequotas",
        singular_name: "resourcequota",
        namespaced: true,
        kind: "ResourceQuota",
        verbs: CORE_VERBS,
        short_names: Some(RESOURCE_QUOTAS_SHORT_NAMES),
    },
    ApiResource {
        name: "secrets",
        singular_name: "secret",
        namespaced: true,
        kind: "Secret",
        verbs: CORE_VERBS,
        short_names: None,
    },
    ApiResource {
        name: "serviceaccounts",
        singular_name: "serviceaccount",
        namespaced: true,
        kind: "ServiceAccount",
        verbs: CORE_VERBS,
        short_names: Some(SERVICE_ACCOUNTS_SHORT_NAMES),
    },
    ApiResource {
        name: "services",
        singular_name: "service",
        namespaced: true,
        kind: "Service",
        verbs: CORE_VERBS,
        short_names: Some(SERVICES_SHORT_NAMES),
    },
];

impl ApiResourceList {
    pub fn v1() -> Self {
        ApiResourceList {
            kind: "APIResourceList",
            api_version: "v1",
            group_version: "v1",
            resources: V1_RESOURCES,
        }
    }
}

// ---------------------------------------------------------------------------
// Resource registry types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceKey {
    pub group: String, // "" for core group
    pub version: String,
    pub plural: String,
}

#[derive(Debug, Clone)]
pub struct ResourceMeta {
    pub kind: String,
    /// Whether this resource is namespace-scoped. Set at registration time; read in tests
    /// to verify the registry is wired correctly. Production routing is determined by the
    /// URL pattern, not this field.
    #[cfg(test)]
    pub namespaced: bool,
    pub has_status_subresource: bool,
}

// ---------------------------------------------------------------------------
// Non-core group discovery wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct GroupVersionForDiscovery {
    #[serde(rename = "groupVersion")]
    pub group_version: String,
    pub version: String,
}

#[derive(Debug, Serialize)]
pub struct APIGroup {
    pub name: String,
    pub versions: Vec<GroupVersionForDiscovery>,
    #[serde(rename = "preferredVersion")]
    pub preferred_version: GroupVersionForDiscovery,
}

#[derive(Debug, Serialize)]
pub struct APIGroupList {
    pub kind: &'static str,
    #[serde(rename = "apiVersion")]
    pub api_version: &'static str,
    pub groups: Vec<APIGroup>,
}

// ---------------------------------------------------------------------------
// Aggregated discovery (v2/v2beta1) wire types — `APIGroupDiscoveryList`
//
// Field declaration order matches ascending key order deliberately: without the
// `preserve_order` serde_json feature (not enabled anywhere in this workspace,
// see Cargo.lock), `serde_json::Value`'s Map is a `BTreeMap`, so the pre-migration
// `serde_json::json!`-built response always serialized object keys in ascending
// order regardless of literal insertion order. A `#[derive(Serialize)]` struct,
// by contrast, serializes fields in declaration order — so these fields are
// declared alphabetically to reproduce that same wire order byte-for-byte.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct APIGroupDiscoveryList {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub items: Vec<APIGroupDiscovery>,
    pub kind: &'static str,
    pub metadata: APIGroupDiscoveryListMeta,
}

#[derive(Debug, Serialize)]
pub struct APIGroupDiscoveryListMeta {
    #[serde(rename = "resourceVersion")]
    pub resource_version: String,
}

#[derive(Debug, Serialize)]
pub struct APIGroupDiscovery {
    pub metadata: APIGroupDiscoveryMeta,
    pub versions: Vec<APIVersionDiscovery>,
}

#[derive(Debug, Serialize)]
pub struct APIGroupDiscoveryMeta {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct APIVersionDiscovery {
    pub freshness: &'static str,
    pub resources: Vec<APIResourceDiscovery>,
    pub version: String,
}

#[derive(Debug, Serialize)]
pub struct APIResourceDiscovery {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    pub resource: String,
    #[serde(rename = "responseKind")]
    pub response_kind: DiscoveryResponseKind,
    pub scope: &'static str,
    #[serde(rename = "shortNames", skip_serializing_if = "Vec::is_empty")]
    pub short_names: Vec<String>,
    #[serde(rename = "singularResource")]
    pub singular_resource: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subresources: Vec<APISubresourceDiscovery>,
    pub verbs: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct DiscoveryResponseKind {
    pub kind: String,
}

#[derive(Debug, Serialize)]
pub struct APISubresourceDiscovery {
    #[serde(rename = "responseKind")]
    pub response_kind: DiscoveryResponseKind,
    pub subresource: String,
    pub verbs: Vec<String>,
}

// ---------------------------------------------------------------------------
// Namespace domain type
// ---------------------------------------------------------------------------

/// Upstream's `IsDNS1123Label` (1-63 chars, `[a-z0-9]([-a-z0-9]*[a-z0-9])?`): the single
/// definition of a valid Namespace name, shared by the create guard, the by-name validator
/// and `Namespace::parse` so they cannot drift. Returns the violation text, or `None`.
pub(crate) fn dns1123_label_violation(value: &str) -> Option<&'static str> {
    if value.len() > 63 {
        return Some("must be no more than 63 characters");
    }
    let is_alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let valid = value.starts_with(is_alnum)
        && value.ends_with(is_alnum)
        && value.chars().all(|c| is_alnum(c) || c == '-');
    (!valid).then_some(
        "a lowercase RFC 1123 label must consist of lower case alphanumeric characters or '-', and must start and end with an alphanumeric character (e.g. 'my-name',  or '123-abc', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?')",
    )
}

/// Validated namespace name (DNS-1123 label).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace(pub String);

impl Namespace {
    /// Parse and validate a raw namespace string.
    /// Returns `Err` with a human-readable message on failure.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if let Some(reason) = dns1123_label_violation(raw) {
            return Err(format!("invalid namespace name '{raw}': {reason}"));
        }
        Ok(Namespace(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Namespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// ObjectMeta — typed metadata struct
// ---------------------------------------------------------------------------

/// Typed representation of a Kubernetes `ownerReferences` entry. Read by the
/// garbage-collector cascade-delete path to decide whether a dependent object
/// still has a live owner.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct OwnerReference {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_owner_deletion: Option<bool>,
}

/// Typed representation of a Kubernetes `managedFields` entry (server-side apply's
/// per-manager field ownership record). Modeled so a full `ObjectMeta` round-trip
/// (e.g. serve-from-store, watch-event encode) does not silently drop it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ManagedFieldsEntry {
    pub manager: String,
    pub operation: String,
    pub api_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields_type: Option<String>,
    /// The SSA field-set (`FieldsV1.raw` upstream) is `map[string]interface{}` in
    /// Go — a structurally arbitrary tree with no fixed schema, so it stays raw
    /// JSON rather than a typed struct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields_v1: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subresource: Option<String>,
}

/// Typed representation of Kubernetes `metadata`. Used to access metadata
/// fields at a boundary rather than via raw string-keyed JSON indexing,
/// which is invisible to the compiler and prone to silent typos.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ObjectMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        rename = "generateName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub generate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(
        rename = "resourceVersion",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub resource_version: Option<String>,
    #[serde(
        rename = "creationTimestamp",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub creation_timestamp: Option<String>,
    #[serde(
        rename = "deletionTimestamp",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub deletion_timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalizers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<std::collections::BTreeMap<String, String>>,
    #[serde(
        rename = "ownerReferences",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub owner_references: Option<Vec<OwnerReference>>,
    #[serde(
        rename = "managedFields",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub managed_fields: Option<Vec<ManagedFieldsEntry>>,
    /// Populated by defaults.rs::initialize_workload_generation for every workload
    /// resource; null generation makes KCM's controllers skip reconciliation entirely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<i64>,
    /// Populated by handlers/pods.rs and handlers/resource.rs during graceful
    /// termination; kubelet and controllers need it to know how long to wait before
    /// force-removing.
    #[serde(
        rename = "deletionGracePeriodSeconds",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub deletion_grace_period_seconds: Option<i64>,
}

// ---------------------------------------------------------------------------
// PodSpec — typed pod spec (fields accessed by handlers and scheduler)
// ---------------------------------------------------------------------------

fn default_true() -> bool {
    true
}

/// Typed representation of the fields in a Pod's `spec` that are read by
/// handlers. Parsing at the handler boundary catches typos the compiler
/// cannot see in raw `["nodeName"]` indexing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default = "default_true")]
    pub enable_service_links: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<Vec<Volume>>,
}

/// Typed representation of a Pod volume entry (fields accessed by handlers).
/// The `rest` field captures all other volume-type fields (emptyDir, hostPath,
/// etc.) opaquely so they survive a round-trip without loss.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Volume {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_map: Option<VolumeProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<VolumeProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected: Option<VolumeProjection>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "downwardAPI"
    )]
    pub downward_api: Option<VolumeProjection>,
    /// All other fields in this volume entry (e.g. emptyDir, hostPath).
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed representation of the subset of configMap/secret/projected/downwardAPI volume
/// source fields that the apiserver reads (defaultMode stamping).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VolumeProjection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<i32>,
    /// All other fields in this volume source.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Binding — typed Binding subresource body
// ---------------------------------------------------------------------------

/// The `target` field of a Binding object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindingTarget {
    pub name: String,
}

/// Typed representation of the Binding subresource body POSTed by the
/// scheduler. Using this instead of raw `binding["target"]["name"]` indexing
/// means a typo in the field path is a compile error, not a silent None.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binding {
    pub target: BindingTarget,
}

// NamespaceStatus — typed status for Namespace objects
// ---------------------------------------------------------------------------

/// The two valid phases for a Namespace. Using an enum makes exhaustive matching
/// explicit — the apiserver pattern-matches on "Terminating" to gate operations,
/// so a typo in a string literal would be a silent logic error.
///
/// Kubernetes wire format uses PascalCase ("Active", "Terminating") so no
/// rename_all is needed — the variant names are already the correct wire names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub enum NamespacePhase {
    Active,
    Terminating,
}

/// Typed status for a Namespace object. Only `phase` is pattern-matched by
/// apiserver logic; all other status fields survive round-trips via `rest`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceStatus {
    pub phase: Option<NamespacePhase>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed spec for a Namespace object. In Kubernetes, namespace finalizers live
/// in `spec.finalizers`, not `metadata.finalizers`. The upstream KCM namespace
/// controller reads `spec.finalizers` to decide whether to drain a namespace.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NamespaceSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalizers: Option<Vec<String>>,
    /// All other spec fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// DeleteOptions
// ---------------------------------------------------------------------------

/// Typed body for DELETE requests.
///
/// The apiserver reasons about propagationPolicy to gate cascade vs orphan
/// behaviour, so it must flow through a typed struct rather than raw JSON map access.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteOptions {
    /// "Orphan", "Background", or "Foreground". Absent/nil means: do not cascade synchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub propagation_policy: Option<String>,
    /// Legacy field. True maps to "Orphan". Nil/absent means "use propagationPolicy".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_dependents: Option<bool>,
    /// Seconds to wait before hard-deleting after deletionTimestamp is stamped.
    /// Absent/nil means: fall back to the object's own grace period (e.g. a pod's
    /// spec.terminationGracePeriodSeconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_period_seconds: Option<i64>,
    /// Matches upstream `metav1.DeleteOptions.DryRun`: client-go's typed Delete() clients send
    /// this in the request BODY (unlike Create/Update/Patch, which send their dry-run flag as
    /// a `?dryRun=All` query param) — see `is_dry_run` for why only "All" is meaningful.
    #[serde(default, rename = "dryRun", skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<Vec<String>>,
    /// The delete only applies to an object that matches; see [`Preconditions`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preconditions: Option<Preconditions>,
}

/// Upstream `metav1.Preconditions`: the delete is refused with a 409 unless the stored object
/// has this uid and resourceVersion.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preconditions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_version: Option<String>,
}

impl Preconditions {
    /// Upstream's `storage.Preconditions.Check`: `Err` carries its message.
    pub(crate) fn check(&self, stored: &serde_json::Value) -> Result<(), String> {
        let meta = &stored["metadata"];
        let have = |field: &str| meta[field].as_str().unwrap_or_default();
        if let Some(uid) = self.uid.as_deref().filter(|u| *u != have("uid")) {
            return Err(format!(
                "Precondition failed: UID in precondition: {uid}, UID in object meta: {}",
                have("uid")
            ));
        }
        if let Some(rv) = self
            .resource_version
            .as_deref()
            .filter(|r| *r != have("resourceVersion"))
        {
            return Err(format!(
                "Precondition failed: ResourceVersion in precondition: {rv}, ResourceVersion in object meta: {}",
                have("resourceVersion")
            ));
        }
        Ok(())
    }
}

impl DeleteOptions {
    /// Returns true when the request must be a dry-run (no store write). Only "All" is
    /// server-meaningful, matching CreateQuery/ReplaceQuery/PatchQuery::is_dry_run.
    pub fn is_dry_run(&self) -> bool {
        self.dry_run
            .as_deref()
            .is_some_and(|v| v.iter().any(|s| s == "All"))
    }

    /// Returns true when the caller has explicitly requested Orphan propagation.
    /// `orphanDependents: true` is the legacy spelling; `propagationPolicy: Orphan` is current.
    pub fn is_orphan(&self) -> bool {
        if let Some(true) = self.orphan_dependents {
            return true;
        }
        self.propagation_policy.as_deref() == Some("Orphan")
    }

    /// Returns true when the caller has explicitly requested cascade (Background or Foreground).
    ///
    /// This is the gate for synchronous cascade-delete on the apiserver.  When both
    /// `propagationPolicy` and `orphanDependents` are absent/nil the request carries no
    /// explicit propagation intent and we do NOT cascade immediately — the GC controller
    /// is expected to clean up orphaned dependants asynchronously.  This matches upstream
    /// Kubernetes: k8s GC conformance spec "should orphan pods created by rc if
    /// deleteOptions.OrphanDependents is nil" deletes with empty DeleteOptions and asserts
    /// pods survive for at least 30 seconds, which only holds if we do not synchronously
    /// cascade them here.
    pub fn is_explicit_cascade(&self) -> bool {
        // Legacy spelling: orphanDependents=false is the old way to request Background.
        if let Some(false) = self.orphan_dependents {
            return true;
        }
        matches!(
            self.propagation_policy.as_deref(),
            Some("Background") | Some("Foreground")
        )
    }
}

// ---------------------------------------------------------------------------
// CertificateSigningRequest typed fields
// ---------------------------------------------------------------------------

/// Typed `spec` for a CertificateSigningRequest.
///
/// Only the fields the apiserver dereferences are typed; everything else is
/// captured in `rest` so callers never lose unknown fields on round-trip.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CertificateSigningRequestSpec {
    /// Base64-encoded PEM CSR bytes (PKCS#10 DER).
    pub request: String,
    /// Identifies which signer controller should handle this CSR.
    pub signer_name: String,
    /// Remaining fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed `status` for a CertificateSigningRequest.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CertificateSigningRequestStatus {
    /// Base64-encoded signed certificate, written by the signer controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// Approval/denial/failure conditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<CsrCondition>>,
    /// Remaining fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// A single condition entry in `status.conditions` of a CSR.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CsrCondition {
    /// "Approved", "Denied", or "Failed".
    #[serde(rename = "type")]
    pub condition_type: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_time: Option<String>,
    /// Remaining fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// ClusterTrustBundle typed fields (certificates.k8s.io/v1)
// ---------------------------------------------------------------------------

/// Typed `spec` for a ClusterTrustBundle.
///
/// `trust_bundle` has no `#[serde(default)]`: upstream marks it `+required` (no
/// `omitempty`), so a create body that omits it entirely must fail deserialization
/// the same way CSR's `request` field does. `signer_name` is genuinely optional
/// upstream (`omitempty`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClusterTrustBundleSpec {
    #[serde(default)]
    pub signer_name: String,
    /// PEM bundle of one or more PEM-wrapped, DER-formatted X.509 CA certificates.
    pub trust_bundle: String,
    /// Remaining fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// PodCertificateRequest typed fields (certificates.k8s.io/v1)
// ---------------------------------------------------------------------------

/// Typed `spec` for a PodCertificateRequest. All fields below are `+required`
/// upstream (no `omitempty`); a create body missing any of them must fail
/// deserialization, mirroring CSR's `request`/`signerName` handling.
///
/// The three `*Uid` fields need an explicit `rename`: `#[serde(rename_all = "camelCase")]`
/// only capitalizes the first letter after each underscore (`pod_uid` -> `podUid`), but
/// upstream's wire field is `podUID` (acronym kept upper-case) — without the override,
/// every create would 422 with "podUID is required" even when the caller sent it correctly.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodCertificateRequestSpec {
    pub signer_name: String,
    pub pod_name: String,
    #[serde(rename = "podUID")]
    pub pod_uid: String,
    pub service_account_name: String,
    #[serde(rename = "serviceAccountUID")]
    pub service_account_uid: String,
    pub node_name: String,
    #[serde(rename = "nodeUID")]
    pub node_uid: String,
    /// `+required` upstream but typed as `Option` here (rather than a bare `i64`) so a
    /// request that omits it entirely still deserializes — letting
    /// `validate_pod_certificate_request_spec` report the more specific "must be set"
    /// error instead of the generic "required field" deserialization failure the other
    /// (string) fields above produce.
    pub max_expiration_seconds: Option<i64>,
    /// Base64 (Go `[]byte`).
    #[serde(default, rename = "stubPKCS10Request")]
    pub stub_pkcs10_request: Option<String>,
    #[serde(default)]
    pub unverified_user_annotations: Option<std::collections::BTreeMap<String, String>>,
    /// Remaining fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Defaulting typed structs — handlers/defaults.rs
//
// Each struct types only the fields a `default_X` function in
// handlers/defaults.rs reads or writes; every other field round-trips
// opaquely via `rest`. This is the same minimal-field pattern as `PodSpec`/
// `NamespaceStatus` above, applied to the defaulting surface: the direct
// motivation is PR #1024, where a field the apiserver was
// supposed to default was missing entirely from a Value-tree-based codebase
// with no compiler-checked inventory of "which fields does this function
// reason about" to catch the gap during review.
// ---------------------------------------------------------------------------

/// Shared `status` shape for PersistentVolume and PersistentVolumeClaim —
/// only `phase` is defaulted by either resource's `default_X` function.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentVolumeStatusFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(flatten)]
    pub rest: Value,
}

/// Shared `spec` shape for PersistentVolume and PersistentVolumeClaim — only
/// `volumeMode` is defaulted by either resource's `default_X` function.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistentVolumeSpecFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_mode: Option<String>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a CSIDriver — the pointer-typed fields upstream's
/// `SetDefaults_CSIDriver` defaults when a client omits them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CsiDriverSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_info_on_mount: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_capacity: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_group_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_lifecycle_modes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_republish: Option<bool>,
    #[serde(flatten)]
    pub rest: Value,
}

/// Top-level fields of a StorageClass — `reclaimPolicy`/`volumeBindingMode` sit
/// directly on the object, not under a `.spec` wrapper.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageClassFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reclaim_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_binding_mode: Option<String>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a Lease — only `leaseTransitions` is defaulted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_transitions: Option<i32>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `roleRef` of a RoleBinding/ClusterRoleBinding — only `apiGroup` is defaulted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleRefFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_group: Option<String>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a ReplicationController.
///
/// `selector` is a flat equality-based map<string,string> — NOT the set-based
/// `{matchLabels: {...}}` shape used by ReplicaSet/StatefulSet/Deployment.
/// Encoding that distinction in the type itself (rather than a shared `Value`
/// field) makes it impossible to accidentally wrap an RC selector in
/// `matchLabels`, which would make KCM fail to parse it as an RC selector.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicationControllerSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(flatten)]
    pub rest: Value,
}

/// Read-only peek at a pod template's `metadata.labels`, used by ReplicaSet,
/// StatefulSet, Deployment, and ReplicationController to default
/// `spec.selector` from `spec.template.metadata.labels` when the caller omits
/// an explicit selector. Never serialized back — the underlying template
/// Value is only read, so no `rest` catch-all is needed here.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TemplateLabelsPeek {
    #[serde(default)]
    pub metadata: TemplateMetaLabelsPeek,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TemplateMetaLabelsPeek {
    #[serde(default)]
    pub labels: Option<std::collections::BTreeMap<String, String>>,
}

/// `spec` of a ReplicaSet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaSetSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a StatefulSet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatefulSetSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_management_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_strategy: Option<StatefulSetUpdateStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_history_limit: Option<i32>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatefulSetUpdateStrategy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_update: Option<StatefulSetRollingUpdate>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatefulSetRollingUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition: Option<i32>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a DaemonSet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSetSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_strategy: Option<DaemonSetUpdateStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_history_limit: Option<i32>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSetUpdateStrategy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_update: Option<DaemonSetRollingUpdate>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSetRollingUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_unavailable: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_surge: Option<Value>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a Deployment.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_history_limit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_deadline_seconds: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<DeploymentStrategy>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentStrategy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_update: Option<DeploymentRollingUpdate>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentRollingUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_surge: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_unavailable: Option<Value>,
    #[serde(flatten)]
    pub rest: Value,
}

/// A pod template that gets *written back* by defaulting (Job's
/// `spec.template`, CronJob's `spec.jobTemplate.spec.template`). Unlike
/// `TemplateLabelsPeek` (read-only), this type must preserve every field the
/// template already has on round-trip — `metadata`/`spec` each carry their
/// own `rest` so that e.g. `containers` (on `spec`) or `ownerReferences` (on
/// `metadata`, in principle) are never dropped when the template is
/// re-serialized after defaulting.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DefaultingPodTemplate {
    #[serde(default)]
    pub metadata: DefaultingPodTemplateMeta,
    #[serde(default)]
    pub spec: DefaultingPodTemplateSpec,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DefaultingPodTemplateMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<serde_json::Map<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Map<String, Value>>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DefaultingPodTemplateSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_service_links: Option<bool>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a Job. `template` is intentionally NOT included here:
/// `default_job` defaults it via a separate `DefaultingPodTemplate`
/// round-trip scoped to `spec.template` alone.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_limit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_limit_per_index: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallelism: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_selector: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<Value>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec` of a Service.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity_config: Option<SessionAffinityConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ports: Option<Vec<ServicePort>>,
    #[serde(default, rename = "clusterIP", skip_serializing_if = "Option::is_none")]
    pub cluster_ip: Option<String>,
    #[serde(
        default,
        rename = "clusterIPs",
        skip_serializing_if = "Option::is_none"
    )]
    pub cluster_ips: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_families: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_family_policy: Option<String>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAffinityConfig {
    #[serde(default, rename = "clientIP", skip_serializing_if = "Option::is_none")]
    pub client_ip: Option<ClientIpConfig>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientIpConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<i64>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServicePort {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    /// `IntOrString` upstream (may be a named container port) — kept opaque.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_port: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_port: Option<Value>,
    #[serde(flatten)]
    pub rest: Value,
}

/// `spec.behavior` of a HorizontalPodAutoscaler.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HpaBehavior {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_up: Option<HpaScalingRules>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale_down: Option<HpaScalingRules>,
    #[serde(flatten)]
    pub rest: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HpaScalingRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stabilization_window_seconds: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select_policy: Option<String>,
    /// Kept opaque: `default_hpa` only ever checks presence and overwrites
    /// the whole array with a literal default; it never reads individual
    /// policy entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policies: Option<Value>,
    #[serde(flatten)]
    pub rest: Value,
}

/// Upstream `metav1.Condition` — the {type, status, reason, message,
/// lastTransitionTime, observedGeneration} shape upstream reuses byte-for-byte
/// across many resources (APIService availability, and future condition-bearing
/// kinds). Hand-rolled once here so each such consumer shares one struct instead
/// of each reimplementing a near-identical one. CSR approval keeps its own
/// `CsrCondition` rather than this type because its wire shape genuinely
/// diverges: `lastUpdateTime` in addition to `lastTransitionTime`, and no
/// `observedGeneration`.
///
/// First consumer: `handlers/aggregation.rs`'s `upsert_available_condition`
/// (APIService's `status.conditions[type=Available]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// Upstream apiregistration/v1 `APIServiceStatus` — the only field upstream reasons
/// about is `conditions` (the aggregator's own Available-condition sweep,
/// `handlers/aggregation.rs::upsert_available_condition`, already reads and writes this
/// shape via `Condition`; this is the write-boundary counterpart for the `/status`
/// subresource itself, wired through `status_dispatch`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApiServiceStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// ResourceQuotaStatus — typed status for ResourceQuota objects
// ---------------------------------------------------------------------------

/// Typed status for a ResourceQuota object. `hard`/`used` are the only two fields
/// upstream defines (`generated.proto`'s `ResourceQuotaStatus`) and the only two the
/// quota reconciler (`quota.rs`) reads and writes on every pod create/delete/resize.
///
/// Map values are `serde_json::Value`, not `String`: upstream's `resource.Quantity`
/// JSON decoder accepts both a quoted string (`"4"`) and a bare JSON number (`4`) for
/// the same value, so a `String`-typed map would reject the (valid) bare-number form
/// as a decode failure.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ResourceQuotaStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// PodStatus — typed status for Pod objects
// ---------------------------------------------------------------------------

/// A single `status.conditions[]` entry on a Pod. Diverges from the generic
/// `Condition` struct (APIService/etc): a `PodCondition` additionally carries
/// `lastProbeTime`, matching upstream's `generated.proto` `PodCondition` message.
///
/// Unlike `CsrCondition`, `type` is the only required field here. `merge_conditions`
/// already preserves a prior non-missing `status` when merging a partial kubelet resync
/// entry (`{"observedGeneration":1,"type":"Ready"}`, no `status`) onto an EXISTING stored
/// condition of the same `type` — the merge loop simply never touches a key absent from the
/// patch. So `status` being `Option` only matters for the two paths that skip that merge:
/// a brand-new condition `type` seen for the first time (pushed as-is), and the
/// `!stored.is_array()` whole-array-replacement branch (e.g. `status.conditions` was absent
/// or non-array before this write). Either path must not fail the whole status write just
/// because the incoming entry's `status` is momentarily absent.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodCondition {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// All other fields on this condition preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a Pod object. Enumerates only the fields u7s validates, defaults,
/// stamps, or routes on: `phase`/`conditions` (pod-creation default-stamping in
/// `create_pod`, readiness read by the endpoints controller),
/// `podIP`/`podIPs`/`hostIP` (the hostNetwork podIP override in `apply_status_patch`,
/// and `status.podIP` field-selector routing), `startTime`/`qosClass` (stamped at
/// admission), `resize` (the in-place-resize stamp `apply_resize_patch` writes), and
/// `containerStatuses` (kept opaque — u7s never reads inside a container status, only
/// strategic-merges and passes the array through).
///
/// Kubelet writes many more fields (`message`, `reason`, `nominatedNodeName`,
/// `hostIPs`, `initContainerStatuses`, `ephemeralContainerStatuses`,
/// `observedGeneration`, DRA claim statuses, ...) — all of them survive round-trips
/// via `rest`, since Pod status is kubelet-owned and field-rich: under-enumerating a
/// field here costs "not validated yet", never data loss.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<PodCondition>>,
    #[serde(rename = "podIP", default, skip_serializing_if = "Option::is_none")]
    pub pod_ip: Option<String>,
    /// Kept opaque: u7s only ever writes this wholesale (`[{"ip": host_ip}]`) or
    /// passes the kubelet's array through untouched; nothing reads individual entries.
    #[serde(rename = "podIPs", default, skip_serializing_if = "Option::is_none")]
    pub pod_ips: Option<serde_json::Value>,
    #[serde(rename = "hostIP", default, skip_serializing_if = "Option::is_none")]
    pub host_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qos_class: Option<String>,
    /// Kept opaque: u7s strategic-merges this array by container name but never reads
    /// or validates a container status's own subfields (state, restartCount, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_statuses: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize: Option<String>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Shared condition shapes for the status_dispatch bulk-registered kinds
//
// Every struct below enumerates exactly the top-level scalar fields of its
// upstream status type (per the vendored `k8s.io/api/.../generated.proto`,
// the mechanical transcription of upstream 1.36 Go behavior) plus
// `#[serde(flatten)] rest` for everything else. Nested nontrivial structures
// (load-balancer ingress points, DRA allocation results, kubelet NodeInfo,
// ...) are deliberately left inside `rest` rather than modeled field-by-field:
// nothing in u7s reasons about their sub-fields, so typing them would add
// decode surface without any validation payoff, and — since `rest` already
// preserves them verbatim — leaving them opaque costs nothing.
// ---------------------------------------------------------------------------

/// The `type`/`status`/`lastTransitionTime`/`reason`/`message`/`lastUpdateTime` condition
/// shape shared, byte-for-byte or as a safe superset, by `DeploymentCondition`,
/// `ReplicaSetCondition`, `StatefulSetCondition`, `DaemonSetCondition`,
/// `ReplicationControllerCondition`, `FlowSchemaCondition`,
/// `PriorityLevelConfigurationCondition`, and autoscaling/v2's
/// `HorizontalPodAutoscalerCondition` — none of these are `metav1.Condition` (the generic
/// `Condition` struct above), so reusing `Condition` here would silently drop
/// `lastUpdateTime` (Deployment's only) via its own lack of a `rest` field. `last_update_time`
/// is `None` for every kind that doesn't have it on the wire; being `Option` makes that safe.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkloadCondition {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// All other fields on this condition preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// `NodeCondition`'s wire shape: `type`/`status`/`lastHeartbeatTime`/`lastTransitionTime`/
/// `reason`/`message`. `lastHeartbeatTime` (kubelet re-stamps this on every periodic status
/// resync) is not on any other condition struct here, so it needs its own type rather than
/// reusing `WorkloadCondition` or `Condition` — either would silently drop it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeCondition {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// All other fields on this condition preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// apps/v1 workload statuses — Deployment, ReplicaSet, StatefulSet, DaemonSet
// ---------------------------------------------------------------------------

/// Typed status for a Deployment object. Source: `apps/v1/generated.proto`'s
/// `DeploymentStatus` — every top-level scalar field it defines; `conditions` uses
/// `WorkloadCondition` (Deployment's own condition carries `lastUpdateTime`, which the
/// generic `Condition` struct lacks a `rest` field to preserve).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminating_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a ReplicaSet object. Source: `apps/v1/generated.proto`'s
/// `ReplicaSetStatus`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaSetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fully_labeled_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminating_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a StatefulSet object. Source: `apps/v1/generated.proto`'s
/// `StatefulSetStatus`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatefulSetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_replicas: Option<i32>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a DaemonSet object. Source: `apps/v1/generated.proto`'s
/// `DaemonSetStatus`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_number_scheduled: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_misscheduled: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_number_scheduled: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_ready: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_number_scheduled: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_available: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_unavailable: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// batch/v1 — Job, CronJob
// ---------------------------------------------------------------------------

/// Typed status for a Job object. Source: `batch/v1/generated.proto`'s `JobStatus`.
/// `conditions` reuses `PodCondition`: `JobCondition`'s shape (type/status/lastProbeTime/
/// lastTransitionTime/reason/message) is a subset of `PodCondition`'s, and `PodCondition`
/// already carries a `rest` catch-all so nothing is dropped. `uncountedTerminatedPods` (a
/// nested struct) stays in `rest` — nothing in u7s reasons about its sub-fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<PodCondition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub succeeded: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminating: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_indexes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_indexes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<i32>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a CronJob object. Source: `batch/v1/generated.proto`'s `CronJobStatus`.
/// `active` (a list of `ObjectReference`s) stays in `rest` — it is the only field on this
/// type with any internal structure, and nothing in u7s reasons about its sub-fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct CronJobStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_schedule_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_successful_time: Option<String>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// core/v1 — PersistentVolume, PersistentVolumeClaim, ReplicationController, Node
// ---------------------------------------------------------------------------

/// Typed status for a PersistentVolume object, used by `status_dispatch`. Source:
/// `core/v1/generated.proto`'s `PersistentVolumeStatus` — every field it defines (all four
/// are scalars; there is no `conditions` field on this type upstream). Distinct from
/// `PersistentVolumeStatusFields` in the defaulting section above: that struct exists only to
/// read/write `phase` at create-time defaulting and is shared with PVC for that narrow
/// purpose; this one is the full status-subresource decode surface for PV specifically.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PersistentVolumeStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_phase_transition_time: Option<String>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a PersistentVolumeClaim object, used by `status_dispatch`. Source:
/// `core/v1/generated.proto`'s `PersistentVolumeClaimStatus`. `capacity`/`allocatedResources`
/// map values are `serde_json::Value`, not `String`, for the same reason as
/// `ResourceQuotaStatus`: upstream's `resource.Quantity` JSON decoder accepts both a quoted
/// string and a bare JSON number for the same value. `conditions` reuses `PodCondition` —
/// `PersistentVolumeClaimCondition`'s shape (type/status/lastProbeTime/lastTransitionTime/
/// reason/message) is a subset of it, and this is exactly the field the CSI conformance
/// test '\[sig-storage\] PersistentVolumes CSI Conformance should apply changes to a pv/pvc
/// status' patches and reads back (see status.rs's `pvc_status_conditions_persisted_via_patch`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PersistentVolumeClaimStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_modes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<PodCondition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocated_resources: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocated_resource_statuses: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_volume_attributes_class_name: Option<String>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a ReplicationController object. Source: `core/v1/generated.proto`'s
/// `ReplicationControllerStatus`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ReplicationControllerStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fully_labeled_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a Node object, used by `status_dispatch`. Source: `core/v1/generated.proto`'s
/// `NodeStatus`. `capacity`/`allocatable` are the scheduler's own fit-check inputs (read as raw
/// `Value` over HTTP by the scheduler crate, external to this typed decode, but the same
/// Quantity-ambiguity reasoning as `ResourceQuotaStatus` applies to their map values).
/// `conditions` uses the dedicated `NodeCondition` (see its doc comment for why). Every other
/// field (`addresses`, `daemonEndpoints`, `nodeInfo`, `images`, `volumesInUse`,
/// `volumesAttached`, `config`) is a nested structure nothing in u7s reasons about the
/// sub-fields of, so it stays in `rest`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocatable: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<NodeCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// autoscaling/v1 and autoscaling/v2 — HorizontalPodAutoscaler
//
// Two distinct structs, not one shared by version: v1 and v2 have genuinely
// different wire shapes (v1 has no `conditions`/`currentMetrics`; v2 replaces v1's
// `currentCPUUtilizationPercentage` scalar with the generic `currentMetrics` list).
// status_dispatch keys on the full (apiVersion, kind) pair for exactly this reason —
// see that module's doc comment.
// ---------------------------------------------------------------------------

/// Typed status for a autoscaling/v1 HorizontalPodAutoscaler. Source:
/// `autoscaling/v1/generated.proto`'s `HorizontalPodAutoscalerStatus` — every field it
/// defines (all scalars). `currentCPUUtilizationPercentage` needs an explicit `rename`:
/// `rename_all = "camelCase"` would otherwise produce `currentCpuUtilizationPercentage`,
/// not upstream's all-caps `CPU`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HorizontalPodAutoscalerStatusV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scale_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_replicas: Option<i32>,
    #[serde(
        rename = "currentCPUUtilizationPercentage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub current_cpu_utilization_percentage: Option<i32>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for an autoscaling/v2 HorizontalPodAutoscaler. Source:
/// `autoscaling/v2/generated.proto`'s `HorizontalPodAutoscalerStatus`. `currentMetrics` (a
/// nested list of `MetricStatus`) stays in `rest` — nothing in u7s reasons about individual
/// metric entries. `conditions` uses `WorkloadCondition`: `HorizontalPodAutoscalerCondition`'s
/// shape (type/status/lastTransitionTime/reason/message) is a subset of it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct HorizontalPodAutoscalerStatusV2 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_scale_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// networking.k8s.io/v1 — Ingress, ServiceCIDR
// ---------------------------------------------------------------------------

/// Typed status for an Ingress object. Source: `networking/v1/generated.proto`'s
/// `IngressStatus` — its only field, `loadBalancer`, is itself a nested structure
/// (`IngressLoadBalancerStatus`) nothing in u7s reasons about the sub-fields of, so it stays
/// in `rest`. The struct still exists (rather than skipping Ingress) so that a scalar/array
/// `status` on Ingress is rejected the same way every other registered built-in's is.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct IngressStatus {
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a ServiceCIDR object. Source: `networking/v1/generated.proto`'s
/// `ServiceCIDRStatus`, whose only field, `conditions`, is explicitly typed
/// `metav1.Condition` upstream — the generic `Condition` struct above is the exact match,
/// no reuse-with-superset needed.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServiceCidrStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a StorageVersionMigration object. Source:
/// `storagemigration/v1/generated.proto`'s `StorageVersionMigrationStatus`: `conditions` is a
/// plain `metav1.Condition` list and `resourceVersion` a string.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct StorageVersionMigrationStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_version: Option<String>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// storage.k8s.io/v1 — VolumeAttachment
// ---------------------------------------------------------------------------

/// Typed status for a VolumeAttachment object. Source: `storage/v1/generated.proto`'s
/// `VolumeAttachmentStatus`. `attached` is the external-attacher CSI sidecar's primary
/// output signal. `attachError`/`detachError` (each a small `time`/`message`/`errorCode`
/// struct) stay in `rest` — nothing in u7s reasons about their sub-fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VolumeAttachmentStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_metadata: Option<std::collections::BTreeMap<String, String>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// flowcontrol.apiserver.k8s.io/v1 — FlowSchema, PriorityLevelConfiguration
// ---------------------------------------------------------------------------

/// Typed status for a FlowSchema object. Source: `flowcontrol/v1/generated.proto`'s
/// `FlowSchemaStatus`, whose only field is `conditions`. `FlowSchemaCondition`'s shape
/// (type/status/lastTransitionTime/reason/message) is a subset of `WorkloadCondition`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FlowSchemaStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a PriorityLevelConfiguration object. Source:
/// `flowcontrol/v1/generated.proto`'s `PriorityLevelConfigurationStatus`, whose only field is
/// `conditions`. `PriorityLevelConfigurationCondition`'s shape is the same subset of
/// `WorkloadCondition` as `FlowSchemaCondition`'s.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PriorityLevelConfigurationStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<WorkloadCondition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// admissionregistration.k8s.io/v1 — ValidatingAdmissionPolicy(+Binding)
// ---------------------------------------------------------------------------

/// Typed status for a ValidatingAdmissionPolicy object. Source:
/// `admissionregistration/v1/generated.proto`'s `ValidatingAdmissionPolicyStatus`.
/// `conditions` is explicitly typed `metav1.Condition` upstream, so the generic `Condition`
/// struct is the exact match. `typeChecking` (a nested `expressionWarnings` list) stays in
/// `rest` — nothing in u7s reasons about its sub-fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ValidatingAdmissionPolicyStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a ValidatingAdmissionPolicyBinding object. Upstream's
/// `ValidatingAdmissionPolicyBinding` type (`admissionregistration/v1/generated.proto`) has
/// no `status` field at all — u7s's resource registry nonetheless marks this kind
/// `has_status=true` (a pre-existing, wider-than-upstream `/status` route), so this struct
/// exists purely to give that route the same scalar/array-status rejection every other
/// registered built-in gets; there is nothing upstream-defined to enumerate.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ValidatingAdmissionPolicyBindingStatus {
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// resource.k8s.io/v1 — ResourceClaim, DeviceClass (Dynamic Resource Allocation)
// ---------------------------------------------------------------------------

/// Typed status for a ResourceClaim object. Source: `resource/v1/generated.proto`'s
/// `ResourceClaimStatus`: `allocation`, `reservedFor`, and `devices` are its only three
/// fields, and all three are nested structures (allocation results, consumer references,
/// per-device driver status) nothing in u7s reasons about the sub-fields of — so every field
/// stays in `rest`. The struct still exists so a scalar/array `status` is rejected the same
/// way every other registered built-in's is.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ResourceClaimStatus {
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a DeviceClass object. Upstream's `DeviceClass` type
/// (`resource/v1/generated.proto`) has no `status` field at all — same situation as
/// `ValidatingAdmissionPolicyBindingStatus` above: u7s's registry marks this kind
/// `has_status=true` regardless, so this struct exists purely to reject a scalar/array
/// status on that route.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct DeviceClassStatus {
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

/// Typed status for a DeviceTaintRule. Source: `resource/v1/generated.proto`'s
/// `DeviceTaintRuleStatus`, whose only field is `conditions`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct DeviceTaintRuleStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// certificates.k8s.io/v1 — PodCertificateRequest
// ---------------------------------------------------------------------------

/// Typed status for a PodCertificateRequest object. Source: upstream
/// `staging/src/k8s.io/api/certificates/v1/types.go`'s `PodCertificateRequestStatus`
/// (not vendored as a `.proto` in this repo). `conditions` is `[]metav1.Condition` upstream,
/// so the generic `Condition` struct is the exact match. `certificateChain`/`notBefore`/
/// `beginRefreshAt`/`notAfter` are upstream-documented as immutable once set by the signer
/// via this exact subresource, even though u7s does not yet enforce that immutability
/// itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodCertificateRequestStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_chain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub begin_refresh_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<String>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// policy/v1 — PodDisruptionBudget
// ---------------------------------------------------------------------------

/// Typed status for a PodDisruptionBudget object. Source: `policy/v1/generated.proto`'s
/// `PodDisruptionBudgetStatus` — every top-level field it defines. `conditions` is
/// `[]metav1.Condition` upstream, so the generic `Condition` struct is the exact match.
/// `disruptedPods` maps a pod name to the RFC3339 timestamp the eviction handler processed
/// its eviction at (`map<string, meta.v1.Time>`, which marshals to a JSON string, not an
/// object) — `pods.rs`'s `decrement_pdb_disruptions_allowed` is the only writer of this map,
/// and this typed decode is what makes a client-forged non-object `status` (the panic vector
/// that map-indexing into it hits) rejected before it ever reaches that eviction-spend path.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodDisruptionBudgetStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disrupted_pods: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disruptions_allowed: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_healthy: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired_healthy: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_pods: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    /// All other status fields preserved opaquely.
    #[serde(flatten)]
    #[schemars(skip)]
    pub rest: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Kubernetes object store type
// ---------------------------------------------------------------------------

/// Every Kubernetes object in memory.
/// Body is kept as a serde_json::Value for cheap pass-through.
/// Accessors parse individual fields on demand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Object {
    #[serde(flatten)]
    pub body: Value,
}

impl Object {
    pub fn name(&self) -> Option<&str> {
        self.body["metadata"]["name"].as_str()
    }

    pub fn resource_version(&self) -> Option<&str> {
        self.body["metadata"]["resourceVersion"].as_str()
    }

    pub fn set_resource_version(&mut self, rv: u64) {
        self.body["metadata"]["resourceVersion"] = Value::String(rv.to_string());
    }

    pub fn to_bytes(&self) -> Bytes {
        // serde_json::Value always serializes to a Vec<u8>: the writer
        // (Vec<u8>) never produces I/O errors and Value holds only
        // JSON-representable data.
        Bytes::from(
            serde_json::to_vec(&self.body).expect("serde_json::Value is always serializable"),
        )
    }

    pub fn from_bytes(bytes: &Bytes) -> Result<Self, serde_json::Error> {
        let body: Value = serde_json::from_slice(bytes)?;
        Ok(Self { body })
    }
}

#[cfg(test)]
mod namespace_status_tests {
    use super::*;

    /// NamespacePhase::Active must serialize to the string "Active".
    /// kubectl displays the phase string directly; a wrong serialization would
    /// show garbage in `kubectl get ns` output.
    #[test]
    fn namespace_phase_active_serializes_correctly() {
        let v = serde_json::to_value(&NamespacePhase::Active).unwrap();
        assert_eq!(v, "Active");
    }

    /// NamespacePhase::Terminating must serialize to the string "Terminating".
    /// The apiserver pattern-matches this value to gate namespace deletion;
    /// a wrong string would silently allow operations on a terminating namespace.
    #[test]
    fn namespace_phase_terminating_serializes_correctly() {
        let v = serde_json::to_value(&NamespacePhase::Terminating).unwrap();
        assert_eq!(v, "Terminating");
    }

    /// NamespaceStatus must serialize to {"phase":"Active"} so that a Namespace stored
    /// with typed construction matches what clients (kubectl) expect to read back.
    /// A field rename regression would silently produce wrong JSON without this test.
    #[test]
    fn namespace_status_serializes_to_phase_key() {
        let s = NamespaceStatus {
            phase: Some(NamespacePhase::Active),
            rest: serde_json::Value::Object(Default::default()),
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["phase"], "Active");
    }

    /// NamespaceStatus must round-trip through JSON so stored values can be read back.
    #[test]
    fn namespace_status_round_trips() {
        let original = NamespaceStatus {
            phase: Some(NamespacePhase::Terminating),
            rest: serde_json::Value::Object(Default::default()),
        };
        let v = serde_json::to_value(&original).unwrap();
        let restored: NamespaceStatus = serde_json::from_value(v).unwrap();
        assert_eq!(restored.phase, Some(NamespacePhase::Terminating));
    }

    /// NamespaceStatus with unknown status fields must preserve them on round-trip.
    /// Kubernetes controllers may write arbitrary extra fields into status; dropping
    /// them on a read-modify-write cycle would silently corrupt the stored object.
    #[test]
    fn namespace_status_round_trips_with_unknown_fields() {
        let json = serde_json::json!({
            "phase": "Active",
            "conditions": [{"type": "NamespaceDeletionContentFailure", "status": "False"}],
            "unknownFutureField": "preserved"
        });
        let status: NamespaceStatus = serde_json::from_value(json).unwrap();
        assert_eq!(status.phase, Some(NamespacePhase::Active));

        // Re-serialize and verify all fields survive
        let out = serde_json::to_value(&status).unwrap();
        assert_eq!(out["phase"], "Active");
        assert_eq!(
            out["conditions"][0]["type"],
            "NamespaceDeletionContentFailure"
        );
        assert_eq!(
            out["unknownFutureField"], "preserved",
            "unknown status fields must survive round-trip via rest — \
             losing them corrupts objects that other controllers wrote"
        );
    }
}

#[cfg(test)]
mod object_meta_tests {
    use super::*;

    /// ObjectMeta must deserialize all fields from a fully-populated JSON object.
    /// Missing any field means the typed API cannot enforce correctness at the
    /// conversion site — a typo in a raw string key is a silent data-loss path.
    #[test]
    fn object_meta_deserializes_all_fields() {
        let json = serde_json::json!({
            "name": "my-pod",
            "generateName": "my-",
            "namespace": "default",
            "uid": "abc-123",
            "resourceVersion": "42",
            "creationTimestamp": "2024-01-01T00:00:00Z",
            "deletionTimestamp": "2024-01-02T00:00:00Z",
            "finalizers": ["my.io/cleanup"],
            "labels": {"app": "nginx"},
            "annotations": {"note": "val"}
        });
        let meta: ObjectMeta = serde_json::from_value(json).unwrap();
        assert_eq!(meta.name.as_deref(), Some("my-pod"));
        assert_eq!(meta.generate_name.as_deref(), Some("my-"));
        assert_eq!(meta.namespace.as_deref(), Some("default"));
        assert_eq!(meta.uid.as_deref(), Some("abc-123"));
        assert_eq!(meta.resource_version.as_deref(), Some("42"));
        assert_eq!(
            meta.creation_timestamp.as_deref(),
            Some("2024-01-01T00:00:00Z")
        );
        assert_eq!(
            meta.deletion_timestamp.as_deref(),
            Some("2024-01-02T00:00:00Z")
        );
        assert_eq!(
            meta.finalizers.as_deref(),
            Some(["my.io/cleanup".to_string()].as_slice())
        );
        assert_eq!(
            meta.labels
                .as_ref()
                .and_then(|l| l.get("app"))
                .map(|s| s.as_str()),
            Some("nginx")
        );
        assert_eq!(
            meta.annotations
                .as_ref()
                .and_then(|a| a.get("note"))
                .map(|s| s.as_str()),
            Some("val")
        );
    }

    /// ObjectMeta must use Option::None for every field when the JSON object is empty.
    /// This is the parse-at-boundary default: missing fields are absent, not panic-inducing.
    #[test]
    fn object_meta_defaults_missing_optional_fields() {
        let meta: ObjectMeta = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(meta.name.is_none());
        assert!(meta.generate_name.is_none());
        assert!(meta.namespace.is_none());
        assert!(meta.uid.is_none());
        assert!(meta.resource_version.is_none());
        assert!(meta.creation_timestamp.is_none());
        assert!(meta.deletion_timestamp.is_none());
        assert!(meta.finalizers.is_none());
        assert!(meta.labels.is_none());
        assert!(meta.annotations.is_none());
        assert!(meta.owner_references.is_none());
        assert!(meta.managed_fields.is_none());
        assert!(meta.generation.is_none());
        assert!(meta.deletion_grace_period_seconds.is_none());
    }

    /// generateName and deletionTimestamp use Kubernetes camelCase names in the wire format.
    /// A wrong rename annotation silently produces snake_case JSON, breaking all clients.
    #[test]
    fn object_meta_camel_case_round_trips() {
        let original = serde_json::json!({
            "generateName": "job-",
            "deletionTimestamp": "2024-06-01T12:00:00Z"
        });
        let meta: ObjectMeta = serde_json::from_value(original.clone()).unwrap();
        assert_eq!(meta.generate_name.as_deref(), Some("job-"));
        assert_eq!(
            meta.deletion_timestamp.as_deref(),
            Some("2024-06-01T12:00:00Z")
        );

        let serialized = serde_json::to_value(&meta).unwrap();
        assert_eq!(serialized["generateName"], "job-");
        assert_eq!(serialized["deletionTimestamp"], "2024-06-01T12:00:00Z");
        // Snake_case variants must be absent — they would not be understood by kubectl
        assert!(serialized.get("generate_name").is_none());
        assert!(serialized.get("deletion_timestamp").is_none());
    }

    /// ObjectMeta must omit None fields from serialization.
    /// Emitting null for absent optional fields wastes bytes and confuses clients
    /// that check for key presence to determine whether a field is set.
    #[test]
    fn object_meta_serialization_omits_none_fields() {
        let meta = ObjectMeta {
            name: Some("my-obj".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_value(&meta).unwrap();
        assert_eq!(json["name"], "my-obj");
        // All other None fields must not appear in the serialized output
        assert!(json.get("generateName").is_none());
        assert!(json.get("namespace").is_none());
        assert!(json.get("uid").is_none());
        assert!(json.get("resourceVersion").is_none());
        assert!(json.get("creationTimestamp").is_none());
        assert!(json.get("deletionTimestamp").is_none());
        assert!(json.get("finalizers").is_none());
        assert!(json.get("labels").is_none());
        assert!(json.get("annotations").is_none());
        assert!(json.get("ownerReferences").is_none());
        assert!(json.get("managedFields").is_none());
        assert!(json.get("generation").is_none());
        assert!(json.get("deletionGracePeriodSeconds").is_none());
    }

    /// A metadata object with two ownerReferences (Job + ReplicaSet, one marked as the
    /// controller, one carrying blockOwnerDeletion) must round-trip through ObjectMeta
    /// byte-identically. The GC cascade-delete path only reasons about reference identity
    /// after this round-trip; if any of the six upstream fields were silently dropped or
    /// renamed on the way through the typed struct, a live-owner check could pass or fail
    /// depending on which fields survived, corrupting cascade-delete decisions.
    #[test]
    fn object_meta_owner_references_round_trip_byte_identical() {
        let meta = ObjectMeta {
            owner_references: Some(vec![
                OwnerReference {
                    api_version: "batch/v1".to_string(),
                    kind: "Job".to_string(),
                    name: "my-job".to_string(),
                    uid: "job-uid-1".to_string(),
                    controller: Some(true),
                    block_owner_deletion: None,
                },
                OwnerReference {
                    api_version: "apps/v1".to_string(),
                    kind: "ReplicaSet".to_string(),
                    name: "my-rs".to_string(),
                    uid: "rs-uid-2".to_string(),
                    controller: None,
                    block_owner_deletion: Some(true),
                },
            ]),
            ..Default::default()
        };
        let first_pass = serde_json::to_vec(&serde_json::to_value(&meta).unwrap()).unwrap();
        let restored: ObjectMeta = serde_json::from_slice(&first_pass).unwrap();
        let second_pass = serde_json::to_vec(&serde_json::to_value(&restored).unwrap()).unwrap();
        assert_eq!(
            first_pass, second_pass,
            "ownerReferences must survive a serialize/deserialize round-trip byte-for-byte — \
             a dropped or reordered field here would corrupt the GC cascade-delete's \
             live-owner check"
        );
        assert_eq!(restored.owner_references, meta.owner_references);
    }

    /// ObjectMeta must not add an `ownerReferences: null` key when the source metadata never
    /// had one. Every object stored before this field existed lacks the key entirely; if the
    /// round-trip through ObjectMeta introduced an explicit null, every subsequent
    /// read-modify-write of such an object would grow an extra key, and clients that check
    /// for key presence to detect "has owners" would start seeing false positives.
    #[test]
    fn object_meta_without_owner_references_wire_format_unchanged() {
        let original = serde_json::json!({
            "name": "my-pod",
            "namespace": "default",
            "uid": "abc-123"
        });
        let original_bytes = serde_json::to_vec(&original).unwrap();
        let meta: ObjectMeta = serde_json::from_value(original).unwrap();
        let round_tripped_bytes =
            serde_json::to_vec(&serde_json::to_value(&meta).unwrap()).unwrap();
        assert_eq!(
            round_tripped_bytes, original_bytes,
            "ObjectMeta without ownerReferences must serialize back byte-identical; an \
             ownerReferences:null key would silently appear on every object never touched \
             by an owner"
        );
    }

    /// A metadata object with two managedFields entries (one fully populated server-side-apply
    /// record with a fieldsV1 tree, one minimal update record with only the required manager/
    /// operation) must round-trip through ObjectMeta byte-identically. This
    /// matters: tightening watch/PartialObjectMetadata handling to a full ObjectMeta round-trip is
    /// only safe once managedFields survives it — before this field existed, any object with
    /// server-side-apply history would silently lose its field-ownership record on that path.
    #[test]
    fn object_meta_managed_fields_round_trip_byte_identical() {
        let meta = ObjectMeta {
            managed_fields: Some(vec![
                ManagedFieldsEntry {
                    manager: "kubectl".to_string(),
                    operation: "Apply".to_string(),
                    api_version: "v1".to_string(),
                    time: Some("2024-06-01T12:00:00Z".to_string()),
                    fields_type: Some("FieldsV1".to_string()),
                    fields_v1: Some(serde_json::json!({"f:metadata": {"f:labels": {}}})),
                    subresource: Some("status".to_string()),
                },
                ManagedFieldsEntry {
                    manager: "kube-controller-manager".to_string(),
                    operation: "Update".to_string(),
                    api_version: "v1".to_string(),
                    time: None,
                    fields_type: None,
                    fields_v1: None,
                    subresource: None,
                },
            ]),
            ..Default::default()
        };
        let first_pass = serde_json::to_vec(&serde_json::to_value(&meta).unwrap()).unwrap();
        let restored: ObjectMeta = serde_json::from_slice(&first_pass).unwrap();
        let second_pass = serde_json::to_vec(&serde_json::to_value(&restored).unwrap()).unwrap();
        assert_eq!(
            first_pass, second_pass,
            "managedFields must survive a serialize/deserialize round-trip byte-for-byte — a \
             dropped or reordered field here would corrupt server-side-apply's field-ownership \
             record for every subsequent apply"
        );
        assert_eq!(restored.managed_fields, meta.managed_fields);
    }

    /// ObjectMeta must not add a `managedFields: null` key when the source metadata never had
    /// one. Every object never touched by server-side apply lacks the key entirely; if the
    /// round-trip through ObjectMeta introduced an explicit null, clients that check for key
    /// presence to detect "has been server-side-applied" would start seeing false positives,
    /// and every such read-modify-write would grow an extra key.
    #[test]
    fn object_meta_without_managed_fields_wire_format_unchanged() {
        let original = serde_json::json!({
            "name": "my-pod",
            "namespace": "default",
            "uid": "abc-123"
        });
        let original_bytes = serde_json::to_vec(&original).unwrap();
        let meta: ObjectMeta = serde_json::from_value(original).unwrap();
        let round_tripped_bytes =
            serde_json::to_vec(&serde_json::to_value(&meta).unwrap()).unwrap();
        assert_eq!(
            round_tripped_bytes, original_bytes,
            "ObjectMeta without managedFields must serialize back byte-identical; a \
             managedFields:null key would silently appear on every object never touched by \
             server-side apply"
        );
    }

    /// A metadata object with generation and deletionGracePeriodSeconds set (the state of a
    /// workload mid-graceful-termination) must round-trip through ObjectMeta byte-identically.
    /// This matters: tightening watch/PartialObjectMetadata handling to a full
    /// ObjectMeta round-trip is only safe once these fields survive it — before they existed,
    /// KCM's controllers would see a null generation on the projected object and silently skip
    /// reconciling it, and the kubelet would lose the grace period needed to know when to
    /// force-remove a terminating pod.
    #[test]
    fn object_meta_generation_and_deletion_grace_period_round_trip_byte_identical() {
        let meta = ObjectMeta {
            generation: Some(7),
            deletion_grace_period_seconds: Some(30),
            ..Default::default()
        };
        let first_pass = serde_json::to_vec(&serde_json::to_value(&meta).unwrap()).unwrap();
        let restored: ObjectMeta = serde_json::from_slice(&first_pass).unwrap();
        let second_pass = serde_json::to_vec(&serde_json::to_value(&restored).unwrap()).unwrap();
        assert_eq!(
            first_pass, second_pass,
            "generation and deletionGracePeriodSeconds must survive a serialize/deserialize \
             round-trip byte-for-byte — a dropped field here would reproduce the exact \
             'generation=null causes controllers to stop reconciling' bug defaults.rs warns \
             about"
        );
        assert_eq!(restored.generation, meta.generation);
        assert_eq!(
            restored.deletion_grace_period_seconds,
            meta.deletion_grace_period_seconds
        );
    }

    /// ObjectMeta must not add `generation: null` or `deletionGracePeriodSeconds: null` keys
    /// when the source metadata never had them. Every object written before these fields
    /// existed lacks the keys entirely; if the round-trip through ObjectMeta introduced
    /// explicit nulls, KCM's controllers reading metadata.generation would see a present-but-
    /// null value rather than an absent field, and every such read-modify-write would grow two
    /// extra keys.
    #[test]
    fn object_meta_without_generation_or_deletion_grace_period_wire_format_unchanged() {
        let original = serde_json::json!({
            "name": "my-pod",
            "namespace": "default",
            "uid": "abc-123"
        });
        let original_bytes = serde_json::to_vec(&original).unwrap();
        let meta: ObjectMeta = serde_json::from_value(original).unwrap();
        let round_tripped_bytes =
            serde_json::to_vec(&serde_json::to_value(&meta).unwrap()).unwrap();
        assert_eq!(
            round_tripped_bytes, original_bytes,
            "ObjectMeta without generation/deletionGracePeriodSeconds must serialize back \
             byte-identical; a generation:null or deletionGracePeriodSeconds:null key would \
             silently appear on every object never touched by these fields"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use serde_json::json;

    // APIVersions::v1 must set the correct kind, apiVersion, and embed the server address
    #[test]
    fn api_versions_v1_fields() {
        let av = APIVersions::v1("192.168.1.1:6443".to_string());
        assert_eq!(av.kind, "APIVersions");
        assert_eq!(av.api_version, "v1");
        assert_eq!(av.versions, &["v1"]);
        assert_eq!(av.server_address_by_client_cidrs.len(), 1);
        assert_eq!(
            av.server_address_by_client_cidrs[0].server_address,
            "192.168.1.1:6443"
        );
        assert_eq!(
            av.server_address_by_client_cidrs[0].client_cidr,
            "0.0.0.0/0"
        );
    }

    // APIVersions::v1 must serialize to valid JSON with the correct field names kubectl expects
    #[test]
    fn api_versions_v1_serializes() {
        let av = APIVersions::v1("localhost:6443".to_string());
        let json = serde_json::to_value(&av).unwrap();
        assert_eq!(json["kind"], "APIVersions");
        assert_eq!(json["apiVersion"], "v1");
        assert!(json["serverAddressByClientCIDRs"].is_array());
        assert_eq!(
            json["serverAddressByClientCIDRs"][0]["serverAddress"],
            "localhost:6443"
        );
    }

    // ApiResourceList::v1 must contain all expected core resources
    #[test]
    fn api_resource_list_v1_contains_core_resources() {
        let list = ApiResourceList::v1();
        assert_eq!(list.kind, "APIResourceList");
        assert_eq!(list.api_version, "v1");
        assert_eq!(list.group_version, "v1");
        let names: Vec<&str> = list.resources.iter().map(|r| r.name).collect();
        assert!(names.contains(&"pods"));
        assert!(names.contains(&"nodes"));
        assert!(names.contains(&"namespaces"));
        assert!(names.contains(&"services"));
        assert!(names.contains(&"secrets"));
        assert!(names.contains(&"serviceaccounts"));
        assert!(names.contains(&"configmaps"));
        assert!(names.contains(&"events"));
        // core v1 resources required for network and storage functionality
        assert!(
            names.contains(&"endpoints"),
            "endpoints must be in /api/v1 — kube-proxy and service routing depend on it"
        );
        assert!(
            names.contains(&"persistentvolumes"),
            "persistentvolumes must be in /api/v1 — cluster-scoped storage lifecycle requires it"
        );
        assert!(
            names.contains(&"persistentvolumeclaims"),
            "persistentvolumeclaims must be in /api/v1 — workloads request storage through PVCs"
        );
        assert!(
            names.contains(&"replicationcontrollers"),
            "replicationcontrollers must be in /api/v1 — legacy but required for API conformance"
        );
    }

    /// podtemplates must be advertised in /api/v1 discovery. kubectl resolves Kind -> resource
    /// name via client-side discovery (RESTMapper) before issuing any request, so without this
    /// entry `kubectl get/apply/describe podtemplates` fails locally with "the server doesn't
    /// have a resource type" — even though the registry (state.rs::build_registry) and the
    /// generic core-resource handlers already serve podtemplates correctly.
    #[test]
    fn podtemplates_advertised_in_v1_discovery() {
        let list = ApiResourceList::v1();
        let podtemplates = list
            .resources
            .iter()
            .find(|r| r.name == "podtemplates")
            .expect(
                "podtemplates absent from /api/v1 discovery — kubectl get/apply/describe \
                 podtemplates fails client-side before ever reaching the apiserver",
            );
        assert_eq!(
            podtemplates.singular_name, "podtemplate",
            "singularName must be 'podtemplate' so `kubectl get podtemplate <name>` resolves"
        );
        assert_eq!(
            podtemplates.kind, "PodTemplate",
            "kind must be 'PodTemplate' so kubectl maps the resource to the correct type"
        );
        assert!(
            podtemplates.namespaced,
            "podtemplates are namespaced — build_registry stores them per-namespace, \
             and mismatched discovery would send kubectl to the wrong URL shape"
        );
    }

    /// pods/resize must be advertised in /api/v1 discovery or client-go falls back
    /// to the regular replace endpoint, bypassing the resize-specific validation
    /// and generation-bump logic.
    ///
    /// All pod subresources (binding, ephemeralcontainers, eviction, log, resize, status)
    /// must be present so that discovery-aware clients can correctly route subresource requests.
    #[test]
    fn pod_subresources_advertised_in_v1_discovery() {
        let list = ApiResourceList::v1();
        let names: Vec<&str> = list.resources.iter().map(|r| r.name).collect();

        assert!(
            names.contains(&"pods/resize"),
            "pods/resize must be in /api/v1 — without it client-go falls back \
             to the replace endpoint and bypasses resize-specific handling"
        );
        assert!(
            names.contains(&"pods/status"),
            "pods/status must be in /api/v1 — kubelet and controllers patch pod status via this subresource"
        );
        assert!(
            names.contains(&"pods/log"),
            "pods/log must be in /api/v1 — kubectl logs depends on this subresource"
        );
        assert!(
            names.contains(&"pods/binding"),
            "pods/binding must be in /api/v1 — scheduler uses this to bind pods to nodes"
        );
        assert!(
            names.contains(&"pods/eviction"),
            "pods/eviction must be in /api/v1 — kubectl drain and PodDisruptionBudget enforcement use this"
        );
        assert!(
            names.contains(&"pods/ephemeralcontainers"),
            "pods/ephemeralcontainers must be in /api/v1 — kubectl debug uses this subresource"
        );

        // Verify pods/resize has the correct verbs for the resize protocol.
        let resize = list
            .resources
            .iter()
            .find(|r| r.name == "pods/resize")
            .expect("pods/resize must be in /api/v1");
        assert!(
            resize.verbs.contains(&"patch"),
            "pods/resize must advertise 'patch' verb — in-place resize uses PATCH"
        );
        assert!(
            resize.verbs.contains(&"update"),
            "pods/resize must advertise 'update' verb — in-place resize uses PUT"
        );
    }

    /// Core v1 resources must advertise "deletecollection" in their verbs list.
    ///
    /// The KCM namespace controller reads the API discovery and only calls
    /// deleteCollection on resources that include "deletecollection" in verbs.
    /// If the verb is missing, services linger after namespace deletion and the
    /// "kubernetes" finalizer is never removed, blocking namespace cleanup forever.
    #[test]
    fn core_resources_advertise_deletecollection_verb() {
        let list = ApiResourceList::v1();
        let services = list
            .resources
            .iter()
            .find(|r| r.name == "services")
            .expect("services must be in /api/v1");
        assert!(
            services.verbs.contains(&"deletecollection"),
            "services must advertise 'deletecollection' — without it the KCM \
             namespace controller skips deleteCollection and services linger \
             after namespace deletion"
        );
        let configmaps = list
            .resources
            .iter()
            .find(|r| r.name == "configmaps")
            .expect("configmaps must be in /api/v1");
        assert!(
            configmaps.verbs.contains(&"deletecollection"),
            "configmaps must advertise 'deletecollection' — namespace cleanup \
             requires deleteCollection for all namespaced resource types"
        );
    }

    // ApiResourceList::v1 must serialize with the correct camelCase field names
    #[test]
    fn api_resource_list_v1_serializes() {
        let list = ApiResourceList::v1();
        let json = serde_json::to_value(&list).unwrap();
        assert_eq!(json["kind"], "APIResourceList");
        assert_eq!(json["groupVersion"], "v1");
        // shortNames must be omitted when None (events has no shortNames)
        let resources = json["resources"].as_array().unwrap();
        let events = resources.iter().find(|r| r["name"] == "events").unwrap();
        assert!(events.get("shortNames").is_none());
        // pods must have shortNames
        let pods = resources.iter().find(|r| r["name"] == "pods").unwrap();
        assert_eq!(pods["shortNames"][0], "po");
    }

    // Namespace::parse must accept valid lowercase-alphanumeric-hyphen names
    #[test]
    fn namespace_parse_valid() {
        let ns = Namespace::parse("default").unwrap();
        assert_eq!(ns.as_str(), "default");
        let ns2 = Namespace::parse("kube-system").unwrap();
        assert_eq!(ns2.as_str(), "kube-system");
        let ns3 = Namespace::parse("ns123").unwrap();
        assert_eq!(ns3.as_str(), "ns123");
    }

    // Namespace::parse must reject empty string — empty is not a valid namespace
    #[test]
    fn namespace_parse_empty_is_error() {
        assert!(Namespace::parse("").is_err());
    }

    // Namespace::parse must reject names with uppercase letters
    #[test]
    fn namespace_parse_uppercase_is_error() {
        let err = Namespace::parse("Default").unwrap_err();
        assert!(err.contains("invalid namespace name"));
    }

    // Namespace::parse must reject names with special characters like underscores or dots
    #[test]
    fn namespace_parse_special_chars_is_error() {
        assert!(Namespace::parse("my_ns").is_err());
        assert!(Namespace::parse("my.ns").is_err());
        assert!(Namespace::parse("my ns").is_err());
        assert!(Namespace::parse("-a").is_err());
        assert!(Namespace::parse("a-").is_err());
        assert!(Namespace::parse(&"a".repeat(64)).is_err());
    }

    // Namespace::fmt must produce the bare string (used in log messages and error text)
    #[test]
    fn namespace_display() {
        let ns = Namespace::parse("default").unwrap();
        assert_eq!(format!("{ns}"), "default");
    }

    // Object::name must return the metadata.name field when present
    #[test]
    fn object_name_present() {
        let obj = Object {
            body: json!({"metadata": {"name": "my-pod"}}),
        };
        assert_eq!(obj.name(), Some("my-pod"));
    }

    // Object::name must return None when metadata.name is absent
    #[test]
    fn object_name_absent() {
        let obj = Object {
            body: json!({"metadata": {}}),
        };
        assert_eq!(obj.name(), None);
    }

    // Object::resource_version must return the metadata.resourceVersion string when present
    #[test]
    fn object_resource_version_present() {
        let obj = Object {
            body: json!({"metadata": {"resourceVersion": "42"}}),
        };
        assert_eq!(obj.resource_version(), Some("42"));
    }

    // Object::resource_version must return None when absent
    #[test]
    fn object_resource_version_absent() {
        let obj = Object {
            body: json!({"metadata": {}}),
        };
        assert_eq!(obj.resource_version(), None);
    }

    // Object::set_resource_version must overwrite the resourceVersion field
    #[test]
    fn object_set_resource_version() {
        let mut obj = Object {
            body: json!({"metadata": {"resourceVersion": "1"}}),
        };
        obj.set_resource_version(99);
        assert_eq!(obj.resource_version(), Some("99"));
    }

    // Object::to_bytes / from_bytes round-trip must preserve the body exactly
    #[test]
    fn object_bytes_round_trip() {
        let original = Object {
            body: json!({"metadata": {"name": "pod-a", "resourceVersion": "7"}, "spec": {}}),
        };
        let bytes = original.to_bytes();
        let restored = Object::from_bytes(&bytes).unwrap();
        assert_eq!(restored.name(), Some("pod-a"));
        assert_eq!(restored.resource_version(), Some("7"));
    }

    // Object::from_bytes must return an error on malformed JSON
    #[test]
    fn object_from_bytes_invalid_json() {
        let bad = Bytes::from_static(b"not json");
        assert!(Object::from_bytes(&bad).is_err());
    }
}

#[cfg(test)]
mod pod_spec_tests {
    use super::*;

    /// PodSpec must deserialize `nodeName` from camelCase JSON.
    /// The scheduler and field-selector handler read `node_name` to route pods;
    /// a wrong rename annotation silently leaves all pods unscheduled.
    #[test]
    fn pod_spec_deserializes_node_name() {
        let json = serde_json::json!({"nodeName": "worker-1"});
        let spec: PodSpec = serde_json::from_value(json).unwrap();
        assert_eq!(spec.node_name.as_deref(), Some("worker-1"));
    }

    /// PodSpec must default `node_name` to None when the field is absent.
    /// An unscheduled pod has no nodeName; None must not be confused with "".
    #[test]
    fn pod_spec_node_name_defaults_to_none() {
        let spec: PodSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(spec.node_name.is_none());
    }

    /// PodSpec must default `enable_service_links` to true when absent.
    /// Kubernetes always defaults this field on create; the kubelet panics if it
    /// is nil (CreateContainerConfigError). Defaulting here ensures typed structs
    /// match the wire behaviour.
    #[test]
    fn pod_spec_enable_service_links_defaults_to_true() {
        let spec: PodSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(
            spec.enable_service_links,
            "enableServiceLinks must default to true to match real kube-apiserver behaviour"
        );
    }

    /// PodSpec must respect an explicit `enableServiceLinks: false`.
    #[test]
    fn pod_spec_enable_service_links_false_is_preserved() {
        let json = serde_json::json!({"enableServiceLinks": false});
        let spec: PodSpec = serde_json::from_value(json).unwrap();
        assert!(!spec.enable_service_links);
    }

    /// PodSpec must not emit `nodeName` in serialized output when it is None.
    /// Emitting null would confuse clients that check for key presence.
    #[test]
    fn pod_spec_serialization_omits_absent_node_name() {
        let spec = PodSpec {
            node_name: None,
            enable_service_links: true,
            volumes: None,
        };
        let v = serde_json::to_value(&spec).unwrap();
        assert!(v.get("nodeName").is_none());
    }
}

#[cfg(test)]
mod pod_typed_fields_tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Round-trip: a full Pod JSON fixture is deserialized into typed structs
    // and re-serialized. No fields must be dropped (the `rest` flatten must
    // capture everything the typed fields don't claim).
    // -----------------------------------------------------------------------

    /// Volume must deserialize configMap.defaultMode and preserve untyped fields.
    ///
    /// The apiserver defaults defaultMode on create; if the typed struct drops
    /// other configMap fields (e.g. `name`, `items`) on round-trip, the pod's
    /// volume spec is silently corrupted.
    #[test]
    fn volume_config_map_round_trips_without_dropping_fields() {
        let json = serde_json::json!({
            "name": "my-cfg",
            "configMap": {
                "name": "app-config",
                "defaultMode": 420,
                "items": [{"key": "app.conf", "path": "app.conf"}]
            }
        });
        let vol: Volume = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(vol.name, "my-cfg");
        let cm = vol.config_map.as_ref().unwrap();
        assert_eq!(cm.default_mode, Some(420));
        // Re-serialize and verify nothing was dropped
        let out = serde_json::to_value(&vol).unwrap();
        assert_eq!(out["configMap"]["name"], "app-config");
        assert_eq!(out["configMap"]["defaultMode"], 420);
        assert_eq!(out["configMap"]["items"][0]["key"], "app.conf");
    }

    /// Volume must deserialize secret.defaultMode and preserve untyped fields.
    #[test]
    fn volume_secret_round_trips_without_dropping_fields() {
        let json = serde_json::json!({
            "name": "my-sec",
            "secret": {
                "secretName": "app-secret",
                "defaultMode": 256
            }
        });
        let vol: Volume = serde_json::from_value(json).unwrap();
        let sec = vol.secret.as_ref().unwrap();
        assert_eq!(sec.default_mode, Some(256));
        let out = serde_json::to_value(&vol).unwrap();
        assert_eq!(out["secret"]["secretName"], "app-secret");
        assert_eq!(out["secret"]["defaultMode"], 256);
    }

    /// Volume with an untyped source (emptyDir) must round-trip through `rest`.
    ///
    /// Volumes that are not configMap/secret/projected must not be silently
    /// dropped. The `rest` field on Volume must capture them.
    #[test]
    fn volume_untyped_source_survives_round_trip() {
        let json = serde_json::json!({
            "name": "scratch",
            "emptyDir": {"medium": "Memory", "sizeLimit": "128Mi"}
        });
        let vol: Volume = serde_json::from_value(json).unwrap();
        assert_eq!(vol.name, "scratch");
        assert!(vol.config_map.is_none());
        assert!(vol.secret.is_none());
        let out = serde_json::to_value(&vol).unwrap();
        assert_eq!(out["emptyDir"]["medium"], "Memory");
        assert_eq!(out["emptyDir"]["sizeLimit"], "128Mi");
    }

    /// PodSpec with volumes round-trips: volumes survive deserialization and
    /// re-serialization intact.
    #[test]
    fn pod_spec_with_volumes_round_trips() {
        let json = serde_json::json!({
            "nodeName": "worker-1",
            "enableServiceLinks": true,
            "volumes": [
                {"name": "cfg", "configMap": {"name": "my-cm", "defaultMode": 420}},
                {"name": "scratch", "emptyDir": {}}
            ],
            "containers": [{"name": "app", "image": "nginx"}]
        });
        let spec: PodSpec = serde_json::from_value(json).unwrap();
        assert_eq!(spec.node_name.as_deref(), Some("worker-1"));
        let vols = spec.volumes.as_ref().unwrap();
        assert_eq!(vols.len(), 2);
        assert_eq!(vols[0].name, "cfg");
        assert_eq!(vols[0].config_map.as_ref().unwrap().default_mode, Some(420));
        assert_eq!(vols[1].name, "scratch");
        // containers must survive in rest (untyped field)
        let out = serde_json::to_value(&spec).unwrap();
        assert_eq!(out["nodeName"], "worker-1");
        assert_eq!(out["volumes"][0]["name"], "cfg");
        assert_eq!(out["volumes"][1]["emptyDir"], serde_json::json!({}));
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    /// Binding must deserialize `target.name` from a full Kubernetes Binding body.
    /// The scheduler POSTs this shape to bind a pod to a node; a wrong field
    /// path silently leaves pods unscheduled.
    #[test]
    fn binding_deserializes_target_name() {
        let json = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Binding",
            "metadata": {"name": "my-pod", "namespace": "default"},
            "target": {"kind": "Node", "name": "worker-1"}
        });
        let binding: Binding = serde_json::from_value(json).unwrap();
        assert_eq!(binding.target.name, "worker-1");
    }

    /// Binding deserialization must fail when `target` is absent.
    /// An absent target cannot produce a valid node name; the handler must
    /// reject the request with 400, not silently bind to an empty node name.
    #[test]
    fn binding_fails_without_target() {
        let json = serde_json::json!({"apiVersion": "v1", "kind": "Binding"});
        let result = serde_json::from_value::<Binding>(json);
        assert!(
            result.is_err(),
            "Binding without target must fail deserialization"
        );
    }

    /// Binding deserialization must fail when `target.name` is absent.
    /// BindingTarget.name is a required String field; missing it means the
    /// scheduler sent a malformed request that must not proceed.
    #[test]
    fn binding_target_fails_without_name() {
        let json = serde_json::json!({"target": {}});
        let result = serde_json::from_value::<Binding>(json);
        assert!(
            result.is_err(),
            "Binding with empty target must fail deserialization — name is required"
        );
    }
}

#[cfg(test)]
mod csr_types_tests {
    use super::*;

    /// A minimal CSR JSON fixture exercising all typed fields and extra unknown fields.
    ///
    /// This test verifies the parse-at-boundary contract: typed fields are accessible
    /// with compiler-checked names, and unknown fields are preserved in `rest` so a
    /// round-trip through serde does not silently drop fields the apiserver does not
    /// yet type.
    #[test]
    fn csr_spec_round_trips_all_typed_fields() {
        let json = serde_json::json!({
            "request": "dGVzdA==",
            "signerName": "kubernetes.io/kube-apiserver-client",
            "usages": ["client auth"],
            "expirationSeconds": 86400
        });

        let spec: CertificateSigningRequestSpec = serde_json::from_value(json.clone()).unwrap();

        // Typed fields are accessible without map indexing.
        assert_eq!(
            spec.request, "dGVzdA==",
            "request must deserialize to typed field — map lookup has no compile-time safety"
        );
        assert_eq!(spec.signer_name, "kubernetes.io/kube-apiserver-client",
            "signerName must deserialize to signer_name — wrong camelCase mapping silently routes to wrong signer");

        // Unknown fields must survive in rest — no data loss on round-trip.
        let round_tripped = serde_json::to_value(&spec).unwrap();
        assert_eq!(round_tripped["request"], "dGVzdA==");
        assert_eq!(
            round_tripped["signerName"],
            "kubernetes.io/kube-apiserver-client"
        );
        assert_eq!(
            round_tripped["usages"][0], "client auth",
            "usages must be preserved in rest — losing unknown fields corrupts the stored object"
        );
        assert_eq!(
            round_tripped["expirationSeconds"], 86400,
            "expirationSeconds must be preserved in rest"
        );
    }

    /// CertificateSigningRequestStatus must deserialize certificate and conditions,
    /// and preserve unknown fields.
    ///
    /// The signer writes status.certificate; the approver writes status.conditions.
    /// Both fields must be accessible via typed structs, and a round-trip must not
    /// drop other status fields (e.g. observedGeneration).
    #[test]
    fn csr_status_round_trips_all_typed_fields() {
        let json = serde_json::json!({
            "certificate": "Q0VSVF9EQVRB",
            "conditions": [
                {
                    "type": "Approved",
                    "status": "True",
                    "reason": "KubectlApprove",
                    "message": "approved by test",
                    "lastUpdateTime": "2024-01-01T00:00:00Z",
                    "extraField": "preserved"
                }
            ],
            "observedGeneration": 1
        });

        let status: CertificateSigningRequestStatus = serde_json::from_value(json.clone()).unwrap();

        assert_eq!(status.certificate.as_deref(), Some("Q0VSVF9EQVRB"),
            "certificate must deserialize to typed Option<String> — map lookup returns Value::Null on absent, not None");
        let conds = status.conditions.as_ref().expect("conditions must be Some");
        assert_eq!(conds.len(), 1);
        assert_eq!(
            conds[0].condition_type, "Approved",
            "condition_type must map from 'type' — wrong rename silently hides approval state"
        );
        assert_eq!(conds[0].status, "True");
        assert_eq!(conds[0].reason.as_deref(), Some("KubectlApprove"));
        assert_eq!(conds[0].message.as_deref(), Some("approved by test"));
        assert_eq!(
            conds[0].last_update_time.as_deref(),
            Some("2024-01-01T00:00:00Z")
        );

        // Round-trip: all fields must survive serialization.
        let round_tripped = serde_json::to_value(&status).unwrap();
        assert_eq!(round_tripped["certificate"], "Q0VSVF9EQVRB");
        assert_eq!(round_tripped["conditions"][0]["type"], "Approved");
        assert_eq!(
            round_tripped["conditions"][0]["extraField"], "preserved",
            "extra fields in a condition must survive round-trip via rest"
        );
        assert_eq!(
            round_tripped["observedGeneration"], 1,
            "status.observedGeneration must survive via rest — losing it corrupts status history"
        );
    }

    /// CertificateSigningRequestStatus with no certificate must deserialize as None.
    ///
    /// A pending CSR has no certificate yet. None must not be confused with an
    /// empty string — a signer that checks for empty string would wrongly think
    /// a cert was issued.
    #[test]
    fn csr_status_certificate_absent_is_none() {
        let json = serde_json::json!({
            "conditions": []
        });
        let status: CertificateSigningRequestStatus = serde_json::from_value(json).unwrap();
        assert!(
            status.certificate.is_none(),
            "absent certificate must be None — only the signer may set it; None != empty string"
        );
    }

    /// CsrCondition 'type' field must serialize as 'type', not 'conditionType'.
    ///
    /// The wire name is 'type' (a reserved word in Rust). The rename annotation must
    /// be present; without it the field would serialize as 'condition_type', breaking
    /// kubectl certificate approve.
    #[test]
    fn csr_condition_type_serializes_as_wire_name_type() {
        let cond = CsrCondition {
            condition_type: "Denied".to_owned(),
            status: "True".to_owned(),
            reason: None,
            message: None,
            last_update_time: None,
            rest: serde_json::Value::Object(Default::default()),
        };
        let v = serde_json::to_value(&cond).unwrap();
        assert_eq!(v["type"], "Denied",
            "CsrCondition must serialize condition_type as 'type' — wrong key breaks kubectl certificate deny");
        assert!(
            v.get("conditionType").is_none(),
            "'conditionType' must not appear — only 'type' is understood by kubectl"
        );
    }
}

#[cfg(test)]
mod condition_tests {
    use super::*;

    /// `Condition` must round-trip all six upstream `metav1.Condition` fields
    /// byte-identically. Every future consumer (e.g. APIService availability)
    /// relies on this shape being wire-exact; a dropped or misnamed field here
    /// would silently corrupt condition reporting for every resource that reuses
    /// this struct, not just one call site.
    #[test]
    fn condition_round_trips_all_fields_byte_identical() {
        let original = serde_json::json!({
            "type": "Available",
            "status": "True",
            "reason": "AllBackendsReachable",
            "message": "all backends healthy",
            "lastTransitionTime": "2024-01-01T00:00:00Z",
            "observedGeneration": 3
        });

        let cond: Condition = serde_json::from_value(original.clone()).unwrap();
        assert_eq!(cond.type_, "Available");
        assert_eq!(cond.status, "True");
        assert_eq!(cond.reason.as_deref(), Some("AllBackendsReachable"));
        assert_eq!(cond.message.as_deref(), Some("all backends healthy"));
        assert_eq!(
            cond.last_transition_time.as_deref(),
            Some("2024-01-01T00:00:00Z")
        );
        assert_eq!(cond.observed_generation, Some(3));

        let round_tripped = serde_json::to_value(&cond).unwrap();
        assert_eq!(
            round_tripped, original,
            "Condition must serialize back byte-identical to the wire form it was \
             parsed from — e.g. dropping #[serde(rename_all = \"camelCase\")] would emit \
             `last_transition_time`/`observed_generation` instead of the camelCase wire \
             names every client (kubectl, controllers) actually reads"
        );
    }

    /// `Condition` fields absent on the wire must round-trip as absent, not as
    /// explicit nulls — controllers that check for key presence (e.g. "has this
    /// resource ever reported a reason") must not see false positives.
    #[test]
    fn condition_without_optional_fields_wire_format_unchanged() {
        let original = serde_json::json!({
            "type": "Available",
            "status": "Unknown"
        });
        let cond: Condition = serde_json::from_value(original.clone()).unwrap();
        let round_tripped = serde_json::to_value(&cond).unwrap();
        assert_eq!(
            round_tripped, original,
            "Condition without reason/message/lastTransitionTime/observedGeneration \
             must not grow explicit null keys on round-trip"
        );
    }
}

// DeleteOptions::is_dry_run — every apiserver write path that honors dryRun via the DELETE
// body (as opposed to a `?dryRun=All` query param) trusts this to gate whether the object
// actually gets deleted. A wrong answer here either silently deletes real data on a
// client's dry-run probe, or silently no-ops a genuine delete request.
#[cfg(test)]
mod delete_options_tests {
    use super::*;

    /// client-go's typed Delete() sends `dryRun: ["All"]` in the DELETE body — this is the
    /// one shape every real dry-run DELETE request actually takes on the wire.
    #[test]
    fn dry_run_all_is_true() {
        let opts: DeleteOptions =
            serde_json::from_value(serde_json::json!({ "dryRun": ["All"] })).unwrap();
        assert!(
            opts.is_dry_run(),
            "dryRun: [\"All\"] must be recognized as dry-run, or a genuine \
             `kubectl delete --dry-run=server` actually deletes the object"
        );
    }

    /// A present-but-empty `dryRun` array (e.g. a client that serializes `DryRun: []`
    /// instead of omitting the field) must NOT be treated as dry-run — the empty array
    /// carries no "All" value, so treating it as dry-run would silently no-op a delete
    /// the caller never asked to skip.
    #[test]
    fn dry_run_empty_array_is_false() {
        let opts: DeleteOptions =
            serde_json::from_value(serde_json::json!({ "dryRun": [] })).unwrap();
        assert!(
            !opts.is_dry_run(),
            "an empty dryRun array must not be treated as dry-run, or a plain DELETE \
             from a client that always sets an (empty) DryRun slice would never persist"
        );
    }

    /// A completely absent `dryRun` field (the common case: almost every DELETE request)
    /// must default to false, not panic or error on the missing key.
    #[test]
    fn dry_run_absent_is_false() {
        let opts: DeleteOptions = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(
            !opts.is_dry_run(),
            "DeleteOptions with no dryRun field at all must not be treated as dry-run — \
             this is the default shape of nearly every real DELETE request"
        );
    }

    /// Only the literal string "All" is server-meaningful (matching upstream's
    /// `metav1.DryRunAll`). An unrecognized value must be ignored rather than treated
    /// as dry-run — a typo or a future dry-run mode this server doesn't implement must
    /// fail safe by actually deleting, not silently skip the delete.
    #[test]
    fn dry_run_unrecognized_value_is_false() {
        let opts: DeleteOptions =
            serde_json::from_value(serde_json::json!({ "dryRun": ["Invalid"] })).unwrap();
        assert!(
            !opts.is_dry_run(),
            "an unrecognized dryRun value must not trigger dry-run behavior — only the \
             literal \"All\" is server-meaningful"
        );
    }

    /// "all" (lowercase) is a different string from "All" and must not match — the
    /// Kubernetes API is case-sensitive here, and silently accepting a case variant
    /// would make this server accept requests upstream apiservers reject.
    #[test]
    fn dry_run_is_case_sensitive() {
        let opts: DeleteOptions =
            serde_json::from_value(serde_json::json!({ "dryRun": ["all"] })).unwrap();
        assert!(
            !opts.is_dry_run(),
            "dryRun matching must be case-sensitive — \"all\" is not \"All\" and must not \
             be treated as dry-run"
        );
    }

    /// "All" must be recognized no matter where it sits in the slice — client-go's
    /// DryRun field is a `[]string`, and nothing in the API guarantees "All" is the
    /// only or first element.
    #[test]
    fn dry_run_all_among_other_values_is_true() {
        let opts: DeleteOptions =
            serde_json::from_value(serde_json::json!({ "dryRun": ["Foo", "All"] })).unwrap();
        assert!(
            opts.is_dry_run(),
            "\"All\" must be recognized anywhere in the dryRun slice, not just as the \
             sole or first element"
        );
    }
}
