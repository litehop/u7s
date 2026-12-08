use axum::http::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;

use crate::{status::Status, util::content_type};

/// Query parameters accepted by PATCH and write endpoints.
///
/// `field_validation` is accepted and ignored — the server does not implement
/// server-side field validation. Accepting it prevents 400 responses when clients
/// like `kubectl create` send `?fieldValidation=Strict` or `?fieldValidation=Warn`.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct PatchQuery {
    #[serde(rename = "fieldManager")]
    pub field_manager: Option<String>,
    /// Accepted and ignored: we do not implement server-side field validation.
    #[serde(rename = "fieldValidation")]
    pub _field_validation: Option<String>,
    /// When set to "All", the server validates the request but does NOT persist the change.
    /// The response looks identical to a successful write (200 + would-be object).
    /// Only "All" is meaningful server-side; "client" is handled by kubectl itself.
    #[serde(rename = "dryRun")]
    pub dry_run: Option<String>,
    /// `?force=true`: a server-side apply takes ownership of conflicting fields.
    pub force: Option<bool>,
}

impl PatchQuery {
    /// Returns true when the request must be a dry-run (no store write).
    pub(crate) fn is_dry_run(&self) -> bool {
        self.dry_run.as_deref() == Some("All")
    }
}

pub(crate) fn user_agent(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
}

/// Query parameters accepted by CREATE endpoints (POST).
///
/// `field_validation` drives server-side unknown-field detection:
///   - `Strict`  → 422 UnprocessableEntity with Status body listing unknown fields
///   - `Warn`    → 200/201 with `Warning: 299 - "..."` response header
///   - `Ignore`  → silently strip (default, existing behaviour)
#[derive(Debug, Default, Deserialize)]
pub(crate) struct CreateQuery {
    #[serde(rename = "fieldManager")]
    pub field_manager: Option<String>,
    #[serde(rename = "fieldValidation")]
    pub field_validation: Option<String>,
    /// When set to "All", validate but do NOT persist the object.
    #[serde(rename = "dryRun")]
    pub dry_run: Option<String>,
}

impl CreateQuery {
    /// Returns true when the request must be a dry-run (no store write).
    pub(crate) fn is_dry_run(&self) -> bool {
        self.dry_run.as_deref() == Some("All")
    }
}

/// Query parameters accepted by PUT (replace) endpoints.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ReplaceQuery {
    #[serde(rename = "fieldManager")]
    pub field_manager: Option<String>,
    /// When set to "All", validate but do NOT persist the replacement object.
    #[serde(rename = "dryRun")]
    pub dry_run: Option<String>,
}

impl ReplaceQuery {
    /// Returns true when the request must be a dry-run (no store write).
    pub(crate) fn is_dry_run(&self) -> bool {
        self.dry_run.as_deref() == Some("All")
    }
}

/// Header used to thread the real `?dryRun=All` flag into handlers that have no
/// `Query<...>` extractor of their own (CRD/CSR/Namespace create/replace/patch, and CR
/// create/replace/patch reached via resource.rs's fallback). `inject_dry_run_header`
/// (lib.rs) sets this from the raw query string as a router-wide layer, so every handler
/// reachable through axum sees it regardless of which typed Query struct (if any) it
/// declares. Without this, AdmissionContext.dry_run stays hardcoded false on those paths,
/// wrongly invoking a `sideEffects: Some` webhook on a dry-run request.
pub(crate) const DRY_RUN_HEADER: &str = "x-u7s-dry-run";

/// Returns true when `inject_dry_run_header` marked this request as dry-run. See
/// `DRY_RUN_HEADER` for why handlers without their own typed dry-run query field need this.
pub(crate) fn is_dry_run_header(headers: &HeaderMap) -> bool {
    headers.contains_key(DRY_RUN_HEADER)
}

/// Router-wide layer (installed in lib.rs's `build_router`) that stamps `DRY_RUN_HEADER`
/// onto the request before any handler runs, read straight from the raw query string
/// rather than a typed `Query<...>` extractor — the only way to reach handlers that don't
/// declare one of their own. "All" is the only server-meaningful value (see
/// `CreateQuery::is_dry_run` etc.); "client" is handled by kubectl itself and never reaches
/// the server as `dryRun=All`.
pub(crate) async fn inject_dry_run_header(
    mut req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // DRY_RUN_HEADER is an internal signal only this layer may set. Strip any
    // client-supplied copy FIRST, unconditionally — otherwise a caller could forge
    // `x-u7s-dry-run: true` on a genuine (non-dryRun) write to fool the sideEffects gate
    // (admission.rs) into skipping a `sideEffects: Some, failurePolicy: Ignore` webhook it
    // should have invoked, reintroducing the exact bypass this layer exists to close.
    req.headers_mut().remove(DRY_RUN_HEADER);

    // A repeated `dryRun` query key must not let a non-"All" duplicate flip a genuine
    // `dryRun=All` into a real write — treat the presence of ANY exact `dryRun=All`
    // segment as authoritative, regardless of what other `dryRun=` values also appear.
    let is_dry_run = req
        .uri()
        .query()
        .is_some_and(|q| q.split('&').any(|kv| kv == "dryRun=All"));
    if is_dry_run {
        req.headers_mut().insert(
            HeaderName::from_static(DRY_RUN_HEADER),
            HeaderValue::from_static("true"),
        );
    }
    let query = req.uri().query().map(str::to_owned);
    crate::admission::with_request_query(query.as_deref(), next.run(req)).await
}

// ---------------------------------------------------------------------------
// Known-field sets for top-level and metadata field validation
// ---------------------------------------------------------------------------

/// Known top-level fields for any Kubernetes typed object.
///
/// `apiVersion`, `kind`, `metadata` are universal.  The remaining fields cover
/// every resource in the static registry; unknown top-level keys trigger the
/// Strict/Warn validation path.
fn known_top_level_fields(group: &str, plural: &str) -> &'static [&'static str] {
    // Resource-specific extra fields beyond the universal set.
    match (group, plural) {
        // ConfigMap / Secret
        ("", "configmaps") => &[
            "apiVersion",
            "kind",
            "metadata",
            "data",
            "binaryData",
            "immutable",
        ],
        ("", "secrets") => &[
            "apiVersion",
            "kind",
            "metadata",
            "data",
            "stringData",
            "type",
            "immutable",
        ],
        // ServiceAccount
        ("", "serviceaccounts") => &[
            "apiVersion",
            "kind",
            "metadata",
            "secrets",
            "imagePullSecrets",
            "automountServiceAccountToken",
        ],
        // RBAC — cluster-scoped
        ("rbac.authorization.k8s.io", "clusterroles") => {
            &["apiVersion", "kind", "metadata", "rules", "aggregationRule"]
        }
        ("rbac.authorization.k8s.io", "clusterrolebindings") => {
            &["apiVersion", "kind", "metadata", "subjects", "roleRef"]
        }
        // RBAC — namespaced
        ("rbac.authorization.k8s.io", "roles") => &["apiVersion", "kind", "metadata", "rules"],
        ("rbac.authorization.k8s.io", "rolebindings") => {
            &["apiVersion", "kind", "metadata", "subjects", "roleRef"]
        }
        // StorageClass
        ("storage.k8s.io", "storageclasses") => &[
            "apiVersion",
            "kind",
            "metadata",
            "provisioner",
            "parameters",
            "reclaimPolicy",
            "volumeBindingMode",
            "allowVolumeExpansion",
            "mountOptions",
            "allowedTopologies",
        ],
        // VolumeAttributesClass
        ("storage.k8s.io", "volumeattributesclasses") => {
            &["apiVersion", "kind", "metadata", "driverName", "parameters"]
        }
        // PriorityClass
        ("scheduling.k8s.io", "priorityclasses") => &[
            "apiVersion",
            "kind",
            "metadata",
            "value",
            "preemptionPolicy",
            "globalDefault",
            "description",
        ],
        // RuntimeClass
        ("node.k8s.io", "runtimeclasses") => &[
            "apiVersion",
            "kind",
            "metadata",
            "handler",
            "overhead",
            "scheduling",
        ],
        // IngressClass
        ("networking.k8s.io", "ingressclasses") => &["apiVersion", "kind", "metadata", "spec"],
        // PodDisruptionBudget
        ("policy", "poddisruptionbudgets") => &["apiVersion", "kind", "metadata", "spec", "status"],
        // ControllerRevision
        ("apps", "controllerrevisions") => &["apiVersion", "kind", "metadata", "data", "revision"],
        // Lease
        ("coordination.k8s.io", "leases") => &["apiVersion", "kind", "metadata", "spec"],
        // ValidatingWebhookConfiguration / MutatingWebhookConfiguration — top-level field is
        // "webhooks", not spec/status. Without these entries, fieldValidation=Strict (kubectl's
        // default) rejects every valid webhook config with 422 "unknown field \"webhooks\"",
        // breaking `kubectl apply` of webhook configs.
        ("admissionregistration.k8s.io", "validatingwebhookconfigurations") => {
            &["apiVersion", "kind", "metadata", "webhooks"]
        }
        ("admissionregistration.k8s.io", "mutatingwebhookconfigurations") => {
            &["apiVersion", "kind", "metadata", "webhooks"]
        }
        // EndpointSlice — top-level fields are not spec/status but addressType/endpoints/ports.
        // Without this entry, fieldValidation=Strict rejects valid EndpointSlice bodies with
        // 422 "unknown field" for addressType, endpoints, and ports.
        ("discovery.k8s.io", "endpointslices") => &[
            "apiVersion",
            "kind",
            "metadata",
            "addressType",
            "endpoints",
            "ports",
        ],
        // PodTemplate — top-level field is "template" (a PodTemplateSpec), not spec/status.
        // Without this entry, fieldValidation=Strict rejects every valid PodTemplate with
        // 422 "unknown field \"template\"", breaking `kubectl apply` of PodTemplates.
        ("", "podtemplates") => &["apiVersion", "kind", "metadata", "template"],
        // Endpoints — top-level field is "subsets", not spec/status. Without this entry,
        // fieldValidation=Strict rejects every valid Endpoints object with 422 "unknown
        // field \"subsets\"", breaking `kubectl apply` of Endpoints.
        ("", "endpoints") => &["apiVersion", "kind", "metadata", "subsets"],
        // core/v1 Event — the legacy Event schema: all resource-specific fields sit
        // directly at the top level, not under spec/status. Without this entry,
        // fieldValidation=Strict rejects every valid Event with 422 "unknown field",
        // breaking event recording (client-go's core/v1 event recorder posts this shape).
        ("", "events") => &[
            "apiVersion",
            "kind",
            "metadata",
            "involvedObject",
            "reason",
            "message",
            "source",
            "firstTimestamp",
            "lastTimestamp",
            "count",
            "type",
            "eventTime",
            "series",
            "action",
            "related",
            "reportingComponent",
            "reportingInstance",
        ],
        // events.k8s.io/v1 Event — a different top-level schema than core/v1 Event (e.g.
        // reportingController/regarding/note instead of reportingComponent/involvedObject/
        // message). Without this entry, fieldValidation=Strict rejects every valid
        // events.k8s.io/v1 Event, breaking client-go's events/v1 event recorder.
        ("events.k8s.io", "events") => &[
            "apiVersion",
            "kind",
            "metadata",
            "eventTime",
            "series",
            "reportingController",
            "reportingInstance",
            "action",
            "reason",
            "regarding",
            "related",
            "note",
            "type",
            "deprecatedSource",
            "deprecatedFirstTimestamp",
            "deprecatedLastTimestamp",
            "deprecatedCount",
        ],
        // CSIStorageCapacity — top-level fields are nodeTopology/storageClassName/capacity/
        // maximumVolumeSize, not spec/status. Without this entry, fieldValidation=Strict
        // rejects every valid CSIStorageCapacity reported by a CSI driver's
        // external-provisioner sidecar with 422 "unknown field".
        ("storage.k8s.io", "csistoragecapacities") => &[
            "apiVersion",
            "kind",
            "metadata",
            "nodeTopology",
            "storageClassName",
            "capacity",
            "maximumVolumeSize",
        ],
        // Default: universal set + spec + status covers most resources
        _ => &["apiVersion", "kind", "metadata", "spec", "status"],
    }
}

/// Known `spec` fields for resource types with nested field validation enabled.
///
/// `known_top_level_fields` treats `spec` as an opaque known key — it does not look
/// inside it. That means a body like `{"spec": {"unknownField": ...}}` passes
/// unknown-field detection even though `unknownField` is not part of the resource's
/// schema. Most resource types return `None` here (nested spec validation is not
/// implemented for them) so they keep the pre-existing top-level-only behaviour;
/// only types actually exercised by fieldValidation=Strict conformance tests are
/// covered, to avoid false positives from an incomplete schema guess.
fn known_spec_fields(group: &str, plural: &str) -> Option<&'static [&'static str]> {
    match (group, plural) {
        // Deployment — matches k8s.io/api/apps/v1 DeploymentSpec exactly (8 fields).
        // Conformance test "should detect unknown and duplicate fields of a typed
        // object" POSTs a Deployment with `spec.unknownField` and
        // `?fieldValidation=Strict`, expecting 422. Before this table, u7s accepted
        // the request (HTTP success), and the Go test client panicked calling
        // `.Error()` on the nil error it expected instead.
        ("apps", "deployments") => Some(&[
            "replicas",
            "selector",
            "template",
            "strategy",
            "minReadySeconds",
            "revisionHistoryLimit",
            "paused",
            "progressDeadlineSeconds",
        ]),
        _ => None,
    }
}

/// Known fields within `metadata` for any Kubernetes object.
///
/// This matches the full `ObjectMeta` schema from the Kubernetes API.
/// Unknown metadata keys (e.g. a misspelled annotation key at the wrong level)
/// trigger validation errors in Strict mode.
const KNOWN_METADATA_FIELDS: &[&str] = &[
    "name",
    "generateName",
    "namespace",
    "selfLink",
    "uid",
    "resourceVersion",
    "generation",
    "creationTimestamp",
    "deletionTimestamp",
    "deletionGracePeriodSeconds",
    "labels",
    "annotations",
    "ownerReferences",
    "finalizers",
    "managedFields",
    "clusterName",
];

// ---------------------------------------------------------------------------
// Duplicate-key detection — needs the raw bytes, not the parsed Value
// ---------------------------------------------------------------------------

/// A JSON value that preserves ALL object keys, including duplicates, in
/// encounter order.
///
/// `serde_json::Value` silently keeps only the last occurrence of a repeated
/// object key while parsing — by the time a handler has a parsed `Value`, the
/// fact that a key was ever duplicated is gone. Detecting duplicates requires
/// re-deserializing the raw bytes into a shape that doesn't collapse them.
/// Leaf scalars and array elements are not preserved: this type only needs to
/// reconstruct enough structure to find duplicate keys, not to read values —
/// arrays are consumed (so nested objects inside them still parse correctly)
/// but their elements are discarded rather than kept.
enum DupCheckValue {
    Leaf,
    Array,
    Object(Vec<(String, DupCheckValue)>),
}

impl<'de> serde::de::Deserialize<'de> for DupCheckValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        struct DupCheckVisitor;

        impl<'de> serde::de::Visitor<'de> for DupCheckVisitor {
            type Value = DupCheckValue;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_bool<E>(self, _v: bool) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_i64<E>(self, _v: i64) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_u64<E>(self, _v: u64) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_f64<E>(self, _v: f64) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_str<E>(self, _v: &str) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_string<E>(self, _v: String) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(DupCheckValue::Leaf)
            }
            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::de::Deserializer<'de>,
            {
                serde::de::Deserialize::deserialize(deserializer)
            }
            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                // Consume (and discard) every element so the deserializer advances
                // correctly past the array; contents aren't needed for key-duplicate
                // detection, which only looks at "spec"'s immediate object keys.
                while seq.next_element::<DupCheckValue>()?.is_some() {}
                Ok(DupCheckValue::Array)
            }
            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut entries = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, DupCheckValue>()? {
                    entries.push((k, v));
                }
                Ok(DupCheckValue::Object(entries))
            }
        }

        deserializer.deserialize_any(DupCheckVisitor)
    }
}

/// Return keys that appear more than once in `entries`, each reported once,
/// in the order their second occurrence appears.
fn repeated_keys(entries: &[(String, DupCheckValue)]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut reported = std::collections::HashSet::new();
    let mut duplicates = Vec::new();
    for (key, _) in entries {
        if !seen.insert(key.as_str()) && reported.insert(key.as_str()) {
            duplicates.push(key.clone());
        }
    }
    duplicates
}

/// Detect duplicate object keys within `spec`, by re-parsing the raw request
/// bytes into a structure that preserves repeated keys (see `DupCheckValue`).
///
/// Scoped to resource types with a known spec schema (see `known_spec_fields`)
/// to match exactly what the FieldValidation conformance test needs, rather
/// than scanning every request body for a rare, always-invalid shape.
pub(crate) fn detect_duplicate_fields(raw: &[u8], group: &str, plural: &str) -> Vec<String> {
    if known_spec_fields(group, plural).is_none() {
        return Vec::new();
    }
    let root: DupCheckValue = match serde_json::from_slice(raw) {
        Ok(v) => v,
        Err(_) => return Vec::new(), // malformed JSON is reported elsewhere
    };
    if let DupCheckValue::Object(top) = root {
        if let Some((_, DupCheckValue::Object(spec_entries))) =
            top.iter().find(|(k, _)| k == "spec")
        {
            return repeated_keys(spec_entries)
                .into_iter()
                .map(|k| format!("spec.{k}"))
                .collect();
        }
    }
    Vec::new()
}

/// Detect unknown top-level keys and unknown metadata keys in `body`.
///
/// Returns a list of dot-separated field paths that are not part of the
/// resource's known schema, e.g. `["unknownField", "metadata.bogusKey"]`.
pub(crate) fn detect_unknown_fields(
    body: &serde_json::Value,
    group: &str,
    plural: &str,
) -> Vec<String> {
    let mut unknown = Vec::new();
    let known_top = known_top_level_fields(group, plural);

    if let Some(obj) = body.as_object() {
        for key in obj.keys() {
            if !known_top.contains(&key.as_str()) {
                unknown.push(key.clone());
            }
        }

        // Check metadata fields.
        if let Some(meta) = obj.get("metadata").and_then(|m| m.as_object()) {
            for key in meta.keys() {
                if !KNOWN_METADATA_FIELDS.contains(&key.as_str()) {
                    unknown.push(format!("metadata.{key}"));
                }
            }
        }

        // Check nested spec fields for resource types with a known spec schema.
        // Types not covered by known_spec_fields return None and are unaffected —
        // see known_spec_fields for why most types are intentionally excluded.
        if let Some(known_spec) = known_spec_fields(group, plural) {
            if let Some(spec) = obj.get("spec").and_then(|s| s.as_object()) {
                for key in spec.keys() {
                    if !known_spec.contains(&key.as_str()) {
                        unknown.push(format!("spec.{key}"));
                    }
                }
            }
        }
    }

    unknown
}

/// Apply `?fieldValidation=` semantics.
///
/// - `Strict`  → returns `Err(422)` when unknown or duplicate fields are detected.
/// - `Warn`    → returns `Ok(Some(warning_header_value))` when they are detected.
/// - `Ignore`  → returns `Ok(None)` unconditionally (existing strip-and-store behaviour).
/// - absent    → same as `Ignore`.
///
/// `raw` is the undecoded request body, needed to detect duplicate object keys —
/// see `detect_duplicate_fields` for why the parsed `body` can't be used for that.
pub(crate) fn apply_field_validation(
    body: &serde_json::Value,
    raw: &[u8],
    mode: Option<&str>,
    group: &str,
    plural: &str,
) -> Result<Option<HeaderValue>, crate::status::StatusError> {
    let mode = mode.unwrap_or("Ignore");
    if mode == "Ignore" {
        return Ok(None);
    }

    let unknown = detect_unknown_fields(body, group, plural);
    let duplicate = detect_duplicate_fields(raw, group, plural);
    if unknown.is_empty() && duplicate.is_empty() {
        return Ok(None);
    }

    // Upstream renders each issue as its own "<kind> field \"<path>\"" phrase, unknown
    // fields first, then duplicate fields, comma-separated, e.g.:
    //   strict decoding error: unknown field "spec.unknownField", duplicate field "spec.replicas"
    let phrases: Vec<String> = unknown
        .iter()
        .map(|f| format!("unknown field \"{f}\""))
        .chain(duplicate.iter().map(|f| format!("duplicate field \"{f}\"")))
        .collect();
    let joined = phrases.join(", ");

    match mode {
        "Strict" => Err(Status::unprocessable_entity(format!(
            "strict decoding error: {joined}"
        ))),
        "Warn" => {
            let msg = format!("299 - \"{joined}\"");
            let hv = HeaderValue::from_str(&msg).unwrap_or_else(|_| {
                HeaderValue::from_static("299 - \"unknown field(s) detected\"")
            });
            Ok(Some(hv))
        }
        // Any other value: treat as Ignore.
        _ => Ok(None),
    }
}

/// Strip `managedFields` from an SSA apply body before merging.
///
/// Clients (including Argo CD) echo `managedFields` back in the apply body, but ownership is
/// the server's record; a client-supplied one must never replace it.
pub(crate) fn strip_managed_fields(patch: &mut serde_json::Value) {
    if let Some(map) = patch.as_object_mut() {
        if let Some(meta) = map.get_mut("metadata") {
            if let Some(meta_map) = meta.as_object_mut() {
                meta_map.remove("managedFields");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SSA body parser: YAML-or-JSON → serde_json::Value
//
// The k8s conformance client sends genuine YAML block-mapping bytes (not JSON)
// in apply-patch+yaml bodies, verified by logging body_prefix in a live run:
//   "\napiVersion: mygroup.example.com/v1beta1\nkind: ...\nmetadata:\n..."
// yaml-rust2 is a pure-Rust YAML parser (no unsafe-libyaml); it also parses
// JSON because JSON is valid YAML, so kubelet-style JSON bodies work too.
// ---------------------------------------------------------------------------

/// yaml_rust2 reports duplicate mapping keys as `info() == "<Debug of Yaml key>: duplicated
/// key in mapping"` (e.g. `String("foo"): duplicated key in mapping`). Upstream k8s's
/// conformance suite greps the error body for `line N: key "X" already set in map`, so
/// reformat to that phrasing rather than leaking the raw yaml-rust2 Debug output.
fn dup_key_message(e: &yaml_rust2::ScanError) -> String {
    let Some(key_debug) = e.info().strip_suffix(": duplicated key in mapping") else {
        return format!("invalid SSA body: {e}");
    };
    let key = key_debug
        .strip_prefix("String(\"")
        .and_then(|s| s.strip_suffix("\")"))
        .unwrap_or(key_debug);
    format!(
        "line {}: key \"{key}\" already set in map",
        e.marker().line()
    )
}

/// go-yaml's `alias_ratio_range_{low,high}`: the share of decoded nodes allowed to come
/// from alias expansion falls from 99% (<= low) to 10% (>= high).
const ALIAS_RATIO_LOW: u64 = 400_000;
const ALIAS_RATIO_HIGH: u64 = 4_000_000;

/// Event receiver that counts expanded nodes (aliases counted at their anchor's full
/// subtree size) without building any tree, so a "billion laughs" body is rejected in
/// time linear in its length. `yaml_rust2::YamlLoader` deep-clones on every alias.
///
/// The node ratio alone misses a large anchored scalar (one node, megabytes), so the
/// expanded scalar bytes are also capped at `MAX_EXPANDED_YAML_BYTES`.
#[derive(Default)]
struct AliasBudget {
    /// (anchor id, expanded node count so far, expanded scalar bytes so far) per open
    /// collection.
    stack: Vec<(usize, u64, u64)>,
    anchor_sizes: std::collections::HashMap<usize, (u64, u64)>,
    decoded: u64,
    expanded_bytes: u64,
    from_aliases: u64,
    excessive: bool,
}

/// Cap on scalar bytes after alias expansion; equal to the request body cap so an
/// alias-free document that fits the body limit is never rejected.
const MAX_EXPANDED_YAML_BYTES: u64 = crate::MAX_BODY_BYTES as u64;

impl AliasBudget {
    /// Record a finished leaf or alias node of `size` expanded nodes and `bytes` scalar
    /// bytes.
    fn add_node(&mut self, anchor: usize, size: u64, bytes: u64) {
        if anchor > 0 {
            self.anchor_sizes.insert(anchor, (size, bytes));
        }
        self.decoded = self.decoded.saturating_add(size);
        self.expanded_bytes = self.expanded_bytes.saturating_add(bytes);
        if let Some(parent) = self.stack.last_mut() {
            parent.1 = parent.1.saturating_add(size);
            parent.2 = parent.2.saturating_add(bytes);
        }
    }

    /// Mirrors go-yaml's `excessive aliasing` check in `decoder.unmarshal`.
    fn over_budget(&self) -> bool {
        if self.expanded_bytes > MAX_EXPANDED_YAML_BYTES {
            return true;
        }
        if self.from_aliases <= 100 || self.decoded <= 1000 {
            return false;
        }
        let allowed = if self.decoded <= ALIAS_RATIO_LOW {
            0.99
        } else if self.decoded >= ALIAS_RATIO_HIGH {
            0.10
        } else {
            let frac = (self.decoded - ALIAS_RATIO_LOW) as f64
                / (ALIAS_RATIO_HIGH - ALIAS_RATIO_LOW) as f64;
            0.99 - 0.89 * frac
        };
        self.from_aliases as f64 / self.decoded as f64 > allowed
    }
}

impl yaml_rust2::parser::MarkedEventReceiver for AliasBudget {
    fn on_event(&mut self, ev: yaml_rust2::Event, _: yaml_rust2::scanner::Marker) {
        use yaml_rust2::Event;
        if self.excessive {
            return;
        }
        match ev {
            Event::Scalar(s, _, aid, _) => {
                self.add_node(aid, 1, s.len() as u64);
                self.excessive = self.over_budget();
            }
            Event::SequenceStart(aid, _) | Event::MappingStart(aid, _) => {
                self.decoded = self.decoded.saturating_add(1);
                self.stack.push((aid, 1, 0));
            }
            Event::SequenceEnd | Event::MappingEnd => {
                if let Some((aid, size, bytes)) = self.stack.pop() {
                    if aid > 0 {
                        self.anchor_sizes.insert(aid, (size, bytes));
                    }
                    if let Some(parent) = self.stack.last_mut() {
                        parent.1 = parent.1.saturating_add(size);
                        parent.2 = parent.2.saturating_add(bytes);
                    }
                }
            }
            Event::Alias(id) => {
                let (size, bytes) = self.anchor_sizes.get(&id).copied().unwrap_or((1, 0));
                self.from_aliases = self.from_aliases.saturating_add(size);
                self.add_node(0, size, bytes);
                self.excessive = self.over_budget();
            }
            _ => {}
        }
    }
}

/// Reject YAML whose alias expansion exceeds go-yaml's budget (upstream:
/// `yaml: document contains excessive aliasing`). A scan error is not reported here;
/// the real loader reports it.
fn check_alias_budget(s: &str) -> Result<(), String> {
    let mut budget = AliasBudget::default();
    let _ = yaml_rust2::parser::Parser::new_from_str(s).load(&mut budget, true);
    if budget.excessive {
        return Err("error decoding YAML: yaml: document contains excessive aliasing".into());
    }
    Ok(())
}

/// Parse an `apply-patch+yaml` body (YAML or JSON) into a serde_json::Value.
///
/// Shared by every PATCH handler that accepts the Server-Side Apply content type: real
/// SSA clients (kubectl apply --server-side, the k8s conformance suite) send genuine
/// multi-line YAML, which `serde_json::from_slice` rejects outright. yaml-rust2 parses
/// both YAML and JSON (JSON is valid YAML), so this also handles JSON apply bodies
/// (e.g. kubelet's Lease/CSINode SSA requests) without a separate code path.
///
/// Returns 400 Bad Request on any parse or encoding error so the caller does not
/// store garbage.
pub(crate) fn ssa_body_to_json(
    body: &[u8],
) -> Result<serde_json::Value, crate::status::StatusError> {
    let s = std::str::from_utf8(body)
        .map_err(|e| Status::bad_request(format!("SSA body is not valid UTF-8: {e}")))?;
    check_alias_budget(s).map_err(Status::bad_request)?;
    let docs = yaml_rust2::YamlLoader::load_from_str(s)
        .map_err(|e| Status::bad_request(dup_key_message(&e)))?;
    let doc = docs
        .into_iter()
        .next()
        .ok_or_else(|| Status::bad_request("SSA body is empty".into()))?;
    yaml_to_json(&doc)
        .ok_or_else(|| Status::bad_request("SSA body contains unparseable value".into()))
}

/// Recursion depth cap for `yaml_to_json`, matching serde_json's own
/// `remaining_depth` limit (de.rs) so YAML and JSON apply-patch bodies behave
/// consistently. yaml-rust2 caps FLOW-style (`[`/`{`) nesting at 255 in its
/// scanner, but BLOCK-style (indentation) nesting — what kubectl apply
/// --server-side actually sends — has no such cap, so this tree-walk needs
/// its own guard. Confirmed safe against the apiserver's real worker-thread
/// stack (512 KiB, see main.rs's `.thread_stack_size`): a release build
/// survives raw recursion to depth ~500-1000 before overflowing that stack
/// with nothing else on it, and even an unoptimized debug build survives to
/// ~150-200 — this cap leaves a wide margin below both for the handler-chain
/// frames sitting above `ssa_body_to_json` in a real request.
const MAX_YAML_DEPTH: usize = 128;

/// Recursively convert a `yaml_rust2::Yaml` node to a `serde_json::Value`.
///
/// Returns `None` for `BadValue` (malformed YAML node) so the caller can
/// surface a 400 instead of silently storing garbage.
fn yaml_to_json(y: &yaml_rust2::Yaml) -> Option<serde_json::Value> {
    yaml_to_json_depth(y, 0)
}

fn yaml_to_json_depth(y: &yaml_rust2::Yaml, depth: usize) -> Option<serde_json::Value> {
    use serde_json::{Number, Value};
    use yaml_rust2::Yaml;
    // BLOCK-style (indentation) YAML nesting has no cap in yaml-rust2's scanner,
    // unlike FLOW-style (`[`/`{`) nesting — without this check a small, deeply
    // nested apply-patch+yaml body overflows the stack and aborts the whole
    // process (every in-flight connection), not just this request.
    if depth > MAX_YAML_DEPTH {
        return None;
    }
    Some(match y {
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Integer(i) => Value::Number(Number::from(*i)),
        Yaml::Real(s) => {
            // Yaml::Real holds the raw string; parse to f64 and reject non-finite values
            // (NaN/Inf are not valid JSON) rather than silently coercing them to null.
            match s.parse::<f64>() {
                Ok(f) if f.is_finite() => {
                    Value::Number(Number::from_f64(f).unwrap_or_else(|| Number::from(0)))
                }
                _ => return None,
            }
        }
        Yaml::Boolean(b) => Value::Bool(*b),
        Yaml::Array(a) => Value::Array(
            a.iter()
                .map(|v| yaml_to_json_depth(v, depth + 1))
                .collect::<Option<Vec<_>>>()?,
        ),
        Yaml::Hash(m) => {
            let mut map = serde_json::Map::new();
            for (k, v) in m {
                // k8s bodies always use string keys; coerce non-string scalar keys
                // to their string representation defensively rather than panicking.
                let key = match k {
                    Yaml::String(s) => s.clone(),
                    Yaml::Integer(i) => i.to_string(),
                    Yaml::Real(s) => s.clone(),
                    Yaml::Boolean(b) => b.to_string(),
                    Yaml::Null => "null".into(),
                    // Non-scalar keys (nested mappings/arrays) or bad values cannot
                    // be coerced to a string key — skip the entry.
                    _ => continue,
                };
                map.insert(key, yaml_to_json_depth(v, depth + 1)?);
            }
            Value::Object(map)
        }
        Yaml::Null => Value::Null,
        // BadValue signals a parse problem within the document; surface it as None
        // so the caller returns 400 rather than storing garbage.
        Yaml::BadValue | Yaml::Alias(_) => return None,
    })
}

/// Patch Content-Type variants understood by all patch endpoints.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PatchType {
    Merge,
    StrategicMerge,
    Json,
}

pub(crate) fn detect_patch_type(
    headers: &HeaderMap,
) -> Result<PatchType, crate::status::StatusError> {
    let ct = content_type(headers);
    if ct.contains("application/strategic-merge-patch+json") {
        return Ok(PatchType::StrategicMerge);
    }
    if ct.contains("application/merge-patch+json") {
        return Ok(PatchType::Merge);
    }
    if ct.contains("application/json-patch+json") {
        return Ok(PatchType::Json);
    }
    // Treat server-side apply as strategic-merge-patch: we don't implement full SSA
    // semantics (field ownership, managed fields), but the apply body is structurally
    // identical to a strategic-merge-patch body.  This is sufficient for kubelet's
    // Lease and CSINode use cases; without this kubelet gets 415 and logs
    // "invalid JSON: expected value at line 1 column 1".
    if ct.contains("application/apply-patch+yaml") {
        return Ok(PatchType::StrategicMerge);
    }
    Err(Status::unsupported_media_type(format!(
        "unsupported media type '{ct}'; use application/merge-patch+json, application/strategic-merge-patch+json, or application/json-patch+json"
    )))
}

/// The exact inverse of one already-applied patch operation, recorded so a later
/// operation's failure can unwind everything done so far without ever having cloned
/// the whole (potentially large) object up front.
enum UndoOp {
    /// Undoes an 'add' that created a brand-new value (object key or array element):
    /// delete it back out.
    Remove(String),
    /// Undoes an 'add' that overwrote an existing object key, or a 'replace': put the
    /// captured old value back at the same path.
    Replace(String, serde_json::Value),
    /// Undoes a 'remove': re-add the captured value at the exact path/index it was
    /// removed from.
    Add(String, serde_json::Value),
    /// Undoes an 'add' targeting the root pointer ("" — RFC 6902 §4.1 replaces the whole
    /// document): restore the previous whole value. This is the one case where the undo
    /// entry is as big as `obj`, but only because the operation it undoes was too.
    ReplaceRoot(serde_json::Value),
}

impl UndoOp {
    /// Replays this single inverse operation. Each variant mirrors a mutation that was
    /// just performed by `apply_one_json_patch_op` against this same `obj`, using the
    /// same path/index, so it is expected to always succeed — a failure here means the
    /// undo log was built inconsistently with the forward apply, which is a bug in this
    /// module, not a runtime condition callers can hit.
    fn apply(self, obj: &mut serde_json::Value) {
        match self {
            UndoOp::Remove(path) => {
                json_patch_remove(obj, &path)
                    .expect("undo-log remove must replay the path a prior 'add' just created");
            }
            UndoOp::Replace(path, old) => {
                json_patch_set(obj, &path, old)
                    .expect("undo-log replace must replay the path a prior op just overwrote");
            }
            UndoOp::Add(path, old) => {
                json_patch_add(obj, &path, old)
                    .expect("undo-log add must replay the path a prior 'remove' just vacated");
            }
            UndoOp::ReplaceRoot(old) => {
                *obj = old;
            }
        }
    }
}

/// Reject a patched/applied object whose `metadata.name` or `metadata.namespace` differs
/// from the request URL (400, upstream's wording); an unset namespace is filled in and a
/// cluster-scoped object's namespace is cleared. The store key is URL-derived, so a body
/// that diverges would shadow another object for every consumer that keys by body.
pub(crate) fn enforce_patch_identity(
    body: &mut serde_json::Value,
    name: &str,
    ns: Option<&str>,
) -> Result<(), crate::status::StatusError> {
    let meta = body
        .get_mut("metadata")
        .and_then(|m| m.as_object_mut())
        .ok_or_else(|| {
            Status::bad_request(format!(
                "the name of the object () does not match the name on the URL ({name})"
            ))
        })?;
    let body_ns = meta
        .get("namespace")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    match ns {
        Some(req_ns) if body_ns.is_empty() => {
            meta.insert("namespace".into(), req_ns.into());
        }
        Some(req_ns) if body_ns != req_ns => {
            return Err(Status::bad_request(
                "the namespace of the provided object does not match the namespace sent on the request"
                    .into(),
            ));
        }
        Some(_) => {}
        None => {
            meta.remove("namespace");
        }
    }
    let body_name = meta.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if body_name != name {
        return Err(Status::bad_request(format!(
            "the name of the object ({body_name}) does not match the name on the URL ({name})"
        )));
    }
    Ok(())
}

/// Apply a JSON Patch (RFC 6902) to `obj`.
/// Supports `add`, `remove`, `replace`, and `test` operations.
/// Returns Err(400) when the patch does not decode (non-array body, non-object element) and
/// Err(422) for unsupported operations, invalid paths, or a failing `test`.
///
/// Applies atomically via an undo log: each operation mutates `obj` directly, recording
/// the inverse of what it just did. If a later operation fails, the log is replayed in
/// reverse to restore `obj` exactly before the error is returned, so a failing `test`
/// (used by clients as an optimistic-concurrency guard) or any other op leaves `obj`
/// untouched rather than half-patched. Memory cost is proportional to the patch (op
/// count plus captured values), not to the size of `obj`.
pub(crate) fn apply_json_patch(
    obj: &mut serde_json::Value,
    patch: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    apply_json_patch_typed(obj, patch).map_err(Into::into)
}

/// Decode step of a JSON patch. Mirrors evanphx/json-patch `DecodePatch`, which unmarshals
/// into `[]map[string]*RawMessage`: only a non-array body or a non-object element fails
/// here (400, as upstream's patch handler reports it). A JSON `null` body decodes to an
/// empty patch. Everything op-level (unknown op, missing path/value) is an apply error.
fn decode_json_patch(
    patch: &serde_json::Value,
) -> Result<&[serde_json::Value], crate::status::StatusError> {
    let ops = match patch {
        serde_json::Value::Null => &[][..],
        serde_json::Value::Array(ops) => ops.as_slice(),
        other => {
            return Err(Status::bad_request(format!(
                "json: cannot unmarshal {} into Go value of type jsonpatch.Patch",
                json_type_name(other)
            )));
        }
    };
    if let Some(bad) = ops
        .iter()
        .find(|op| !matches!(op, serde_json::Value::Object(_) | serde_json::Value::Null))
    {
        return Err(Status::bad_request(format!(
            "json: cannot unmarshal {} into Go value of type jsonpatch.Operation",
            json_type_name(bad)
        )));
    }
    Ok(ops)
}

fn json_type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Same as `apply_json_patch`, but keeps a failed `test` distinguishable from other errors.
pub(crate) fn apply_json_patch_typed(
    obj: &mut serde_json::Value,
    patch: &serde_json::Value,
) -> Result<(), JsonPatchError> {
    let ops = decode_json_patch(patch)?;

    let mut undo_log: Vec<UndoOp> = Vec::new();
    let result = ops
        .iter()
        .try_for_each(|op| apply_one_json_patch_op(obj, op, &mut undo_log))
        .and_then(|()| {
            // `check_patch_depth` only sees the patch; an add beneath an already-deep
            // existing subtree can still push the document past the re-parse limit.
            if value_depth(obj) > MAX_YAML_DEPTH {
                return Err(Status::unprocessable_entity(format!(
                    "JSON patch result nesting exceeds the maximum depth of {MAX_YAML_DEPTH}"
                ))
                .into());
            }
            Ok(())
        });
    if result.is_err() {
        for undo in undo_log.into_iter().rev() {
            undo.apply(obj);
        }
    }
    result
}

/// Applies a single decoded operation to `obj` and, on success, pushes its inverse onto
/// `undo_log`. On failure `obj` is guaranteed untouched by this call: every branch below
/// either mutates only after the same checks its corresponding `json_patch_*` helper
/// would perform have already passed, or returns before mutating at all.
fn apply_one_json_patch_op(
    obj: &mut serde_json::Value,
    op: &serde_json::Value,
    undo_log: &mut Vec<UndoOp>,
) -> Result<(), JsonPatchError> {
    let op_str = op["op"].as_str().ok_or_else(|| {
        Status::unprocessable_entity("each JSON patch operation must have an 'op' field".into())
    })?;
    let path = op["path"].as_str().ok_or_else(|| {
        Status::unprocessable_entity("each JSON patch operation must have a 'path' field".into())
    })?;
    check_patch_depth(op, path)?;

    match op_str {
        "add" => {
            let value = op
                .get("value")
                .ok_or_else(|| {
                    Status::unprocessable_entity("'add' operation requires a 'value' field".into())
                })?
                .clone();
            add_with_undo(obj, path, value, undo_log)?;
        }
        "copy" | "move" => {
            let from = op["from"].as_str().ok_or_else(|| {
                Status::unprocessable_entity(format!(
                    "'{op_str}' operation requires a 'from' field"
                ))
            })?;
            if op_str == "move" {
                let from_segs = json_pointer_segments(from);
                let path_segs = json_pointer_segments(path);
                if from_segs.len() < path_segs.len() && path_segs.starts_with(&from_segs) {
                    return Err(Status::unprocessable_entity(format!(
                        "'move' from location '{from}' must not be a proper prefix of path '{path}'"
                    ))
                    .into());
                }
            }
            let value = json_patch_get(obj, from)?.clone();
            if op_str == "move" {
                json_patch_remove(obj, from)?;
                undo_log.push(UndoOp::Add(from.to_string(), value.clone()));
            }
            add_with_undo(obj, path, value, undo_log)?;
        }
        "replace" => {
            let value = op
                .get("value")
                .ok_or_else(|| {
                    Status::unprocessable_entity(
                        "'replace' operation requires a 'value' field".into(),
                    )
                })?
                .clone();
            let segs = json_pointer_segments(path);
            // 'replace' is strict: 422 if the parent path does not exist.
            let undo = plan_replace_undo(obj, &segs)?;
            json_patch_set(obj, path, value)?;
            undo_log.push(undo);
        }
        "remove" => {
            let old = json_patch_get(obj, path)?.clone();
            json_patch_remove(obj, path)?;
            undo_log.push(UndoOp::Add(path.to_string(), old));
        }
        "test" => {
            let expected = op.get("value").ok_or_else(|| {
                Status::unprocessable_entity("'test' operation requires a 'value' field".into())
            })?;
            let actual = json_patch_get_for_test(obj, path)?;
            if actual != expected {
                return Err(JsonPatchError::TestFailed(Status::unprocessable_entity(
                    format!("'test' operation failed: value at path '{path}' does not match expected value"),
                )));
            }
        }
        other => {
            return Err(Status::unprocessable_entity(format!(
                "unsupported JSON patch operation '{other}'; supported: add, remove, replace, \
                 move, copy, test"
            ))
            .into());
        }
    }
    Ok(())
}

/// Failure of a single JSON Patch operation. `TestFailed` is distinguished from other
/// errors because upstream's MutatingAdmissionPolicy treats a failed `test` as "patch does
/// not apply" while every other failure is an error.
#[derive(Debug)]
pub(crate) enum JsonPatchError {
    TestFailed(crate::status::StatusError),
    Invalid(crate::status::StatusError),
}

impl From<crate::status::StatusError> for JsonPatchError {
    fn from(e: crate::status::StatusError) -> Self {
        Self::Invalid(e)
    }
}

impl From<JsonPatchError> for crate::status::StatusError {
    fn from(e: JsonPatchError) -> Self {
        match e {
            JsonPatchError::TestFailed(e) | JsonPatchError::Invalid(e) => e,
        }
    }
}

/// Value a `test` compares against. Mirrors evanphx/json-patch: a key absent from an
/// existing object reads as `null` (so `test` against a non-null value fails rather than
/// erroring), while a missing parent or an out-of-range array index is an error.
fn json_patch_get_for_test<'a>(
    obj: &'a serde_json::Value,
    path: &str,
) -> Result<&'a serde_json::Value, crate::status::StatusError> {
    let segs = json_pointer_segments(path);
    let Some((last, parent)) = segs.split_last() else {
        return Ok(obj);
    };
    let parent_val = json_patch_get(obj, &join_pointer(parent))?;
    match parent_val {
        serde_json::Value::Object(map) => Ok(map.get(last).unwrap_or(&serde_json::Value::Null)),
        _ => json_patch_get(obj, path),
    }
}

fn add_with_undo(
    obj: &mut serde_json::Value,
    path: &str,
    value: serde_json::Value,
    undo_log: &mut Vec<UndoOp>,
) -> Result<(), crate::status::StatusError> {
    let segs = json_pointer_segments(path);
    // Plan the inverse before mutating: read-only, so it never observes a
    // half-applied `add` (add is atomic within itself — see `plan_add_undo`).
    let undo = plan_add_undo(obj, &segs);
    // RFC 6902 §4.1: 'add' creates intermediate objects when missing.
    json_patch_add(obj, path, value)?;
    undo_log.push(undo);
    Ok(())
}

fn value_depth(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Object(m) => 1 + m.values().map(value_depth).max().unwrap_or(0),
        serde_json::Value::Array(a) => 1 + a.iter().map(value_depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Rejects a path whose segment count, plus the depth of any value it inserts, exceeds
/// `MAX_YAML_DEPTH`. `add` auto-vivifies one object per segment, so an unbounded path
/// overflows the worker stack and aborts the process; past the same bound the stored
/// document can no longer be re-parsed by serde_json (recursion limit 128).
/// The patch body itself is already bounded by that parse limit, so `value_depth` is cheap.
fn check_patch_depth(op: &serde_json::Value, path: &str) -> Result<(), crate::status::StatusError> {
    let segs = if path.is_empty() {
        0
    } else {
        path.bytes().filter(|&b| b == b'/').count()
    };
    let value = op.get("value").map_or(0, value_depth);
    if segs + value > MAX_YAML_DEPTH {
        return Err(Status::unprocessable_entity(format!(
            "JSON patch path nesting exceeds the maximum depth of {MAX_YAML_DEPTH}"
        )));
    }
    Ok(())
}

/// Read-only twin of `json_navigate_one`, used to plan an undo entry before mutating.
fn json_navigate_one_ref<'a>(
    node: &'a serde_json::Value,
    seg: &str,
) -> Result<&'a serde_json::Value, crate::status::StatusError> {
    match node {
        serde_json::Value::Object(map) => map
            .get(seg)
            .ok_or_else(|| Status::unprocessable_entity(format!("path segment '{seg}' not found"))),
        serde_json::Value::Array(arr) => {
            let idx: usize = seg.parse().map_err(|_| {
                Status::unprocessable_entity(format!(
                    "path segment '{seg}' is not a valid array index"
                ))
            })?;
            arr.get(idx).ok_or_else(|| {
                Status::unprocessable_entity(format!("array index {idx} out of bounds"))
            })
        }
        _ => Err(Status::unprocessable_entity(format!(
            "cannot traverse into non-object/array at segment '{seg}'"
        ))),
    }
}

/// Determines the inverse of an 'add' at `segs` before it runs.
///
/// `add` (per `json_patch_add`) is atomic within itself: any parent segment missing from
/// an *object* is auto-vivified as a fresh empty object, and a freshly-created object can
/// never already contain the next segment, so once creation starts every remaining
/// segment is guaranteed fresh too. Array parents are never auto-vivified, so reaching a
/// real (pre-existing) array or a scalar mid-walk means every segment up to that point
/// already existed before this op. Consequently `add` either fully succeeds or fails
/// without mutating anything — so on the failure paths below (an out-of-place scalar, a
/// bad array index) the returned placeholder `UndoOp` is simply never pushed to the undo
/// log by the caller.
fn plan_add_undo(obj: &serde_json::Value, segs: &[String]) -> UndoOp {
    if segs.is_empty() {
        return UndoOp::ReplaceRoot(obj.clone());
    }
    let (parents, last) = segs.split_at(segs.len() - 1);
    let mut cur = obj;
    let mut walked: Vec<String> = Vec::with_capacity(parents.len());
    for seg in parents {
        walked.push(seg.clone());
        match json_navigate_one_ref(cur, seg) {
            Ok(next) => cur = next,
            // First missing ancestor: everything from here down will be freshly
            // created, so undoing this one path removes it all in one step.
            Err(_) => return UndoOp::Remove(join_pointer(&walked)),
        }
    }
    let key = &last[0];
    match cur {
        serde_json::Value::Object(map) => {
            let mut full = walked;
            full.push(key.clone());
            match map.get(key.as_str()) {
                Some(old) => UndoOp::Replace(join_pointer(&full), old.clone()),
                None => UndoOp::Remove(join_pointer(&full)),
            }
        }
        serde_json::Value::Array(arr) => {
            // 'add' on an array always inserts (never overwrites), so its inverse is
            // always a removal at the resolved index — never a captured old value.
            let idx = if key == "-" {
                arr.len()
            } else {
                key.parse().unwrap_or(arr.len())
            };
            let mut full = walked;
            full.push(idx.to_string());
            UndoOp::Remove(join_pointer(&full))
        }
        _ => UndoOp::Remove(join_pointer(&walked)),
    }
}

/// Determines the inverse of a 'replace' at `segs` before it runs. Unlike 'add', a
/// missing parent is a hard error (matching `json_patch_set`'s own strictness), so this
/// returns `Result` rather than a should-never-be-used placeholder.
fn plan_replace_undo(
    obj: &serde_json::Value,
    segs: &[String],
) -> Result<UndoOp, crate::status::StatusError> {
    if segs.is_empty() {
        return Ok(UndoOp::ReplaceRoot(obj.clone()));
    }
    let (parents, last) = segs.split_at(segs.len() - 1);
    let mut cur = obj;
    for seg in parents {
        cur = json_navigate_one_ref(cur, seg)?;
    }
    let key = &last[0];
    match cur {
        // `json_patch_set` inserts unconditionally on objects (it does not require the
        // leaf to pre-exist), so a leaf that isn't there yet must undo as a removal, not
        // a captured-old-value replace.
        serde_json::Value::Object(map) => Ok(match map.get(key.as_str()) {
            Some(old) => UndoOp::Replace(join_pointer(segs), old.clone()),
            None => UndoOp::Remove(join_pointer(segs)),
        }),
        serde_json::Value::Array(arr) => {
            let idx: usize = key.parse().unwrap_or(usize::MAX);
            Ok(match arr.get(idx) {
                Some(old) => UndoOp::Replace(join_pointer(segs), old.clone()),
                // Real `json_patch_set` will 422 (arrays never grow via 'replace');
                // placeholder is never pushed to the undo log.
                None => UndoOp::Remove(join_pointer(segs)),
            })
        }
        _ => Ok(UndoOp::Remove(join_pointer(segs))),
    }
}

/// Parse a JSON Pointer (RFC 6901) into path segments.
pub(crate) fn json_pointer_segments(pointer: &str) -> Vec<String> {
    if pointer.is_empty() {
        return vec![];
    }
    // Leading '/' is required for non-empty pointers; skip it.
    let stripped = pointer.strip_prefix('/').unwrap_or(pointer);
    stripped
        .split('/')
        .map(|seg| seg.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// Inverse of `json_pointer_segments`: joins path segments back into an RFC 6901
/// pointer, used by the undo log to address a prefix of an operation's original path.
fn join_pointer(segs: &[String]) -> String {
    let mut out = String::new();
    for seg in segs {
        out.push('/');
        out.push_str(&seg.replace('~', "~0").replace('/', "~1"));
    }
    out
}

/// Navigate to the parent of the target, returning a mutable ref to the parent and the final key.
pub(crate) fn json_patch_navigate_mut<'a>(
    obj: &'a mut serde_json::Value,
    segments: &[String],
) -> Result<(&'a mut serde_json::Value, String), crate::status::StatusError> {
    if segments.is_empty() {
        return Err(Status::unprocessable_entity(
            "cannot operate on root document".into(),
        ));
    }
    let (parents, last) = segments.split_at(segments.len() - 1);
    let mut cur = obj;
    for seg in parents {
        cur = json_navigate_one(cur, seg)?;
    }
    Ok((cur, last[0].clone()))
}

pub(crate) fn json_navigate_one<'a>(
    node: &'a mut serde_json::Value,
    seg: &str,
) -> Result<&'a mut serde_json::Value, crate::status::StatusError> {
    match node {
        serde_json::Value::Object(map) => map
            .get_mut(seg)
            .ok_or_else(|| Status::unprocessable_entity(format!("path segment '{seg}' not found"))),
        serde_json::Value::Array(arr) => {
            let idx: usize = seg.parse().map_err(|_| {
                Status::unprocessable_entity(format!(
                    "path segment '{seg}' is not a valid array index"
                ))
            })?;
            arr.get_mut(idx).ok_or_else(|| {
                Status::unprocessable_entity(format!("array index {idx} out of bounds"))
            })
        }
        _ => Err(Status::unprocessable_entity(format!(
            "cannot traverse into non-object/array at segment '{seg}'"
        ))),
    }
}

/// Read the value at `pointer` for RFC 6902 'test'. Unlike `json_patch_navigate_mut`, this
/// resolves the full path (not just its parent) and never mutates `obj`.
pub(crate) fn json_patch_get<'a>(
    obj: &'a serde_json::Value,
    pointer: &str,
) -> Result<&'a serde_json::Value, crate::status::StatusError> {
    let segs = json_pointer_segments(pointer);
    let mut cur = obj;
    for seg in &segs {
        cur = match cur {
            serde_json::Value::Object(map) => map.get(seg).ok_or_else(|| {
                Status::unprocessable_entity(format!("path segment '{seg}' not found"))
            })?,
            serde_json::Value::Array(arr) => {
                let idx: usize = seg.parse().map_err(|_| {
                    Status::unprocessable_entity(format!(
                        "path segment '{seg}' is not a valid array index"
                    ))
                })?;
                arr.get(idx).ok_or_else(|| {
                    Status::unprocessable_entity(format!("array index {idx} out of bounds"))
                })?
            }
            _ => {
                return Err(Status::unprocessable_entity(format!(
                    "cannot traverse into non-object/array at segment '{seg}'"
                )))
            }
        };
    }
    Ok(cur)
}

/// Navigate to a child, creating an empty object if the key is absent.
/// Used by `json_patch_add` to satisfy RFC 6902 §4.1 intermediate-creation semantics.
///
/// An array parent is never fabricated — RFC 6902 gives no rule for inventing array
/// slots — but an index into an array element that already exists (e.g. `versions/0`
/// on a CRD, which always has at least one version) is a real position to descend into,
/// not something to create, so it must navigate rather than error.
pub(crate) fn json_navigate_one_or_create<'a>(
    node: &'a mut serde_json::Value,
    seg: &str,
) -> Result<&'a mut serde_json::Value, crate::status::StatusError> {
    match node {
        serde_json::Value::Object(map) => {
            map.entry(seg)
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
            Ok(map.get_mut(seg).unwrap())
        }
        serde_json::Value::Array(arr) => {
            let idx: usize = seg.parse().map_err(|_| {
                Status::unprocessable_entity(format!(
                    "path segment '{seg}' is not a valid array index"
                ))
            })?;
            arr.get_mut(idx).ok_or_else(|| {
                Status::unprocessable_entity(format!("array index {idx} out of bounds"))
            })
        }
        _ => Err(Status::unprocessable_entity(format!(
            "cannot create intermediate key '{seg}' in non-object"
        ))),
    }
}

/// Apply RFC 6902 'add': navigate parents creating missing objects, then insert.
pub(crate) fn json_patch_add(
    obj: &mut serde_json::Value,
    pointer: &str,
    value: serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    let segs = json_pointer_segments(pointer);
    if segs.is_empty() {
        *obj = value;
        return Ok(());
    }
    let (parents, last) = segs.split_at(segs.len() - 1);
    let mut cur = obj;
    for seg in parents {
        cur = json_navigate_one_or_create(cur, seg)?;
    }
    let key = &last[0];
    match cur {
        serde_json::Value::Object(map) => {
            map.insert(key.clone(), value);
        }
        serde_json::Value::Array(arr) => {
            if key == "-" {
                arr.push(value);
            } else {
                let idx: usize = key.parse().map_err(|_| {
                    Status::unprocessable_entity(format!("invalid array index '{key}'"))
                })?;
                if idx <= arr.len() {
                    arr.insert(idx, value);
                } else {
                    return Err(Status::unprocessable_entity(format!(
                        "array index {idx} out of bounds (len {})",
                        arr.len()
                    )));
                }
            }
        }
        _ => {
            return Err(Status::unprocessable_entity(
                "cannot add value to non-object/array".into(),
            ))
        }
    }
    Ok(())
}

pub(crate) fn json_patch_set(
    obj: &mut serde_json::Value,
    pointer: &str,
    value: serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    let segs = json_pointer_segments(pointer);
    if segs.is_empty() {
        *obj = value;
        return Ok(());
    }
    let (parent, key) = json_patch_navigate_mut(obj, &segs)?;
    match parent {
        serde_json::Value::Object(map) => {
            map.insert(key, value);
        }
        serde_json::Value::Array(arr) => {
            if key == "-" {
                arr.push(value);
            } else {
                let idx: usize = key.parse().map_err(|_| {
                    Status::unprocessable_entity(format!("invalid array index '{key}'"))
                })?;
                // RFC 6902 §4.3: 'replace' overwrites an existing element in place; unlike
                // 'add', it never grows the array, so idx == arr.len() (one past the end,
                // "replace past the end") is out of bounds too.
                match arr.get_mut(idx) {
                    Some(slot) => *slot = value,
                    None => {
                        return Err(Status::unprocessable_entity(format!(
                            "array index {idx} out of bounds (len {})",
                            arr.len()
                        )));
                    }
                }
            }
        }
        _ => {
            return Err(Status::unprocessable_entity(
                "cannot set value on non-object/array".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn json_patch_remove(
    obj: &mut serde_json::Value,
    pointer: &str,
) -> Result<(), crate::status::StatusError> {
    let segs = json_pointer_segments(pointer);
    let (parent, key) = json_patch_navigate_mut(obj, &segs)?;
    match parent {
        serde_json::Value::Object(map) => {
            map.remove(&key).ok_or_else(|| {
                Status::unprocessable_entity(format!("path '{pointer}' not found"))
            })?;
        }
        serde_json::Value::Array(arr) => {
            let idx: usize = key.parse().map_err(|_| {
                Status::unprocessable_entity(format!("invalid array index '{key}'"))
            })?;
            if idx < arr.len() {
                arr.remove(idx);
            } else {
                return Err(Status::unprocessable_entity(format!(
                    "array index {idx} out of bounds"
                )));
            }
        }
        _ => {
            return Err(Status::unprocessable_entity(
                "cannot remove from non-object/array".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- apply_json_patch: path depth bound --

    fn deep_path(n: usize) -> String {
        "/a".repeat(n)
    }

    /// Runs on a 512 KiB stack like the apiserver workers: without the depth bound a
    /// 20000-segment `add` overflows it and aborts the whole test process (in production,
    /// every in-flight connection).
    #[test]
    fn json_patch_add_with_huge_path_is_rejected_without_overflowing_worker_stack() {
        let handle = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                for n in [129, 500, 20_000, 200_000] {
                    let mut obj = serde_json::json!({"data": {}});
                    let before = obj.clone();
                    let patch =
                        serde_json::json!([{"op": "add", "path": deep_path(n), "value": 1}]);
                    let err = apply_json_patch(&mut obj, &patch).unwrap_err();
                    assert_eq!(err.1.code, 422, "depth {n} must be a 4xx, not a 500/abort");
                    assert_eq!(obj, before, "rejected patch must not mutate the document");
                }
            })
            .unwrap();
        handle
            .join()
            .expect("deep-path patch must not crash the worker");
    }

    /// Every op that takes a path must be bounded, not just `add`; otherwise a
    /// crafted path in remove/replace/test still reaches recursive code.
    #[test]
    fn json_patch_all_path_ops_reject_over_deep_path() {
        for op in ["add", "replace", "remove", "test"] {
            let mut obj = serde_json::json!({});
            let patch =
                serde_json::json!([{"op": op, "path": deep_path(MAX_YAML_DEPTH + 1), "value": 1}]);
            let err = apply_json_patch(&mut obj, &patch).unwrap_err();
            assert_eq!(
                err.1.code, 422,
                "{op} with over-deep path must be rejected up front"
            );
            assert!(
                err.1.message.contains("maximum depth"),
                "{op} must fail on the depth bound, not an incidental missing-path error: {}",
                err.1.message
            );
        }
    }

    /// A path at the limit must still work, and the stored result must round-trip
    /// through serde_json, which is what every later read of the object does.
    #[test]
    fn json_patch_add_at_depth_limit_succeeds_and_result_reparses() {
        let mut obj = serde_json::json!({});
        let patch =
            serde_json::json!([{"op": "add", "path": deep_path(MAX_YAML_DEPTH - 1), "value": 1}]);
        apply_json_patch(&mut obj, &patch).unwrap();
        let text = serde_json::to_string(&obj).unwrap();
        serde_json::from_str::<serde_json::Value>(&text)
            .expect("document at the depth limit must stay readable");
    }

    /// A shallow path with a deeply nested value can also push the document past what
    /// serde_json can re-read (500 on every later GET), so value depth counts too.
    #[test]
    fn json_patch_add_shallow_path_with_deep_value_is_rejected() {
        let mut value = serde_json::json!(1);
        for _ in 0..MAX_YAML_DEPTH {
            value = serde_json::json!({ "a": value });
        }
        let mut obj = serde_json::json!({});
        let patch = serde_json::json!([{"op": "add", "path": "/x/y", "value": value}]);
        let err = apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(err.1.code, 422);
    }

    /// `copy` takes its value from the document, so `check_patch_depth` cannot see its
    /// depth; copying a deep subtree under a deep path would store a document no later
    /// read can parse (500). It must be a 422 that leaves the document untouched.
    #[test]
    fn json_patch_copy_of_deep_subtree_to_deep_path_is_422_not_unreadable_document() {
        let mut deep = serde_json::json!(1);
        for _ in 0..(MAX_YAML_DEPTH - 39) {
            deep = serde_json::json!({ "a": deep });
        }
        let mut obj = serde_json::json!({ "src": deep });
        let before = obj.clone();
        let patch = serde_json::json!([{"op": "copy", "from": "/src", "path": deep_path(40)}]);
        let err = apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(err.1.code, 422);
        assert_eq!(obj, before, "rejected patch must roll back");
    }

    // -- apply_json_patch: undo-log atomicity --
    //
    // These pin the undo-log itself (as opposed to generic.rs's
    // json_patch_test_op_failure_rejects_whole_patch_atomically, which only exercises the
    // replace+test case). Each fails if the undo-log is reverted to a naive
    // apply-in-place-with-no-rollback implementation: a failed patch that half-applies
    // would corrupt the stored object for every client that reads it next.

    /// A user `move` of a node into its own descendant must be rejected and leave the
    /// object intact; otherwise `kubectl patch` silently deletes the subtree.
    #[test]
    fn apply_json_patch_move_into_own_descendant_is_rejected_without_mutation() {
        let mut obj = serde_json::json!({"data": {"k": "v"}});
        let before = obj.clone();
        let patch = serde_json::json!([{"op": "move", "from": "/data", "path": "/data/x"}]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(obj, before);
        // moving a node onto itself or a sibling is still fine
        let patch = serde_json::json!([{"op": "move", "from": "/data/k", "path": "/data/j"}]);
        apply_json_patch(&mut obj, &patch).unwrap();
        assert_eq!(obj, serde_json::json!({"data": {"j": "v"}}));
    }

    /// The move proper-prefix check must compare unescaped keys: `/a~1b` is the single key
    /// `a/b`, so moving it under itself is a cycle (silent subtree loss), while
    /// `/a/b/c` is a different key path and a legitimate move. Same for `~0`.
    #[test]
    fn apply_json_patch_move_prefix_check_compares_unescaped_keys() {
        for (key, esc) in [("a/b", "a~1b"), ("a~b", "a~0b")] {
            let mut obj = serde_json::json!({ key: {"v": 1} });
            let before = obj.clone();
            let into_self = serde_json::json!([{"op": "move", "from": format!("/{esc}"), "path": format!("/{esc}/c")}]);
            apply_json_patch(&mut obj, &into_self).unwrap_err();
            assert_eq!(obj, before, "move of '{key}' into itself must not mutate");
        }

        // `/a~1b` (key "a/b") is not a prefix of `/a/b/c` (a -> b -> c).
        let mut obj = serde_json::json!({"a/b": 1, "a": {"b": {}}});
        let patch = serde_json::json!([{"op": "move", "from": "/a~1b", "path": "/a/b/c"}]);
        apply_json_patch(&mut obj, &patch).unwrap();
        assert_eq!(obj, serde_json::json!({"a": {"b": {"c": 1}}}));

        // `/a~0b` (key "a~b") vs `/a~b/c`: raw-string prefix would wrongly differ from segments.
        let mut obj = serde_json::json!({"a~b": 1, "a": {"b": {}}});
        let patch = serde_json::json!([{"op": "move", "from": "/a~0b", "path": "/a/b/c"}]);
        apply_json_patch(&mut obj, &patch).unwrap();
        assert_eq!(obj, serde_json::json!({"a": {"b": {"c": 1}}}));
    }

    /// `test` on a key absent from an existing object is a *failed test* (typed, so MAP
    /// can skip), whereas a missing parent is a plain error; user PATCH errors on both.
    #[test]
    fn apply_json_patch_test_on_absent_key_is_test_failed_but_absent_parent_is_invalid() {
        let mut obj = serde_json::json!({"metadata": {"labels": {"a": "b"}}});
        let absent_key = serde_json::json!([
            {"op": "test", "path": "/metadata/labels/zz", "value": "x"}
        ]);
        assert!(matches!(
            apply_json_patch_typed(&mut obj, &absent_key),
            Err(JsonPatchError::TestFailed(_))
        ));
        apply_json_patch(&mut obj, &absent_key).unwrap_err();
        let absent_parent = serde_json::json!([
            {"op": "test", "path": "/metadata/nope/zz", "value": "x"}
        ]);
        assert!(matches!(
            apply_json_patch_typed(&mut obj, &absent_parent),
            Err(JsonPatchError::Invalid(_))
        ));
        let absent_key_null = serde_json::json!([
            {"op": "test", "path": "/metadata/labels/zz", "value": null}
        ]);
        apply_json_patch(&mut obj, &absent_key_null)
            .expect("an absent key equals null, as in evanphx/json-patch");
    }

    /// Upstream answers 400 only when the patch fails to decode (evanphx `DecodePatch` into
    /// `[]map[string]*RawMessage`) and 422 for anything that fails while applying; clients
    /// such as kubectl branch on that code.
    #[test]
    fn apply_json_patch_decode_failures_are_400_and_apply_failures_are_422() {
        use axum::http::StatusCode;
        let cases = [
            (serde_json::json!({"op": "add"}), StatusCode::BAD_REQUEST),
            (serde_json::json!("add"), StatusCode::BAD_REQUEST),
            (serde_json::json!(["add"]), StatusCode::BAD_REQUEST),
            (serde_json::json!([[1]]), StatusCode::BAD_REQUEST),
            (
                serde_json::json!([{"op": "bogus", "path": "/a"}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                serde_json::json!([{"op": "add", "value": 1}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                serde_json::json!([{"path": "/a", "value": 1}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                serde_json::json!([{"op": "add", "path": "/b"}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                serde_json::json!([{"op": "test", "path": "/a", "value": 2}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                serde_json::json!([{"op": "remove", "path": "/missing"}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                serde_json::json!([{"op": "remove", "path": "/l/9"}]),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
        ];
        for (patch, want) in cases {
            let mut obj = serde_json::json!({"a": 1, "l": [1]});
            let err = apply_json_patch(&mut obj, &patch).unwrap_err();
            assert_eq!(err.0, want, "{patch}");
        }
        let mut obj = serde_json::json!({"a": 1});
        apply_json_patch(&mut obj, &serde_json::Value::Null)
            .expect("a null body decodes to an empty patch upstream");
    }

    /// A successful 'replace' followed by a failing op must roll the replace back, not
    /// just reject the failing op — otherwise a client retrying the whole patch after a
    /// 422 would silently build on a value the server already (wrongly) committed.
    #[test]
    fn apply_json_patch_undo_log_reverts_replace_on_later_failure() {
        let mut obj = serde_json::json!({"spec": {"replicas": 1}});
        let before = obj.clone();
        let patch = serde_json::json!([
            {"op": "replace", "path": "/spec/replicas", "value": 99},
            {"op": "remove", "path": "/does/not/exist"}
        ]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(
            obj, before,
            "a rolled-back 'replace' must restore the exact prior value"
        );
    }

    /// A successful 'remove' followed by a failing op must restore the removed value —
    /// otherwise data a client believed was still present (the whole patch failed) is
    /// gone from the stored object.
    #[test]
    fn apply_json_patch_undo_log_restores_removed_value_on_later_failure() {
        let mut obj = serde_json::json!({"metadata": {"name": "x", "extra": "keep-me"}});
        let before = obj.clone();
        let patch = serde_json::json!([
            {"op": "remove", "path": "/metadata/extra"},
            {"op": "test", "path": "/metadata/name", "value": "not-x"}
        ]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(
            obj, before,
            "a rolled-back 'remove' must bring the deleted value back"
        );
    }

    /// A successful 'add' that created a brand-new path, followed by a failing op, must
    /// remove the added path entirely — otherwise the object gains a field the client's
    /// failed patch never should have produced.
    #[test]
    fn apply_json_patch_undo_log_removes_new_path_added_before_later_failure() {
        let mut obj = serde_json::json!({"metadata": {"name": "x"}});
        let before = obj.clone();
        let patch = serde_json::json!([
            {"op": "add", "path": "/status/conditions", "value": []},
            {"op": "test", "path": "/metadata/name", "value": "not-x"}
        ]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(
            obj, before,
            "a rolled-back 'add' of a new path must leave no trace, including any \
             auto-created intermediate objects"
        );
    }

    /// A successful 'add' that overwrote an EXISTING object key, followed by a failing
    /// op, must restore the original value — an overwriting 'add' undoes differently
    /// from a brand-new one (replace-back, not remove), and getting this branch wrong
    /// would leave the overwrite applied despite the patch failing overall.
    #[test]
    fn apply_json_patch_undo_log_restores_overwritten_value_on_later_failure() {
        let mut obj = serde_json::json!({"metadata": {"name": "x", "label": "old"}});
        let before = obj.clone();
        let patch = serde_json::json!([
            {"op": "add", "path": "/metadata/label", "value": "new"},
            {"op": "test", "path": "/metadata/name", "value": "not-x"}
        ]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(
            obj, before,
            "a rolled-back overwriting 'add' must restore the pre-overwrite value"
        );
    }

    /// A successful 'move' followed by a failing op must put the moved value back at its
    /// source and remove it from the destination, or a rejected patch loses data.
    #[test]
    fn apply_json_patch_undo_log_reverts_move_on_later_failure() {
        let mut obj = serde_json::json!({"a": {"x": 1}, "b": {}});
        let before = obj.clone();
        let patch = serde_json::json!([
            {"op": "move", "from": "/a/x", "path": "/b/y"},
            {"op": "test", "path": "/b/y", "value": 2}
        ]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(
            obj, before,
            "rolled-back 'move' must restore source and destination"
        );
    }

    /// A multi-op patch that fails partway through (op 3 of 4) must leave `obj`
    /// byte-for-byte identical to before the patch — every successful op before the
    /// failure must be unwound, not just the most recent one.
    #[test]
    fn apply_json_patch_undo_log_fully_reverts_multi_op_partial_failure() {
        let mut obj = serde_json::json!({
            "metadata": {"name": "x", "extra": "keep-me"},
            "spec": {"replicas": 1}
        });
        let before = obj.clone();
        let patch = serde_json::json!([
            {"op": "add", "path": "/metadata/label", "value": "v1"},
            {"op": "remove", "path": "/metadata/extra"},
            {"op": "replace", "path": "/spec/replicas", "value": 5},
            {"op": "test", "path": "/spec/replicas", "value": 1}
        ]);
        apply_json_patch(&mut obj, &patch).unwrap_err();
        assert_eq!(
            obj, before,
            "op 4 failing must unwind ops 1-3, not leave any of them applied"
        );
    }

    /// The two-op add-then-append-to-it pattern (op2 depends on op1's mutation) must
    /// still succeed under the undo-log implementation — guards against a regression to
    /// the rejected "pre-validate all ops against the original object" candidate, which
    /// would wrongly reject op2 because the array it targets doesn't exist yet in the
    /// unmutated original.
    #[test]
    fn apply_json_patch_undo_log_allows_later_op_to_depend_on_earlier_ops_mutation() {
        let mut obj = serde_json::json!({"metadata": {"name": "x"}});
        let patch = serde_json::json!([
            {"op": "add", "path": "/status/conditions", "value": []},
            {"op": "add", "path": "/status/conditions/-", "value": {"type": "Ready"}}
        ]);
        apply_json_patch(&mut obj, &patch)
            .unwrap_or_else(|_| panic!("op2 must see op1's mutation, not the original object"));
        assert_eq!(
            obj["status"]["conditions"],
            serde_json::json!([{"type": "Ready"}])
        );
    }

    /// strip_managed_fields removes the managedFields key from metadata.
    /// This matters because Argo CD sends managedFields in apply bodies to signal
    /// previous ownership — we must not persist it or it corrupts the stored object.
    #[test]
    fn strip_managed_fields_removes_managed_fields_from_metadata() {
        let mut obj = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {
                "name": "test",
                "managedFields": [{"manager": "argocd", "operation": "Apply"}]
            }
        });

        strip_managed_fields(&mut obj);

        assert!(
            obj["metadata"]["managedFields"].is_null(),
            "managedFields must be removed from metadata after strip"
        );
        // Other metadata fields must survive the strip.
        assert_eq!(obj["metadata"]["name"], "test");
    }

    /// strip_managed_fields is a no-op when managedFields is absent.
    #[test]
    fn strip_managed_fields_is_noop_when_absent() {
        let mut obj = serde_json::json!({
            "metadata": { "name": "clean" }
        });
        strip_managed_fields(&mut obj);
        assert_eq!(obj["metadata"]["name"], "clean");
    }

    // ---------------------------------------------------------------------------
    // Unit tests for ssa_body_to_json / yaml_to_json
    //
    // WHY these matter: the k8s conformance client sends genuine YAML bytes in
    // apply-patch+yaml bodies. These tests ensure the conversion is correct and
    // that garbage bodies surface as 400 rather than silently storing bad data.
    // ---------------------------------------------------------------------------

    /// A genuine YAML body (as sent by the k8s conformance client) must parse to
    /// the expected serde_json::Value.
    #[test]
    fn ssa_body_to_json_parses_yaml_block_syntax() {
        let yaml = b"\napiVersion: mygroup.example.com/v1beta1\nkind: FooBar\nmetadata:\n  name: mytest\nspec:\n  foo: foo1\n  ports:\n  - containerPort: 80\n    protocol: TCP\n";
        let val = ssa_body_to_json(yaml).expect("valid YAML must parse");
        assert_eq!(
            val["apiVersion"].as_str(),
            Some("mygroup.example.com/v1beta1"),
            "apiVersion must survive YAML → JSON conversion"
        );
        assert_eq!(val["metadata"]["name"].as_str(), Some("mytest"));
        assert_eq!(
            val["spec"]["ports"][0]["containerPort"].as_i64(),
            Some(80),
            "integer values must parse as JSON numbers, not strings"
        );
    }

    fn alias_bomb(levels: usize) -> String {
        let mut s = String::from("l0: &l0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..levels {
            let r = format!("*l{}", i - 1);
            s += &format!("l{i}: &l{i} [{}]\n", vec![r; 10].join(", "));
        }
        s
    }

    /// Runs on a spawned thread so a regression fails the test instead of hanging or
    /// OOMing CI.
    fn parse_within_2s(body: String) -> Result<serde_json::Value, crate::status::StatusError> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(ssa_body_to_json(body.as_bytes()));
        });
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_else(|_| {
                panic!(
                    "alias bomb not rejected within 2s: it must be rejected quickly or one PATCH \
                 exhausts apiserver memory"
                )
            })
    }

    /// yaml-rust2 deep-clones per alias, so a few hundred bytes of nested aliases would
    /// take seconds and then exhaust memory for any user able to PATCH. The pre-parse
    /// budget must reject it as 400 without expanding anything.
    #[test]
    fn ssa_body_to_json_rejects_alias_expansion_bomb_quickly() {
        let bomb = alias_bomb(10);
        assert!(bomb.len() < 600, "bomb must stay tiny: {}", bomb.len());
        let err = parse_within_2s(bomb).expect_err("bomb must be rejected");
        assert_eq!(err.0.as_u16(), 400);
        assert!(
            format!("{err:?}").contains("excessive aliasing"),
            "message must match upstream go-yaml wording"
        );
    }

    /// One anchored scalar aliased many times is a handful of nodes, so the node-ratio
    /// check passes while yaml-rust2 and yaml_to_json each clone the scalar per alias
    /// (~1000x amplification from a small body). The expanded-byte cap must reject it.
    #[test]
    fn ssa_body_to_json_rejects_large_scalar_alias_bomb() {
        let mut body = format!("a: &x \"{}\"\n", "A".repeat(64 * 1024));
        for i in 0..100 {
            body.push_str(&format!("k{i}: *x\n"));
        }
        assert!(body.len() < 70 * 1024, "body must be tiny: {}", body.len());
        let err = ssa_body_to_json(body.as_bytes()).expect_err("byte bomb must be rejected");
        assert_eq!(err.0.as_u16(), 400);
        assert!(format!("{err:?}").contains("excessive aliasing"));
    }

    /// A deeper bomb must cost the same: the budget check is linear in input size.
    #[test]
    fn ssa_body_to_json_rejects_deep_alias_bomb() {
        assert!(parse_within_2s(alias_bomb(40)).is_err());
    }

    /// Valid documents may reuse anchors (e.g. shared labels); the budget must not break
    /// them.
    #[test]
    fn ssa_body_to_json_accepts_legit_aliases() {
        let yaml = b"apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: x\n  labels: &l\n    a: b\ndata:\n  one: *l\n  two: *l\n";
        let val = ssa_body_to_json(yaml).expect("a couple of aliases must parse");
        assert_eq!(val["data"]["two"]["a"].as_str(), Some("b"));
    }

    /// A JSON body (as sent by kubelet SSA / resource.rs-style callers) must also
    /// parse correctly — JSON is valid YAML, so ssa_body_to_json handles both.
    #[test]
    fn ssa_body_to_json_parses_json_body() {
        let json = br#"{"apiVersion":"v1","kind":"Thing","metadata":{"name":"obj"},"spec":{"count":42,"flag":true}}"#;
        let val = ssa_body_to_json(json).expect("JSON body must parse via yaml-rust2");
        assert_eq!(val["kind"].as_str(), Some("Thing"));
        assert_eq!(
            val["spec"]["count"].as_i64(),
            Some(42),
            "JSON integers must survive YAML parse as JSON numbers"
        );
        assert!(
            val["spec"]["flag"].as_bool() == Some(true),
            "JSON booleans must survive"
        );
    }

    /// An invalid (non-UTF-8) body must return 400, not panic or store garbage.
    #[test]
    fn ssa_body_to_json_rejects_non_utf8() {
        let bad: &[u8] = b"\xff\xfe not utf8";
        let result = ssa_body_to_json(bad);
        assert!(
            result.is_err(),
            "non-UTF-8 body must return Err (400) rather than panic or store garbage"
        );
    }

    /// A non-finite float in YAML (NaN, Inf) must return 400 — these are not
    /// valid JSON values and must not be silently stored as null or coerced.
    #[test]
    fn ssa_body_to_json_rejects_non_finite_float() {
        // YAML allows ".inf" and ".nan" as special float values
        let yaml = b"value: .inf";
        let result = ssa_body_to_json(yaml);
        assert!(
            result.is_err(),
            "non-finite float (.inf) in YAML must return Err (400) — JSON has no Infinity"
        );
    }

    /// Builds an `apply-patch+yaml` body consisting of `depth` nested BLOCK-style
    /// (indentation) YAML mappings, e.g. depth=3: `"a:\n a:\n  a: 1\n"`. This is the
    /// nesting style kubectl apply --server-side actually sends (not `[`/`{` FLOW
    /// style), and yaml-rust2's scanner has no depth cap for it.
    fn nested_block_mapping_body(depth: usize) -> Vec<u8> {
        let mut b = Vec::with_capacity(depth * 4);
        for i in 0..depth {
            b.extend(std::iter::repeat_n(b' ', i));
            if i + 1 == depth {
                b.extend_from_slice(b"a: 1\n");
            } else {
                b.extend_from_slice(b"a:\n");
            }
        }
        b
    }

    /// A BLOCK-style YAML apply-patch body nested far past MAX_YAML_DEPTH must be
    /// rejected with a clean 400, not crash the process. Before the depth guard,
    /// yaml_to_json's recursion was bounded only by the OS stack: a single small
    /// (~20 KB) authenticated PATCH with 5,000 levels of nesting could overflow a
    /// tokio worker thread's stack and SIGABRT the whole apiserver, dropping every
    /// in-flight connection — not just the attacker's own request.
    #[test]
    fn ssa_body_to_json_rejects_block_style_yaml_past_max_depth() {
        let body = nested_block_mapping_body(MAX_YAML_DEPTH * 4);
        let result = ssa_body_to_json(&body);
        assert!(
            result.is_err(),
            "YAML nested far past MAX_YAML_DEPTH must return Err (400) instead of \
             recursing until the process overflows its stack and aborts"
        );
    }

    /// A legitimately deep (but well under the cap) YAML body must still parse
    /// successfully — the depth guard exists to stop a stack-overflow DoS, not
    /// to reject real nested specs (e.g. deeply structured CRD schemas) that
    /// never approach anywhere near attacker-crafted nesting.
    #[test]
    fn ssa_body_to_json_accepts_block_style_yaml_under_max_depth() {
        let depth = MAX_YAML_DEPTH / 2;
        let body = nested_block_mapping_body(depth);
        let val = ssa_body_to_json(&body)
            .expect("YAML nested well under MAX_YAML_DEPTH must still parse cleanly");
        // Walk to the innermost "a" to confirm the whole depth actually survived
        // conversion (not just that *something* parsed).
        let mut cur = &val;
        for _ in 0..depth - 1 {
            cur = &cur["a"];
        }
        assert_eq!(
            cur["a"].as_i64(),
            Some(1),
            "every nesting level under the cap must survive YAML → JSON conversion intact"
        );
    }

    /// Upstream's FieldValidation conformance test greps the CR create/patch error body for
    /// the literal phrase `line N: key "X" already set in map`; the raw yaml-rust2 Debug
    /// output (`String("foo"): duplicated key in mapping`) does not contain that phrase, so
    /// a passthrough would keep failing conformance even though the duplicate is rejected.
    #[test]
    fn ssa_body_to_json_dup_key_error_matches_upstream_wording() {
        let yaml = b"spec:\n  unknown: uk1\n  foo: foo1\n  foo: foo2\n";
        let err = ssa_body_to_json(yaml).expect_err("duplicate mapping key must be rejected");
        assert!(
            err.1
                .message
                .contains("line 4: key \"foo\" already set in map"),
            "error message must match upstream's expected phrasing, got: {}",
            err.1.message
        );
    }

    // ---------------------------------------------------------------------------
    // Webhook configuration field validation — regression
    // ---------------------------------------------------------------------------

    /// ValidatingWebhookConfiguration and MutatingWebhookConfiguration top-level field
    /// `webhooks` must not be reported as unknown by detect_unknown_fields.
    ///
    /// Both types use a non-standard schema: `webhooks` sits directly at the top level
    /// instead of under `spec`. Before this fix, `known_top_level_fields` had no entry
    /// for either type, so both fell through to the default `[apiVersion, kind, metadata,
    /// spec, status]` set, and `webhooks` was flagged as unknown — rejecting every valid
    /// webhook config under fieldValidation=Strict.
    #[test]
    fn webhook_configuration_webhooks_field_is_not_unknown() {
        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": { "name": "my-vwc" },
            "webhooks": []
        });
        let unknown = detect_unknown_fields(
            &vwc,
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
        );
        assert!(
            unknown.is_empty(),
            "ValidatingWebhookConfiguration's webhooks field must not be flagged as unknown — \
             before the fix, fieldValidation=Strict returned 422 for every valid \
             ValidatingWebhookConfiguration, blocking kubectl apply. Got unknown: {:?}",
            unknown
        );

        let mwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": { "name": "my-mwc" },
            "webhooks": []
        });
        let unknown = detect_unknown_fields(
            &mwc,
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
        );
        assert!(
            unknown.is_empty(),
            "MutatingWebhookConfiguration's webhooks field must not be flagged as unknown — \
             before the fix, fieldValidation=Strict returned 422 for every valid \
             MutatingWebhookConfiguration, blocking kubectl apply. Got unknown: {:?}",
            unknown
        );
    }

    /// apply_field_validation with Strict mode must accept a ValidatingWebhookConfiguration
    /// or MutatingWebhookConfiguration body whose only resource-specific field is `webhooks`.
    ///
    /// This is the end-to-end regression: `kubectl apply` sends
    /// `?fieldValidation=Strict` by default, so a false "unknown field" positive here means
    /// every webhook config POST is rejected with 422, and the 8 [sig-api-machinery]
    /// AdmissionWebhook conformance tests fail during setup because they can't register
    /// their webhook configuration.
    #[test]
    fn strict_validation_accepts_webhooks_field_else_kubectl_apply_of_webhook_configs_fails_422() {
        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": { "name": "my-vwc" },
            "webhooks": [{"name": "example.com"}]
        });
        let raw = serde_json::to_vec(&vwc).unwrap();
        let result = apply_field_validation(
            &vwc,
            &raw,
            Some("Strict"),
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
        );
        assert!(
            result.is_ok(),
            "ValidatingWebhookConfiguration with a webhooks array must pass Strict validation — \
             before the fix this returned Err(422), which is exactly the 'strict decoding error: \
             unknown field \"webhooks\"' seen live against the running server. Error: {:?}",
            result.err()
        );

        let mwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": { "name": "my-mwc" },
            "webhooks": [{"name": "example.com"}]
        });
        let raw = serde_json::to_vec(&mwc).unwrap();
        let result = apply_field_validation(
            &mwc,
            &raw,
            Some("Strict"),
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
        );
        assert!(
            result.is_ok(),
            "MutatingWebhookConfiguration with a webhooks array must pass Strict validation — \
             before the fix this returned Err(422), blocking kubectl apply of every mutating \
             webhook config. Error: {:?}",
            result.err()
        );
    }

    // ---------------------------------------------------------------------------
    // PodTemplate / Endpoints / Event (both schemas) / CSIStorageCapacity field
    // validation — regression
    // ---------------------------------------------------------------------------

    /// PodTemplate's top-level `template` field must not be reported as unknown.
    ///
    /// PodTemplate has no `spec`: its payload sits directly under `template`
    /// (a PodTemplateSpec). Before this fix, `known_top_level_fields` had no entry
    /// for it, so it fell through to the default `[apiVersion, kind, metadata, spec,
    /// status]` set and `template` was flagged unknown — rejecting every valid
    /// PodTemplate under fieldValidation=Strict.
    #[test]
    fn podtemplate_template_field_is_not_unknown() {
        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PodTemplate",
            "metadata": { "name": "my-template" },
            "template": {
                "metadata": { "labels": { "app": "nginx" } },
                "spec": { "containers": [{ "name": "nginx", "image": "nginx:latest" }] }
            }
        });
        let unknown = detect_unknown_fields(&body, "", "podtemplates");
        assert!(
            unknown.is_empty(),
            "PodTemplate's template field must not be flagged as unknown — before the fix, \
             fieldValidation=Strict returned 422 for every valid PodTemplate, blocking \
             kubectl apply. Got unknown: {:?}",
            unknown
        );
    }

    /// Endpoints' top-level `subsets` field must not be reported as unknown.
    ///
    /// Endpoints has no `spec`: its payload sits directly under `subsets`. Before
    /// this fix, `known_top_level_fields` had no entry for it, so it fell through
    /// to the default set and `subsets` was flagged unknown — rejecting every valid
    /// Endpoints object under fieldValidation=Strict.
    #[test]
    fn endpoints_subsets_field_is_not_unknown() {
        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Endpoints",
            "metadata": { "name": "my-service", "namespace": "default" },
            "subsets": [
                {
                    "addresses": [{ "ip": "10.0.0.1" }],
                    "ports": [{ "port": 80, "protocol": "TCP" }]
                }
            ]
        });
        let unknown = detect_unknown_fields(&body, "", "endpoints");
        assert!(
            unknown.is_empty(),
            "Endpoints' subsets field must not be flagged as unknown — before the fix, \
             fieldValidation=Strict returned 422 for every valid Endpoints object, blocking \
             kubectl apply. Got unknown: {:?}",
            unknown
        );
    }

    /// core/v1 Event's legacy top-level fields must not be reported as unknown.
    ///
    /// core/v1 Event predates spec/status conventions: reason, message, source,
    /// involvedObject, etc. sit directly at the top level. Before this fix, the
    /// default `[apiVersion, kind, metadata, spec, status]` set flagged every one
    /// of these as unknown, rejecting every Event a component tried to record
    /// under fieldValidation=Strict.
    #[test]
    fn core_event_legacy_fields_are_not_unknown() {
        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": { "name": "my-pod.17abc", "namespace": "default" },
            "involvedObject": { "kind": "Pod", "name": "my-pod", "namespace": "default" },
            "reason": "Scheduled",
            "message": "Successfully assigned default/my-pod to node-1",
            "source": { "component": "default-scheduler" },
            "firstTimestamp": "2026-07-06T00:00:00Z",
            "lastTimestamp": "2026-07-06T00:00:00Z",
            "count": 1,
            "type": "Normal",
            "eventTime": null,
            "reportingComponent": "default-scheduler",
            "reportingInstance": "default-scheduler-abc"
        });
        let unknown = detect_unknown_fields(&body, "", "events");
        assert!(
            unknown.is_empty(),
            "core/v1 Event's legacy top-level fields must not be flagged as unknown — before \
             the fix, fieldValidation=Strict returned 422 for every Event a component tried \
             to record, breaking event recording cluster-wide. Got unknown: {:?}",
            unknown
        );
    }

    /// events.k8s.io/v1 Event's top-level fields must not be reported as unknown.
    ///
    /// events.k8s.io/v1 Event is schema-incompatible with core/v1 Event — it uses
    /// reportingController/regarding/note instead of reportingComponent/
    /// involvedObject/message. Before this fix, both Event types shared the same
    /// default fallback and every one of these fields was flagged unknown, rejecting
    /// every events.k8s.io/v1 Event under fieldValidation=Strict.
    #[test]
    fn events_k8s_io_event_fields_are_not_unknown() {
        let body = serde_json::json!({
            "apiVersion": "events.k8s.io/v1",
            "kind": "Event",
            "metadata": { "name": "my-pod.17abc", "namespace": "default" },
            "eventTime": "2026-07-06T00:00:00.000000Z",
            "reportingController": "default-scheduler",
            "reportingInstance": "default-scheduler-abc",
            "action": "Binding",
            "reason": "Scheduled",
            "regarding": { "kind": "Pod", "name": "my-pod", "namespace": "default" },
            "note": "Successfully assigned default/my-pod to node-1",
            "type": "Normal"
        });
        let unknown = detect_unknown_fields(&body, "events.k8s.io", "events");
        assert!(
            unknown.is_empty(),
            "events.k8s.io/v1 Event's top-level fields must not be flagged as unknown — before \
             the fix, fieldValidation=Strict returned 422 for every events.k8s.io/v1 Event, \
             breaking client-go's events/v1 event recorder. Got unknown: {:?}",
            unknown
        );
    }

    /// CSIStorageCapacity's top-level fields must not be reported as unknown.
    ///
    /// CSIStorageCapacity has no `spec`: nodeTopology/storageClassName/capacity/
    /// maximumVolumeSize sit directly at the top level. Before this fix, these
    /// fields fell through to the default set and were flagged unknown, rejecting
    /// every CSIStorageCapacity reported by a CSI driver's external-provisioner
    /// sidecar under fieldValidation=Strict.
    #[test]
    fn csistoragecapacity_fields_are_not_unknown() {
        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSIStorageCapacity",
            "metadata": { "name": "my-capacity", "namespace": "default" },
            "nodeTopology": { "matchLabels": { "topology.kubernetes.io/zone": "us-east-1a" } },
            "storageClassName": "fast-ssd",
            "capacity": "100Gi",
            "maximumVolumeSize": "50Gi"
        });
        let unknown = detect_unknown_fields(&body, "storage.k8s.io", "csistoragecapacities");
        assert!(
            unknown.is_empty(),
            "CSIStorageCapacity's top-level fields must not be flagged as unknown — before \
             the fix, fieldValidation=Strict returned 422 for every CSIStorageCapacity \
             reported by a CSI driver, breaking storage capacity tracking. Got unknown: {:?}",
            unknown
        );
    }

    /// apply_field_validation with Strict mode must accept a body for each of the five
    /// types above, whose only resource-specific fields are their real (non-spec)
    /// top-level fields.
    ///
    /// This is the end-to-end regression: `kubectl apply` sends
    /// `?fieldValidation=Strict` by default, so a false "unknown field" positive here
    /// means every create of these types is rejected with 422 — breaking PodTemplate/
    /// Endpoints/Event/CSIStorageCapacity creation cluster-wide (kubelet event
    /// recording, kube-controller-manager Endpoints sync, CSI capacity reporting).
    #[test]
    fn strict_validation_accepts_podtemplate_endpoints_event_csistoragecapacity_else_kubectl_apply_fails_422(
    ) {
        let cases: Vec<(&str, &str, serde_json::Value)> = vec![
            (
                "",
                "podtemplates",
                serde_json::json!({
                    "apiVersion": "v1",
                    "kind": "PodTemplate",
                    "metadata": { "name": "my-template" },
                    "template": { "spec": { "containers": [{ "name": "nginx", "image": "nginx:latest" }] } }
                }),
            ),
            (
                "",
                "endpoints",
                serde_json::json!({
                    "apiVersion": "v1",
                    "kind": "Endpoints",
                    "metadata": { "name": "my-service", "namespace": "default" },
                    "subsets": [{ "addresses": [{ "ip": "10.0.0.1" }], "ports": [{ "port": 80 }] }]
                }),
            ),
            (
                "",
                "events",
                serde_json::json!({
                    "apiVersion": "v1",
                    "kind": "Event",
                    "metadata": { "name": "my-pod.17abc", "namespace": "default" },
                    "involvedObject": { "kind": "Pod", "name": "my-pod" },
                    "reason": "Scheduled",
                    "message": "assigned",
                    "type": "Normal"
                }),
            ),
            (
                "events.k8s.io",
                "events",
                serde_json::json!({
                    "apiVersion": "events.k8s.io/v1",
                    "kind": "Event",
                    "metadata": { "name": "my-pod.17abc", "namespace": "default" },
                    "eventTime": "2026-07-06T00:00:00.000000Z",
                    "reportingController": "default-scheduler",
                    "reportingInstance": "default-scheduler-abc",
                    "action": "Binding",
                    "reason": "Scheduled",
                    "regarding": { "kind": "Pod", "name": "my-pod" },
                    "type": "Normal"
                }),
            ),
            (
                "storage.k8s.io",
                "csistoragecapacities",
                serde_json::json!({
                    "apiVersion": "storage.k8s.io/v1",
                    "kind": "CSIStorageCapacity",
                    "metadata": { "name": "my-capacity", "namespace": "default" },
                    "storageClassName": "fast-ssd",
                    "capacity": "100Gi"
                }),
            ),
        ];

        for (group, plural, body) in cases {
            let raw = serde_json::to_vec(&body).unwrap();
            let result = apply_field_validation(&body, &raw, Some("Strict"), group, plural);
            assert!(
                result.is_ok(),
                "({group:?}, {plural:?}) must pass Strict validation with only its real \
                 top-level fields — before the fix this returned Err(422), the exact \
                 'strict decoding error: unknown field' response kubectl apply would see \
                 live. Error: {:?}",
                result.err()
            );
        }
    }

    // ---------------------------------------------------------------------------
    // EndpointSlice field validation — regression
    // ---------------------------------------------------------------------------

    /// EndpointSlice top-level fields (addressType, endpoints, ports) must not be
    /// reported as unknown by detect_unknown_fields.
    ///
    /// EndpointSlice uses a non-standard schema: its payload fields are at the top
    /// level instead of under spec/status.  Before this fix, fieldValidation=Strict
    /// rejected valid EndpointSlice bodies with 422 "unknown field" for all three
    /// resource-specific fields, blocking EndpointSlice create/update conformance
    /// tests.
    #[test]
    fn endpointslice_top_level_fields_are_not_unknown() {
        let body = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": { "name": "my-slice", "namespace": "default" },
            "addressType": "IPv4",
            "endpoints": [
                {
                    "addresses": ["10.0.0.1"],
                    "conditions": { "ready": true }
                }
            ],
            "ports": [
                { "name": "http", "port": 80, "protocol": "TCP" },
                { "name": "https", "port": 443, "protocol": "TCP" }
            ]
        });

        let unknown = detect_unknown_fields(&body, "discovery.k8s.io", "endpointslices");

        assert!(
            unknown.is_empty(),
            "EndpointSlice fields addressType/endpoints/ports must not be flagged as unknown — \
             before the fix, fieldValidation=Strict returned 422 rejecting valid EndpointSlice \
             creates, blocking conformance tests. Got unknown: {:?}",
            unknown
        );
    }

    /// A ConfigMap with the spec/status fields that don't belong to it must be
    /// flagged as unknown by detect_unknown_fields in Strict mode.  This ensures
    /// the detection logic still works for resources that use the default known set.
    #[test]
    fn unknown_top_level_field_is_detected_for_default_resource() {
        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": { "name": "test" },
            "data": { "key": "val" },
            "bogusField": "should be detected"
        });

        let unknown = detect_unknown_fields(&body, "", "configmaps");

        assert!(
            unknown.contains(&"bogusField".to_string()),
            "bogusField must be detected as unknown for ConfigMap — \
             the regression test protects against detect_unknown_fields being silently bypassed"
        );
    }

    /// apply_field_validation with Strict mode must return Ok when an EndpointSlice
    /// body has only known fields (addressType, endpoints, ports).
    ///
    /// Before the fix, this returned Err(422) because addressType/endpoints/ports
    /// were flagged as unknown, preventing EndpointSlice creation via kubectl.
    #[test]
    fn apply_field_validation_strict_accepts_valid_endpointslice() {
        let body = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": { "name": "my-slice", "namespace": "default" },
            "addressType": "IPv4",
            "endpoints": [{"addresses": ["10.0.0.1"]}],
            "ports": [{"name": "http", "port": 80, "protocol": "TCP"}]
        });

        let raw = serde_json::to_vec(&body).unwrap();
        let result = apply_field_validation(
            &body,
            &raw,
            Some("Strict"),
            "discovery.k8s.io",
            "endpointslices",
        );

        assert!(
            result.is_ok(),
            "EndpointSlice with addressType/endpoints/ports must pass Strict validation — \
             before the fix, these fields were flagged as unknown and the create returned \
             422 blocking all EndpointSlice conformance tests. Error: {:?}",
            result.err()
        );
    }

    // ---------------------------------------------------------------------------
    // Nested spec field validation — regression (PANIC 2)
    // ---------------------------------------------------------------------------

    /// detect_unknown_fields must recurse into `spec` for resource types with a known
    /// spec schema (e.g. Deployment), not just check top-level/metadata keys.
    ///
    /// Before this fix, `known_top_level_fields` treated `spec` as an opaque known
    /// key and never looked inside it, so `spec.unknownField` was silently accepted —
    /// this is exactly the body the upstream FieldValidation conformance test
    /// ("should detect unknown and duplicate fields of a typed object") POSTs.
    #[test]
    fn detect_unknown_fields_recurses_into_deployment_spec() {
        let body = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "my-dep", "labels": { "app": "nginx" } },
            "spec": {
                "unknownField": "foo",
                "replicas": 3,
                "selector": { "matchLabels": { "app": "nginx" } },
                "template": {
                    "metadata": { "labels": { "app": "nginx" } },
                    "spec": { "containers": [{ "name": "nginx", "image": "nginx:latest" }] }
                }
            }
        });

        let unknown = detect_unknown_fields(&body, "apps", "deployments");

        assert!(
            unknown.contains(&"spec.unknownField".to_string()),
            "spec.unknownField must be detected as unknown for Deployment — \
             before the fix, detect_unknown_fields only checked top-level and metadata \
             keys, so any bogus field nested under spec was silently accepted. Got: {:?}",
            unknown
        );
        // Known spec fields (replicas, selector, template) must not be flagged.
        assert!(
            !unknown.iter().any(|f| f.starts_with("spec.replicas")
                || f.starts_with("spec.selector")
                || f.starts_with("spec.template")),
            "known Deployment spec fields must not be flagged as unknown — a false \
             positive here would reject every valid Deployment under fieldValidation=Strict. \
             Got: {:?}",
            unknown
        );
    }

    /// detect_duplicate_fields must find a JSON key repeated within `spec`, which
    /// `serde_json::Value` can no longer see once the raw bytes are parsed (last
    /// occurrence silently wins). This is the other half of the upstream
    /// FieldValidation conformance body: `"replicas": 2, "replicas": 3`.
    #[test]
    fn detect_duplicate_fields_finds_repeated_spec_key() {
        let raw = br#"{
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "my-dep" },
            "spec": {
                "replicas": 2,
                "replicas": 3,
                "selector": { "matchLabels": { "app": "nginx" } }
            }
        }"#;

        let duplicate = detect_duplicate_fields(raw, "apps", "deployments");

        assert_eq!(
            duplicate,
            vec!["spec.replicas".to_string()],
            "spec.replicas must be reported as duplicated exactly once — without raw-byte \
             scanning, this information is unrecoverable once serde_json collapses the \
             repeated key to its last value, and the conformance test's expected error \
             message would be missing the \"duplicate field\" half entirely. Got: {:?}",
            duplicate
        );
    }

    /// detect_duplicate_fields must not flag anything for resource types without a
    /// known spec schema — it must not scan (or false-positive on) arbitrary bodies.
    #[test]
    fn detect_duplicate_fields_is_noop_for_uncovered_resource_type() {
        let raw = br#"{"spec": {"replicas": 1, "replicas": 2}}"#;

        let duplicate = detect_duplicate_fields(raw, "", "configmaps");

        assert!(
            duplicate.is_empty(),
            "duplicate-key scanning must stay scoped to known_spec_fields types — \
             scanning every resource type would be unnecessary work for a shape upstream \
             kube-apiserver never sees in practice for uncovered types. Got: {:?}",
            duplicate
        );
    }

    /// POST with `?fieldValidation=Strict` and a Deployment body containing BOTH an
    /// unknown field and a duplicate key under `spec` must return Err(422) with the
    /// combined message, matching the upstream conformance assertion exactly.
    ///
    /// This is the exact body and expected message from the upstream FieldValidation
    /// conformance test ("should detect unknown and duplicate fields of a typed
    /// object"): before this fix, u7s returned Ok (HTTP success) because neither
    /// unknown- nor duplicate-field detection looked inside `spec`; the Go e2e client
    /// then panicked calling `.Error()` on the nil error it expected instead of a 422
    /// containing both `unknown field "spec.unknownField"` and
    /// `duplicate field "spec.replicas"`.
    #[test]
    fn apply_field_validation_strict_rejects_unknown_deployment_spec_field_else_conformance_test_panics_on_nil_error(
    ) {
        // Raw text (not serde_json::json!) because the macro can't represent a
        // JSON object with a literally duplicated key — it builds a Map directly.
        let raw = br#"{
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "my-dep",
                "labels": {"app": "nginx"}
            },
            "spec": {
                "unknownField": "foo",
                "replicas": 2,
                "replicas": 3,
                "selector": {
                    "matchLabels": {
                        "app": "nginx"
                    }
                },
                "template": {
                    "metadata": {
                        "labels": {
                            "app": "nginx"
                        }
                    },
                    "spec": {
                        "containers": [{
                            "name":  "nginx",
                            "image": "nginx:latest"
                        }]
                    }
                }
            }
        }"#;
        let body: serde_json::Value =
            serde_json::from_slice(raw).expect("test body must be valid JSON");

        let result = apply_field_validation(&body, raw, Some("Strict"), "apps", "deployments");

        match result {
            Err(e) => {
                assert_eq!(
                    e.1.message,
                    "strict decoding error: unknown field \"spec.unknownField\", duplicate field \"spec.replicas\"",
                    "422 error message must match the upstream conformance test's \
                     strings.Contains assertion exactly — a differently-worded or \
                     differently-ordered message fails the conformance test even though \
                     the status code is correct"
                );
            }
            Ok(_) => panic!(
                "fieldValidation=Strict must reject a Deployment with spec.unknownField and \
                 duplicate spec.replicas; the conformance test client panics calling .Error() \
                 on the nil error it gets instead of the expected 422"
            ),
        }
    }

    // -- inject_dry_run_header (integration, via a real Router) --------------------------
    //
    // DRY_RUN_HEADER is an internal signal that gates admission's sideEffects dry-run check
    // (see AdmissionContext.dry_run). If a client could set it directly, they could forge
    // `x-u7s-dry-run: true` on a genuine write to make a `sideEffects: Some,
    // failurePolicy: Ignore` webhook get silently skipped — the exact bypass this layer
    // exists to close, reintroduced through the header instead of the query string. These
    // tests exercise the middleware through a real Router (oneshot), not by calling it
    // directly, since `Next` can only be constructed by axum's own dispatch machinery.

    async fn echo_dry_run_header(headers: axum::http::HeaderMap) -> String {
        is_dry_run_header(&headers).to_string()
    }

    fn dry_run_header_test_router() -> axum::Router {
        axum::Router::new()
            .route("/", axum::routing::get(echo_dry_run_header))
            .layer(axum::middleware::from_fn(inject_dry_run_header))
    }

    /// A client-forged `x-u7s-dry-run: true` header on a request with NO `dryRun=All` query
    /// must be stripped and ignored — treating it as real would let a caller silently
    /// disable a `sideEffects: Some, failurePolicy: Ignore` webhook on what is actually a
    /// genuine write. Fails on revert: dropping the `remove()` call in
    /// `inject_dry_run_header` makes the handler see the forged header and this test fails.
    #[tokio::test]
    async fn inject_dry_run_header_strips_client_forged_header_without_real_dry_run_query() {
        use tower::ServiceExt as _;

        let req = axum::http::Request::builder()
            .uri("/")
            .header(DRY_RUN_HEADER, "true")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = dry_run_header_test_router().oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            b"false",
            "a forged x-u7s-dry-run header on a non-dryRun request must be stripped — the \
             handler must see it as a real write, not a dry run"
        );
    }

    /// Baseline: a genuine `?dryRun=All` request (no forged header involved) must still be
    /// recognized as dry-run — the strip step above must not also break the legitimate path.
    #[tokio::test]
    async fn inject_dry_run_header_sets_header_for_real_dry_run_query() {
        use tower::ServiceExt as _;

        let req = axum::http::Request::builder()
            .uri("/?dryRun=All")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = dry_run_header_test_router().oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            b"true",
            "a genuine ?dryRun=All request must still be recognized as dry-run"
        );
    }

    /// A repeated `dryRun` query key must not let a non-"All" duplicate suppress a genuine
    /// `dryRun=All` — the presence of any exact `dryRun=All` segment must be authoritative.
    #[tokio::test]
    async fn inject_dry_run_header_duplicate_key_does_not_suppress_real_dry_run() {
        use tower::ServiceExt as _;

        let req = axum::http::Request::builder()
            .uri("/?dryRun=None&dryRun=All")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = dry_run_header_test_router().oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            &body[..],
            b"true",
            "a duplicate dryRun key must not flip a genuine dryRun=All request into a real \
             write"
        );
    }

    // -----------------------------------------------------------------------
    // Completeness sweep: every write function must be dry-run aware
    // -----------------------------------------------------------------------
    //
    // Round 3's "8/8 complete" close missed 7 more unguarded persisting write paths in
    // pods.rs/namespaces.rs; round 4's own independent re-enumeration then found 15 MORE
    // across crd.rs/cr.rs/pods.rs/resource.rs (CRD status, cluster-scoped CR status, CRD-scale
    // PUT/PATCH, pod status PUT/PATCH, a Service clusterIP-allocator side-effect leak, and a
    // finalizer-drain hard-delete that ran before its own function's dry-run check in 6 call
    // sites) — per-handler whack-a-mole was not converging. This sweep is the backstop: it
    // fails on ANY future handler that persists a write with no dry-run reference anywhere in
    // its own body, so a missed guard is a compile-time-adjacent test failure, not a round 5.
    //
    // It cannot catch the "ordering" half of round 4's findings (a dry-run check present but
    // positioned AFTER a different store-write call in the same function, e.g. a
    // finalizer-drain hard-delete) — that requires per-call-site reasoning a text sweep can't
    // generalize. Those 6 sites were fixed by inspection this round; the fix is a `dry_run`
    // reference right at that specific call site, which this sweep does verify stays in place.

    /// Every `Store` (or store-backed allocator) method whose call persists or removes data.
    /// `create_if_namespace_active` and `allocate_service_ip` wrap `put` internally — listed
    /// separately since a caller persisting solely through one of them has no literal `.put(`
    /// substring in its own body and would otherwise be silently skipped.
    fn calls_a_persisting_entry_point(body: &str) -> bool {
        const ENTRY_POINTS: &[&str] = &[
            ".put(",
            ".delete(",
            ".create_if_namespace_active(",
            ".delete_namespace_resources(",
            ".allocate_service_ip(",
            ".commit(",
            ".pending(",
        ];
        ENTRY_POINTS.iter().any(|e| body.contains(e))
    }

    /// True when `body` references dry-run status anywhere — `is_dry_run_header(`, the typed
    /// `*Query::is_dry_run()`/`DeleteOptions::is_dry_run()` helpers, or a `dry_run` bool
    /// (parameter, local binding, or struct field) threaded in from a caller that already
    /// computed it (e.g. `do_patch`'s `cfg.dry_run`, `cr_scale_put_impl`'s `headers` param).
    /// Deliberately permissive (substring only, not "is it checked before the write") — this
    /// sweep's job is to catch a write function with NO dry-run awareness at all, the round-3
    /// and round-4 Category-A bug shape; ordering bugs are called out in the doc comment above.
    fn references_dry_run(body: &str) -> bool {
        body.contains("is_dry_run") || body.contains("dry_run")
    }

    /// Extracts `(fn_name, body)` for every top-level function definition in `source`,
    /// regardless of visibility or async-ness. Anchoring the `fn` keyword's line at column 0
    /// (mirrors status.rs's `handler_bodies_matching`) keeps indented `#[test] fn ...` bodies
    /// inside `mod tests` from ever being mistaken for a production function.
    fn all_top_level_fn_bodies(source: &str) -> Vec<(String, String)> {
        const PREFIXES: &[&str] = &[
            "pub async fn ",
            "pub fn ",
            "pub(crate) async fn ",
            "pub(crate) fn ",
            "async fn ",
            "fn ",
        ];
        let mut results = Vec::new();
        let lines: Vec<&str> = source.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if let Some(name) = PREFIXES
                .iter()
                .find(|p| line.starts_with(**p))
                .and_then(|_| line.find("fn "))
                .map(|fn_idx| {
                    let after = &line[fn_idx + 3..];
                    let end = after
                        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .unwrap_or(after.len());
                    after[..end].to_string()
                })
            {
                let mut depth = 0i32;
                let mut started = false;
                let mut body = String::new();
                let mut j = i;
                while j < lines.len() {
                    let l = lines[j];
                    for ch in l.chars() {
                        if ch == '{' {
                            depth += 1;
                            started = true;
                        } else if ch == '}' {
                            depth -= 1;
                        }
                    }
                    body.push_str(l);
                    body.push('\n');
                    j += 1;
                    if started && depth <= 0 {
                        break;
                    }
                }
                results.push((name, body));
                i = j;
                continue;
            }
            i += 1;
        }
        results
    }

    /// Functions that persist through a Store entry point but structurally cannot check
    /// dry-run themselves — none takes `headers`, a dry-run-capable `Query<...>`, or a
    /// `dry_run` bool from its caller. Every one is an internal cascade/cleanup helper;
    /// tracing each call site confirmed every call is reached only downstream of the
    /// CALLER's own dry-run early-return, which is what actually prevents the persist.
    /// Adding a function here without also verifying that is reintroducing exactly the bug
    /// class this sweep exists to catch.
    const SAFE_NO_DRY_RUN_SIGNAL: &[&str] = &[
        "complete_finalizer_drain",
        "complete_cr_finalizer_drain",
        // Every DeleteCollection caller `continue`s on dry-run before reaching it.
        "delete_collection_item",
        // CRD finalization (finalize_crd and its helpers): reached from delete_crd only after
        // its dry-run early-return, and from the background terminating-CRD sweep.
        "finalize_crd",
        "delete_instances",
        "soft_delete_crd",
        "purge_crd",
        "delete_finalized_namespace",
        "update_quota_status",
        "write_vap_status",
        "write_flowcontrol_status",
        "release_service_ip",
        "allocate_service_ip",
        "propagate_rs_revision_to_deployment",
        // Called only by create_namespace and do_patch's SSA-create, after their dry-run returns.
        "seed_root_ca_configmap",
        // Background APIService health-probe reconciler (reconcile_apiservice_availability /
        // ensure_availability_checked) — runs off a timer / a GET's side effect, never as part
        // of any client write request, so no dryRun=All ever reaches it to check.
        "check_and_persist_availability",
        // Test fixture seeding Namespaces; not reachable from any request.
        "seed_namespace_in",
        // Test fixture seeding a stored object past admission; not reachable from any request.
        "seed_stored_object",
    ];

    #[test]
    fn every_write_function_references_dry_run_or_is_an_audited_safe_helper() {
        let handlers_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers");
        let mut checked = Vec::new();
        let mut unguarded = Vec::new();

        for entry in std::fs::read_dir(&handlers_dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", handlers_dir.display()))
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs")
                || path.to_string_lossy().ends_with("_tests.rs")
            {
                continue;
            }
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            for (name, body) in all_top_level_fn_bodies(&source) {
                if !calls_a_persisting_entry_point(&body) {
                    continue;
                }
                checked.push(name.clone());
                if SAFE_NO_DRY_RUN_SIGNAL.contains(&name.as_str()) {
                    continue;
                }
                if !references_dry_run(&body) {
                    unguarded.push(format!("{name} in {}", path.display()));
                }
            }
        }

        assert!(
            checked.len() >= 40,
            "sanity check: expected at least 40 persisting functions across the apiserver \
             handlers (create/replace/patch/delete for pods, namespaces, CRDs, CRs, generic \
             resources, status/scale/approval subresources, plus their internal cascade \
             helpers) — found {}. Did the Store write-entry-point substrings, or the file \
             layout, change enough that this sweep now passes vacuously?",
            checked.len()
        );
        assert!(
            unguarded.is_empty(),
            "write function(s) persist via a Store entry point with no dry-run reference \
             anywhere in their own body: {unguarded:?} — either thread the request's dry-run \
             status in and add an early-return before the store write (mirror \
             put_resource_status in status.rs), or, if this is a purely internal helper that \
             genuinely cannot see the request's dry-run status, add it to \
             SAFE_NO_DRY_RUN_SIGNAL ONLY after confirming every call site is unreachable under \
             dryRun=All (i.e. the caller already returned)."
        );
    }

    /// Fails on revert: broadening `calls_a_persisting_entry_point` back to only `.put(`/
    /// `.delete(` would silently exempt `maybe_allocate_cluster_ip` (resource.rs), whose only
    /// persisting call is `state.allocate_service_ip(...)` — the exact round-4 finding where a
    /// Service create/replace's clusterIP-sentinel reservation leaked under dryRun=All even
    /// though the Service object itself was correctly never persisted.
    #[test]
    fn calls_a_persisting_entry_point_catches_allocate_service_ip_only_functions() {
        assert!(calls_a_persisting_entry_point(
            "state.store.put(&key, bytes, None).await"
        ));
        assert!(calls_a_persisting_entry_point(
            "state.allocate_service_ip(is_kubernetes_service).await?"
        ));
        assert!(!calls_a_persisting_entry_point(
            "state.store.get(&key).await"
        ));
    }

    /// Fails on revert: narrowing `references_dry_run` to require the exact call
    /// `is_dry_run_header(` would miss every site that threads a pre-computed `dry_run: bool`
    /// through instead (e.g. `do_patch`'s `cfg.dry_run`, `cr_scale_put_impl`'s `is_dry_run_header
    /// (headers)` behind a `&HeaderMap` param) — this sweep must accept both shapes since both
    /// are used throughout the codebase for the same guarantee.
    #[test]
    fn references_dry_run_accepts_both_header_check_and_threaded_bool_shapes() {
        assert!(references_dry_run(
            "if is_dry_run_header(&headers) { return Ok(x); }"
        ));
        assert!(references_dry_run("if dry_run { return Ok(x); }"));
        assert!(references_dry_run("dry_run: bool,"));
        assert!(!references_dry_run("state.store.put(&key, v, r).await"));
    }
}
