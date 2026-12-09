/// ResourceQuota admission plugin.
///
/// On object CREATE: fetch all ResourceQuota objects in the namespace, compute the
/// current usage, and deny the request if creation would exceed any quota.
///
/// Design:
/// - The usage arithmetic (quantities, scopes, per-object charges) lives in `u7s_quota`, shared
///   with the controller manager's quota controller; this module only reads the store and writes
///   `status`.
/// - For every resource kind EXCEPT pods, usage is recomputed on every admission check by
///   listing the store, and `status.used` is fully recomputed and written after every
///   successful CREATE or DELETE of a quota-covered object. This is correct for pre-alpha
///   (no in-memory cache needed); the controller manager's quota controller recomputes the
///   same values periodically and on pod phase changes and deletions.
/// - For pods specifically, a namespace filling up with N pods makes the full-scan design
///   O(N) *per create* (O(N^2) total) — the one resource kind dense enough in practice to hit
///   this. Pod-covered quota entries (`pods`/`count/pods`, and resource-request entries like
///   `requests.cpu`) instead use `status.used` itself as an incrementally-maintained running
///   counter: `check_resource_quota` reads it as the O(1) baseline, and every pod create/
///   hard-delete call site calls `record_pod_created`/`record_pod_removed` to adjust it by
///   exactly that one pod's contribution. A full scan still runs, once, whenever an entry is
///   missing from `status.used` (a freshly hard-limited resource) — see `pod_entry_baseline`.
///   Non-pod resource kinds are untouched by this and keep using the full-recompute path
///   above, which also acts as a safety net: it still runs whenever anything else in the
///   namespace mutates, self-healing any pod-counter drift.
/// - Both count-based quotas (pods, services) and resource-request-based quotas
///   (cpu, memory, ephemeral-storage) are enforced at admission.
///
/// Kubernetes spec reference:
///   https://kubernetes.io/docs/concepts/policy/resource-quotas/
use serde_json::Value;
use u7s_quota::{
    format_quantity, is_pvc_resource, is_service_type_quota, parse_count,
    pod::{pod_is_terminal, pod_resource_milli, pod_usage_milli, quota_to_pod_resource},
    pvc_usage_milli,
    quantity::parse_quantity_milli,
    quota_resource_covers,
    scope::{
        object_matches_scope, object_matches_scope_selector, pod_matches_quota_scope,
        pvc_matches_quota_scope,
    },
    service_quota_units, source_of, Source, Usage,
};
use u7s_store::{ListOptions, Store};

use crate::{
    guaranteed_update::GuaranteedUpdate, keys::group_list_prefix, state::AppState, status::Status,
    status::StatusError,
};

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// ---------------------------------------------------------------------------
// Store helpers
// ---------------------------------------------------------------------------

/// Fetch all ResourceQuota objects in a namespace.
async fn fetch_resource_quotas<S: Store>(state: &AppState<S>, namespace: &str) -> Vec<Value> {
    // ResourceQuota is a core/v1 namespaced resource.
    let prefix = group_list_prefix("", "resourcequotas", Some(namespace));
    match state.store.list(&prefix, ListOptions::default()).await {
        Ok(resp) => resp
            .items
            .into_iter()
            .filter_map(|item| serde_json::from_slice(&item.value).ok())
            .collect(),
        Err(e) => {
            tracing::warn!("quota: failed to list ResourceQuotas in {namespace}: {e}");
            vec![]
        }
    }
}

/// Count the current number of objects of a given resource kind in a namespace.
///
/// Tries the built-in-resource keyspace (`/registry/<group>/<plural>/<ns>/`) first, then
/// falls back to the CRD-backed keyspace (`/registry/cr/<group>/<plural>/<ns>/`, see
/// `handlers::cr::cr_store_key`) when that comes up empty. A given `(group, plural)` pair
/// is never both, so this is safe — without the fallback, a `count/<crd>.<group>` quota's
/// admission check always saw 0 existing CRs (the built-in prefix is structurally never
/// populated for CRD-backed resources), so the hard limit could never trigger.
async fn count_objects<S: Store>(store: &S, namespace: &str, group: &str, plural: &str) -> u64 {
    let prefix = group_list_prefix(group, plural, Some(namespace));
    let count = match store.list(&prefix, ListOptions::default()).await {
        Ok(resp) => resp.items.len() as u64,
        Err(e) => {
            tracing::warn!("quota: failed to count {plural} in {namespace}: {e}");
            0
        }
    };
    if count > 0 || group.is_empty() {
        return count;
    }
    let cr_prefix = crate::handlers::cr::cr_list_prefix(group, plural, Some(namespace));
    match store.list(&cr_prefix, ListOptions::default()).await {
        Ok(resp) => resp.items.len() as u64,
        Err(e) => {
            tracing::warn!("quota: failed to count CR {plural} in {namespace}: {e}");
            0
        }
    }
}

/// Feed every object of `source` in `namespace` into `usage`.
async fn add_source<S: Store>(store: &S, namespace: &str, source: &Source, usage: &mut Usage) {
    let (group, plural) = source.list_target();
    if !source.reads_body() {
        let count = count_objects(store, namespace, group, plural).await;
        usage.add_count(source, count);
        return;
    }
    let prefix = group_list_prefix(group, plural, Some(namespace));
    let items = match store.list(&prefix, ListOptions::default()).await {
        Ok(resp) => resp.items,
        Err(e) => {
            tracing::warn!("quota: failed to list {plural} in {namespace}: {e}");
            return;
        }
    };
    for item in &items {
        if let Ok(obj) = serde_json::from_slice::<Value>(&item.value) {
            usage.add(source, &obj);
        }
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Read the current usage of a pod-sourced quota entry from `quota["status"]["used"]` — the
/// O(1) baseline `check_resource_quota` uses instead of a full pod-list scan on every admission
/// (see module docs). `status.used` is kept in sync with the live pods by every pod create/
/// delete call site (`record_pod_created`, `record_pod_removed`), so it always reflects usage as
/// of just before the pod currently being admitted. Milli-units.
///
/// Falls back to a full scoped scan when the entry is absent — a ResourceQuota whose
/// `spec.hard` was just edited to track the resource for the first time. The fallback runs at
/// most once per (quota, key): the very next `record_pod_*` call populates the entry.
async fn pod_entry_baseline<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    quota: &Value,
    quota_resource: &str,
) -> i64 {
    if let Some(m) = quota["status"]["used"][quota_resource]
        .as_str()
        .and_then(parse_quantity_milli)
    {
        return m;
    }
    scan_usage(state, namespace, quota, &Source::Pods, quota_resource).await
}

/// Full-scan usage of one quota entry across the namespace's stored objects of `source`.
async fn scan_usage<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    quota: &Value,
    source: &Source,
    quota_resource: &str,
) -> i64 {
    let mut usage = Usage::new(quota, now_secs());
    add_source(&*state.store, namespace, source, &mut usage).await;
    usage.milli(quota_resource)
}

/// New usage of a pod-sourced entry after a pod mutation that moved it by `delta_milli`.
///
/// When `status.used` already has an entry, the new value is that entry plus the delta — O(1),
/// no store scan. When it's absent, a full scan is the bootstrap: this is only ever called
/// strictly after the pod's mutation has already been persisted, so the scan's result already
/// reflects it and must be used AS-IS, not additionally adjusted by the delta — doing so would
/// double-count the very pod that triggered this call.
async fn pod_entry_new_value<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    quota: &Value,
    quota_resource: &str,
    delta_milli: i64,
) -> i64 {
    match quota["status"]["used"][quota_resource]
        .as_str()
        .and_then(parse_quantity_milli)
    {
        Some(old) => (old + delta_milli).max(0),
        None => scan_usage(state, namespace, quota, &Source::Pods, quota_resource).await,
    }
}

/// Compute live usage for all hard-limit entries in a single ResourceQuota object.
///
/// Returns a map from quota resource name (e.g. `"pods"`, `"count/deployments.apps"`,
/// `"count/widgets.example.com"`, `"requests.storage"`) to its formatted usage. Entries
/// `u7s_quota::source_of` cannot measure are omitted.
///
/// This function is pure with respect to writes — it only reads from the store.
pub async fn count_quota_usage<S: Store>(
    store: &S,
    quota: &Value,
) -> std::collections::BTreeMap<String, String> {
    let Some(namespace) = quota["metadata"]["namespace"].as_str() else {
        return Default::default();
    };
    if !quota["spec"]["hard"].is_object() {
        return Default::default();
    }
    let mut usage = Usage::new(quota, now_secs());
    for source in usage.sources() {
        add_source(store, namespace, &source, &mut usage).await;
    }
    usage.finish()
}

/// Recompute and persist `status.used` (and `status.hard`) for every ResourceQuota
/// in `namespace` whose `spec.hard` covers at least one known resource.
///
/// Called after a successful CREATE or DELETE of a quota-covered object. Errors are
/// logged and silently swallowed — the primary operation already succeeded and quota
/// status is best-effort observability, not a correctness gate.
pub async fn update_quota_status<S: Store>(state: &AppState<S>, namespace: &str) {
    let quotas = fetch_resource_quotas(state, namespace).await;
    if quotas.is_empty() {
        return;
    }

    for quota in quotas {
        let quota_name = match quota["metadata"]["name"].as_str() {
            Some(n) => n.to_string(),
            None => continue,
        };

        let used = count_quota_usage(&*state.store, &quota).await;
        if used.is_empty() {
            continue;
        }

        let key = crate::keys::group_object_key("", "resourcequotas", Some(namespace), &quota_name);

        // The quota may be edited or deleted while its usage is being counted; the status is
        // written onto the quota as it is at write time.
        let mut gu = GuaranteedUpdate::new(
            state.store.clone(),
            &key,
            None,
            ("", "resourcequotas", &quota_name, "ResourceQuota"),
        );
        loop {
            let stored = match gu.read().await {
                Ok(Some(s)) => s,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("quota status: failed to fetch {quota_name}: {e:?}");
                    break;
                }
            };

            let mut obj: Value = match serde_json::from_slice(&stored.value) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("quota status: corrupt quota {quota_name}: {e}");
                    break;
                }
            };

            // status.hard mirrors spec.hard.
            let hard = obj["spec"]["hard"].clone();

            // An entry this recompute cannot measure keeps the value another writer put
            // there, as long as spec.hard still names it.
            let mut used_map = obj["status"]["used"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            used_map.retain(|k, _| hard.get(k).is_some());
            for (k, v) in &used {
                used_map.insert(k.clone(), Value::String(v.clone()));
            }

            obj["status"] = serde_json::json!({
                "hard": hard,
                "used": Value::Object(used_map),
            });

            let bytes =
                bytes::Bytes::from(serde_json::to_vec(&obj).expect("Value always serializable"));
            match gu.commit(bytes).await {
                Ok(None) => continue,
                Ok(Some(_)) => break,
                Err(e) => {
                    tracing::warn!("quota status: failed to write status for {quota_name}: {e:?}");
                    break;
                }
            }
        }
    }
}

/// Merge `updates` (quota resource name -> new formatted value) into a single ResourceQuota's
/// `status.used`, preserving every other entry already there (e.g. a non-pod resource kind's
/// count that `update_quota_status`'s full recompute last wrote). Unlike `update_quota_status`,
/// this never re-derives anything outside `updates` — callers only ever pass keys they know
/// this one pod's create/removal actually changed.
async fn write_quota_used_updates<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    quota_name: &str,
    updates: Vec<(String, String)>,
) {
    let key = crate::keys::group_object_key("", "resourcequotas", Some(namespace), quota_name);
    let mut gu = GuaranteedUpdate::new(
        state.store.clone(),
        &key,
        None,
        ("", "resourcequotas", quota_name, "ResourceQuota"),
    );
    loop {
        let stored = match gu.read().await {
            Ok(Some(s)) => s,
            Ok(None) => return, // quota deleted concurrently with this pod mutation
            Err(e) => {
                tracing::warn!(
                    "quota status: failed to fetch {quota_name} for incremental update: {e:?}"
                );
                return;
            }
        };
        let mut obj: Value = match serde_json::from_slice(&stored.value) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("quota status: corrupt quota {quota_name}: {e}");
                return;
            }
        };

        // Auto-vivify status/status.used defensively rather than relying on serde_json's Index
        // cascading through Null: a quota created before status was ever written could have
        // "status" absent entirely.
        if !obj["status"].is_object() {
            obj["status"] = serde_json::json!({});
        }
        if !obj["status"]["used"].is_object() {
            obj["status"]["used"] = serde_json::json!({});
        }
        for (resource_name, value) in &updates {
            obj["status"]["used"][resource_name] = Value::String(value.clone());
        }
        obj["status"]["hard"] = obj["spec"]["hard"].clone();

        let bytes =
            bytes::Bytes::from(serde_json::to_vec(&obj).expect("Value always serializable"));
        match gu.commit(bytes).await {
            Ok(None) => continue,
            Ok(Some(_)) => return,
            Err(e) => {
                tracing::warn!(
                    "quota status: failed to write incremental status for {quota_name}: {e:?}"
                );
                return;
            }
        }
    }
}
/// Incrementally adjust every ResourceQuota's `status.used` in `namespace` for a single pod
/// that was just created (`sign = 1`) or permanently removed (`sign = -1`) — the write-side
/// half of the incremental usage counter described in the module docs. Every code path that
/// creates or hard-deletes a pod (plain DELETE, finalizer-drain completion via PATCH/PUT,
/// DeleteCollection, eviction) MUST call `record_pod_created`/`record_pod_removed` exactly
/// once, or a quota's `status.used` — the enforcement baseline `check_resource_quota` now
/// reads — silently drifts from the true count/resource sum, wrongly rejecting or wrongly
/// admitting future creates. Non-pod-covered resource kinds are untouched here; they keep
/// using `update_quota_status`'s full recompute, which doubles as this counter's safety net
/// (it still runs whenever anything else mutates in the namespace).
async fn adjust_pod_quota_usage<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    pod: &Value,
    sign: i64,
) {
    let now = now_secs();
    adjust_matching_quotas(state, namespace, pod, |key| {
        Some(sign * pod_usage_milli(key, pod, now))
    })
    .await;
}

/// Write `delta_milli_for(entry)` onto every pod-sourced `status.used` entry of each quota in
/// `namespace` whose scopes `pod` matches. A pod outside a quota's scope was never counted
/// toward it, so its create/removal must not touch that quota's usage either — the same gate
/// `check_resource_quota` applies before admitting the pod in the first place.
async fn adjust_matching_quotas<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    pod: &Value,
    delta_milli_for: impl Fn(&str) -> Option<i64>,
) {
    let quotas = fetch_resource_quotas(state, namespace).await;
    for quota in &quotas {
        if !pod_matches_quota_scope(quota, pod) {
            continue;
        }
        adjust_quota_entries(state, namespace, quota, &delta_milli_for).await;
    }
}

/// Compute and write the `status.used` updates for the entries of `quota` that
/// `delta_milli_for` returns a delta for. Always evaluates the delta even when it is zero: when
/// `status.used` has no prior entry yet, `pod_entry_new_value`'s fallback full scan is what
/// bootstraps it — skipping on a zero delta would silently defer that bootstrap and reintroduce
/// an O(n) scan on every subsequent admission check.
async fn adjust_quota_entries<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    quota: &Value,
    delta_milli_for: &impl Fn(&str) -> Option<i64>,
) {
    let (Some(quota_name), Some(hard)) = (
        quota["metadata"]["name"].as_str(),
        quota["spec"]["hard"].as_object(),
    ) else {
        return;
    };
    let mut updates = Vec::new();
    for quota_resource in hard.keys() {
        if source_of(quota_resource) != Some(Source::Pods) {
            continue;
        }
        let Some(delta) = delta_milli_for(quota_resource) else {
            continue;
        };
        let new_milli = pod_entry_new_value(state, namespace, quota, quota_resource, delta).await;
        updates.push((
            quota_resource.clone(),
            format_quantity(quota_resource, new_milli),
        ));
    }
    if !updates.is_empty() {
        write_quota_used_updates(state, namespace, quota_name, updates).await;
    }
}

/// Record that `pod` was just admitted (persisted) in `namespace`. Call exactly once, strictly
/// after the store write succeeds, from every pod-create call site.
pub async fn record_pod_created<S: Store>(state: &AppState<S>, namespace: &str, pod: &Value) {
    adjust_pod_quota_usage(state, namespace, pod, 1).await;
}

/// Record that `pod` was just permanently removed (hard-deleted) from `namespace`. Call
/// exactly once, strictly after the store delete succeeds, from every pod hard-delete call
/// site (plain DELETE, finalizer-drain completion via PATCH/PUT, DeleteCollection, eviction).
pub async fn record_pod_removed<S: Store>(state: &AppState<S>, namespace: &str, pod: &Value) {
    adjust_pod_quota_usage(state, namespace, pod, -1).await;
}

/// Adjust every ResourceQuota's resource-request-based `status.used` entries in `namespace`
/// for a pod that was just resized via PATCH/PUT .../resize. Pod count entries (`pods`,
/// `count/pods`) are untouched — resize neither creates nor destroys a pod. Call exactly once,
/// strictly after the resize's store write succeeds.
///
/// Without this, `status.used` is only ever adjusted by the pod's create-time request amount
/// and its eventual delete-time (post-resize) amount: a pod created with `requests.cpu: 100m`
/// then resized up to `500m` adds 100m at create and subtracts 500m at delete, permanently
/// leaking 400m out of `requests.cpu` usage even though no pod remains — a namespace can end
/// up unable to schedule pods a fresh ResourceQuota calculation would allow.
///
/// `old_spec` is the pod's `spec` exactly as stored before the resize patch was applied;
/// `new_pod` is the full pod object after. In-place resize cannot change QoS class (rejected
/// before this is ever called — see `validate_resize_patch`), so scope membership (BestEffort/
/// NotBestEffort etc.) cannot change either; matching scopes against the post-resize pod is
/// therefore equivalent to matching pre-resize.
pub async fn record_pod_resized<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    old_spec: &Value,
    new_pod: &Value,
) {
    let old_pod = serde_json::json!({ "spec": old_spec });
    adjust_matching_quotas(state, namespace, new_pod, |key| {
        let (field, resource) = quota_to_pod_resource(key)?;
        Some(
            pod_resource_milli(Some(new_pod), field, resource)
                - pod_resource_milli(Some(&old_pod), field, resource),
        )
    })
    .await;
}

/// Adjust every ResourceQuota's `status.used` in `namespace` for a pod whose write just
/// changed a scope-determining spec field — currently only `activeDeadlineSeconds`, which
/// toggles Terminating/NotTerminating scope membership; every other scope-relevant field
/// (`priorityClassName`, container resources, cross-namespace affinity on an already-scheduled
/// pod) is frozen post-creation by `validate_pod_spec_immutable`, so this is written
/// generically against ALL scopes rather than hardcoding Terminating, in case that
/// immutability set ever widens. Called (via `record_scope_change_if_spec_changed` in
/// handlers/pods.rs) from both `patch_pod`'s (PATCH — strategic-merge, merge, JSON Patch, and
/// SSA all fold into one body before that call) and `replace_pod`'s (PUT) store-write success
/// arm, since `validate_pod_spec_immutable` permits this same activeDeadlineSeconds transition
/// on either write path — a fix wired into only one of them leaves the other free to drift
/// quota usage right back out of sync.
///
/// Without this, a running pod whose write newly matches (or stops matching) a scoped quota
/// keeps counting against its OLD scope forever: the quota that should now cover the pod never
/// sees it, and the quota that used to cover it never releases it. `status.used` — the O(1)
/// baseline `check_resource_quota` trusts — permanently drifts from true membership, wrongly
/// admitting pods against the scope that under-counts and wrongly rejecting them against the
/// one that over-counts.
///
/// A quota with no scopes at all is skipped entirely: its usage is a flat count/sum over every
/// pod in the namespace, so no per-pod scope match can ever change it.
pub async fn record_pod_scope_changed<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    old_spec: &Value,
    new_pod: &Value,
) {
    let quotas = fetch_resource_quotas(state, namespace).await;
    let old_pod = serde_json::json!({ "spec": old_spec });
    let now = now_secs();

    for quota in &quotas {
        if !u7s_quota::scope::quota_has_pod_scopes(quota) {
            continue;
        }
        let matches_old = pod_matches_quota_scope(quota, &old_pod);
        let matches_new = pod_matches_quota_scope(quota, new_pod);
        if matches_old == matches_new {
            continue;
        }
        let sign: i64 = if matches_new { 1 } else { -1 };
        let resource_pod: &Value = if matches_new { new_pod } else { &old_pod };
        adjust_quota_entries(state, namespace, quota, &|key| {
            Some(sign * pod_usage_milli(key, resource_pod, now))
        })
        .await;
    }
}

/// Check ResourceQuota constraints before a CREATE operation.
///
/// Fetches all ResourceQuota objects in `namespace` and checks two quota types:
/// - Count-based: pods, services, configmaps, etc. — checks current count + 1 vs hard limit.
/// - Resource-request-based: cpu, memory, ephemeral-storage, etc. — sums existing pod
///   requests, adds the incoming pod's requests, and checks against the hard limit.
///
/// `object` is the pod (or other object) being created; it is used for scope matching
/// and for reading the incoming pod's resource requests. Pass `None` for non-pod resources.
///
/// Returns Ok(()) if all quotas allow the create, or a 403 StatusError if any
/// quota would be exceeded. Returns Ok(()) immediately for cluster-scoped
/// resources (no namespace) and when no ResourceQuota objects exist.
pub async fn check_resource_quota<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    group: &str,
    resource: &str,
    object: Option<&Value>,
) -> Result<(), StatusError> {
    check_resource_quota_inner(state, namespace, group, resource, None, object).await
}

/// Quota check for an in-place update of an existing pod (resize): the pod already counts
/// towards `status.used`, so only the positive growth of its requests/limits from `previous`
/// to `updated` is charged, and object-count quotas are not consulted.
pub async fn check_pod_update_quota<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    previous: &Value,
    updated: &Value,
) -> Result<(), StatusError> {
    check_resource_quota_inner(state, namespace, "", "pods", Some(previous), Some(updated)).await
}

/// Quota check for an update of an existing PersistentVolumeClaim: only the growth of what the
/// claim is charged (e.g. a resize) counts against the hard limits.
pub async fn check_pvc_update_quota<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    previous: &Value,
    updated: &Value,
) -> Result<(), StatusError> {
    check_resource_quota_inner(
        state,
        namespace,
        "",
        "persistentvolumeclaims",
        Some(previous),
        Some(updated),
    )
    .await
}

async fn check_resource_quota_inner<S: Store>(
    state: &AppState<S>,
    namespace: &str,
    group: &str,
    resource: &str,
    previous: Option<&Value>,
    object: Option<&Value>,
) -> Result<(), StatusError> {
    let quotas = fetch_resource_quotas(state, namespace).await;
    if quotas.is_empty() {
        return Ok(());
    }

    for quota in &quotas {
        let quota_name = quota["metadata"]["name"].as_str().unwrap_or("<unknown>");

        let is_pvc = group.is_empty() && resource == "persistentvolumeclaims";
        if is_pvc {
            // A claim has its own scope (VolumeAttributesClass), unrelated to the pod scopes.
            if object.is_some_and(|pvc| !pvc_matches_quota_scope(quota, pvc)) {
                continue;
            }
        } else {
            // Scope matching: if the quota has scopes, the object must match ALL of them.
            if let Some(scopes) = quota["spec"]["scopes"].as_array() {
                let matches = scopes
                    .iter()
                    .filter_map(|s| s.as_str())
                    .all(|scope| object_matches_scope(scope, object));
                if !matches {
                    // This quota does not apply to the incoming object — skip it entirely.
                    continue;
                }
            }
            // scopeSelector matching: if the quota has a scopeSelector, the object must match it.
            let scope_selector = &quota["spec"]["scopeSelector"];
            if scope_selector.is_object() && !object_matches_scope_selector(scope_selector, object)
            {
                continue;
            }
        }

        let hard = &quota["spec"]["hard"];
        if !hard.is_object() {
            continue;
        }

        if let Some(map) = hard.as_object() {
            for (quota_resource, limit_val) in map {
                let limit_str = limit_val.as_str().unwrap_or("");

                // Path 0: service-type quotas (services.nodeports, services.loadbalancers).
                // These sum a per-port/per-type contribution rather than a flat 1-per-object
                // count, so they bypass the generic count-based path below.
                if resource == "services"
                    && group.is_empty()
                    && is_service_type_quota(quota_resource)
                {
                    let hard_limit = match parse_count(limit_str) {
                        Some(l) => l,
                        None => continue,
                    };
                    let existing =
                        scan_usage(state, namespace, quota, &Source::Services, quota_resource)
                            .await
                            / 1000;
                    let existing = existing as u64;
                    let incoming = object
                        .map(|o| service_quota_units(o, quota_resource))
                        .unwrap_or(0);
                    if existing + incoming > hard_limit {
                        tracing::debug!(
                            quota = %quota_name,
                            resource = %quota_resource,
                            requested = incoming,
                            used = existing,
                            limit = %limit_str,
                            "quota: request rejected — hard limit exceeded"
                        );
                        crate::metrics::record_admission_rejected("ResourceQuota");
                        return Err(Status::forbidden(format!(
                            "exceeded quota: {quota_name}, requested: \
                             {quota_resource}={incoming}, used: {quota_resource}={existing}, \
                             limited: {quota_resource}={hard_limit}"
                        )));
                    }
                    continue;
                }

                // PVC entries (claim counts and storage, overall and per StorageClass): charge
                // the claim's usage on create, and only the growth on update — a shrink or an
                // unchanged size charges nothing, so a namespace already over quota can still
                // be edited.
                if is_pvc && is_pvc_resource(quota_resource) {
                    let Some(hard_milli) = parse_quantity_milli(limit_str) else {
                        continue;
                    };
                    let Some(pvc) = object else { continue };
                    let new_usage = pvc_usage_milli(quota_resource, pvc);
                    let old_usage = previous
                        .filter(|old| pvc_matches_quota_scope(quota, old))
                        .map_or(0, |old| pvc_usage_milli(quota_resource, old));
                    let delta = new_usage - old_usage;
                    if delta <= 0 {
                        continue;
                    }
                    let used =
                        scan_usage(state, namespace, quota, &Source::Pvcs, quota_resource).await;
                    if used + delta > hard_milli {
                        let used_str = format_quantity(quota_resource, used);
                        let req_str = format_quantity(quota_resource, delta);
                        tracing::debug!(
                            quota = %quota_name,
                            resource = %quota_resource,
                            requested = %req_str,
                            used = %used_str,
                            limit = %limit_str,
                            "quota: request rejected — hard limit exceeded"
                        );
                        crate::metrics::record_admission_rejected("ResourceQuota");
                        return Err(Status::forbidden(format!(
                            "exceeded quota: {quota_name}, requested: \
                             {quota_resource}={req_str}, used: {quota_resource}={used_str}, \
                             limited: {quota_resource}={limit_str}"
                        )));
                    }
                    continue;
                }

                // Path 1: count-based quota — covers the API resource type being created.
                if previous.is_none() && quota_resource_covers(quota_resource, group, resource) {
                    let hard_limit = match parse_count(limit_str) {
                        Some(l) => l,
                        None => continue,
                    };
                    let source = source_of(quota_resource);
                    // Pods: read the incrementally-maintained status.used baseline instead of
                    // a full namespace pod scan on every admission — see pod_entry_baseline —
                    // which is what keeps filling a namespace with pods from being O(n^2).
                    // Scope filtering (a scoped quota's count must only include pods matching
                    // its scope) lives inside pod_entry_baseline's fallback and in every write
                    // to status.used, so it's preserved without re-checking it here. Every
                    // other resource kind still does a full count; they aren't the hot path.
                    let current = if source == Some(Source::Pods) {
                        (pod_entry_baseline(state, namespace, quota, quota_resource).await / 1000)
                            as u64
                    } else {
                        let (count_group, count_plural) = source
                            .as_ref()
                            .map_or((group, resource), Source::list_target);
                        count_objects(&*state.store, namespace, count_group, count_plural).await
                    };
                    if current >= hard_limit {
                        tracing::debug!(
                            quota = %quota_name,
                            resource = %quota_resource,
                            requested = 1,
                            used = current,
                            limit = %limit_str,
                            "quota: request rejected — hard limit exceeded"
                        );
                        crate::metrics::record_admission_rejected("ResourceQuota");
                        return Err(Status::forbidden(format!(
                            "exceeded quota: {quota_name}, requested: {quota_resource}=1, \
                             used: {quota_resource}={current}, limited: {quota_resource}={hard_limit}"
                        )));
                    }
                    continue;
                }

                // Path 2: resource-request quota (cpu, memory, ephemeral-storage, etc.).
                // Only applies when creating pods.
                if resource == "pods" && group.is_empty() {
                    if let Some((field, resource_key)) = quota_to_pod_resource(quota_resource) {
                        // A hard limit that fails to parse is unenforced for this resource
                        // (falls through to the next quota entry), not a request error. Since
                        // parse_quantity_milli now accepts fractional quantities, a fractional
                        // `spec.hard` value (e.g. "1.5") that previously landed here as None
                        // (silently unenforced) now parses and is actively enforced instead —
                        // an intentional behavior change, not a regression.
                        let hard_milli = match parse_quantity_milli(limit_str) {
                            Some(m) => m,
                            None => continue,
                        };
                        // Same status.used-backed O(1) baseline as Path 1's pod count — see
                        // pod_resource_milli_baseline.
                        let existing_milli =
                            pod_entry_baseline(state, namespace, quota, quota_resource).await;
                        let incoming_milli = if pod_is_terminal(object) {
                            0
                        } else {
                            pod_resource_milli(object, field, resource_key)
                                - pod_resource_milli(previous, field, resource_key)
                        };
                        if (previous.is_none() || incoming_milli > 0)
                            && existing_milli + incoming_milli > hard_milli
                        {
                            let used_str = format_quantity(quota_resource, existing_milli);
                            let req_str = format_quantity(quota_resource, incoming_milli);
                            tracing::debug!(
                                quota = %quota_name,
                                resource = %quota_resource,
                                requested = %req_str,
                                used = %used_str,
                                limit = %limit_str,
                                "quota: request rejected — hard limit exceeded"
                            );
                            crate::metrics::record_admission_rejected("ResourceQuota");
                            return Err(Status::forbidden(format!(
                                "exceeded quota: {quota_name}, requested: \
                                 {quota_resource}={req_str}, used: {quota_resource}={used_str}, \
                                 limited: {quota_resource}={limit_str}"
                            )));
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use serde_json::json;
    use std::sync::Arc;
    use u7s_store::SqliteStore;

    fn make_state() -> AppState {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        )
    }

    async fn seed(state: &AppState, key: &str, val: Value) {
        state
            .store
            .put(key, Bytes::from(serde_json::to_vec(&val).unwrap()), None)
            .await
            .unwrap();
    }

    async fn used_requests_cpu_milli(state: &AppState) -> i64 {
        let stored = state
            .store
            .get("/registry/resourcequotas/default/q")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        parse_quantity_milli(obj["status"]["used"]["requests.cpu"].as_str().unwrap()).unwrap()
    }

    async fn seed_cpu_quota(state: &AppState, used: &str) {
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "default" },
            "spec": { "hard": { "requests.cpu": "10" } },
            "status": { "used": { "requests.cpu": used } }
        });
        seed(state, "/registry/resourcequotas/default/q", quota).await;
    }

    fn pod_with_cpu(cpu: Value) -> Value {
        json!({ "spec": { "containers": [{ "name": "c", "resources": { "requests": { "cpu": cpu } } }] } })
    }

    /// A JSON-number request (`cpu: 2`) is a valid quantity; counting it as 0 would let
    /// such pods bypass requests.cpu quota entirely.
    #[tokio::test]
    async fn record_pod_created_charges_plain_number_cpu_as_whole_cores() {
        let state = make_state();
        seed_cpu_quota(&state, "0").await;
        record_pod_created(&state, "default", &pod_with_cpu(json!(2))).await;
        assert_eq!(used_requests_cpu_milli(&state).await, 2000);
    }

    /// Pods created before plain numbers were counted contributed 0; deleting them must not
    /// push status.used below zero.
    #[tokio::test]
    async fn record_pod_removed_clamps_used_at_zero() {
        let state = make_state();
        seed_cpu_quota(&state, "0").await;
        record_pod_removed(&state, "default", &pod_with_cpu(json!(2))).await;
        assert_eq!(used_requests_cpu_milli(&state).await, 0);
    }

    /// Terminal pods hold no quota upstream, so creating one over the limit must be admitted.
    #[tokio::test]
    async fn check_quota_does_not_charge_terminal_phase_pods() {
        let state = make_state();
        seed_cpu_quota(&state, "9").await;
        let mut pod = pod_with_cpu(json!("5"));
        assert!(
            check_resource_quota(&state, "default", "", "pods", Some(&pod))
                .await
                .is_err(),
            "a running pod over the limit must be denied"
        );
        pod["status"] = json!({ "phase": "Succeeded" });
        assert!(
            check_resource_quota(&state, "default", "", "pods", Some(&pod))
                .await
                .is_ok(),
            "a Succeeded pod must not be charged against requests.cpu"
        );
    }

    // -- pod_resource_milli observes apiserver-side defaulting --

    /// `pod_resource_milli` must observe requests that `apply_pod_create_defaults`
    /// backfilled from limits, not just requests the client explicitly sent.
    ///
    /// This is the integration point for the create-defaulting fix: create_pod runs
    /// `apply_pod_create_defaults` (handlers::pods) BEFORE `check_resource_quota`, so a
    /// pod declaring only `limits.memory` (no `requests.memory`) must already carry the
    /// backfilled `requests.memory` by the time quota reads it here — otherwise
    /// ResourceQuota silently undercounts the pod's true memory footprint, the same bug
    /// class the scheduler had for pod-overhead accounting. If this regresses (either
    /// the defaulting is skipped, or quota admission moves ahead of it), this test
    /// reads a pod with no `requests.memory` and asserts 0, which fails against the
    /// non-zero expectation below.
    #[test]
    fn pod_resource_milli_reads_apiserver_defaulted_requests() {
        let mut pod = serde_json::json!({
            "spec": {
                "containers": [{
                    "name": "app",
                    "image": "busybox",
                    "resources": {"limits": {"memory": "256Mi"}}
                }]
            }
        });
        crate::handlers::pods::apply_pod_create_defaults(&mut pod);
        assert_eq!(
            pod_resource_milli(Some(&pod), "requests", "memory"),
            256 * 1024 * 1024 * 1000,
            "quota must count the requests.memory that create-defaulting backfilled from \
             limits.memory — reading only client-supplied requests undercounts a \
             limits-only pod's footprint against namespace ResourceQuota"
        );
    }

    // -- check_resource_quota --

    /// No ResourceQuota in namespace → creation must be allowed.
    /// Most namespaces have no quota; absence must never block writes.
    #[tokio::test]
    async fn check_quota_no_quota_objects_allows() {
        let state = make_state();
        let result = check_resource_quota(&state, "default", "", "pods", None).await;
        assert!(result.is_ok(), "no quota must allow creation");
    }

    /// Quota exists but is not yet reached → creation must be allowed.
    #[tokio::test]
    async fn check_quota_under_limit_allows() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Quota: max 5 pods
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "default-quota", "namespace": "default" },
            "spec": { "hard": { "pods": "5" } }
        });
        seed(
            &state,
            "/registry/resourcequotas/default/default-quota",
            quota,
        )
        .await;

        // 0 pods currently → should allow (0 < 5)
        let result = check_resource_quota(&state, "default", "", "pods", None).await;
        assert!(result.is_ok(), "quota under limit must allow creation");
    }

    /// Quota is exactly at the hard limit → creation must be denied.
    /// The new object would be the (limit+1)th — must be rejected.
    #[tokio::test]
    async fn check_quota_at_limit_denies() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Quota: max 2 pods
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "tight", "namespace": "default" },
            "spec": { "hard": { "pods": "2" } }
        });
        seed(&state, "/registry/resourcequotas/default/tight", quota).await;

        // Seed 2 pods in the namespace (at the limit)
        for i in 0..2 {
            let pod = json!({
                "apiVersion": "v1",
                "kind": "Pod",
                "metadata": { "name": format!("pod-{i}"), "namespace": "default" }
            });
            seed(&state, &format!("/registry/pods/default/pod-{i}"), pod).await;
        }

        let result = check_resource_quota(&state, "default", "", "pods", None).await;
        assert!(
            result.is_err(),
            "quota at hard limit must deny creation of additional pods"
        );
        let err = result.unwrap_err();
        assert_eq!(
            err.0,
            axum::http::StatusCode::FORBIDDEN,
            "quota exceeded must return 403 Forbidden"
        );
    }

    /// A `count/<crd>.<group>` quota at its hard limit must deny a new custom resource.
    /// CRs are stored under `/registry/cr/<group>/<plural>/<ns>/` (see
    /// `handlers::cr::cr_store_key`), NOT the built-in `/registry/<group>/<plural>/<ns>/`
    /// keyspace `count_objects` checks first — without the CR-keyspace fallback,
    /// `count_objects` always saw 0 existing CRs and the hard limit could never trigger.
    /// Reproduces upstream conformance's "should create a ResourceQuota and capture the
    /// life of a custom resource".
    #[tokio::test]
    async fn check_quota_count_crd_denies_when_cr_keyspace_at_limit() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "crd-quota", "namespace": "default" },
            "spec": { "hard": { "count/widgets.example.com": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/crd-quota", quota).await;

        // One existing CR, stored under the CR keyspace — not the built-in keyspace.
        seed(
            &state,
            "/registry/cr/example.com/widgets/default/widget-1",
            json!({
                "apiVersion": "example.com/v1",
                "kind": "Widget",
                "metadata": { "name": "widget-1", "namespace": "default" }
            }),
        )
        .await;

        let result = check_resource_quota(&state, "default", "example.com", "widgets", None).await;
        assert!(
            result.is_err(),
            "a second custom resource must be denied once count/widgets.example.com=1 is \
             already claimed by a CR stored in the CR keyspace"
        );
    }

    /// The exceeded-quota error message must repeat `<resource>=<value>` in ALL THREE of
    /// requested/used/limited — mirroring upstream's `ResourceList.String()` rendering —
    /// not bare numbers for used/limited. Upstream conformance tests assert on this exact
    /// substring (e.g. DRA's "supports count/resourceclaims.resource.k8s.io ResourceQuota":
    /// `ContainSubstring("exceeded quota: object-count, requested:
    /// count/resourceclaims.resource.k8s.io=1, used: count/resourceclaims.resource.k8s.io=1,
    /// limited: count/resourceclaims.resource.k8s.io=1")`) — a bare number there left the
    /// create correctly REJECTED but failed the test's message-content assertion.
    #[tokio::test]
    async fn check_quota_denial_message_repeats_resource_name_in_used_and_limited() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "object-count", "namespace": "default" },
            "spec": { "hard": { "count/resourceclaims.resource.k8s.io": "1" } }
        });
        seed(
            &state,
            "/registry/resourcequotas/default/object-count",
            quota,
        )
        .await;
        seed(
            &state,
            "/registry/resource.k8s.io/resourceclaims/default/claim-0",
            json!({
                "apiVersion": "resource.k8s.io/v1",
                "kind": "ResourceClaim",
                "metadata": { "name": "claim-0", "namespace": "default" }
            }),
        )
        .await;

        let rejected =
            crate::metrics::ADMISSION_REJECTED_TOTAL.with_label_values(&["ResourceQuota"]);
        let before = rejected.get();
        let err =
            check_resource_quota(&state, "default", "resource.k8s.io", "resourceclaims", None)
                .await
                .expect_err("quota at limit must deny the second claim");
        assert!(
            rejected.get() > before,
            "a quota denial must be countable per plugin or tenants hitting limits are invisible"
        );
        assert_eq!(
            err.1.message,
            "exceeded quota: object-count, requested: count/resourceclaims.resource.k8s.io=1, \
             used: count/resourceclaims.resource.k8s.io=1, \
             limited: count/resourceclaims.resource.k8s.io=1",
            "denial message must match upstream's exact ResourceList.String() format so \
             conformance tests asserting on message content (not just error-occurred) pass"
        );
    }

    /// Multiple quotas: ALL must pass. If any quota is exceeded, deny.
    /// This mirrors the Kubernetes spec: a namespace can have multiple ResourceQuotas
    /// and creation is only allowed when ALL are satisfied simultaneously.
    #[tokio::test]
    async fn check_quota_multiple_quotas_all_must_pass() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Quota A: max 10 pods (not reached)
        let quota_a = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "quota-a", "namespace": "ns1" },
            "spec": { "hard": { "pods": "10" } }
        });
        seed(&state, "/registry/resourcequotas/ns1/quota-a", quota_a).await;

        // Quota B: max 0 pods (already exceeded — no pods allowed)
        let quota_b = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "quota-b", "namespace": "ns1" },
            "spec": { "hard": { "pods": "0" } }
        });
        seed(&state, "/registry/resourcequotas/ns1/quota-b", quota_b).await;

        // Even though quota-a allows it, quota-b denies it.
        let result = check_resource_quota(&state, "ns1", "", "pods", None).await;
        assert!(
            result.is_err(),
            "if any quota is exceeded, creation must be denied"
        );
    }

    /// Quota in namespace A must not affect namespace B.
    /// Namespace isolation is fundamental.
    #[tokio::test]
    async fn check_quota_namespace_isolation() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Exhausted quota in ns-a
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "ns-a" },
            "spec": { "hard": { "pods": "0" } }
        });
        seed(&state, "/registry/resourcequotas/ns-a/q", quota).await;

        // ns-b has no quota — must allow creation
        let result = check_resource_quota(&state, "ns-b", "", "pods", None).await;
        assert!(
            result.is_ok(),
            "exhausted quota in ns-a must not affect ns-b"
        );
    }

    // -- BestEffort scope filtering --

    /// A BestEffort-scoped ResourceQuota must only count BestEffort pods (no requests, no limits).
    /// A Burstable pod (has CPU requests) must NOT count against a BestEffort quota.
    /// Without scope filtering, any pod would be counted against a BestEffort quota,
    /// causing legitimate Burstable pods to be incorrectly rejected.
    #[tokio::test]
    async fn bestefffort_scoped_quota_only_counts_bestefffort_pods() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // BestEffort-scoped quota: max 1 pod
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "be-quota", "namespace": "default" },
            "spec": {
                "scopes": ["BestEffort"],
                "hard": { "pods": "1" }
            }
        });
        seed(&state, "/registry/resourcequotas/default/be-quota", quota).await;

        // Seed 1 pod (at the limit) — simulates an existing BestEffort pod.
        let existing_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "be-pod-0", "namespace": "default" },
            "spec": { "containers": [{"name": "c"}] }
        });
        seed(&state, "/registry/pods/default/be-pod-0", existing_pod).await;

        // A BestEffort pod (no requests, no limits) must be denied — quota at limit.
        let be_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "be-pod-new", "namespace": "default" },
            "spec": {
                "containers": [{"name": "c", "image": "nginx"}]
            }
        });
        let result = check_resource_quota(&state, "default", "", "pods", Some(&be_pod)).await;
        assert!(
            result.is_err(),
            "BestEffort pod must be denied when BestEffort-scoped quota is at its limit"
        );
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::FORBIDDEN,
            "quota exceeded for BestEffort pod must return 403"
        );

        // A Burstable pod (has CPU requests) must NOT be counted against BestEffort quota.
        let burstable_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "burstable-pod", "namespace": "default" },
            "spec": {
                "containers": [{
                    "name": "c",
                    "image": "nginx",
                    "resources": {
                        "requests": {"cpu": "100m"}
                    }
                }]
            }
        });
        let result =
            check_resource_quota(&state, "default", "", "pods", Some(&burstable_pod)).await;
        assert!(
            result.is_ok(),
            "Burstable pod must NOT be counted against a BestEffort-scoped quota — \
             it does not match the BestEffort scope and should be allowed"
        );
    }

    /// A `PriorityClass In [pclass4]`-scoped quota's status.used.pods must stay "0" when
    /// only non-matching (pclass3) pods exist in the namespace — `count_quota_usage` must
    /// route pod counting through the scope-filtered path for ANY non-empty scopeSelector,
    /// not just the four hard-coded scope names (BestEffort/NotBestEffort/Terminating/
    /// NotTerminating). Before this fix, a PriorityClass scopeSelector fell through to the
    /// unscoped raw pod count, so status.used.pods would wrongly report the pod as
    /// consuming the quota — reproduces the status half of upstream conformance's "should
    /// verify ResourceQuota's priority class scope".
    #[tokio::test]
    async fn count_quota_usage_excludes_non_matching_priority_class_pods() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "quota-priorityclass", "namespace": "default" },
            "spec": {
                "scopeSelector": {
                    "matchExpressions": [{
                        "scopeName": "PriorityClass",
                        "operator": "In",
                        "values": ["pclass4"]
                    }]
                },
                "hard": { "pods": "1" }
            }
        });
        seed(
            &state,
            "/registry/resourcequotas/default/quota-priorityclass",
            quota.clone(),
        )
        .await;

        // A pod using an unrelated priority class must not count against this quota.
        let non_matching_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "testpod-pclass3", "namespace": "default" },
            "spec": { "priorityClassName": "pclass3", "containers": [{"name": "c"}] }
        });
        seed(
            &state,
            "/registry/pods/default/testpod-pclass3",
            non_matching_pod,
        )
        .await;

        let used = count_quota_usage(&*state.store, &quota).await;
        assert_eq!(
            used.get("pods").map(String::as_str),
            Some("0"),
            "a pod using a priority class outside the quota's scopeSelector In-list must \
             not be counted in status.used.pods"
        );
    }

    /// A bare `spec.scopes: ["PriorityClass"]`-scoped quota's status.used.pods must exclude
    /// a pod with no `priorityClassName` and include one that has it set.
    ///
    /// `count_quota_usage` only routes pod counting through the scope-filtered path when
    /// `has_pod_scopes` is true; before this fix, its scope-name allowlist recognized only
    /// BestEffort/NotBestEffort/Terminating/NotTerminating, so a bare `["PriorityClass"]`
    /// quota fell through to the unfiltered raw pod count regardless of the
    /// `object_matches_scope("PriorityClass", ...)` fix above.
    #[tokio::test]
    async fn count_quota_usage_excludes_pods_without_priority_class_for_bare_scope() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "quota-priorityclass-bare", "namespace": "default" },
            "spec": {
                "scopes": ["PriorityClass"],
                "hard": { "pods": "1" }
            }
        });
        seed(
            &state,
            "/registry/resourcequotas/default/quota-priorityclass-bare",
            quota.clone(),
        )
        .await;

        // A pod with no priorityClassName must not count against a bare PriorityClass scope.
        let unclassed_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "testpod-unclassed", "namespace": "default" },
            "spec": { "containers": [{"name": "c"}] }
        });
        seed(
            &state,
            "/registry/pods/default/testpod-unclassed",
            unclassed_pod,
        )
        .await;

        let used = count_quota_usage(&*state.store, &quota).await;
        assert_eq!(
            used.get("pods").map(String::as_str),
            Some("0"),
            "a pod with no priorityClassName must not be counted against a bare \
             `spec.scopes: [\"PriorityClass\"]` quota — else the quota behaves as unscoped \
             and would reject unrelated pod creates once its hard limit is 'reached' by \
             pods that were never eligible for it"
        );

        // A pod with any priorityClassName set must count against the same quota.
        let classed_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "testpod-classed", "namespace": "default" },
            "spec": { "priorityClassName": "system-cluster-critical", "containers": [{"name": "c"}] }
        });
        seed(
            &state,
            "/registry/pods/default/testpod-classed",
            classed_pod,
        )
        .await;

        let used = count_quota_usage(&*state.store, &quota).await;
        assert_eq!(
            used.get("pods").map(String::as_str),
            Some("1"),
            "a pod that declares a priorityClassName must be counted against a bare \
             `spec.scopes: [\"PriorityClass\"]` quota"
        );
    }

    /// A bare `spec.scopes: ["PriorityClass"]`-scoped quota with `hard: {pods: "1"}` must
    /// ALLOW creating a scope-matching pod even when a non-matching (unclassed) pod already
    /// exists in the namespace — the quota's admission-time "current" count must only
    /// include pods that match its scope.
    ///
    /// This pins down a live kubectl repro found while fixing the bare-existence arm above:
    /// `check_resource_quota`'s count-based path used a scope-blind `count_objects`, so an
    /// unrelated pod with no priorityClassName inflated `used` to 1, which collided with
    /// `hard: pods=1` and denied the second, scope-matching pod outright — even though the
    /// quota was never meant to restrict the first pod at all.
    #[tokio::test]
    async fn check_resource_quota_priority_class_scope_ignores_non_matching_pod_for_admission() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "quota-priorityclass-bare", "namespace": "default" },
            "spec": {
                "scopes": ["PriorityClass"],
                "hard": { "pods": "1" }
            }
        });
        seed(
            &state,
            "/registry/resourcequotas/default/quota-priorityclass-bare",
            quota,
        )
        .await;

        // An unclassed pod exists but does not match the PriorityClass scope.
        let unclassed_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "testpod-unclassed", "namespace": "default" },
            "spec": { "containers": [{"name": "c"}] }
        });
        seed(
            &state,
            "/registry/pods/default/testpod-unclassed",
            unclassed_pod,
        )
        .await;

        // Creating a scope-matching pod must be allowed: the existing unclassed pod
        // must not count against this quota's hard limit of 1.
        let classed_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "testpod-classed", "namespace": "default" },
            "spec": { "priorityClassName": "system-cluster-critical", "containers": [{"name": "c"}] }
        });
        let result = check_resource_quota(&state, "default", "", "pods", Some(&classed_pod)).await;
        assert!(
            result.is_ok(),
            "a pod matching the PriorityClass scope must be admitted even with an \
             unrelated non-matching pod already in the namespace — an unscoped admission \
             count would wrongly deny this create with 'exceeded quota'"
        );
    }

    // -- update_quota_status --

    /// After a pod is added to the store (simulating CREATE), update_quota_status must
    /// write status.used.pods = 1 to the ResourceQuota. Without this, the conformance
    /// test polling status.used.pods times out after 5 minutes.
    #[tokio::test]
    async fn update_quota_status_reflects_pod_count_after_create() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "test-quota", "namespace": "default" },
            "spec": { "hard": { "pods": "10" } }
        });
        seed(&state, "/registry/resourcequotas/default/test-quota", quota).await;

        // Initially no pods → update should write used.pods = "0".
        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/test-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            obj["status"]["used"]["pods"].as_str(),
            Some("0"),
            "status.used.pods must be 0 when no pods exist — \
             conformance test polls this field; absent or wrong value causes 5 min timeout"
        );
        assert_eq!(
            obj["status"]["hard"]["pods"].as_str(),
            Some("10"),
            "status.hard must mirror spec.hard so kubectl get resourcequota shows limits"
        );

        // Seed a pod → used.pods must become "1".
        let pod = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": { "name": "p1", "namespace": "default" }
        });
        seed(&state, "/registry/pods/default/p1", pod).await;

        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/test-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            obj["status"]["used"]["pods"].as_str(),
            Some("1"),
            "status.used.pods must be 1 after a pod is created — \
             this is the field the conformance test 'capture the life of a pod' polls"
        );
    }

    /// After a pod is removed from the store (simulating hard-DELETE), update_quota_status
    /// must write status.used.pods = 0. Without this, the quota status is stale forever
    /// and any subsequent quota check would incorrectly count the deleted pod.
    #[tokio::test]
    async fn update_quota_status_reflects_pod_count_after_delete() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "test-quota", "namespace": "default" },
            "spec": { "hard": { "pods": "10" } }
        });
        seed(&state, "/registry/resourcequotas/default/test-quota", quota).await;

        let pod = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": { "name": "p1", "namespace": "default" }
        });
        seed(&state, "/registry/pods/default/p1", pod).await;

        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/test-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(obj["status"]["used"]["pods"].as_str(), Some("1"));

        // Delete the pod.
        state
            .store
            .delete("/registry/pods/default/p1", None)
            .await
            .unwrap();

        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/test-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            obj["status"]["used"]["pods"].as_str(),
            Some("0"),
            "status.used.pods must decrement to 0 after the pod is hard-deleted — \
             stale counts prevent new pods from being created when the quota is tight"
        );
    }

    /// `count/<crd>.<group>` isn't in `quota_resource_to_group_plural`'s static table — without
    /// `generic_count_group_plural`'s fallback, `count_quota_usage` silently omits this key from
    /// `used` entirely (not even "0"), so `update_quota_status` never writes status.used for a
    /// CRD-backed quota no matter how many custom resources exist. Reproduces upstream's "should
    /// create a ResourceQuota and capture the life of a custom resource": the quota's status
    /// never advances past its initial empty state.
    #[tokio::test]
    async fn update_quota_status_reflects_crd_count_quota_via_generic_fallback() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "crd-quota", "namespace": "default" },
            "spec": { "hard": { "count/widgets.example.com": "10" } }
        });
        seed(&state, "/registry/resourcequotas/default/crd-quota", quota).await;

        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/crd-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            obj["status"]["used"]["count/widgets.example.com"].as_str(),
            Some("0"),
            "status.used must have an explicit 0 entry for a CRD-backed count quota with no \
             custom resources yet — an absent entry means the generic count/<crd>.<group> \
             fallback was never reached"
        );

        // Seed a CR under the CR keyspace (not the built-in one — see count_objects) →
        // used must become "1".
        seed(
            &state,
            "/registry/cr/example.com/widgets/default/widget-1",
            json!({
                "apiVersion": "example.com/v1",
                "kind": "Widget",
                "metadata": { "name": "widget-1", "namespace": "default" }
            }),
        )
        .await;

        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/crd-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            obj["status"]["used"]["count/widgets.example.com"].as_str(),
            Some("1"),
            "status.used must count a custom resource stored in the CR keyspace — this is the \
             field the e2e spec 'capture the life of a custom resource' polls"
        );
    }

    /// A pod whose CPU request would push total CPU usage over the hard limit must be denied.
    /// Without resource-request enforcement, cpu/memory/ephemeral-storage quotas are silently
    /// skipped at admission and pods can consume unbounded resources.
    #[tokio::test]
    async fn check_quota_cpu_request_exceeds_limit_denies() {
        let state = make_state();

        // Quota: max 1 CPU total
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "cpu-quota", "namespace": "default" },
            "spec": { "hard": { "cpu": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/cpu-quota", quota).await;

        // Existing pod already using 500m CPU
        let existing_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "existing", "namespace": "default" },
            "spec": {
                "containers": [{
                    "name": "c",
                    "resources": { "requests": { "cpu": "500m" } }
                }]
            }
        });
        seed(&state, "/registry/pods/default/existing", existing_pod).await;

        // Incoming pod requests 750m CPU — total would be 1250m > 1000m limit
        let new_pod = json!({
            "spec": {
                "containers": [{
                    "name": "c",
                    "resources": { "requests": { "cpu": "750m" } }
                }]
            }
        });
        let result = check_resource_quota(&state, "default", "", "pods", Some(&new_pod)).await;
        assert!(
            result.is_err(),
            "pod that pushes total CPU over quota limit must be denied at admission"
        );
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::FORBIDDEN,
            "cpu quota exceeded must return 403 Forbidden"
        );
    }

    /// A pod whose requests fit within remaining quota must be allowed.
    /// Verifies the enforcement is not overly strict (no false denials).
    #[tokio::test]
    async fn check_quota_cpu_request_within_limit_allows() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "cpu-quota", "namespace": "default" },
            "spec": { "hard": { "cpu": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/cpu-quota", quota).await;

        // Existing pod using 500m CPU
        let existing_pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": "existing", "namespace": "default" },
            "spec": {
                "containers": [{
                    "name": "c",
                    "resources": { "requests": { "cpu": "500m" } }
                }]
            }
        });
        seed(&state, "/registry/pods/default/existing", existing_pod).await;

        // Incoming pod requests 499m CPU — total 999m < 1000m — must be allowed
        let new_pod = json!({
            "spec": {
                "containers": [{
                    "name": "c",
                    "resources": { "requests": { "cpu": "499m" } }
                }]
            }
        });
        let result = check_resource_quota(&state, "default", "", "pods", Some(&new_pod)).await;
        assert!(
            result.is_ok(),
            "pod within remaining CPU quota must be allowed"
        );
    }

    /// A pod's `spec.overhead` (set by the apiserver's RuntimeClass admission plugin
    /// from `RuntimeClass.overhead.podFixed`, e.g. gVisor/Kata sandbox tax — see
    /// `handlers::pods::apply_runtime_class_overhead`, which runs before ResourceQuota
    /// admission) must be added on top of its container requests when checked against
    /// a `cpu` ResourceQuota: the container request alone (900m) fits a 1-core quota,
    /// but the true footprint including the 200m overhead (1100m) does not. Before this
    /// fix `pod_resource_milli` dropped `spec.overhead` entirely, so this pod would be
    /// admitted and its true footprint would be undercounted against the namespace's
    /// ResourceQuota — mirrors the scheduler-side
    /// `resource_fits_false_when_runtime_class_overhead_pushes_pod_over_capacity` test
    /// in `crates/scheduler/src/lib.rs`.
    #[tokio::test]
    async fn check_quota_cpu_denies_when_runtime_class_overhead_pushes_pod_over_limit() {
        let state = make_state();

        // Quota: max 1 CPU total
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "cpu-quota", "namespace": "default" },
            "spec": { "hard": { "cpu": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/cpu-quota", quota).await;

        // Incoming sandboxed pod: container requests 900m cpu (fits alone), plus
        // spec.overhead of 200m cpu (as the RuntimeClass admission plugin would have
        // already injected by the time ResourceQuota admission runs) — true total 1100m.
        let sandboxed_pod = json!({
            "spec": {
                "containers": [{
                    "name": "c",
                    "resources": { "requests": { "cpu": "900m" } }
                }],
                "overhead": { "cpu": "200m" }
            }
        });
        let result =
            check_resource_quota(&state, "default", "", "pods", Some(&sandboxed_pod)).await;
        assert!(
            result.is_err(),
            "a pod whose container requests alone fit the cpu quota, but whose \
             RuntimeClass overhead pushes it past the hard limit, must be denied — \
             otherwise ResourceQuota under-reports the namespace's true cpu usage"
        );
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::FORBIDDEN,
            "cpu quota exceeded (once overhead is correctly included) must return 403"
        );
    }

    // -- services.nodeports / services.loadbalancers quotas --

    fn nodeport_service(name: &str, ns: &str) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": name, "namespace": ns },
            "spec": { "type": "NodePort", "ports": [{"port": 80}] }
        })
    }

    fn loadbalancer_service(name: &str, ns: &str) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": { "name": name, "namespace": ns },
            "spec": {
                "type": "LoadBalancer",
                "ports": [{"port": 80}],
                "allocateLoadBalancerNodePorts": true
            }
        })
    }

    /// A quota capping services.nodeports=1 must deny a 2nd NodePort service once the
    /// first has claimed the only allowed nodeport. Cluster nodeports are a finite,
    /// shared resource (30000-32767 range) — without this check a namespace could
    /// exhaust the whole cluster's nodeport range unbounded.
    #[tokio::test]
    async fn check_quota_second_nodeport_service_denied_when_nodeports_quota_at_limit() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "np-quota", "namespace": "default" },
            "spec": { "hard": { "services.nodeports": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/np-quota", quota).await;
        seed(
            &state,
            "/registry/services/default/svc-np-1",
            nodeport_service("svc-np-1", "default"),
        )
        .await;

        let incoming = nodeport_service("svc-np-2", "default");
        let result = check_resource_quota(&state, "default", "", "services", Some(&incoming)).await;
        assert!(
            result.is_err(),
            "2nd NodePort service must be denied once services.nodeports=1 is already claimed"
        );
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::FORBIDDEN,
            "services.nodeports exceeded must return 403 Forbidden"
        );
    }

    /// Matches the upstream conformance scenario directly: a NodePort service exhausts
    /// services.nodeports=1; a subsequent LoadBalancer service (which also allocates a
    /// nodeport by default) must then be denied even though services.loadbalancers=1
    /// alone would allow it. If u7s only checked services.loadbalancers and ignored
    /// that LoadBalancer services also consume nodeports, this would wrongly succeed.
    #[tokio::test]
    async fn check_quota_loadbalancer_service_denied_when_nodeports_exhausted_by_nodeport_service()
    {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "svc-quota", "namespace": "default" },
            "spec": { "hard": { "services.nodeports": "1", "services.loadbalancers": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/svc-quota", quota).await;
        seed(
            &state,
            "/registry/services/default/svc-np",
            nodeport_service("svc-np", "default"),
        )
        .await;

        let incoming = loadbalancer_service("svc-lb", "default");
        let result = check_resource_quota(&state, "default", "", "services", Some(&incoming)).await;
        assert!(
            result.is_err(),
            "LoadBalancer service creation must be denied when it would exceed the \
             remaining services.nodeports quota, even though services.loadbalancers alone \
             would allow it — matches k8s conformance 'capture the life of a service'"
        );
        assert_eq!(
            result.unwrap_err().0,
            axum::http::StatusCode::FORBIDDEN,
            "services.nodeports exceeded via a LoadBalancer service must return 403 Forbidden"
        );
    }

    /// A LoadBalancer service must be allowed and counted when the loadbalancers quota
    /// has room — verifies the check is not overly strict (no false denials for the
    /// first LoadBalancer service in a namespace).
    #[tokio::test]
    async fn check_quota_loadbalancer_service_within_limit_allows() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "lb-quota", "namespace": "default" },
            "spec": { "hard": { "services.loadbalancers": "1" } }
        });
        seed(&state, "/registry/resourcequotas/default/lb-quota", quota).await;

        let incoming = loadbalancer_service("svc-lb", "default");
        let result = check_resource_quota(&state, "default", "", "services", Some(&incoming)).await;
        assert!(
            result.is_ok(),
            "first LoadBalancer service must be allowed when services.loadbalancers quota has room"
        );
    }

    /// status.used must report services.nodeports and services.loadbalancers correctly
    /// split by service type — a NodePort service must not be counted against
    /// services.loadbalancers and vice versa. `kubectl get resourcequota` and the
    /// conformance test poll these exact fields.
    #[tokio::test]
    async fn update_quota_status_reflects_nodeport_and_loadbalancer_counts_separately() {
        let state = make_state();

        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "svc-quota", "namespace": "default" },
            "spec": { "hard": { "services.nodeports": "10", "services.loadbalancers": "10" } }
        });
        seed(&state, "/registry/resourcequotas/default/svc-quota", quota).await;
        seed(
            &state,
            "/registry/services/default/svc-np",
            nodeport_service("svc-np", "default"),
        )
        .await;
        seed(
            &state,
            "/registry/services/default/svc-lb",
            loadbalancer_service("svc-lb", "default"),
        )
        .await;

        update_quota_status(&state, "default").await;
        let stored = state
            .store
            .get("/registry/resourcequotas/default/svc-quota")
            .await
            .unwrap()
            .unwrap();
        let obj: Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            obj["status"]["used"]["services.nodeports"].as_str(),
            Some("2"),
            "services.nodeports must count both the NodePort service's port AND the \
             LoadBalancer service's port (LB services also allocate nodeports by default) — \
             dropping this leaves nodeports unbounded"
        );
        assert_eq!(
            obj["status"]["used"]["services.loadbalancers"].as_str(),
            Some("1"),
            "services.loadbalancers must count only the LoadBalancer-type service, not \
             the NodePort-type one"
        );
    }

    async fn stored_quota(state: &AppState, name: &str) -> Value {
        let stored = state
            .store
            .get(&format!("/registry/resourcequotas/default/{name}"))
            .await
            .unwrap()
            .unwrap();
        serde_json::from_slice(&stored.value).unwrap()
    }

    /// The recompute used to replace `status` wholesale, erasing any `used` entry another
    /// writer (the quota controller) had put there for a limit this recompute cannot measure,
    /// and keeping entries for limits that were removed. Both leave `kubectl describe quota`
    /// wrong until the controller next runs.
    #[tokio::test]
    async fn update_quota_status_keeps_entries_it_cannot_measure_and_drops_removed_limits() {
        let state = make_state();
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "default" },
            "spec": { "hard": { "pods": "5", "example.com/thing": "3" } },
            "status": { "used": { "pods": "9", "example.com/thing": "2", "services": "4" } }
        });
        seed(&state, "/registry/resourcequotas/default/q", quota).await;

        update_quota_status(&state, "default").await;

        let obj = stored_quota(&state, "q").await;
        assert_eq!(
            obj["status"]["used"],
            json!({ "pods": "0", "example.com/thing": "2" }),
            "an unmeasurable limit keeps its value, a measured one is recomputed, and a key \
             spec.hard no longer names is dropped"
        );
    }

    /// A claim's storage class splits its usage into extra keys, and `requests.storage` is a
    /// claim resource, not a pod one. Reporting `requests.storage` as 0 and omitting the class
    /// keys left a quota showing no usage for claims that exist.
    #[tokio::test]
    async fn count_quota_usage_charges_claims_to_their_storage_class() {
        let state = make_state();
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "default" },
            "spec": { "hard": {
                "persistentvolumeclaims": "5",
                "requests.storage": "10Gi",
                "gold.storageclass.storage.k8s.io/requests.storage": "10Gi",
                "silver.storageclass.storage.k8s.io/persistentvolumeclaims": "5",
            } }
        });
        seed(
            &state,
            "/registry/persistentvolumeclaims/default/c",
            json!({
                "metadata": { "name": "c", "namespace": "default" },
                "spec": { "storageClassName": "gold",
                    "resources": { "requests": { "storage": "2Gi" } } }
            }),
        )
        .await;

        let used = count_quota_usage(&*state.store, &quota).await;

        assert_eq!(used["persistentvolumeclaims"], "1");
        assert_eq!(used["requests.storage"], "2Gi");
        assert_eq!(
            used["gold.storageclass.storage.k8s.io/requests.storage"],
            "2Gi"
        );
        assert_eq!(
            used["silver.storageclass.storage.k8s.io/persistentvolumeclaims"],
            "0"
        );
    }

    /// A claim quota scoped by VolumeAttributesClass must admit-check claims by the class they
    /// reference: a second claim of the same class goes over the limit and is denied, while a
    /// claim of another class is outside the quota and unaffected. The pod-scope matcher
    /// matches no claim at all, which left the quota silently unenforced.
    #[tokio::test]
    async fn check_quota_vac_scoped_pvc_count_denies_second_claim_of_same_class() {
        let state = make_state();
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "default" },
            "spec": {
                "hard": { "persistentvolumeclaims": "1" },
                "scopeSelector": { "matchExpressions": [{
                    "scopeName": "VolumeAttributesClass",
                    "operator": "In",
                    "values": ["gold"]
                }] }
            }
        });
        seed(&state, "/registry/resourcequotas/default/q", quota).await;
        let pvc = |name: &str, class: &str| {
            json!({
                "metadata": { "name": name, "namespace": "default" },
                "spec": { "volumeAttributesClassName": class,
                    "resources": { "requests": { "storage": "1Gi" } } }
            })
        };
        seed(
            &state,
            "/registry/persistentvolumeclaims/default/c1",
            pvc("c1", "gold"),
        )
        .await;
        seed(
            &state,
            "/registry/persistentvolumeclaims/default/other",
            pvc("other", "silver"),
        )
        .await;

        let same = check_resource_quota(
            &state,
            "default",
            "",
            "persistentvolumeclaims",
            Some(&pvc("c2", "gold")),
        )
        .await;
        let err = same.expect_err("second gold claim must exceed the quota of 1");
        assert_eq!(err.0, axum::http::StatusCode::FORBIDDEN);

        let other = check_resource_quota(
            &state,
            "default",
            "",
            "persistentvolumeclaims",
            Some(&pvc("c3", "bronze")),
        )
        .await;
        assert!(
            other.is_ok(),
            "a claim of another class is outside the quota"
        );
    }

    /// A pod that already finished freed its `pods` slot (the recompute does not count it).
    /// Deleting it later must not free a second one, or the counter drifts below the truth and
    /// admission lets the namespace exceed its limit; `count/pods` still counts every stored pod
    /// and so does shrink.
    #[tokio::test]
    async fn record_pod_removed_does_not_release_a_slot_a_finished_pod_already_released() {
        let state = make_state();
        let quota = json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "default" },
            "spec": { "hard": { "pods": "5", "count/pods": "5" } },
            "status": { "used": { "pods": "1", "count/pods": "2" } }
        });
        seed(&state, "/registry/resourcequotas/default/q", quota).await;
        let finished = json!({ "spec": { "containers": [{ "name": "c" }] },
            "status": { "phase": "Succeeded" } });

        record_pod_removed(&state, "default", &finished).await;

        let used = stored_quota(&state, "q").await["status"]["used"].clone();
        assert_eq!(used, json!({ "pods": "1", "count/pods": "1" }));
    }

    fn claim(class: Option<&str>, storage: &str) -> Value {
        let mut spec = json!({"resources": {"requests": {"storage": storage}}});
        if let Some(c) = class {
            spec["storageClassName"] = json!(c);
        }
        json!({"metadata": {"name": "n", "namespace": "default"}, "spec": spec})
    }

    /// Runs one cell: a quota holding only `hard_name` at its limit, one existing 1Gi `gold`
    /// claim already using all of it, then `previous -> updated` (a create when no previous).
    async fn pvc_denied(
        hard_name: &str,
        limit: &str,
        previous: Option<Value>,
        updated: Value,
    ) -> bool {
        let state = make_state();
        seed(
            &state,
            "/registry/resourcequotas/default/q",
            json!({
                "apiVersion": "v1", "kind": "ResourceQuota",
                "metadata": {"name": "q", "namespace": "default"},
                "spec": {"hard": {hard_name: limit}}
            }),
        )
        .await;
        let mut existing = claim(Some("gold"), "1Gi");
        existing["metadata"]["name"] = json!("existing");
        seed(
            &state,
            "/registry/persistentvolumeclaims/default/existing",
            existing,
        )
        .await;
        let r = match &previous {
            None => {
                check_resource_quota(
                    &state,
                    "default",
                    "",
                    "persistentvolumeclaims",
                    Some(&updated),
                )
                .await
            }
            Some(old) => check_pvc_update_quota(&state, "default", old, &updated).await,
        };
        r.is_err()
    }

    const GOLD_STORAGE: &str = "gold.storageclass.storage.k8s.io/requests.storage";
    const GOLD_COUNT: &str = "gold.storageclass.storage.k8s.io/persistentvolumeclaims";

    /// A namespace must not create a claim that pushes any PVC quota name over its hard limit;
    /// class-qualified names charge only claims of that class, plain names charge every claim.
    #[tokio::test]
    async fn namespace_cannot_create_claims_past_pvc_quota_names() {
        // (hard name, limit, denied for: matching class, other class, no class)
        let cells = [
            ("requests.storage", "1Gi", true, true, true),
            (GOLD_STORAGE, "1Gi", true, false, false),
            (GOLD_COUNT, "1", true, false, false),
            ("persistentvolumeclaims", "1", true, true, true),
        ];
        let mut n = 0;
        for (name, limit, matching, other, none) in cells {
            for (class, want) in [
                (Some("gold"), matching),
                (Some("silver"), other),
                (None, none),
            ] {
                let got = pvc_denied(name, limit, None, claim(class, "1Gi")).await;
                assert_eq!(got, want, "create {name} class {class:?}");
                n += 1;
            }
        }
        assert_eq!(n, 12);
    }

    /// A resize charges only its growth: growing past the limit is denied for storage names,
    /// while a shrink, an unchanged size and a claim-count name (growth 0) never are, even
    /// when the namespace is already at the limit.
    #[tokio::test]
    async fn resize_is_charged_only_its_growth_against_pvc_quota_names() {
        // (hard name, limit, class of the resized claim, growth denied)
        let cells = [
            ("requests.storage", "1Gi", Some("gold"), true),
            ("requests.storage", "1Gi", Some("silver"), true),
            ("requests.storage", "1Gi", None, true),
            (GOLD_STORAGE, "1Gi", Some("gold"), true),
            (GOLD_STORAGE, "1Gi", Some("silver"), false),
            (GOLD_STORAGE, "1Gi", None, false),
            (GOLD_COUNT, "1", Some("gold"), false),
            ("persistentvolumeclaims", "1", Some("gold"), false),
        ];
        let mut n = 0;
        for (name, limit, class, grow_denied) in cells {
            let old = claim(class, "1Gi");
            let got = pvc_denied(name, limit, Some(old.clone()), claim(class, "2Gi")).await;
            assert_eq!(got, grow_denied, "resize-up {name} class {class:?}");
            let got = pvc_denied(name, limit, Some(old.clone()), claim(class, "500Mi")).await;
            assert!(
                !got,
                "resize-down {name} class {class:?} must not be quota-denied"
            );
            let got = pvc_denied(name, limit, Some(old.clone()), old.clone()).await;
            assert!(
                !got,
                "unchanged {name} class {class:?} must not be quota-denied"
            );
            n += 3;
        }
        assert_eq!(n, 24);
    }
}
