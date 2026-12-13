use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Extension, Json,
};
use bytes::Bytes;
use serde::Deserialize;
use u7s_store::Store;

use crate::{
    admission::{admit_write, mutating_admission_configured, AdmissionTarget},
    auth::UserInfo,
    guaranteed_update::GuaranteedUpdate,
    keys::group_object_key,
    state::AppState,
    status::Status,
    types::Object,
    util::{content_type, extract_body, parse_resource_version},
};

use super::generic::{lookup, validate_path_segment};
use super::json_patch::{
    apply_json_patch, detect_patch_type, is_dry_run_header, ssa_body_to_json, PatchType,
};
use super::resource::{
    get_namespaced_resource, get_resource, inject_type_meta, object_at_request_version,
    storage_bytes,
};

/// Merge incoming metadata onto the current object's metadata, preserving fields that
/// must never change via a status subresource write.
///
/// Protected fields: identity fields (name, namespace, uid, creationTimestamp,
/// resourceVersion, generation) AND lifecycle-control fields (finalizers,
/// deletionTimestamp). A status write that changes finalizers can restore a finalizer
/// a peer controller just removed, causing livelock where the object stays Terminating
/// forever.
///
/// `labels` is protected for Deployment only: upstream's `deploymentStatusStrategy` is the one
/// status strategy that resets `metadata.labels`; every other kind leaves labels and
/// annotations writable. kubelet holds only `nodes/status` RBAC and relies on that to publish arch/os and CSI
/// topology labels; protecting labels silently drops them and PVCs never leave Pending.
///
/// Restore semantics: if the field was absent (null) in the stored object, the field is
/// removed after merge even if the incoming body added it. If it was present, it is
/// restored to its stored value unconditionally.
///
/// `kind` is the built-in kind; `None` is a custom resource, whose `/status` strategy
/// resets all of `metadata`. Metadata the kind's status strategy resets (see
/// `field_manager::reset_fields`) is dropped from `incoming` too.
///
/// What the strategy does not reset and the write changes anyway is upstream's immutable-field
/// rejection (`check_immutable_metadata`): 422 for a PATCH, and for a PUT a `uid` naming another
/// incarnation is the storage precondition's 409.
pub(crate) fn merge_incoming_metadata(
    current: &mut serde_json::Value,
    incoming: &serde_json::Value,
    kind: Option<&str>,
    group: &str,
    write: Write,
) -> Result<(), crate::status::StatusError> {
    if write != Write::Patch {
        check_put_identity(&current["metadata"], &incoming["metadata"])?;
    }
    let Some(kind) = kind else {
        return Ok(());
    };
    let mut incoming = incoming.clone();
    crate::field_manager::strip_paths(
        &mut incoming,
        crate::field_manager::reset_fields(Some(kind), Some("status")),
    );
    let incoming_meta = &incoming["metadata"];
    if !incoming_meta.is_object() {
        return Ok(());
    }
    if write == Write::Put {
        if let Some(uid) = incoming_meta["uid"].as_str().filter(|u| !u.is_empty()) {
            crate::types::Preconditions {
                uid: Some(uid.to_owned()),
                resource_version: None,
            }
            .check(current)
            .map_err(|msg| {
                let name = current["metadata"]["name"].as_str().unwrap_or_default();
                Status::conflict(format!(
                    "Operation cannot be fulfilled on {kind} \"{name}\": StorageError: invalid \
                     object, Code: 4, AdditionalErrorMsg: {msg}"
                ))
            })?;
        }
    }
    super::generic::check_immutable_metadata(group, kind, &current["metadata"], incoming_meta)?;
    check_no_new_finalizers(group, kind, &current["metadata"], incoming_meta)?;
    let saved = protected_metadata(&current["metadata"], kind);
    if write == Write::JsonPatch {
        current["metadata"] = incoming_meta.clone();
    } else {
        crate::patch::merge_patch(&mut current["metadata"], incoming_meta);
    }
    restore_metadata(&mut current["metadata"], saved);
    Ok(())
}

/// Upstream's 400 for a PUT body naming another object than the URL (`checkName` and
/// `EnsureObjectNamespaceMatchesRequestNamespace`): an omitted name mismatches the URL's, while
/// a cluster-scoped object's body namespace is cleared (by the protected-metadata restore), not
/// rejected.
fn check_put_identity(
    stored: &serde_json::Value,
    incoming: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    let n = incoming["name"].as_str().unwrap_or_default();
    let url_name = stored["name"].as_str().unwrap_or_default();
    if n != url_name {
        return Err(Status::bad_request(format!(
            "the name of the object ({n}) does not match the name on the URL ({url_name})"
        )));
    }
    if let Some(ns) = incoming["namespace"].as_str().filter(|s| !s.is_empty()) {
        if stored["namespace"].is_string() && Some(ns) != stored["namespace"].as_str() {
            return Err(Status::bad_request(
                "the namespace of the provided object does not match the namespace sent on the \
                 request"
                    .into(),
            ));
        }
    }
    Ok(())
}

/// Upstream's `ValidateNoNewFinalizers`: 422 for a finalizer the write adds to an object that
/// is already being deleted. Removal is not rejected, and the status path keeps the stored
/// finalizers regardless (`restore_metadata`).
fn check_no_new_finalizers(
    group: &str,
    kind: &str,
    stored: &serde_json::Value,
    new: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    if stored["deletionTimestamp"].is_null() {
        return Ok(());
    }
    let existing: Vec<&str> = stored["finalizers"]
        .as_array()
        .map(|a| a.iter().filter_map(|f| f.as_str()).collect())
        .unwrap_or_default();
    let added = new["finalizers"].as_array().is_some_and(|a| {
        a.iter()
            .filter_map(|f| f.as_str())
            .any(|f| !existing.contains(&f))
    });
    if !added {
        return Ok(());
    }
    let name = stored["name"].as_str().unwrap_or_default();
    let qualified = if group.is_empty() {
        kind.to_owned()
    } else {
        format!("{kind}.{group}")
    };
    let cause = "no new finalizers can be added if the object is being deleted";
    let mut err = Status::unprocessable_entity(format!(
        "{qualified} \"{name}\" is invalid: metadata.finalizers: Forbidden: {cause}"
    ));
    err.1.details = Some(Box::new(serde_json::json!({
        "name": name,
        "group": group,
        "kind": kind,
        "causes": [{
            "reason": "FieldValueForbidden",
            "message": format!("Forbidden: {cause}"),
            "field": "metadata.finalizers",
        }],
    })));
    Err(err)
}

/// Whether a status write is a PUT (its body `uid` is a storage precondition upstream) or a
/// PATCH (no precondition, so a differing `uid` fails validation). A JSON Patch hands over the
/// whole patched object, so its metadata replaces the stored one (a `remove` op takes effect)
/// and its name is checked like a PUT body's.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Write {
    Put,
    Patch,
    JsonPatch,
}

/// What a status-subresource write takes from `patch`, and so what an apply to it owns:
/// `status` and the `metadata` the write may change, minus what the subresource's strategy
/// resets. `kind` is `None` for a custom resource.
pub(crate) fn status_write_fields(
    patch: &serde_json::Value,
    kind: Option<&str>,
    subresource: &str,
) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for member in ["status", "metadata"] {
        if let Some(v) = patch.get(member) {
            out.insert(member.into(), v.clone());
        }
    }
    let mut out = serde_json::Value::Object(out);
    crate::field_manager::strip_paths(
        &mut out,
        crate::field_manager::reset_fields(kind, Some(subresource)),
    );
    if let (Some(kind), Some(meta)) = (
        kind,
        out.get_mut("metadata").and_then(|m| m.as_object_mut()),
    ) {
        for (k, _) in protected_metadata(&serde_json::Value::Null, kind) {
            meta.remove(k);
        }
        if meta.is_empty() {
            out.as_object_mut().map(|o| o.remove("metadata"));
        }
    }
    out
}

fn protected_metadata(
    metadata: &serde_json::Value,
    kind: &str,
) -> Vec<(&'static str, serde_json::Value)> {
    const PROTECTED: &[&str] = &[
        "name",
        "namespace",
        "uid",
        "creationTimestamp",
        "resourceVersion",
        "generation",
        "finalizers",
        "deletionTimestamp",
        "deletionGracePeriodSeconds",
        "labels",
    ];
    PROTECTED
        .iter()
        .filter(|&&k| k != "labels" || kind == "Deployment")
        .map(|&k| (k, metadata[k].clone()))
        .collect()
}

fn restore_metadata(metadata: &mut serde_json::Value, saved: Vec<(&str, serde_json::Value)>) {
    for (k, v) in saved {
        if v.is_null() {
            if let Some(meta_obj) = metadata.as_object_mut() {
                meta_obj.remove(k);
            }
        } else {
            metadata[k] = v;
        }
    }
}

/// Run the admission chain for an UPDATE of `<resource>/status` and return the object to
/// persist (see `status_write_strategy` for what survives mutation).
pub(crate) async fn admit_status_write<S: Store>(
    state: &AppState<S>,
    target: &AdmissionTarget<'_>,
    old: &serde_json::Value,
    new: serde_json::Value,
    kind: &str,
) -> Result<serde_json::Value, crate::status::StatusError> {
    let api_version = if target.group.is_empty() {
        target.version.to_owned()
    } else {
        format!("{}/{}", target.group, target.version)
    };
    // Nothing to re-project when no mutator exists: the handler already validated `new`.
    let may_mutate = mutating_admission_configured(state).await;
    admit_write(state, target, "UPDATE", Some(old), new, |mutated| {
        let admitted = if may_mutate {
            status_write_strategy(old, mutated, &api_version, kind)?
        } else {
            mutated
        };
        // Upstream validates the status after mutating admission, so a webhook cannot
        // persist a status the validation would have refused.
        let errs = if target.group == "batch" && kind == "Job" {
            super::job_validation::validate_job_status_update(old, &admitted)
        } else {
            super::status_validation::validate_status_update(target.group, kind, old, &admitted)
        };
        if !errs.is_empty() {
            return Err(Status::invalid_fields(
                target.group,
                kind,
                target.name,
                &errs,
            ));
        }
        Ok(admitted)
    })
    .await
}

/// What a status subresource keeps of an object after mutating admission, mirroring upstream's
/// `PrepareForUpdate` + validation for `*/status` (run after `UpdatedObject` in
/// `registry/generic/registry/store.go`): everything but `status` and the metadata a status
/// write may change comes from the stored object, and the status must still decode.
pub(crate) fn status_write_strategy(
    old: &serde_json::Value,
    mutated: serde_json::Value,
    api_version: &str,
    kind: &str,
) -> Result<serde_json::Value, crate::status::StatusError> {
    let mut out = old.clone();
    match mutated.get("status") {
        Some(s) if !s.is_null() => out["status"] = s.clone(),
        _ => {
            out.as_object_mut().map(|m| m.remove("status"));
        }
    }
    if mutated["metadata"].is_object() {
        let saved = protected_metadata(&old["metadata"], kind);
        out["metadata"] = mutated["metadata"].clone();
        restore_metadata(&mut out["metadata"], saved);
    }
    if !out["status"].is_null() {
        match crate::status_dispatch::decode_status_patch(api_version, kind, &out["status"]) {
            Some(result) => {
                result?;
            }
            None => reject_non_object_status(&out["status"])?,
        }
    }
    Ok(out)
}

/// Reject a status merge/strategic patch whose `metadata.name`/`metadata.namespace` names a
/// different object than the URL (400, as upstream applies `checkName` to the patched object
/// of every subresource). `merge_incoming_metadata` would otherwise silently restore them,
/// hiding a client bug that upstream surfaces. Keys the patch omits are not checked.
pub(crate) fn reject_patch_identity_mismatch(
    patch: &serde_json::Value,
    name: &str,
    ns: Option<&str>,
) -> Result<(), crate::status::StatusError> {
    let Some(meta) = patch.get("metadata").and_then(|m| m.as_object()) else {
        return Ok(());
    };
    let mut probe = serde_json::json!({ "metadata": { "name": name } });
    if let Some(v) = meta.get("name") {
        probe["metadata"]["name"] = v.clone();
    }
    if let (Some(v), Some(_)) = (meta.get("namespace"), ns) {
        probe["metadata"]["namespace"] = v.clone();
    }
    super::json_patch::enforce_patch_identity(&mut probe, name, ns)
}

fn status_api_version(group: &str, version: &str) -> String {
    if group.is_empty() {
        version.to_string()
    } else {
        format!("{group}/{version}")
    }
}

/// Plan an apply to the status subresource: it owns what the write takes (`status_write_fields`)
/// under an Apply entry scoped to `status`, never the main resource's fields.
pub(super) fn plan_status_apply(
    headers: &HeaderMap,
    is_ssa: bool,
    live: &serde_json::Value,
    patch: &serde_json::Value,
    group: &str,
    version: &str,
    kind: Option<&str>,
) -> Result<Option<crate::field_manager::ApplyPlan>, crate::status::StatusError> {
    if !is_ssa {
        return Ok(None);
    }
    crate::field_manager::WriteIdentity::new(None, headers)
        .plan_subresource_apply(
            live,
            &status_write_fields(patch, kind, "status"),
            &["status", "metadata"],
            &status_api_version(group, version),
            "status",
            None,
        )
        .map(Some)
}

/// Record the writer of a status-subresource PUT/PATCH: an apply owns exactly the fields it
/// named, any other write owns the fields it changed.
pub(super) fn record_status_write(
    headers: &HeaderMap,
    plan: Option<&crate::field_manager::ApplyPlan>,
    before: &serde_json::Value,
    after: &mut serde_json::Value,
    group: &str,
    version: &str,
) -> Result<(), crate::status::StatusError> {
    crate::field_manager::WriteIdentity::new(None, headers).record_subresource_write(
        plan,
        before,
        after,
        &status_api_version(group, version),
        "status",
        None,
    )
}

// -- cluster-scoped --

fn is_storage_version_migration(group: &str, plural: &str) -> bool {
    group == "storagemigration.k8s.io" && plural == "storageversionmigrations"
}

pub async fn get_resource_status<S: Store>(
    State(state): State<AppState<S>>,
    Path((group, version, plural, name)): Path<(String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, crate::status::StatusError> {
    // Same as get_resource; status is embedded in the object.
    get_resource(State(state), Path((group, version, plural, name)), headers).await
}

pub async fn put_resource_status<S: Store>(
    State(state): State<AppState<S>>,
    Path((group, version, plural, name)): Path<(String, String, String, String)>,
    Extension(user): Extension<UserInfo>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, crate::status::StatusError> {
    validate_path_segment("name", &name)?;
    let meta = lookup(&state, &group, &version, &plural)?.clone();
    let body = extract_body(&body, content_type(&headers))?;
    let incoming =
        Object::from_bytes(&body).map_err(|e| Status::bad_request(format!("invalid JSON: {e}")))?;

    let key = group_object_key(&group, &plural, None, &name);
    let expected_rv = parse_resource_version(
        crate::object_meta::decode_request_meta(&incoming.body["metadata"])?
            .resource_version
            .as_deref(),
    )?;
    let dry_run = is_dry_run_header(&headers);

    let mut gu = GuaranteedUpdate::new(
        state.store.clone(),
        &key,
        expected_rv,
        (&group, &plural, &name, &meta.kind),
    );
    let (mut current, rv) = loop {
        let stored = gu.read_existing().await?;
        gu.check_client_pin()?;
        let mut current = object_at_request_version(&stored.value, &group, &version, &plural)?;
        let before_write = current.body.clone();
        // node_authz's own doc comment on restrict_node_self_write: upstream's NodeRestriction
        // admission plugin runs on every subresource, not just the main resource — a
        // `system:node:<name>` identity holding only `nodes/status` RBAC (which is all kubelet
        // ever needs) could otherwise set a `node-restriction.kubernetes.io/*` label through this
        // path even though the main-resource PUT/PATCH above already blocks it.
        let node_before = if group.is_empty() && plural == "nodes" {
            Some(current.body.clone())
        } else {
            None
        };
        let svm_before =
            is_storage_version_migration(&group, &plural).then(|| current.body.clone());
        let csr_before = super::csr::is_csr(&group, &plural).then(|| current.body.clone());

        // Replace status and merge metadata; leave spec and identity fields untouched.
        // Typed dispatch first: a registered built-in kind (see status_dispatch.rs's table for
        // the full list) fails a scalar or wrong-typed status at typed decode (400). A dispatch
        // miss (every other built-in) falls through to `replace_status_field` UNCHANGED — same
        // object-shape guard (400) this call site always had.
        let incoming_status = &incoming.body["status"];
        if incoming_status.is_null() {
            current.body.as_object_mut().map(|m| m.remove("status"));
        } else {
            let api_version = if group.is_empty() {
                version.clone()
            } else {
                format!("{group}/{version}")
            };
            match crate::status_dispatch::decode_status_put(
                &api_version,
                &meta.kind,
                incoming_status,
            ) {
                Some(result) => current.body["status"] = result?,
                None => replace_status_field(&mut current.body, incoming_status)?,
            }
        }
        merge_incoming_metadata(
            &mut current.body,
            &incoming.body,
            Some(meta.kind.as_str()),
            &group,
            Write::Put,
        )?;

        if let Some(ref old_node) = node_before {
            crate::node_authz::restrict_node_self_write(
                &user.username,
                &user.groups,
                &name,
                Some(old_node),
                &current.body,
            )
            .map_err(Status::forbidden)?;
        }
        if let Some(ref old) = csr_before {
            super::csr::guard_csr_status_write(&state, &user, old, &mut current.body)?;
        }
        if let Some(ref old) = svm_before {
            super::storagemigration::validate_status_update(old, &current.body)
                .map_err(Status::unprocessable_entity)?;
        }

        current.body = admit_status_write(
            &state,
            &AdmissionTarget {
                group: &group,
                version: &version,
                resource: &format!("{plural}/status"),
                name: &name,
                namespace: None,
                user: Some(&user),
                dry_run: is_dry_run_header(&headers),
            },
            &before_write,
            current.body,
            &meta.kind,
        )
        .await?;

        // Dry-run: validation and node-restriction checks passed; return the would-be
        // status object without persisting — mirrors replace_pod/replace_namespace's
        // dry-run early-return.
        record_status_write(
            &headers,
            None,
            &before_write,
            &mut current.body,
            &group,
            &version,
        )?;
        super::resource::require_builtin_resourceversion_on_update(
            &group,
            &plural,
            expected_rv,
            &name,
        )?;
        if dry_run {
            inject_type_meta(&mut current.body, &group, &version, &meta.kind);
            return Ok(Json(current.body));
        }
        let bytes = storage_bytes(&group, &version, &plural, &current, Some(&stored.value))?;
        if let Some(rv) = gu.commit(bytes).await? {
            break (current, rv);
        }
    };

    current.set_resource_version(rv);
    inject_type_meta(&mut current.body, &group, &version, &meta.kind);
    Ok(Json(current.body))
}

pub async fn patch_resource_status<S: Store>(
    State(state): State<AppState<S>>,
    Path((group, version, plural, name)): Path<(String, String, String, String)>,
    Extension(user): Extension<UserInfo>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, crate::status::StatusError> {
    validate_path_segment("name", &name)?;
    let meta = lookup(&state, &group, &version, &plural)?.clone();
    let patch_type = detect_patch_type(&headers)?;
    let is_ssa = content_type(&headers).contains("apply-patch+yaml");

    let key = group_object_key(&group, &plural, None, &name);
    // apply-patch+yaml bodies are genuine YAML (e.g. kubectl apply --server-side status);
    // every other patch type here is JSON.
    let patch: serde_json::Value = if is_ssa {
        ssa_body_to_json(&body)?
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| Status::bad_request(format!("invalid patch JSON: {e}")))?
    };
    reject_patch_identity_mismatch(&patch, &name, None)?;
    let client_rv = parse_resource_version(
        crate::object_meta::decode_request_meta(&patch["metadata"])?
            .resource_version
            .as_deref(),
    )?;
    let dry_run = is_dry_run_header(&headers);

    let mut gu = GuaranteedUpdate::new(
        state.store.clone(),
        &key,
        client_rv,
        (&group, &plural, &name, &meta.kind),
    );
    let (mut current, rv) = loop {
        let stored = gu.read_existing().await?;
        let mut current = object_at_request_version(&stored.value, &group, &version, &plural)?;
        let before_write = current.body.clone();
        // See put_resource_status's node_before comment: same gap applies to PATCH /status.
        let node_before = if group.is_empty() && plural == "nodes" {
            Some(current.body.clone())
        } else {
            None
        };
        let svm_before =
            is_storage_version_migration(&group, &plural).then(|| current.body.clone());
        let csr_before = super::csr::is_csr(&group, &plural).then(|| current.body.clone());

        let ssa_plan = plan_status_apply(
            &headers,
            is_ssa,
            &current.body,
            &patch,
            &group,
            &version,
            Some(meta.kind.as_str()),
        )?;

        match patch_type {
            PatchType::Json => {
                apply_status_json_patch(
                    &mut current.body,
                    &patch,
                    Some(meta.kind.as_str()),
                    &group,
                )?;
            }
            _ => {
                // Merge and strategic merge: apply status and metadata from the patch body.
                if let Some(status_patch) = patch.get("status") {
                    crate::patch::patch_field(
                        &mut current.body,
                        "status",
                        status_patch,
                        matches!(patch_type, PatchType::StrategicMerge),
                    )
                    .map_err(Status::patch_error)?;
                }
                merge_incoming_metadata(
                    &mut current.body,
                    &patch,
                    Some(meta.kind.as_str()),
                    &group,
                    Write::Patch,
                )?;
            }
        }
        if let Some(plan) = &ssa_plan {
            plan.remove_dropped_fields(&mut current.body);
        }
        // Convergence point for every patch content-type above (JSON Patch, merge, strategic
        // merge): guard once here, right before the store write, instead of per-branch. A
        // per-branch guard covered merge/strategic-merge but missed PatchType::Json, since
        // `validate_status_json_patch_paths` permits a whole-`/status` replace and
        // `apply_json_patch` happily turns that into a scalar. `null` bypasses both guards below
        // (RFC 7396 field deletion is legal regardless of typed shape).
        //
        // Typed dispatch first: every built-in kind with a status subresource is registered in
        // status_dispatch (see its table), so this is the only guard that ever actually runs for
        // a built-in — it also fails on a wrong-typed enumerated field, which
        // `reject_non_object_status` alone can't see. A dispatch miss (a genuine CR/CRD reaching
        // this call site) falls through to `reject_non_object_status` UNCHANGED.
        if !current.body["status"].is_null() {
            let api_version = if group.is_empty() {
                version.to_string()
            } else {
                format!("{group}/{version}")
            };
            match crate::status_dispatch::decode_status_patch(
                &api_version,
                &meta.kind,
                &current.body["status"],
            ) {
                Some(result) => {
                    result?;
                }
                None => reject_non_object_status(&current.body["status"])?,
            }
        }

        if let Some(ref old_node) = node_before {
            crate::node_authz::restrict_node_self_write(
                &user.username,
                &user.groups,
                &name,
                Some(old_node),
                &current.body,
            )
            .map_err(Status::forbidden)?;
        }
        if let Some(ref old) = csr_before {
            super::csr::guard_csr_status_write(&state, &user, old, &mut current.body)?;
        }
        if let Some(ref old) = svm_before {
            super::storagemigration::validate_status_update(old, &current.body)
                .map_err(Status::unprocessable_entity)?;
        }

        current.body = admit_status_write(
            &state,
            &AdmissionTarget {
                group: &group,
                version: &version,
                resource: &format!("{plural}/status"),
                name: &name,
                namespace: None,
                user: Some(&user),
                dry_run,
            },
            &before_write,
            current.body,
            &meta.kind,
        )
        .await?;

        // Dry-run: same convergence point as reject_non_object_status above — return the
        // would-be patched status object without persisting.
        record_status_write(
            &headers,
            ssa_plan.as_ref(),
            &before_write,
            &mut current.body,
            &group,
            &version,
        )?;
        if dry_run {
            inject_type_meta(&mut current.body, &group, &version, &meta.kind);
            return Ok(Json(current.body));
        }
        let bytes = storage_bytes(&group, &version, &plural, &current, Some(&stored.value))?;
        if let Some(rv) = gu.commit(bytes).await? {
            break (current, rv);
        }
    };

    current.set_resource_version(rv);
    inject_type_meta(&mut current.body, &group, &version, &meta.kind);
    Ok(Json(current.body))
}

/// Typed view of just the `kind` field, used by the CR-fallback /status handlers
/// below to recover the real kind from the stored object when the static resource
/// registry has no entry for this group (so `lookup` can't supply one).
#[derive(Debug, Deserialize)]
struct StatusEnvelope {
    kind: String,
}

// -- namespaced --

/// The object to persist for a namespaced `/status` write: for a CR, `current` (at the
/// request version) converted back to the CRD's storage version; otherwise `current` as is.
async fn to_storage_object<S: Store>(
    state: &AppState<S>,
    cr_ctx: Option<&super::cr::CrContext>,
    group: &str,
    current: &Object,
) -> Result<Object, crate::status::StatusError> {
    let body = match cr_ctx {
        Some(ctx) => {
            super::cr::convert_cr_for_storage(state, ctx, group, current.body.clone()).await?
        }
        None => current.body.clone(),
    };
    Ok(Object { body })
}

pub async fn get_namespaced_resource_status<S: Store>(
    State(state): State<AppState<S>>,
    Path((group, version, ns, plural, name)): Path<(String, String, String, String, String)>,
    headers: HeaderMap,
) -> Result<Response, crate::status::StatusError> {
    // Same as get_namespaced_resource; status is embedded in the object.
    get_namespaced_resource(
        State(state),
        Path((group, version, ns, plural, name)),
        headers,
    )
    .await
}

/// Called with `(stored object, would-be object)` right before a status write is persisted
/// (and before the dry-run early return); an `Err` aborts the write. Lets a kind enforce
/// status-write rules that need the stored object, at the one point every PUT/PATCH flavor
/// converges on.
pub(crate) type StatusWriteGuard<'a> = dyn Fn(&serde_json::Value, &serde_json::Value) -> Result<(), crate::status::StatusError>
    + Send
    + Sync
    + 'a;

/// A ResourceQuota status write must not land between a pod being persisted and its
/// `record_pod_created`/`record_pod_removed`: a controller that measured the persisted pod
/// would write it into `status.used`, and the incremental adjustment would then count it
/// again. Taking the namespace's admission lock makes that write wait for the adjustment, and
/// its resourceVersion pin then fails it so the writer measures again.
async fn quota_status_lock<S: Store>(
    state: &AppState<S>,
    group: &str,
    plural: &str,
    ns: &str,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    if group.is_empty() && plural == "resourcequotas" {
        Some(state.quota_admission_locks.lock(ns).await)
    } else {
        None
    }
}

pub async fn put_namespaced_resource_status<S: Store>(
    State(state): State<AppState<S>>,
    Path(path): Path<(String, String, String, String, String)>,
    user: Option<Extension<UserInfo>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, crate::status::StatusError> {
    let user = user.as_ref().map(|u| &u.0);
    let guard = super::certificates::status_write_guard(&state, &path.0, &path.3, user);
    put_namespaced_resource_status_guarded(
        State(state.clone()),
        Path(path),
        user,
        headers,
        body,
        guard.as_deref(),
    )
    .await
}

pub(crate) async fn put_namespaced_resource_status_guarded<S: Store>(
    State(state): State<AppState<S>>,
    Path((group, version, ns, plural, name)): Path<(String, String, String, String, String)>,
    user: Option<&UserInfo>,
    headers: HeaderMap,
    body: Bytes,
    guard: Option<&StatusWriteGuard<'_>>,
) -> Result<Response, crate::status::StatusError> {
    validate_path_segment("namespace", &ns)?;
    validate_path_segment("name", &name)?;
    let body = extract_body(&body, content_type(&headers))?;
    let incoming =
        Object::from_bytes(&body).map_err(|e| Status::bad_request(format!("invalid JSON: {e}")))?;
    let _quota_lock = quota_status_lock(&state, &group, &plural, &ns).await;

    // CR fallback: if the resource is not in the registry (e.g. Gateway API CRDs), fall back
    // to the CR storage key. This allows Gateway/GatewayClass controllers to PUT status on
    // their custom resources using the same /status route as built-in types.
    let (key, kind_fallback, cr_ctx) = match lookup(&state, &group, &version, &plural) {
        Ok(meta) => (
            group_object_key(&group, &plural, Some(&ns), &name),
            meta.kind.clone(),
            None,
        ),
        Err(_) => {
            // CR fallback: CRs are stored under /registry/cr/<group>/<plural>/<ns>/<name> —
            // version-independent, matching cr_store_key (a CR's storage location must not
            // depend on which served version this request names).
            let cr_key = format!("/registry/cr/{group}/{plural}/{ns}/{name}");
            let ctx = super::cr::find_crd(&state, &group, &version, &plural).await?;
            (cr_key, plural.clone(), Some(ctx))
        }
    };

    let expected_rv = parse_resource_version(
        crate::object_meta::decode_request_meta(&incoming.body["metadata"])?
            .resource_version
            .as_deref(),
    )?;
    let dry_run = is_dry_run_header(&headers);

    let mut gu = GuaranteedUpdate::new(
        state.store.clone(),
        &key,
        expected_rv,
        (&group, &plural, &name, &kind_fallback),
    );
    let (mut current, kind, rv) = loop {
        let stored = gu.read_existing().await?;
        gu.check_client_pin()?;
        let mut current = object_at_request_version(&stored.value, &group, &version, &plural)?;
        if let Some(ctx) = &cr_ctx {
            current.body = super::cr::convert_cr_to_request_version(
                &state,
                ctx,
                &group,
                &version,
                current.body,
            )
            .await?;
        }
        let before_write = current.body.clone();

        let kind = StatusEnvelope::deserialize(&current.body)
            .map(|e| e.kind)
            .unwrap_or_else(|_| kind_fallback.clone());
        let stored_body = guard.map(|_| current.body.clone());

        // Typed dispatch first: a registered built-in kind (see status_dispatch.rs's table for
        // the full list) fails a scalar or wrong-typed status at typed decode (400). A dispatch
        // miss (every other built-in, and every genuine CR) falls through to
        // `replace_status_field` UNCHANGED — same object-shape guard (400) this call site
        // always had.
        let incoming_status = &incoming.body["status"];
        if incoming_status.is_null() {
            current.body.as_object_mut().map(|m| m.remove("status"));
        } else {
            let api_version = if group.is_empty() {
                version.clone()
            } else {
                format!("{group}/{version}")
            };
            match crate::status_dispatch::decode_status_put(&api_version, &kind, incoming_status) {
                Some(result) => current.body["status"] = result?,
                None => replace_status_field(&mut current.body, incoming_status)?,
            }
        }
        merge_incoming_metadata(
            &mut current.body,
            &incoming.body,
            cr_ctx.is_none().then_some(kind.as_str()),
            &group,
            Write::Put,
        )?;

        if let (Some(guard), Some(stored_body)) = (guard, &stored_body) {
            guard(stored_body, &current.body)?;
        }

        current.body = admit_status_write(
            &state,
            &AdmissionTarget {
                group: &group,
                version: &version,
                resource: &format!("{plural}/status"),
                name: &name,
                namespace: Some(&ns),
                user,
                dry_run,
            },
            &before_write,
            current.body,
            &kind,
        )
        .await?;

        // Dry-run: return the would-be status object without persisting — mirrors
        // put_resource_status's dry-run early-return above.
        record_status_write(
            &headers,
            None,
            &before_write,
            &mut current.body,
            &group,
            &version,
        )?;
        if cr_ctx.is_some() {
            super::resource::require_cr_resourceversion_on_update(
                &group,
                &plural,
                expected_rv,
                &name,
            )?;
        } else {
            super::resource::require_builtin_resourceversion_on_update(
                &group,
                &plural,
                expected_rv,
                &name,
            )?;
        }
        if dry_run {
            inject_type_meta(&mut current.body, &group, &version, &kind);
            return Ok(Json(current.body).into_response());
        }

        let storage_obj = to_storage_object(&state, cr_ctx.as_ref(), &group, &current).await?;
        let bytes = storage_bytes(&group, &version, &plural, &storage_obj, Some(&stored.value))?;
        if let Some(rv) = gu.commit(bytes).await? {
            break (current, kind, rv);
        }
    };

    current.set_resource_version(rv);
    inject_type_meta(&mut current.body, &group, &version, &kind);
    Ok(Json(current.body).into_response())
}

pub async fn patch_namespaced_resource_status<S: Store>(
    State(state): State<AppState<S>>,
    Path(path): Path<(String, String, String, String, String)>,
    user: Option<Extension<UserInfo>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, crate::status::StatusError> {
    let user = user.as_ref().map(|u| &u.0);
    let guard = super::certificates::status_write_guard(&state, &path.0, &path.3, user);
    patch_namespaced_resource_status_guarded(
        State(state.clone()),
        Path(path),
        user,
        headers,
        body,
        guard.as_deref(),
    )
    .await
}

pub(crate) async fn patch_namespaced_resource_status_guarded<S: Store>(
    State(state): State<AppState<S>>,
    Path((group, version, ns, plural, name)): Path<(String, String, String, String, String)>,
    user: Option<&UserInfo>,
    headers: HeaderMap,
    body: Bytes,
    guard: Option<&StatusWriteGuard<'_>>,
) -> Result<Response, crate::status::StatusError> {
    validate_path_segment("namespace", &ns)?;
    validate_path_segment("name", &name)?;
    let patch_type = detect_patch_type(&headers)?;
    let is_ssa = content_type(&headers).contains("apply-patch+yaml");
    let _quota_lock = quota_status_lock(&state, &group, &plural, &ns).await;

    let (key, kind_fallback, cr_ctx) = match lookup(&state, &group, &version, &plural) {
        Ok(meta) => (
            group_object_key(&group, &plural, Some(&ns), &name),
            meta.kind.clone(),
            None,
        ),
        Err(_) => {
            // CR fallback: CRs are stored under /registry/cr/<group>/<plural>/<ns>/<name> —
            // version-independent, matching cr_store_key (a CR's storage location must not
            // depend on which served version this request names).
            let ctx = super::cr::find_crd(&state, &group, &version, &plural).await?;
            super::cr::detect_cr_patch_type(&headers)?;
            (
                format!("/registry/cr/{group}/{plural}/{ns}/{name}"),
                plural.clone(),
                Some(ctx),
            )
        }
    };

    // apply-patch+yaml bodies are genuine YAML (e.g. kubectl apply --server-side status);
    // every other patch type here is JSON.
    let patch: serde_json::Value = if is_ssa {
        ssa_body_to_json(&body)?
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| Status::bad_request(format!("invalid patch JSON: {e}")))?
    };
    reject_patch_identity_mismatch(&patch, &name, Some(&ns))?;
    let client_rv = parse_resource_version(
        crate::object_meta::decode_request_meta(&patch["metadata"])?
            .resource_version
            .as_deref(),
    )?;
    let dry_run = is_dry_run_header(&headers);

    let mut gu = GuaranteedUpdate::new(
        state.store.clone(),
        &key,
        client_rv,
        (&group, &plural, &name, &kind_fallback),
    );
    let (mut current, kind, rv) = loop {
        let stored = gu.read_existing().await?;
        let mut current = object_at_request_version(&stored.value, &group, &version, &plural)?;
        if let Some(ctx) = &cr_ctx {
            current.body = super::cr::convert_cr_to_request_version(
                &state,
                ctx,
                &group,
                &version,
                current.body,
            )
            .await?;
        }
        let before_write = current.body.clone();

        let kind = StatusEnvelope::deserialize(&current.body)
            .map(|e| e.kind)
            .unwrap_or_else(|_| kind_fallback.clone());
        let stored_body = guard.map(|_| current.body.clone());

        let ssa_plan = plan_status_apply(
            &headers,
            is_ssa,
            &current.body,
            &patch,
            &group,
            &version,
            cr_ctx.is_none().then_some(kind.as_str()),
        )?;

        match patch_type {
            PatchType::Json => {
                apply_status_json_patch(
                    &mut current.body,
                    &patch,
                    cr_ctx.is_none().then_some(kind.as_str()),
                    &group,
                )?;
            }
            _ => {
                // Merge and strategic merge: apply status and metadata from the patch body.
                if let Some(status_patch) = patch.get("status") {
                    crate::patch::patch_field(
                        &mut current.body,
                        "status",
                        status_patch,
                        matches!(patch_type, PatchType::StrategicMerge),
                    )
                    .map_err(Status::patch_error)?;
                }
                merge_incoming_metadata(
                    &mut current.body,
                    &patch,
                    cr_ctx.is_none().then_some(kind.as_str()),
                    &group,
                    Write::Patch,
                )?;
            }
        }
        if let Some(plan) = &ssa_plan {
            plan.remove_dropped_fields(&mut current.body);
        }
        // Convergence point for every patch content-type above (JSON Patch, merge, strategic
        // merge): guard once here, right before the store write, instead of per-branch. A
        // per-branch guard covered merge/strategic-merge but missed PatchType::Json, since
        // `validate_status_json_patch_paths` permits a whole-`/status` replace and
        // `apply_json_patch` happily turns that into a scalar. `null` bypasses both guards below
        // (RFC 7396 field deletion is legal regardless of typed shape).
        //
        // Typed dispatch first: every built-in kind with a status subresource is registered in
        // status_dispatch (see its table), so this is the only guard that ever actually runs for
        // a built-in — it also fails on a wrong-typed enumerated field, which
        // `reject_non_object_status` alone can't see. A dispatch miss (every genuine CR) falls
        // through to `reject_non_object_status` UNCHANGED.
        if !current.body["status"].is_null() {
            let api_version = if group.is_empty() {
                version.clone()
            } else {
                format!("{group}/{version}")
            };
            match crate::status_dispatch::decode_status_patch(
                &api_version,
                &kind,
                &current.body["status"],
            ) {
                Some(result) => {
                    result?;
                }
                None => reject_non_object_status(&current.body["status"])?,
            }
        }

        if let (Some(guard), Some(stored_body)) = (guard, &stored_body) {
            guard(stored_body, &current.body)?;
        }

        current.body = admit_status_write(
            &state,
            &AdmissionTarget {
                group: &group,
                version: &version,
                resource: &format!("{plural}/status"),
                name: &name,
                namespace: Some(&ns),
                user,
                dry_run,
            },
            &before_write,
            current.body,
            &kind,
        )
        .await?;

        // Dry-run: same convergence point as reject_non_object_status above — return the
        // would-be patched status object without persisting.
        record_status_write(
            &headers,
            ssa_plan.as_ref(),
            &before_write,
            &mut current.body,
            &group,
            &version,
        )?;
        if dry_run {
            inject_type_meta(&mut current.body, &group, &version, &kind);
            return Ok(Json(current.body).into_response());
        }

        let storage_obj = to_storage_object(&state, cr_ctx.as_ref(), &group, &current).await?;
        let bytes = storage_bytes(&group, &version, &plural, &storage_obj, Some(&stored.value))?;
        if let Some(rv) = gu.commit(bytes).await? {
            break (current, kind, rv);
        }
    };

    current.set_resource_version(rv);
    inject_type_meta(&mut current.body, &group, &version, &kind);
    Ok(Json(current.body).into_response())
}

/// A resource's `status` is always a message/object type in the Kubernetes API — never a
/// scalar or array. `merge_patch` (RFC 7396) legitimately replaces `target` wholesale
/// whenever `patch` is not itself an object, so a merge-patch body like `{"status":"x"}`
/// would otherwise silently persist a scalar `status`. That corrupts the object's own
/// schema and, worse, panics any code that later stamps status fields in place via
/// `obj.body["status"]["field"] = ...` (e.g. `apply_delete_policy`), crashing the apiserver.
/// Reject before it's ever written to the store.
///
/// `null` is explicitly ALLOWED (not rejected): `{"status": null}` is RFC 7396's own
/// field-deletion syntax, not an invalid scalar — a merge-patch that clears status
/// entirely is legitimate and must not 422.
///
/// For merge-PATCH / JSON-Patch / strategic-merge only. Upstream (release-1.36) rejects a
/// scalar status here at post-merge validation (`NewInvalid` = 422); PUT fails earlier, at
/// whole-body typed decode, so PUT callers use `reject_non_object_status_put` below instead.
pub(crate) fn reject_non_object_status(
    status: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    if is_object_or_null_status(status) {
        return Ok(());
    }
    Err(Status::unprocessable_entity(format!(
        "status must be an object, got {status}"
    )))
}

/// PUT sibling of `reject_non_object_status`: identical object-type rule, different HTTP
/// status. Upstream's PUT /status path decodes the whole request body into a typed object
/// before validation ever runs, so a scalar status there fails at the decode layer
/// (`transformDecodeError` -> `NewBadRequest` = 400), not at post-merge validation (422)
/// like PATCH. Kept as a thin wrapper over the same `is_object_or_null_status` check so the
/// object-type rule itself has exactly one definition, not two that can drift apart.
fn reject_non_object_status_put(
    status: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    if is_object_or_null_status(status) {
        return Ok(());
    }
    Err(Status::bad_request(format!(
        "status must be an object, got {status}"
    )))
}

fn is_object_or_null_status(status: &serde_json::Value) -> bool {
    status.is_object() || status.is_null()
}

/// Shared PUT-/status body mutation for both guard variants below: null removes the
/// `status` field (a PUT's own field-clearing convention), a present value replaces it
/// wholesale. Factored out so the 400-vs-422 guard choice can't drag a second, drifting
/// copy of this assignment logic along with it.
fn apply_status_replacement(current: &mut serde_json::Value, incoming_status: &serde_json::Value) {
    match incoming_status {
        serde_json::Value::Null => {
            if let Some(m) = current.as_object_mut() {
                m.remove("status");
            }
        }
        v => {
            current["status"] = v.clone();
        }
    }
}

/// PUT-/status body for BUILT-IN resources: replace `current`'s `status` field with
/// `incoming_status`, or reject with 400 if `incoming_status` is a present-but-non-object
/// scalar/array (see `reject_non_object_status_put`).
///
/// `put_resource_status` and `put_namespaced_resource_status` call this only on a
/// `status_dispatch` MISS — a registered built-in (see status_dispatch.rs's table) takes its
/// typed-decode path instead and never reaches here. `replace_pod_status` never calls this at
/// all: Pod is unconditionally registered in `status_dispatch`, so it always takes the typed
/// path too. Every built-in with a status subresource is registered today, so this
/// object-type guard is currently unreachable dead weight for the happy path — kept as the
/// fallback for a future built-in added to the resource registry before its status kind is
/// also registered in `status_dispatch`, so the object-type invariant can't silently lapse
/// for that window the way it did across two prior review rounds.
///
/// NOT used by `put_cr_status`/`put_crd_status` — see `replace_status_field_dynamic`,
/// their 422 sibling, for why custom-resource status writes get a different code here.
pub(crate) fn replace_status_field(
    current: &mut serde_json::Value,
    incoming_status: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    reject_non_object_status_put(incoming_status)?;
    apply_status_replacement(current, incoming_status);
    Ok(())
}

/// PUT-/status body for CRDs and their custom resource instances: same field-replacement
/// semantics as `replace_status_field`, but guarded by `reject_non_object_status` (422)
/// instead of `reject_non_object_status_put` (400). A custom resource is stored as
/// unstructured JSON with no typed Go-style decode step to fail — its scalar-status
/// rejection instead comes from the CRD's structural-schema validation, which (like
/// PATCH's post-merge validation) runs after decode succeeds, so it is a 422 for every
/// verb including PUT, not just for PATCH.
pub(crate) fn replace_status_field_dynamic(
    current: &mut serde_json::Value,
    incoming_status: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    reject_non_object_status(incoming_status)?;
    apply_status_replacement(current, incoming_status);
    Ok(())
}

/// Apply a JSON Patch sent to a `/status` subresource. Upstream applies the ops to the whole
/// object and then lets the status strategy reset what the subresource does not own, so a
/// `/metadata` op is not an error: it takes effect for metadata the kind's strategy leaves
/// writable (checked like any other write), and is dropped for what the strategy resets or
/// protects. Only `status` and `metadata` are taken from the patched object.
///
/// `kind` is the built-in kind; `None` is a custom resource, whose strategy resets all of
/// `metadata`.
pub(crate) fn apply_status_json_patch(
    current: &mut serde_json::Value,
    patch: &serde_json::Value,
    kind: Option<&str>,
    group: &str,
) -> Result<(), crate::status::StatusError> {
    validate_status_json_patch_paths(patch)?;
    let mut patched = current.clone();
    apply_json_patch(&mut patched, patch)?;
    match patched["status"].take() {
        serde_json::Value::Null => {
            current.as_object_mut().map(|m| m.remove("status"));
        }
        status => current["status"] = status,
    }
    merge_incoming_metadata(current, &patched, kind, group, Write::JsonPatch)
}

/// Every op in a JSON Patch sent to a `/status` subresource must target `/status` or
/// `/metadata`. `/spec` is refused (422): the status strategy would discard it.
pub(crate) fn validate_status_json_patch_paths(
    patch: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    let ops = patch
        .as_array()
        .ok_or_else(|| Status::unprocessable_entity("JSON patch must be an array".into()))?;
    for op in ops {
        let path = op["path"].as_str().ok_or_else(|| {
            Status::unprocessable_entity("JSON patch op missing 'path' field".into())
        })?;
        let under = |root: &str| path == root || path.starts_with(&format!("{root}/"));
        if !under("/status") && !under("/metadata") {
            return Err(Status::unprocessable_entity(format!(
                "JSON patch on /status subresource may only target /status or /metadata \
                 paths; got '{path}'"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use u7s_store::SqliteStore;

    use crate::handlers::test_support::{make_state, MockStore};

    fn json_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        h
    }

    fn merge_patch_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/merge-patch+json"),
        );
        h
    }

    /// A non-node identity: restrict_node_self_write is a no-op for anyone but a genuine
    /// `system:node:<name>`, so this is the safe default for every test that isn't itself
    /// exercising node self-write restriction.
    fn test_user() -> UserInfo {
        UserInfo {
            username: "test-user".into(),
            uid: "test-uid".into(),
            groups: vec!["system:authenticated".into()],
            extra: Default::default(),
        }
    }

    fn node_user(name: &str) -> UserInfo {
        UserInfo {
            username: format!("system:node:{name}"),
            uid: "kubelet-uid".into(),
            groups: vec!["system:nodes".into()],
            extra: Default::default(),
        }
    }

    /// get_resource_status returns 404 when the cluster-scoped object does not exist.
    /// Status reads delegate to get_resource; a missing object must never return 200.
    #[tokio::test]
    async fn get_resource_status_returns_404_for_missing() {
        let state = make_state();
        let result = get_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "nonexistent".into(),
            )),
            Default::default(),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 404 error"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// get_resource_status returns the stored object (same as get_resource) when it exists.
    /// Controllers read status via this path; returning the full object is correct.
    #[tokio::test]
    async fn get_resource_status_returns_stored_object() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "worker-1" },
            "spec": { "drivers": [] },
            "status": { "ready": true }
        });
        store
            .put(
                "/registry/storage.k8s.io/csinodes/worker-1",
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let result = get_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "worker-1".into(),
            )),
            Default::default(),
        )
        .await;
        let resp = match result {
            Ok(r) => r,
            Err(_) => panic!("get_resource_status must succeed when object exists"),
        };
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    /// put_resource_status returns 404 when the cluster-scoped object does not exist.
    /// Controllers must not create objects via the status subresource.
    #[tokio::test]
    async fn put_resource_status_returns_404_for_missing_resource() {
        let state = make_state();
        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "nonexistent" },
            "status": { "ready": true }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "nonexistent".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 404 error"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// PUT /status with dryRun=All must compute and return the would-be status object
    /// but never persist it — a kubelet or CSI driver probing "would this write
    /// succeed" (or a client that accidentally left dryRun set) must not actually
    /// flip a CSINode's status in the store.
    #[tokio::test]
    async fn put_resource_status_dry_run_all_does_not_mutate_store() {
        use axum::body::to_bytes;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "dry-run-node" },
            "spec": { "drivers": [] },
            "status": { "ready": false }
        });
        let key = "/registry/storage.k8s.io/csinodes/dry-run-node";
        let stored_rv = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut dry_run_headers = json_headers();
        dry_run_headers.insert(
            axum::http::HeaderName::from_static(crate::handlers::json_patch::DRY_RUN_HEADER),
            axum::http::HeaderValue::from_static("true"),
        );
        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "dry-run-node", "resourceVersion": stored_rv.to_string() },
            "status": { "ready": true }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "dry-run-node".into(),
            )),
            axum::Extension(test_user()),
            dry_run_headers,
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let resp = match result {
            Ok(r) => r.into_response(),
            Err(e) => {
                panic!("dry-run PUT /status must still return a success response, got: {e:?}")
            }
        };
        let resp_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let resp_json: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(
            resp_json["status"]["ready"], true,
            "dry-run response must show the would-be status change so the caller can \
             tell the write would have succeeded"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["ready"], false,
            "dryRun=All must NOT persist the status change — if this fails, \
             put_resource_status's dry-run guard was removed and status.ready was \
             actually flipped to true in the store"
        );
    }

    /// put_resource_status with a null status body removes the status field.
    /// When a controller explicitly sets status=null, the field must be removed
    /// rather than set to null — Kubernetes serializes absent and null fields differently.
    #[tokio::test]
    async fn put_resource_status_null_status_removes_field() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "worker-3" },
            "spec": { "drivers": [] },
            "status": { "ready": true }
        });
        let key = "/registry/storage.k8s.io/csinodes/worker-3";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // PUT body with explicit null status (JSON: "status": null)
        let null_body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "worker-3", "resourceVersion": "1" },
            "status": null
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "worker-3".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&null_body).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "put with null status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert!(
            v.get("status").is_none(),
            "null status in PUT body must remove the status field from the stored object"
        );
    }

    /// put_resource_status with a scalar or array `status` body must be rejected with 400,
    /// not persisted. `status` is a message/object type for every resource; a PUT that
    /// wholesale-replaces it with a scalar corrupts the object's own schema and panics any
    /// later in-place status stamper (e.g. `apply_delete_policy`) that indexes
    /// `["status"]["field"]` on it, crashing the apiserver for every other request in flight.
    /// 400 (not 422) because upstream fails this at whole-body typed decode, before
    /// validation ever runs — unlike the merge-patch equivalent, which is a post-merge 422.
    #[tokio::test]
    async fn put_resource_status_rejects_non_object_status() {
        for bad_status in [serde_json::json!("x"), serde_json::json!(["a", "b"])] {
            let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
            let csinode = serde_json::json!({
                "apiVersion": "storage.k8s.io/v1",
                "kind": "CSINode",
                "metadata": { "name": "put-scalar-node" },
                "spec": { "drivers": [] },
                "status": { "ready": true }
            });
            let key = "/registry/storage.k8s.io/csinodes/put-scalar-node";
            store
                .put(
                    key,
                    bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                    None,
                )
                .await
                .unwrap();
            let state = crate::state::AppState::new(
                store.clone(),
                None,
                std::collections::HashMap::new(),
                "https://localhost:6443".into(),
            );

            let bad_body = serde_json::json!({
                "apiVersion": "storage.k8s.io/v1",
                "kind": "CSINode",
                "metadata": { "name": "put-scalar-node" },
                "status": bad_status
            });
            let result = put_resource_status(
                axum::extract::State(state),
                axum::extract::Path((
                    "storage.k8s.io".into(),
                    "v1".into(),
                    "csinodes".into(),
                    "put-scalar-node".into(),
                )),
                axum::Extension(test_user()),
                json_headers(),
                bytes::Bytes::from(serde_json::to_vec(&bad_body).unwrap()),
            )
            .await;

            let err = match result {
                Err(e) => e,
                Ok(_) => panic!(
                    "a non-object status ({bad_status}) via PUT must be rejected, not \
                     persisted — it would corrupt the object's schema and later crash any \
                     in-place status stamper"
                ),
            };
            assert_eq!(
                err.0,
                axum::http::StatusCode::BAD_REQUEST,
                "a non-object status via PUT must be rejected with 400, not 422 — upstream \
                 fails a whole-body PUT with a scalar status at decode time \
                 (transformDecodeError -> NewBadRequest), before schema validation ever \
                 runs: got {bad_status}"
            );

            let stored = store.get(key).await.unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
            assert_eq!(
                v["status"]["ready"], true,
                "the rejected PUT must not have been persisted — status must remain the \
                 original object for input {bad_status}"
            );
        }
    }

    /// A scalar status is rejected with a status code that depends on BOTH the write verb
    /// AND the resource kind — three cases, all exercised here so drift in any one of them
    /// fails this single test instead of three that could silently rot in lockstep:
    ///   - built-in PUT (`put_resource_status`): 400 — upstream's whole-body typed decode
    ///     fails before validation ever runs (`transformDecodeError` -> `NewBadRequest`).
    ///   - CR/CRD PUT (`replace_status_field_dynamic`, used by `put_cr_status` /
    ///     `put_crd_status`): 422 — a CR has no typed decode step to fail; the CRD's
    ///     structural-schema validation catches the scalar after decode succeeds, same as
    ///     PATCH.
    ///   - merge-PATCH, any resource (`patch_resource_status`): 422 — the JSON merge
    ///     itself succeeds, so rejection happens at the same post-merge validation point
    ///     PUT-on-a-CR uses.
    /// A fix that collapsed any two of these onto the same code (e.g. reverting the
    /// built-in PUT fix, or applying it to CR/CRD too) would pass single-case tests only
    /// if reverted in lockstep; pinning all three together here closes that gap.
    #[tokio::test]
    async fn put_and_merge_patch_diverge_on_scalar_status_code() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "verb-split-node" },
            "spec": { "drivers": [] },
            "status": { "ready": true }
        });
        let key = "/registry/storage.k8s.io/csinodes/verb-split-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "verb-split-node" },
            "status": "scalar"
        });
        let put_result = put_resource_status(
            axum::extract::State(state.clone()),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "verb-split-node".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        let put_err = put_result
            .err()
            .expect("scalar status PUT must be rejected");
        assert_eq!(
            put_err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "built-in PUT with a scalar status must be a decode-layer 400, matching \
             upstream's transformDecodeError -> NewBadRequest for a whole-body replace"
        );

        // Same scalar, same "PUT a whole status object" shape, but on a CR/CRD-shaped
        // write: `replace_status_field_dynamic` is what `put_cr_status`/`put_crd_status`
        // call instead of `replace_status_field`, precisely because a CR has no typed
        // decode step to fail at 400 — the CRD's structural-schema validation catches
        // the scalar post-decode, so PUT gets the same 422 PATCH does.
        let mut cr_current = serde_json::json!({
            "apiVersion": "example.io/v1",
            "kind": "Widget",
            "metadata": { "name": "verb-split-widget" },
            "status": { "ready": true }
        });
        let cr_err = replace_status_field_dynamic(&mut cr_current, &serde_json::json!("scalar"))
            .expect_err("scalar status on a CR/CRD PUT must be rejected");
        assert_eq!(
            cr_err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "CR/CRD PUT with a scalar status must stay a post-merge-shaped 422, not the \
             built-in's decode-layer 400 — a CR is unstructured JSON, so there is no typed \
             decode to fail"
        );

        let patch = serde_json::json!({"status": "scalar"});
        let patch_result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "verb-split-node".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        let patch_err = patch_result
            .err()
            .expect("scalar status merge-patch must be rejected");
        assert_eq!(
            patch_err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "merge-PATCH with a scalar status must stay a post-merge 422, matching \
             upstream's NewInvalid — the JSON merge itself succeeds before validation \
             catches the scalar, unlike PUT's earlier decode-layer failure"
        );
    }

    /// patch_resource_status returns 404 when cluster-scoped object does not exist.
    /// Controllers must receive an unambiguous error so they know the resource is gone.
    #[tokio::test]
    async fn patch_resource_status_returns_404_for_missing_resource() {
        let state = make_state();
        let patch = serde_json::json!({"status": {"phase": "Failed"}});
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "nonexistent".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 404 error"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// PATCH /status with dryRun=All must compute and return the would-be patched
    /// status object but never persist it — the guard sits at the same convergence
    /// point as reject_non_object_status (reached by every patch content-type), so
    /// this also proves that shared guard placement doesn't accidentally skip the
    /// dry-run check for merge-patch specifically.
    #[tokio::test]
    async fn patch_resource_status_dry_run_all_does_not_mutate_store() {
        use axum::body::to_bytes;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "dry-run-patch-node" },
            "spec": { "drivers": [] },
            "status": { "ready": false }
        });
        let key = "/registry/storage.k8s.io/csinodes/dry-run-patch-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut dry_run_headers = merge_patch_headers();
        dry_run_headers.insert(
            axum::http::HeaderName::from_static(crate::handlers::json_patch::DRY_RUN_HEADER),
            axum::http::HeaderValue::from_static("true"),
        );
        let patch = serde_json::json!({"status": {"ready": true}});
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "dry-run-patch-node".into(),
            )),
            axum::Extension(test_user()),
            dry_run_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        let resp = match result {
            Ok(r) => r.into_response(),
            Err(e) => {
                panic!("dry-run PATCH /status must still return a success response, got: {e:?}")
            }
        };
        let resp_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let resp_json: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(
            resp_json["status"]["ready"], true,
            "dry-run response must show the would-be status change"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["ready"], false,
            "dryRun=All must NOT persist the patched status — if this fails, \
             patch_resource_status's dry-run guard was removed and status.ready was \
             actually flipped to true in the store"
        );
    }

    /// get_namespaced_resource_status returns the stored object when it exists.
    /// Namespaced controllers (e.g. Deployment controller) read status via this path.
    #[tokio::test]
    async fn get_namespaced_resource_status_returns_stored_object() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "node-x", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node-x" }
        });
        store
            .put(
                "/registry/coordination.k8s.io/leases/kube-node-lease/node-x",
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let result = get_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "node-x".into(),
            )),
            Default::default(),
        )
        .await;
        let resp = match result {
            Ok(r) => r,
            Err(_) => panic!("get_namespaced_resource_status must succeed when object exists"),
        };
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    }

    /// get_namespaced_resource_status returns 404 when the object does not exist.
    #[tokio::test]
    async fn get_namespaced_resource_status_returns_404_for_missing() {
        let state = make_state();
        let result = get_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "nonexistent".into(),
            )),
            Default::default(),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 404 error"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// put_namespaced_resource_status updates only the status field for a registered resource.
    /// The spec must remain unchanged — status isolation is critical for controllers.
    #[tokio::test]
    async fn put_namespaced_resource_status_updates_status() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "node-y", "namespace": "kube-node-lease", "resourceVersion": "1" },
            "spec": { "holderIdentity": "node-y", "leaseDurationSeconds": 40 }
        });
        store
            .put(
                "/registry/coordination.k8s.io/leases/kube-node-lease/node-y",
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let put_body = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "node-y", "namespace": "kube-node-lease", "resourceVersion": "1" },
            "status": { "phase": "Active" }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "node-y".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "put_namespaced_resource_status must succeed"
        );
        let stored = store
            .get("/registry/coordination.k8s.io/leases/kube-node-lease/node-y")
            .await
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["status"]["phase"], "Active");
        assert_eq!(v["spec"]["holderIdentity"], "node-y");
    }

    /// put_namespaced_resource_status returns 404 when the object does not exist.
    #[tokio::test]
    async fn put_namespaced_resource_status_returns_404_for_missing() {
        let state = make_state();
        let body = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "missing", "namespace": "kube-node-lease" },
            "status": { "phase": "Active" }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "missing".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 404 error"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// PUT /status on a namespaced resource with dryRun=All must compute and return
    /// the would-be status object but never persist it — a Lease-holding kubelet
    /// probing dry-run (or a client that left dryRun set by mistake) must not
    /// actually flip the Lease's status in the store.
    #[tokio::test]
    async fn put_namespaced_resource_status_dry_run_all_does_not_mutate_store() {
        use axum::body::to_bytes;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "dry-run-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node-a" },
            "status": { "phase": "Active" }
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/dry-run-lease";
        let stored_rv = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut dry_run_headers = json_headers();
        dry_run_headers.insert(
            axum::http::HeaderName::from_static(crate::handlers::json_patch::DRY_RUN_HEADER),
            axum::http::HeaderValue::from_static("true"),
        );
        let body = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "dry-run-lease", "namespace": "kube-node-lease", "resourceVersion": stored_rv.to_string() },
            "status": { "phase": "Expired" }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "dry-run-lease".into(),
            )),
            None,
            dry_run_headers,
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let resp = match result {
            Ok(r) => r.into_response(),
            Err(e) => {
                panic!("dry-run PUT /status must still return a success response, got: {e:?}")
            }
        };
        let resp_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let resp_json: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(
            resp_json["status"]["phase"], "Expired",
            "dry-run response must show the would-be status change"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["phase"], "Active",
            "dryRun=All must NOT persist the status change — if this fails, \
             put_namespaced_resource_status's dry-run guard was removed and \
             status.phase was actually flipped to Expired in the store"
        );
    }

    /// Upstream's dry-run storage path still runs the update validation, so a status PUT
    /// without a resourceVersion on a kind that forbids unconditional updates is 422 with
    /// dryRun=All too — otherwise `kubectl --dry-run=server` would approve a write the real
    /// request rejects.
    #[tokio::test]
    async fn put_namespaced_resource_status_dry_run_without_resource_version_is_422() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "dry-run-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node-a" }
        });
        store
            .put(
                "/registry/coordination.k8s.io/leases/kube-node-lease/dry-run-lease",
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let mut dry_run_headers = json_headers();
        dry_run_headers.insert(
            axum::http::HeaderName::from_static(crate::handlers::json_patch::DRY_RUN_HEADER),
            axum::http::HeaderValue::from_static("true"),
        );
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "dry-run-lease".into(),
            )),
            None,
            dry_run_headers,
            bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("dryRun=All without resourceVersion must be rejected"),
        };
        assert_eq!(err.0, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// put_namespaced_resource_status with null status removes the status field.
    /// Same semantics as the cluster-scoped variant — controllers can clear status.
    #[tokio::test]
    async fn put_namespaced_resource_status_null_status_removes_field() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "node-z", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node-z" },
            "status": { "phase": "Active" }
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/node-z";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let null_body = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "node-z", "namespace": "kube-node-lease", "resourceVersion": "1" },
            "status": null
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "node-z".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&null_body).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "put with null status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert!(
            v.get("status").is_none(),
            "null status in PUT body must remove the status field"
        );
    }

    /// put_namespaced_resource_status with a scalar or array `status` body must be rejected
    /// with 400 (decode-layer, not post-merge validation), not persisted — same protection
    /// as the cluster-scoped handler above, on the namespaced route most real resources
    /// (Deployments, Leases, ...) actually use.
    #[tokio::test]
    async fn put_namespaced_resource_status_rejects_non_object_status() {
        for bad_status in [serde_json::json!("x"), serde_json::json!(["a", "b"])] {
            let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
            let lease = serde_json::json!({
                "apiVersion": "coordination.k8s.io/v1",
                "kind": "Lease",
                "metadata": { "name": "put-scalar-lease", "namespace": "kube-node-lease" },
                "spec": { "holderIdentity": "put-scalar-lease" },
                "status": { "phase": "Active" }
            });
            let key = "/registry/coordination.k8s.io/leases/kube-node-lease/put-scalar-lease";
            store
                .put(
                    key,
                    bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                    None,
                )
                .await
                .unwrap();
            let state = crate::state::AppState::new(
                store.clone(),
                None,
                std::collections::HashMap::new(),
                "https://localhost:6443".into(),
            );

            let bad_body = serde_json::json!({
                "apiVersion": "coordination.k8s.io/v1",
                "kind": "Lease",
                "metadata": { "name": "put-scalar-lease", "namespace": "kube-node-lease" },
                "status": bad_status
            });
            let result = put_namespaced_resource_status(
                axum::extract::State(state),
                axum::extract::Path((
                    "coordination.k8s.io".into(),
                    "v1".into(),
                    "kube-node-lease".into(),
                    "leases".into(),
                    "put-scalar-lease".into(),
                )),
                None,
                json_headers(),
                bytes::Bytes::from(serde_json::to_vec(&bad_body).unwrap()),
            )
            .await;

            let err = match result {
                Err(e) => e,
                Ok(_) => panic!(
                    "a non-object status ({bad_status}) via PUT must be rejected, not persisted"
                ),
            };
            assert_eq!(
                err.0,
                axum::http::StatusCode::BAD_REQUEST,
                "a non-object status via PUT must be rejected with 400, not 422 — upstream \
                 fails a whole-body PUT with a scalar status at decode time, before schema \
                 validation ever runs: got {bad_status}"
            );

            let stored = store.get(key).await.unwrap().unwrap();
            let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
            assert_eq!(
                v["status"]["phase"], "Active",
                "the rejected PUT must not have been persisted for input {bad_status}"
            );
        }
    }

    fn ct_headers(ct: &'static str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static(ct),
        );
        h
    }

    const NULL_PATCH_TYPES: [&str; 2] = [
        "application/merge-patch+json",
        "application/strategic-merge-patch+json",
    ];

    /// `status.<key>: null` on the /status subresource deletes the key for both patch flavours
    /// (cluster-scoped handler); storing the null leaves clients unable to tell it from unset.
    #[tokio::test]
    async fn patch_resource_status_null_deletes_key_and_status() {
        for ct in NULL_PATCH_TYPES {
            for (patch, expect_status_gone) in [
                (serde_json::json!({"status": {"phase": null}}), false),
                (serde_json::json!({"status": null}), true),
            ] {
                let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
                let key = "/registry/storage.k8s.io/csinodes/null-node";
                let csinode = serde_json::json!({
                    "apiVersion": "storage.k8s.io/v1", "kind": "CSINode",
                    "metadata": { "name": "null-node" },
                    "spec": { "drivers": [] },
                    "status": { "phase": "Bound" }
                });
                store
                    .put(
                        key,
                        bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                        None,
                    )
                    .await
                    .unwrap();
                let state = crate::state::AppState::new(
                    store.clone(),
                    None,
                    std::collections::HashMap::new(),
                    "https://localhost:6443".into(),
                );
                patch_resource_status(
                    axum::extract::State(state),
                    axum::extract::Path((
                        "storage.k8s.io".into(),
                        "v1".into(),
                        "csinodes".into(),
                        "null-node".into(),
                    )),
                    axum::Extension(test_user()),
                    ct_headers(ct),
                    bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
                )
                .await
                .unwrap_or_else(|e| panic!("{ct} {patch}: {e:?}"));
                let v: serde_json::Value =
                    serde_json::from_slice(&store.get(key).await.unwrap().unwrap().value).unwrap();
                if expect_status_gone {
                    assert!(
                        v.get("status").is_none(),
                        "{ct}: status: null stored as {v}"
                    );
                } else {
                    assert!(
                        v["status"].get("phase").is_none(),
                        "{ct}: status.phase: null must delete the key, got {v}"
                    );
                }
            }
        }
    }

    /// Same invariant on the namespaced /status handler.
    #[tokio::test]
    async fn patch_namespaced_resource_status_null_deletes_key_and_status() {
        for ct in NULL_PATCH_TYPES {
            for (patch, expect_status_gone) in [
                (serde_json::json!({"status": {"phase": null}}), false),
                (serde_json::json!({"status": null}), true),
            ] {
                let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
                let key = "/registry/coordination.k8s.io/leases/kube-node-lease/null-w";
                let lease = serde_json::json!({
                    "apiVersion": "coordination.k8s.io/v1", "kind": "Lease",
                    "metadata": { "name": "null-w", "namespace": "kube-node-lease" },
                    "spec": { "holderIdentity": "null-w" },
                    "status": { "phase": "Bound" }
                });
                store
                    .put(
                        key,
                        bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                        None,
                    )
                    .await
                    .unwrap();
                let state = crate::state::AppState::new(
                    store.clone(),
                    None,
                    std::collections::HashMap::new(),
                    "https://localhost:6443".into(),
                );
                patch_namespaced_resource_status(
                    axum::extract::State(state),
                    axum::extract::Path((
                        "coordination.k8s.io".into(),
                        "v1".into(),
                        "kube-node-lease".into(),
                        "leases".into(),
                        "null-w".into(),
                    )),
                    None,
                    ct_headers(ct),
                    bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
                )
                .await
                .unwrap_or_else(|e| panic!("{ct} {patch}: {e:?}"));
                let v: serde_json::Value =
                    serde_json::from_slice(&store.get(key).await.unwrap().unwrap().value).unwrap();
                if expect_status_gone {
                    assert!(
                        v.get("status").is_none(),
                        "{ct}: status: null stored as {v}"
                    );
                } else {
                    assert!(
                        v["status"].get("phase").is_none(),
                        "{ct}: status.phase: null must delete the key, got {v}"
                    );
                }
            }
        }
    }

    /// patch_namespaced_resource_status with merge-patch updates the status field.
    /// This is the primary path used by namespaced controllers to report status.
    #[tokio::test]
    async fn patch_namespaced_resource_status_with_merge_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "node-w", "namespace": "kube-node-lease", "resourceVersion": "1" },
            "spec": { "holderIdentity": "node-w" },
            "status": {}
        });
        store
            .put(
                "/registry/coordination.k8s.io/leases/kube-node-lease/node-w",
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let patch = serde_json::json!({"status": {"phase": "Bound"}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "node-w".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "patch_namespaced_resource_status must succeed"
        );
        let stored = store
            .get("/registry/coordination.k8s.io/leases/kube-node-lease/node-w")
            .await
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["status"]["phase"], "Bound");
        assert_eq!(v["spec"]["holderIdentity"], "node-w");
    }

    /// patch_resource_status with strategic-merge-patch applies the status portion only.
    #[tokio::test]
    async fn patch_resource_status_with_strategic_merge_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "smp-node" },
            "spec": { "drivers": [] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/smp-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut smp_headers = axum::http::HeaderMap::new();
        smp_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/strategic-merge-patch+json"),
        );
        let patch =
            serde_json::json!({"status": {"conditions": [{"type": "Ready", "status": "True"}]}});

        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "smp-node".into(),
            )),
            axum::Extension(test_user()),
            smp_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "strategic-merge-patch on status must succeed"
        );
    }

    /// patch_resource_status must accept a genuine multi-line YAML apply-patch+yaml body,
    /// not just a JSON body wearing the +yaml content-type.
    ///
    /// WHY this matters: `kubectl apply --server-side` against a /status subresource
    /// (e.g. e2e ApplyStatus()) sends real YAML block syntax. Before this fix,
    /// patch_resource_status had no is_ssa handling at all — every apply-patch+yaml body
    /// was parsed with serde_json::from_slice, which rejects YAML outright with "invalid
    /// patch JSON", so ApplyStatus() 400'd on every call.
    #[tokio::test]
    async fn patch_resource_status_accepts_real_yaml_apply_patch_body() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "ssa-node" },
            "spec": { "drivers": [] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/ssa-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut ssa_headers = axum::http::HeaderMap::new();
        ssa_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/apply-patch+yaml"),
        );
        // Genuine YAML block syntax — NOT JSON serialized to bytes.
        let yaml_body = b"status:\n  conditions:\n  - type: Ready\n    status: \"True\"\n".to_vec();

        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "ssa-node".into(),
            )),
            axum::Extension(test_user()),
            ssa_headers,
            bytes::Bytes::from(yaml_body),
        )
        .await;
        assert!(
            result.is_ok(),
            "apply-patch+yaml with a genuine YAML body on /status must succeed, not 400 \
             'invalid patch JSON': {:?}",
            result.err()
        );
    }

    /// patch_namespaced_resource_status with strategic-merge-patch.
    #[tokio::test]
    async fn patch_namespaced_resource_status_with_strategic_merge_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "smp-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "smp-lease" },
            "status": {}
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/smp-lease";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut smp_headers = axum::http::HeaderMap::new();
        smp_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/strategic-merge-patch+json"),
        );
        let patch = serde_json::json!({"status": {"conditions": [{"type": "Available", "status": "True"}]}});

        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "smp-lease".into(),
            )),
            None,
            smp_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "strategic-merge-patch on namespaced status must succeed"
        );
    }

    /// A status patch naming a different object must be a 400, like upstream's `checkName`
    /// on every subresource; silently restoring the name hides a client that is patching the
    /// wrong object (and fails the conformance expectation that the write is refused).
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_mismatched_name_and_namespace() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "id-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "id-lease" },
            "status": {}
        });
        store
            .put(
                "/registry/coordination.k8s.io/leases/kube-node-lease/id-lease",
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        for (patch, what) in [
            (
                serde_json::json!({"metadata": {"name": "other"}, "status": {}}),
                "name",
            ),
            (
                serde_json::json!({"metadata": {"namespace": "other"}, "status": {}}),
                "namespace",
            ),
            (
                serde_json::json!({"metadata": {"name": "id-lease", "namespace": "kube-node-lease"}, "status": {}}),
                "matching identity",
            ),
        ] {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/merge-patch+json"),
            );
            let result = patch_namespaced_resource_status(
                axum::extract::State(state.clone()),
                axum::extract::Path((
                    "coordination.k8s.io".into(),
                    "v1".into(),
                    "kube-node-lease".into(),
                    "leases".into(),
                    "id-lease".into(),
                )),
                None,
                headers,
                bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
            )
            .await;
            if what == "matching identity" {
                assert!(
                    result.is_ok(),
                    "a patch repeating the URL identity is legal"
                );
            } else {
                let err = result.err().unwrap_or_else(|| {
                    panic!("a status patch with a mismatched {what} must be rejected")
                });
                assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST, "{what}");
            }
        }
    }

    /// patch_namespaced_resource_status must accept a genuine multi-line YAML
    /// apply-patch+yaml body, not just a JSON body wearing the +yaml content-type.
    ///
    /// WHY this matters: same ApplyStatus() SSA gap as the cluster-scoped test above,
    /// but for namespaced resources (e.g. Deployment/status, which conformance also
    /// applies via SSA).
    #[tokio::test]
    async fn patch_namespaced_resource_status_accepts_real_yaml_apply_patch_body() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "ssa-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "ssa-lease" },
            "status": {}
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/ssa-lease";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut ssa_headers = axum::http::HeaderMap::new();
        ssa_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/apply-patch+yaml"),
        );
        // Genuine YAML block syntax — NOT JSON serialized to bytes.
        let yaml_body =
            b"status:\n  conditions:\n  - type: Available\n    status: \"True\"\n".to_vec();

        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "ssa-lease".into(),
            )),
            None,
            ssa_headers,
            bytes::Bytes::from(yaml_body),
        )
        .await;
        assert!(
            result.is_ok(),
            "apply-patch+yaml with a genuine YAML body on namespaced /status must succeed, \
             not 400 'invalid patch JSON': {:?}",
            result.err()
        );
    }

    async fn apply_deployment_status(
        state: &crate::state::AppState<SqliteStore>,
        manager: &str,
        yaml: &str,
    ) -> serde_json::Value {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/apply-patch+yaml"),
        );
        headers.insert(
            "x-u7s-field-manager",
            axum::http::HeaderValue::from_str(manager).unwrap(),
        );
        let resp = patch_namespaced_resource_status(
            axum::extract::State(state.clone()),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "web".into(),
            )),
            None,
            headers,
            bytes::Bytes::from(yaml.to_owned()),
        )
        .await
        .unwrap_or_else(|e| panic!("status apply must succeed: {e:?}"))
        .into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn managed_entry<'a>(
        obj: &'a serde_json::Value,
        manager: &str,
        subresource: Option<&str>,
    ) -> Option<&'a serde_json::Value> {
        obj["metadata"]["managedFields"]
            .as_array()?
            .iter()
            .find(|e| {
                e["manager"] == manager
                    && e["operation"] == "Apply"
                    && e["subresource"].as_str() == subresource
            })
    }

    /// An apply to /status must be recorded as `{operation: Apply, subresource: status}` and
    /// dropping a status field from the next status apply must delete only that field.
    /// Before, the write was recorded as an Update, so `kubectl apply --server-side
    /// --subresource=status` never owned what it applied and later applies could not
    /// remove fields it had dropped.
    #[tokio::test]
    async fn status_apply_records_subresource_scoped_apply_manager_and_removes_only_its_own_dropped_fields(
    ) {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deployment = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "web", "namespace": "default",
                "managedFields": [{
                    "manager": "applier", "operation": "Apply", "apiVersion": "apps/v1",
                    "time": "2026-01-01T00:00:00Z", "fieldsType": "FieldsV1",
                    "fieldsV1": {"f:spec": {"f:replicas": {}}}
                }]
            },
            "spec": { "replicas": 3 },
            "status": { "replicas": 3 }
        });
        store
            .put(
                "/registry/apps/deployments/default/web",
                bytes::Bytes::from(serde_json::to_vec(&deployment).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let after_first = apply_deployment_status(
            &state,
            "applier",
            "status:\n  readyReplicas: 1\n  availableReplicas: 1\n",
        )
        .await;
        let status_entry = managed_entry(&after_first, "applier", Some("status"))
            .expect("a status apply must record an Apply manager scoped to the status subresource");
        assert_eq!(
            status_entry["fieldsV1"]["f:status"]["f:readyReplicas"],
            serde_json::json!({}),
            "the applied status field must be owned by the status-scoped manager"
        );
        assert_eq!(
            managed_entry(&after_first, "applier", None).unwrap()["fieldsV1"],
            serde_json::json!({"f:spec": {"f:replicas": {}}}),
            "the main-resource Apply entry must be untouched by a status apply"
        );

        let after_second =
            apply_deployment_status(&state, "applier", "status:\n  availableReplicas: 0\n").await;
        assert!(
            after_second["status"].get("readyReplicas").is_none(),
            "a field the status-scoped applier stopped applying must be removed: {after_second}"
        );
        assert_eq!(after_second["status"]["availableReplicas"], 0);
        assert_eq!(
            after_second["status"]["replicas"], 3,
            "status fields the applier never owned must survive its apply"
        );
        assert_eq!(
            after_second["spec"]["replicas"], 3,
            "a status apply must not touch main-resource fields"
        );
    }

    async fn deployment_status_apply(
        state: &crate::state::AppState<SqliteStore>,
        manager: &str,
        force: bool,
        yaml: String,
    ) -> Result<serde_json::Value, crate::status::StatusError> {
        let resp = patch_namespaced_resource_status(
            axum::extract::State(state.clone()),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "web".into(),
            )),
            None,
            crate::handlers::test_support::apply_headers(manager, force),
            bytes::Bytes::from(yaml),
        )
        .await?
        .into_response();
        Ok(crate::handlers::test_support::response_json(resp).await)
    }

    /// kubectl/controllers that apply status over a field the kubelet-style Update writers
    /// own must be told (409) rather than silently stealing it, unless they force.
    #[tokio::test]
    async fn namespaced_status_apply_over_update_owner_conflicts_without_force() {
        use crate::handlers::test_support::{
            assert_status_apply_conflicts_without_force, update_entry,
        };
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deployment = serde_json::json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {
                "name": "web", "namespace": "default",
                "managedFields": [update_entry(
                    "deployment-controller", "apps/v1", Some("status"),
                    serde_json::json!({"f:status": {"f:readyReplicas": {}}}),
                )]
            },
            "spec": { "replicas": 3 },
            "status": { "replicas": 3, "readyReplicas": 1 }
        });
        store
            .put(
                "/registry/apps/deployments/default/web",
                bytes::Bytes::from(serde_json::to_vec(&deployment).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        assert_status_apply_conflicts_without_force(
            |m, f, y| deployment_status_apply(&state, m, f, y),
            "status:\n  replicas: 3\n  readyReplicas: 2\n",
            "readyReplicas",
        )
        .await;
    }

    async fn seeded_deployment_state() -> crate::state::AppState<SqliteStore> {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deployment = serde_json::json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {
                "name": "web", "namespace": "default",
                "labels": {"app": "web"}
            },
            "spec": { "replicas": 3 },
            "status": { "replicas": 3 }
        });
        store
            .put(
                "/registry/apps/deployments/default/web",
                bytes::Bytes::from(serde_json::to_vec(&deployment).unwrap()),
                None,
            )
            .await
            .unwrap();
        crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        )
    }

    /// Upstream's deployment status strategy resets `spec` and `metadata.labels` only, so a
    /// status apply lands the annotation it carries and owns it (a later apply can delete
    /// it), while the spec and label changes in the same body are dropped. Before, the
    /// annotation landed under no manager at all.
    #[tokio::test]
    async fn deployment_status_apply_lands_and_owns_annotations_but_drops_spec_and_labels() {
        let state = seeded_deployment_state().await;
        let out = deployment_status_apply(
            &state,
            "ctrl",
            false,
            "metadata:\n  annotations:\n    deployment.kubernetes.io/revision: \"2\"\n  labels:\n    app: hijacked\nspec:\n  replicas: 9\nstatus:\n  replicas: 3\n  readyReplicas: 1\n".into(),
        )
        .await
        .unwrap_or_else(|e| panic!("status apply must succeed: {e:?}"));
        assert_eq!(
            out["spec"]["replicas"], 3,
            "status apply must not change spec"
        );
        assert_eq!(
            out["metadata"]["labels"]["app"], "web",
            "status apply must not change labels"
        );
        assert_eq!(
            out["metadata"]["annotations"]["deployment.kubernetes.io/revision"],
            "2"
        );
        let entry =
            crate::handlers::test_support::managed_entry(&out, "ctrl", "Apply", Some("status"))
                .expect("status-scoped entry");
        let owned = &entry["fieldsV1"];
        assert!(
            owned["f:metadata"]["f:annotations"]["f:deployment.kubernetes.io/revision"].is_object(),
            "the annotation a status apply writes must be owned: {owned}"
        );
        assert!(
            owned["f:metadata"].get("f:labels").is_none() && owned.get("f:spec").is_none(),
            "reset fields must never be owned: {owned}"
        );

        let out = deployment_status_apply(
            &state,
            "ctrl",
            false,
            "status:\n  replicas: 3\n  readyReplicas: 1\n".into(),
        )
        .await
        .unwrap();
        assert!(
            out["metadata"].get("annotations").is_none(),
            "an owned annotation the applier stops sending must be removed: {out}"
        );
    }

    /// The per-kind reset table mirrors upstream release-1.37 `GetResetFields`: a status apply
    /// owns exactly status + non-reset metadata, so this is what every `*/status` site builds.
    #[test]
    fn status_write_fields_drop_exactly_what_upstream_resets() {
        let patch = serde_json::json!({
            "spec": {"x": 1},
            "metadata": {
                "name": "n", "labels": {"l": "1"}, "annotations": {"a": "1"},
                "ownerReferences": [{"name": "o"}], "deletionTimestamp": "t"
            },
            "status": {"conditions": [{"type": "T"}], "certificate": "c", "phase": "p"}
        });
        let fields = |kind: Option<&str>, sub: &str| status_write_fields(&patch, kind, sub);

        let pod = fields(Some("Pod"), "status");
        assert_eq!(
            pod["metadata"],
            serde_json::json!({"annotations": {"a": "1"}, "labels": {"l": "1"}}),
            "pods/status resets ownerReferences and deletionTimestamp only: {pod}"
        );
        assert_eq!(
            fields(Some("Node"), "status")["metadata"],
            serde_json::json!({"annotations": {"a": "1"}, "labels": {"l": "1"}, "ownerReferences": [{"name": "o"}]}),
            "kubelet publishes Node labels through nodes/status, so they stay in"
        );
        assert!(
            fields(None, "status").get("metadata").is_none()
                && fields(None, "status").get("spec").is_none(),
            "a custom resource's /status resets all of metadata and spec"
        );
        let csr = fields(Some("CertificateSigningRequest"), "status");
        assert!(
            csr["status"].get("conditions").is_none() && csr["status"]["certificate"] == "c",
            "csr /status resets status.conditions only: {csr}"
        );
        let approval = fields(Some("CertificateSigningRequest"), "approval");
        assert!(
            approval["status"].get("certificate").is_none()
                && approval["status"]["conditions"].is_array(),
            "csr /approval resets status.certificate only: {approval}"
        );
        for kind in [
            "StatefulSet",
            "DaemonSet",
            "ReplicaSet",
            "Job",
            "CronJob",
            "ReplicationController",
            "Namespace",
            "CustomResourceDefinition",
            "PersistentVolume",
            "PersistentVolumeClaim",
            "Service",
            "Ingress",
            "HorizontalPodAutoscaler",
            "PodDisruptionBudget",
            "ResourceQuota",
        ] {
            let f = fields(Some(kind), "status");
            assert!(f.get("spec").is_none(), "{kind} /status resets spec");
            assert_eq!(
                f["metadata"],
                serde_json::json!({"annotations": {"a": "1"}, "labels": {"l": "1"}, "ownerReferences": [{"name": "o"}]}),
                "{kind} /status leaves metadata alone, labels included"
            );
            assert_eq!(f["status"], patch["status"], "{kind} status is taken whole");
        }
        for kind in [
            "APIService",
            "FlowSchema",
            "PriorityLevelConfiguration",
            "PodCertificateRequest",
            "ResourceClaim",
            "DeviceTaintRule",
            "ServiceCIDR",
            "StorageVersionMigration",
            "ValidatingAdmissionPolicy",
            "VolumeAttachment",
        ] {
            let f = fields(Some(kind), "status");
            assert!(
                f.get("spec").is_none() && f.get("metadata").is_none(),
                "{kind} /status resets spec and all of metadata, as upstream: {f}"
            );
            assert_eq!(f["status"], patch["status"], "{kind} status is taken whole");
        }
        assert!(
            fields(Some("Deployment"), "status")["metadata"]
                .get("labels")
                .is_none(),
            "only Deployment's status strategy resets labels"
        );
    }

    /// Upstream's `csrStrategy.GetResetFields` resets `spec` and `status` on the main
    /// resource, so an apply of the main resource owns neither.
    #[test]
    fn csr_main_resource_apply_owns_neither_spec_nor_status() {
        let body = serde_json::json!({
            "metadata": {"name": "c"},
            "spec": {"request": "x", "signerName": "s"},
            "status": {"certificate": "c"}
        });
        let owned =
            crate::field_manager::applied_fields(&body, Some("CertificateSigningRequest"), true);
        assert!(
            owned.get("spec").is_none() && owned.get("status").is_none(),
            "CSR main strategy resets spec and status: {owned}"
        );
        let other = crate::field_manager::applied_fields(&body, Some("Service"), true);
        assert!(
            other.get("spec").is_some() && other.get("status").is_none(),
            "other kinds reset status only: {other}"
        );
    }

    /// Cluster-scoped `*/status` (PersistentVolume here) has its own handler: it must scope
    /// the applier to `status` and prune fields it stops applying, like the namespaced one.
    #[tokio::test]
    async fn cluster_scoped_status_apply_is_scoped_and_prunes() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let pv = serde_json::json!({
            "apiVersion": "v1", "kind": "PersistentVolume",
            "metadata": { "name": "pv1" },
            "spec": { "capacity": { "storage": "1Gi" } },
            "status": { "phase": "Available" }
        });
        store
            .put(
                &group_object_key("", "persistentvolumes", None, "pv1"),
                bytes::Bytes::from(serde_json::to_vec(&pv).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let apply = |m: &'static str, f: bool, y: String| {
            let state = state.clone();
            async move {
                let resp = patch_resource_status(
                    axum::extract::State(state),
                    axum::extract::Path((
                        "".into(),
                        "v1".into(),
                        "persistentvolumes".into(),
                        "pv1".into(),
                    )),
                    axum::Extension(UserInfo::default()),
                    crate::handlers::test_support::apply_headers(m, f),
                    bytes::Bytes::from(y),
                )
                .await?
                .into_response();
                Ok::<_, crate::status::StatusError>(
                    crate::handlers::test_support::response_json(resp).await,
                )
            }
        };
        let (_, second) = crate::handlers::test_support::assert_status_apply_is_scoped_and_prunes(
            apply,
            "status:\n  message: first\n",
            "status:\n  reason: second\n",
        )
        .await;
        assert!(
            second["status"].get("message").is_none(),
            "a field the applier stopped applying must be removed: {second}"
        );
        assert_eq!(second["status"]["reason"], "second");
        assert_eq!(
            second["status"]["phase"], "Available",
            "status the applier never owned must survive"
        );
    }

    /// patch_namespaced_resource_status returns 404 when the object does not exist.
    #[tokio::test]
    async fn patch_namespaced_resource_status_returns_404_for_missing() {
        let state = make_state();
        let patch = serde_json::json!({"status": {"phase": "Failed"}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "nonexistent".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 404 error"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
    }

    /// PATCH /status on a namespaced resource with dryRun=All must compute and
    /// return the would-be patched status object but never persist it.
    #[tokio::test]
    async fn patch_namespaced_resource_status_dry_run_all_does_not_mutate_store() {
        use axum::body::to_bytes;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "dry-run-patch-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "node-b" },
            "status": { "phase": "Active" }
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/dry-run-patch-lease";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut dry_run_headers = merge_patch_headers();
        dry_run_headers.insert(
            axum::http::HeaderName::from_static(crate::handlers::json_patch::DRY_RUN_HEADER),
            axum::http::HeaderValue::from_static("true"),
        );
        let patch = serde_json::json!({"status": {"phase": "Expired"}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "dry-run-patch-lease".into(),
            )),
            None,
            dry_run_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        let resp = match result {
            Ok(r) => r.into_response(),
            Err(e) => {
                panic!("dry-run PATCH /status must still return a success response, got: {e:?}")
            }
        };
        let resp_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let resp_json: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
        assert_eq!(
            resp_json["status"]["phase"], "Expired",
            "dry-run response must show the would-be status change"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["phase"], "Active",
            "dryRun=All must NOT persist the patched status — if this fails, \
             patch_namespaced_resource_status's dry-run guard was removed and \
             status.phase was actually flipped to Expired in the store"
        );
    }

    async fn put_node_status(
        store: &Arc<SqliteStore>,
        body: serde_json::Value,
    ) -> Result<(), crate::status::StatusError> {
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        put_resource_status(
            axum::extract::State(state),
            axum::extract::Path(("".into(), "v1".into(), "nodes".into(), "n1".into())),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await
        .map(|_| ())
    }

    async fn seed_node(store: &Arc<SqliteStore>) -> u64 {
        let key = "/registry/nodes/n1";
        let ns = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": { "name": "n1" }
        });
        store
            .put(key, bytes::Bytes::from(ns.to_string()), None)
            .await
            .unwrap();
        store.get(key).await.unwrap().unwrap().revision
    }

    /// Upstream's store Update returns the resourceVersion 409 before the strategy validates, so
    /// a client retrying on conflict must see 409 even when its body is also invalid.
    #[tokio::test]
    async fn put_status_stale_resource_version_is_409_before_validation_422() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let rev = seed_node(&store).await;
        let bad = |rv: String| {
            serde_json::json!({
                "metadata": { "name": "n1", "resourceVersion": rv },
                "status": { "capacity": { "cpu": "-1" } }
            })
        };
        let err = put_node_status(&store, bad((rev + 7).to_string()))
            .await
            .expect_err("stale pin with invalid status must fail");
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "a stale resourceVersion must be 409 even when the status is invalid"
        );
        let err = put_node_status(&store, bad(rev.to_string()))
            .await
            .expect_err("current pin with invalid status must fail");
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "a current resourceVersion still reaches validation"
        );
        let err = put_node_status(&store, bad(String::new()))
            .await
            .expect_err("unpinned invalid status must fail");
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "an empty body resourceVersion is an unconditional write that reaches validation"
        );
    }

    /// Upstream's `checkName` compares the body name to the URL, so an omitted name is a 400.
    #[tokio::test]
    async fn put_status_omitted_name_is_400() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        seed_node(&store).await;
        let err = put_node_status(&store, serde_json::json!({ "metadata": {}, "status": {} }))
            .await
            .expect_err("omitted metadata.name must fail");
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "an omitted name must not slip past the URL-name check"
        );
    }

    /// Upstream clears a body namespace on a cluster-scoped PUT instead of rejecting it, so a
    /// client sending the field is not broken.
    #[tokio::test]
    async fn put_status_cluster_scoped_body_namespace_is_cleared_not_rejected() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        seed_node(&store).await;
        put_node_status(
            &store,
            serde_json::json!({
                "metadata": { "name": "n1", "namespace": "default" },
                "status": {}
            }),
        )
        .await
        .expect("cluster-scoped PUT with a body namespace must be accepted");
        let stored = store.get("/registry/nodes/n1").await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert!(
            v["metadata"]["namespace"].is_null(),
            "the body namespace must not be persisted on a cluster-scoped object: {v}"
        );
    }

    /// put_resource_status replaces only the status field, leaving spec untouched.
    /// Status subresource isolation is required so that controllers cannot accidentally
    /// overwrite spec data when updating status (and vice versa).
    #[tokio::test]
    async fn put_resource_status_replaces_status_only() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Seed a CSINode in the store.
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "worker-1", "resourceVersion": "1" },
            "spec": { "drivers": [{"name": "csi.io", "nodeID": "worker-1"}] }
        });
        let key = "/registry/storage.k8s.io/csinodes/worker-1";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        let put_body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "worker-1", "resourceVersion": store.get(key).await.unwrap().unwrap().revision.to_string() },
            "status": { "allocatable": {"count": 10} }
        });

        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "worker-1".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;

        assert!(result.is_ok(), "put_resource_status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["status"]["allocatable"]["count"], 10);
        assert_eq!(v["spec"]["drivers"][0]["name"], "csi.io");
    }

    /// patch_resource_status with merge-patch updates only the status sub-field.
    #[tokio::test]
    async fn patch_resource_status_merge_patch_updates_status() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "worker-2", "resourceVersion": "1" },
            "spec": { "drivers": [{"name": "csi.io", "nodeID": "worker-2"}] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/worker-2";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        let patch = serde_json::json!({"status": {"phase": "Ready"}});
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/merge-patch+json"),
        );

        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "worker-2".into(),
            )),
            axum::Extension(test_user()),
            headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        assert!(result.is_ok(), "patch_resource_status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["status"]["phase"], "Ready");
        assert_eq!(v["spec"]["drivers"][0]["name"], "csi.io");
    }

    /// patch_resource_status with a merge-patch body `{"status":"x"}` must be rejected with
    /// 422, not persisted.
    ///
    /// WHY this matters: `status` is a message/object type for every Kubernetes resource.
    /// `merge_patch` (RFC 7396) legitimately replaces the whole target with the patch value
    /// whenever the patch is not itself an object, so without this check a scalar `status`
    /// would silently overwrite the object's status field. That corrupts the stored object's
    /// own schema AND panics `apply_delete_policy`'s in-place `status["phase"] = ...` stamp on
    /// the next DELETE of this object — crashing the apiserver for every other request in
    /// flight, not just failing this one write.
    #[tokio::test]
    async fn patch_resource_status_rejects_scalar_status_merge_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "scalar-status-node", "resourceVersion": "1" },
            "spec": { "drivers": [] },
            "status": { "phase": "Ready" }
        });
        let key = "/registry/storage.k8s.io/csinodes/scalar-status-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        let patch = serde_json::json!({"status": "x"});
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "scalar-status-node".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "a scalar status merge-patch must be rejected, not accepted — it would \
                 corrupt the object's schema and later crash apply_delete_policy on DELETE"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "a scalar status must be rejected with 422, matching upstream schema validation"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["phase"], "Ready",
            "the rejected patch must not have been persisted — status must remain the \
             original object"
        );
    }

    /// `validate_status_json_patch_paths` explicitly permits a JSON Patch op whose path is
    /// exactly `/status` (a whole-status replace, not a sub-field), so a
    /// `[{"op":"replace","path":"/status","value":"x"}]` body must be rejected the same way
    /// the merge-patch equivalent above is — same corrupted-schema-then-apiserver-panic
    /// outcome, just reached via a different content-type. This is the gap two prior review
    /// rounds each closed for the merge/strategic-merge branch but left open here.
    #[tokio::test]
    async fn patch_resource_status_rejects_scalar_status_json_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "scalar-status-jp-node", "resourceVersion": "1" },
            "spec": { "drivers": [] },
            "status": { "phase": "Ready" }
        });
        let key = "/registry/storage.k8s.io/csinodes/scalar-status-jp-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        let mut jp_headers = axum::http::HeaderMap::new();
        jp_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json-patch+json"),
        );
        let patch = serde_json::json!([{"op": "replace", "path": "/status", "value": "x"}]);
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "scalar-status-jp-node".into(),
            )),
            axum::Extension(test_user()),
            jp_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "a JSON Patch replacing /status with a scalar must be rejected, not \
                 accepted — it would corrupt the object's schema and later crash \
                 apply_delete_policy on DELETE"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "a scalar status must be rejected with 422, matching the merge-patch behavior"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["phase"], "Ready",
            "the rejected patch must not have been persisted — status must remain the \
             original object"
        );
    }

    /// patch_resource_status with a merge-patch body `{"status": null}` must be ACCEPTED,
    /// not 422'd. `null` is RFC 7396's own field-deletion syntax, not an invalid scalar —
    /// a controller clearing status entirely via /status is legitimate traffic that must
    /// not be confused with the scalar-status attack the 422 check above exists to reject.
    #[tokio::test]
    async fn patch_resource_status_accepts_null_status_as_field_deletion() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "null-status-node", "resourceVersion": "1" },
            "spec": { "drivers": [] },
            "status": { "phase": "Ready" }
        });
        let key = "/registry/storage.k8s.io/csinodes/null-status-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        let patch = serde_json::json!({"status": null});
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "null-status-node".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        assert!(
            result.is_ok(),
            "a null status merge-patch is RFC 7396 field deletion, not a 422: {:?}",
            result.err()
        );
    }

    /// patch_namespaced_resource_status with a merge-patch body `{"status":"x"}` must be
    /// rejected with 422, not persisted — same protection as the cluster-scoped handler above,
    /// exercised on the namespaced route since most real resources (Deployments, Leases, etc.)
    /// are namespaced.
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_scalar_status_merge_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "scalar-status-lease", "namespace": "kube-node-lease", "resourceVersion": "1" },
            "spec": { "holderIdentity": "scalar-status-lease" },
            "status": { "phase": "Active" }
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/scalar-status-lease";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();

        let patch = serde_json::json!({"status": "x"});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "scalar-status-lease".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a scalar status merge-patch must be rejected, not accepted"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "a scalar status must be rejected with 422, matching upstream schema validation"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["phase"], "Active",
            "the rejected patch must not have been persisted — status must remain the \
             original object"
        );
    }

    /// patch_namespaced_resource_status with a JSON Patch body
    /// `[{"op":"replace","path":"/status","value":"x"}]` must be rejected too — same
    /// `validate_status_json_patch_paths` whole-`/status`-replace gap as the cluster-scoped
    /// handler, exercised on the namespaced route.
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_scalar_status_json_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "scalar-status-jp-lease", "namespace": "kube-node-lease", "resourceVersion": "1" },
            "spec": { "holderIdentity": "scalar-status-jp-lease" },
            "status": { "phase": "Active" }
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/scalar-status-jp-lease";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();

        let mut jp_headers = axum::http::HeaderMap::new();
        jp_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json-patch+json"),
        );
        let patch = serde_json::json!([{"op": "replace", "path": "/status", "value": "x"}]);
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "scalar-status-jp-lease".into(),
            )),
            None,
            jp_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "a JSON Patch replacing /status with a scalar must be rejected, not accepted"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "a scalar status must be rejected with 422, matching the merge-patch behavior"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["phase"], "Active",
            "the rejected patch must not have been persisted — status must remain the \
             original object"
        );
    }

    /// patch_resource_status with JSON Patch (`application/json-patch+json`) applies operations
    /// on the full document. JSON Patch addresses the /status prefix explicitly.
    #[tokio::test]
    async fn patch_resource_status_with_json_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "jp-node" },
            "spec": { "drivers": [] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/jp-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut jp_headers = axum::http::HeaderMap::new();
        jp_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json-patch+json"),
        );
        let patch = serde_json::json!([
            {"op": "add", "path": "/status/ready", "value": true}
        ]);

        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "jp-node".into(),
            )),
            axum::Extension(test_user()),
            jp_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "JSON patch on status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["status"]["ready"], true);
    }

    /// patch_namespaced_resource_status with JSON Patch applies operations on the full document.
    #[tokio::test]
    async fn patch_namespaced_resource_status_with_json_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let lease = serde_json::json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": "jp-lease", "namespace": "kube-node-lease" },
            "spec": { "holderIdentity": "jp-lease" },
            "status": {}
        });
        let key = "/registry/coordination.k8s.io/leases/kube-node-lease/jp-lease";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&lease).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let mut jp_headers = axum::http::HeaderMap::new();
        jp_headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json-patch+json"),
        );
        let patch = serde_json::json!([
            {"op": "add", "path": "/status/phase", "value": "Bound"}
        ]);

        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "coordination.k8s.io".into(),
                "v1".into(),
                "kube-node-lease".into(),
                "leases".into(),
                "jp-lease".into(),
            )),
            None,
            jp_headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "JSON patch on namespaced status must succeed"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["status"]["phase"], "Bound");
    }

    // OCC is enforced by SqliteStore::put's CAS; tested in crates/store/src/lib.rs.

    /// put_namespaced_resource_status uses the CR fallback key when the group is not
    /// in the static resource registry. This allows CRD-backed controllers (e.g. cert-manager)
    /// to update status on their custom resources via the same /status route as built-in types.
    #[tokio::test]
    async fn put_namespaced_resource_status_uses_cr_fallback_key_for_unknown_group() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        // Store a CR under the CR fallback key path.
        // "certificates.cert-manager.io" is not in the static registry, so the handler
        // must fall back to /registry/cr/<group>/<plural>/<ns>/<name> (version-independent —
        // see cr_store_key).
        let cert = serde_json::json!({
            "apiVersion": "cert-manager.io/v1",
            "kind": "Certificate",
            "metadata": { "name": "my-cert", "namespace": "default" },
            "spec": { "secretName": "my-tls" }
        });
        let cr_key = "/registry/cr/cert-manager.io/certificates/default/my-cert";
        store
            .put(
                cr_key,
                bytes::Bytes::from(serde_json::to_vec(&cert).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        crate::handlers::test_support::install_namespaced_crd(
            &state,
            "cert-manager.io",
            "v1",
            "certificates",
            "Certificate",
        )
        .await;

        let put_body = serde_json::json!({
            "apiVersion": "cert-manager.io/v1",
            "kind": "Certificate",
            "metadata": { "name": "my-cert", "namespace": "default", "resourceVersion": "1" },
            "status": { "conditions": [{"type": "Ready", "status": "True"}] }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "cert-manager.io".into(),
                "v1".into(),
                "default".into(),
                "certificates".into(),
                "my-cert".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "put_namespaced_resource_status must succeed via CR fallback key for unknown group"
        );

        let stored = store.get(cr_key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["conditions"][0]["type"], "Ready",
            "status must be updated via CR fallback key"
        );
        // spec must be unchanged — status subresource isolation applies to CRs too
        assert_eq!(
            v["spec"]["secretName"], "my-tls",
            "spec must not be modified"
        );
    }

    /// patch_namespaced_resource_status uses the CR fallback key when the group is not
    /// in the static resource registry. Controllers that manage custom resources must be
    /// able to patch status via the same /status route used for built-in resources.
    #[tokio::test]
    async fn patch_namespaced_resource_status_uses_cr_fallback_key_for_unknown_group() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let cert = serde_json::json!({
            "apiVersion": "cert-manager.io/v1",
            "kind": "Certificate",
            "metadata": { "name": "patch-cert", "namespace": "default" },
            "spec": { "secretName": "patch-tls" },
            "status": {}
        });
        let cr_key = "/registry/cr/cert-manager.io/certificates/default/patch-cert";
        store
            .put(
                cr_key,
                bytes::Bytes::from(serde_json::to_vec(&cert).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        crate::handlers::test_support::install_namespaced_crd(
            &state,
            "cert-manager.io",
            "v1",
            "certificates",
            "Certificate",
        )
        .await;

        let patch =
            serde_json::json!({"status": {"conditions": [{"type": "Issued", "status": "True"}]}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "cert-manager.io".into(),
                "v1".into(),
                "default".into(),
                "certificates".into(),
                "patch-cert".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "patch_namespaced_resource_status must succeed via CR fallback key for unknown group"
        );

        let stored = store.get(cr_key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["conditions"][0]["type"], "Issued",
            "status must be patched via CR fallback key"
        );
        assert_eq!(
            v["spec"]["secretName"], "patch-tls",
            "spec must not be modified by status patch"
        );
    }

    /// put_resource_status returns 400 when the name parameter is empty.
    /// validate_name runs before any store access, so an empty name is rejected
    /// before touching the database — this prevents path-traversal store key attacks.
    #[tokio::test]
    async fn put_resource_status_rejects_empty_name() {
        let state = make_state();
        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "" },
            "status": { "ready": true }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "".into(), // empty name
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 400 for empty name"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "empty name must return 400, not reach the store"
        );
    }

    /// Regression test: PATCH resourcequotas/status updates status.used
    /// but must not touch spec.hard.
    ///
    /// The KCM's resourcequota controller patches this endpoint to record how many objects
    /// have been created against each quota. If the patch clobbers spec.hard, the quota's
    /// hard limits are lost and subsequent enforcement checks will allow unlimited creates.
    #[tokio::test]
    async fn patch_resourcequota_status_updates_used_not_spec() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let quota = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "compute-quota", "namespace": "default", "resourceVersion": "1" },
            "spec": { "hard": { "pods": "10", "services": "5" } },
            "status": { "hard": { "pods": "10", "services": "5" }, "used": { "pods": "0", "services": "0" } }
        });
        let key = "/registry/resourcequotas/default/compute-quota";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&quota).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // KCM quota controller patches status.used after a pod is created.
        let patch = serde_json::json!({
            "status": {
                "hard": { "pods": "10", "services": "5" },
                "used": { "pods": "1", "services": "0" }
            }
        });
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "compute-quota".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "PATCH resourcequotas/status must succeed so KCM quota controller can update used counts"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();

        assert_eq!(
            v["status"]["used"]["pods"], "1",
            "status.used.pods must be updated to 1 after KCM patches it — \
             if not, kubectl describe quota shows stale counts and conformance polls forever"
        );
        assert_eq!(
            v["spec"]["hard"]["pods"], "10",
            "spec.hard must not be modified by a PATCH to /status — \
             status subresource isolation prevents controllers from accidentally overwriting limits"
        );
        assert_eq!(
            v["spec"]["hard"]["services"], "5",
            "spec.hard.services must survive a PATCH to /status"
        );
    }

    // ---------------------------------------------------------------------------
    // status_dispatch coverage matrix: ResourceQuota PUT/merge-PATCH/JSON-Patch/
    // strategic-merge-PATCH scalar status, an object-shaped-but-wrong-typed-field
    // status, and a valid round-trip proving flatten-rest lossless-passthrough at the
    // handler level (not just status_dispatch.rs's own unit tests). Mirrors the
    // {CSR, APIService} matrix in cr.rs from Phase 1.
    // ---------------------------------------------------------------------------

    async fn seed_quota(state: &crate::state::AppState, name: &str, status: serde_json::Value) {
        let quota = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": name, "namespace": "default" },
            "spec": { "hard": { "pods": "10" } },
            "status": status
        });
        state
            .store
            .put(
                &format!("/registry/resourcequotas/default/{name}"),
                bytes::Bytes::from(serde_json::to_vec(&quota).unwrap()),
                None,
            )
            .await
            .unwrap();
    }

    /// ResourceQuota PUT with a scalar status must be 400 (typed decode failure) — the
    /// same code CSR/APIService got in Phase 1, now generalized through the shared
    /// convergence point in `put_namespaced_resource_status` instead of a per-kind handler.
    #[tokio::test]
    async fn put_namespaced_resource_status_rejects_scalar_status_on_resourcequota_via_typed_dispatch(
    ) {
        let state = make_state();
        seed_quota(&state, "put-scalar-quota", serde_json::json!({"hard": {}})).await;

        let body = serde_json::json!({
            "apiVersion": "v1", "kind": "ResourceQuota",
            "metadata": { "name": "put-scalar-quota", "namespace": "default" },
            "status": "oops"
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "put-scalar-quota".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a scalar status PUT on ResourceQuota must be rejected, not persisted"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "ResourceQuota is a status_dispatch-registered built-in, so PUT scalar status \
             fails at typed decode (400), same as CSR/APIService"
        );
    }

    /// ResourceQuota merge-PATCH with a scalar status must stay 422 (not flip to 400): only
    /// PUT's whole-body decode failure is 400 upstream; PATCH's is post-merge validation.
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_scalar_status_merge_patch_on_resourcequota_via_typed_dispatch(
    ) {
        let state = make_state();
        seed_quota(
            &state,
            "merge-scalar-quota",
            serde_json::json!({"hard": {"pods": "10"}}),
        )
        .await;

        let patch = serde_json::json!({"status": "oops"});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "merge-scalar-quota".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "a scalar status merge-patch on ResourceQuota must be rejected, not persisted"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "merge-PATCH scalar status on a typed kind must stay 422"
        );
    }

    /// ResourceQuota strategic-merge-PATCH with an OBJECT-shaped status whose `hard` field is
    /// the wrong JSON type must also be 422, reached via `decode_status_patch`.
    ///
    /// Unlike merge-patch (RFC 7396: a non-object patch value replaces the target wholesale,
    /// so `{"status": "oops"}` turns `status` itself into a scalar), a top-level scalar
    /// `{"status": "oops"}` sent as strategic-merge-patch fails earlier and differently:
    /// `strategic_merge_patch` requires its patch value be a JSON object
    /// (`patch.as_object().ok_or(PatchError::NotAnObject)`), so `status_patch = "oops"` 400s
    /// at that call, never reaching `reject_non_object_status`/`decode_status_patch` at all.
    /// A per-FIELD type mismatch inside an object patch has no such early exit — strategic
    /// merge treats a scalar patch value for a known key as a plain overwrite
    /// (`target_obj.insert(key, value.clone())`) regardless of the stored field's type — so
    /// this is the genuine way to reach `decode_status_patch` through this content type.
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_object_status_wrong_typed_field_strategic_merge_on_resourcequota_via_typed_dispatch(
    ) {
        let state = make_state();
        seed_quota(
            &state,
            "sm-wrong-typed-quota",
            serde_json::json!({"hard": {"pods": "10"}}),
        )
        .await;

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/strategic-merge-patch+json"),
        );
        let patch = serde_json::json!({"status": {"hard": "not-a-map"}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "sm-wrong-typed-quota".into(),
            )),
            None,
            headers,
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "status.hard as a string instead of a map via strategic-merge-patch must be \
                 rejected — reject_non_object_status alone can't see inside the object"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "this only fails via decode_status_patch's typed decode — proves it is reached \
             from the strategic-merge branch too, not just plain merge-patch"
        );
    }

    /// ResourceQuota JSON-Patch with a whole-`/status` scalar replace must also be 422 — a
    /// different code branch (`PatchType::Json`) than merge/strategic-merge, proving the
    /// shared convergence point is reached from that branch too.
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_scalar_status_json_patch_on_resourcequota_via_typed_dispatch(
    ) {
        let state = make_state();
        seed_quota(
            &state,
            "jp-scalar-quota",
            serde_json::json!({"hard": {"pods": "10"}}),
        )
        .await;

        let patch = serde_json::json!([{"op": "replace", "path": "/status", "value": "oops"}]);
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "jp-scalar-quota".into(),
            )),
            None,
            json_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a scalar status JSON Patch on ResourceQuota must be rejected"),
        };
        assert_eq!(err.0, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// ResourceQuota merge-PATCH with an OBJECT-shaped status whose `hard` field is the wrong
    /// JSON type (a string, not a map) must also be 422. The scalar-status tests above never
    /// reach `decode_status_patch`: `reject_non_object_status` already rejects a top-level
    /// scalar/array before typed dispatch runs, so they'd pass identically even if the
    /// `decode_status_patch` call were deleted. This status IS an object, so it clears that
    /// guard — only the typed decode inside `decode_status_patch` can catch the wrong-typed
    /// field, making this the real fail-on-revert case for ResourceQuota.
    #[tokio::test]
    async fn patch_namespaced_resource_status_rejects_object_status_wrong_typed_field_on_resourcequota_via_typed_dispatch(
    ) {
        let state = make_state();
        seed_quota(
            &state,
            "wrong-typed-quota",
            serde_json::json!({"hard": {"pods": "10"}}),
        )
        .await;

        let patch = serde_json::json!({"status": {"hard": "not-a-map"}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "wrong-typed-quota".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "status.hard as a string instead of a map must be rejected — \
                 reject_non_object_status alone can't see inside the object"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "this only fails via decode_status_patch's typed decode, not the object-shape \
             guard — proves decode_status_patch is actually wired into \
             patch_namespaced_resource_status"
        );
    }

    /// ResourceQuota PUT with a valid, richly-populated status round-trips 200 and preserves
    /// an unenumerated field verbatim — the flatten-rest lossless-passthrough property that
    /// makes a hand-written minimal-field struct safe instead of a lossy codegen struct.
    #[tokio::test]
    async fn put_namespaced_resource_status_resourcequota_valid_status_round_trips_and_preserves_unknown_field(
    ) {
        let state = make_state();
        seed_quota(&state, "valid-quota", serde_json::json!({})).await;

        let body = serde_json::json!({
            "apiVersion": "v1", "kind": "ResourceQuota",
            "metadata": { "name": "valid-quota", "namespace": "default" },
            "status": {
                "hard": { "pods": "10", "cpu": 4 },
                "used": { "pods": "3" },
                "someFutureField": { "nested": 1 }
            }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state.clone()),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "resourcequotas".into(),
                "valid-quota".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "a valid ResourceQuota status must round-trip through the typed decode"
        );

        let stored = state
            .store
            .get("/registry/resourcequotas/default/valid-quota")
            .await
            .unwrap()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["status"]["hard"]["pods"], "10",
            "the enumerated `hard` map must persist"
        );
        assert_eq!(
            v["status"]["hard"]["cpu"], 4,
            "a bare-number quantity value (not quoted) must decode — upstream's \
             resource.Quantity JSON decoder accepts both forms"
        );
        assert_eq!(
            v["status"]["used"]["pods"], "3",
            "the enumerated `used` map must persist"
        );
        assert_eq!(
            v["status"]["someFutureField"]["nested"], 1,
            "a field not enumerated on ResourceQuotaStatus must survive verbatim via `rest` — \
             under-enumerating must cost \"not validated\", never data loss"
        );
    }

    // ---------------------------------------------------------------------------
    // Representative coverage: a scalar-status-rejection sample spanning three different
    // resource families (apps, flowcontrol, core/Node), at the HANDLER level — proving
    // `status_dispatch`'s table is actually wired into
    // put_namespaced_resource_status/patch_resource_status, not just reachable from
    // status_dispatch.rs's own unit tests.
    // ---------------------------------------------------------------------------

    /// Deployment PUT with a scalar status must be 400, exercised through
    /// `put_namespaced_resource_status` (apps/v1, namespaced).
    #[tokio::test]
    async fn put_namespaced_resource_status_rejects_scalar_status_on_deployment_via_typed_dispatch()
    {
        let state = make_state();
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": { "name": "scalar-deploy", "namespace": "default" },
            "spec": { "replicas": 1 },
            "status": { "replicas": 1 }
        });
        state
            .store
            .put(
                "/registry/apps/deployments/default/scalar-deploy",
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let body = serde_json::json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": { "name": "scalar-deploy", "namespace": "default" },
            "status": "oops"
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "scalar-deploy".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a scalar status PUT on Deployment must be rejected, not persisted"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "Deployment is a status_dispatch-registered built-in, so PUT scalar status \
             fails at typed decode (400), same as ResourceQuota"
        );
    }

    /// FlowSchema merge-PATCH with a scalar status must be 422, exercised through
    /// `patch_resource_status` (flowcontrol.apiserver.k8s.io/v1, cluster-scoped).
    #[tokio::test]
    async fn patch_resource_status_rejects_scalar_status_on_flowschema_via_typed_dispatch() {
        let state = make_state();
        let fs = serde_json::json!({
            "apiVersion": "flowcontrol.apiserver.k8s.io/v1", "kind": "FlowSchema",
            "metadata": { "name": "scalar-fs" },
            "spec": { "priorityLevelConfiguration": { "name": "exempt" } },
            "status": { "conditions": [] }
        });
        state
            .store
            .put(
                "/registry/flowcontrol.apiserver.k8s.io/flowschemas/scalar-fs",
                bytes::Bytes::from(serde_json::to_vec(&fs).unwrap()),
                None,
            )
            .await
            .unwrap();

        let patch = serde_json::json!({"status": "oops"});
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "flowcontrol.apiserver.k8s.io".into(),
                "v1".into(),
                "flowschemas".into(),
                "scalar-fs".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => {
                panic!("a scalar status merge-patch on FlowSchema must be rejected, not persisted")
            }
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "merge-PATCH scalar status on a status_dispatch-registered kind must stay 422, \
             not flip to 400"
        );
    }

    /// Node JSON-Patch whole-`/status` scalar replace must also be 422, exercised through
    /// `patch_resource_status` (core/v1, cluster-scoped) with the JSON-Patch content-type —
    /// a different code branch than merge-patch, proving the convergence point is reached
    /// from that branch too for a status_dispatch-registered kind.
    #[tokio::test]
    async fn patch_resource_status_rejects_scalar_status_json_patch_on_node_via_typed_dispatch() {
        let state = make_state();
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": { "name": "scalar-node" },
            "status": { "capacity": { "cpu": "4" } }
        });
        state
            .store
            .put(
                "/registry/nodes/scalar-node",
                bytes::Bytes::from(serde_json::to_vec(&node).unwrap()),
                None,
            )
            .await
            .unwrap();

        let patch = serde_json::json!([{"op": "replace", "path": "/status", "value": "oops"}]);
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path(("".into(), "v1".into(), "nodes".into(), "scalar-node".into())),
            axum::Extension(test_user()),
            json_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a scalar status JSON Patch on Node must be rejected, not persisted"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "JSON-Patch scalar status on a status_dispatch-registered kind must stay 422"
        );
    }

    /// Regression test: PATCH/PUT poddisruptionbudgets/status must persist
    /// status.disruptedPods so the DisruptionController conformance test passes.
    ///
    /// The spec '[sig-apps] DisruptionController should update/patch PodDisruptionBudget status'
    /// writes status.disruptedPods['pod-0'] via the PDB /status subresource and reads back the
    /// key. If the handler wipes status (because the incoming proto-decoded body had null status),
    /// the read-back returns an empty map and the conformance test fails with:
    ///   `<map[string]v1.Time | len:0>: nil, expected key 'pod-0'`
    ///
    /// This test operates at the JSON level (the proto-decode layer is tested in proto.rs).
    /// It fails if put_namespaced_resource_status removes status when incoming status is non-null.
    #[tokio::test]
    async fn put_pdb_status_persists_disrupted_pods() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let pdb = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": {
                "name": "my-pdb",
                "namespace": "default",
                "resourceVersion": "1"
            },
            "spec": { "minAvailable": 1 }
        });
        let key = "/registry/policy/poddisruptionbudgets/default/my-pdb";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pdb).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // DisruptionController PUT /status body with disruptedPods set.
        let put_body = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": { "name": "my-pdb", "namespace": "default", "resourceVersion": "1" },
            "status": {
                "disruptedPods": { "pod-0": "2024-01-01T00:00:00Z" },
                "disruptionsAllowed": 0,
                "currentHealthy": 1,
                "desiredHealthy": 1,
                "expectedPods": 1
            }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "policy".into(),
                "v1".into(),
                "default".into(),
                "poddisruptionbudgets".into(),
                "my-pdb".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "PUT poddisruptionbudgets/status must succeed — DisruptionController calls this \
             to record disrupted pods"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();

        let disrupted_pods = v["status"]["disruptedPods"].as_object().expect(
            "status.disruptedPods must be present after PUT /status — \
             the conformance test reads it back and expects key 'pod-0'; \
             if missing the test fails with `<map[string]v1.Time | len:0>: nil`",
        );
        assert!(
            disrupted_pods.contains_key("pod-0"),
            "pod-0 must be in status.disruptedPods after PUT /status — \
             the DisruptionController conformance test fails if this key is absent"
        );

        // spec must be unchanged — status subresource isolation applies to PDB too
        assert_eq!(
            v["spec"]["minAvailable"], 1,
            "spec.minAvailable must not be modified by a PUT to /status"
        );
    }

    /// Regression test: PATCH poddisruptionbudgets/status with merge-patch must persist
    /// status.disruptedPods. The DisruptionController may use PATCH instead of PUT.
    ///
    /// This test fails if patch_namespaced_resource_status drops the status field when
    /// applying a merge-patch that includes status.disruptedPods.
    #[tokio::test]
    async fn patch_pdb_status_persists_disrupted_pods() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let pdb = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": {
                "name": "patch-pdb",
                "namespace": "default",
                "resourceVersion": "1"
            },
            "spec": { "minAvailable": 2 },
            "status": {}
        });
        let key = "/registry/policy/poddisruptionbudgets/default/patch-pdb";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pdb).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({
            "status": {
                "disruptedPods": { "pod-0": "2024-01-01T00:00:00Z" },
                "disruptionsAllowed": 1,
                "currentHealthy": 2,
                "desiredHealthy": 2,
                "expectedPods": 2
            }
        });
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "policy".into(),
                "v1".into(),
                "default".into(),
                "poddisruptionbudgets".into(),
                "patch-pdb".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "PATCH poddisruptionbudgets/status must succeed"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();

        let disrupted_pods = v["status"]["disruptedPods"].as_object().expect(
            "status.disruptedPods must survive PATCH /status — \
             the DisruptionController conformance test fails if this field is absent after patch",
        );
        assert!(
            disrupted_pods.contains_key("pod-0"),
            "pod-0 must be in status.disruptedPods after PATCH /status"
        );
        assert_eq!(
            v["spec"]["minAvailable"], 2,
            "spec.minAvailable must not be changed by PATCH /status"
        );
    }

    /// put_resource_status returns 409 Conflict when the store rejects the write
    /// with RevisionMismatch (OCC: another writer updated the object concurrently).
    ///
    /// The handler must propagate RevisionMismatch as 409, not 500.  Without this
    /// guarantee, controllers that retry on 409 would instead see 500 and stop
    /// retrying, leaving the status field permanently stale.
    #[tokio::test]
    async fn put_resource_status_returns_409_on_revision_mismatch() {
        let mock = Arc::new(MockStore::new());
        // Seed a CSINode via the inner store (bypasses the inject flag).
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "node-occ" },
            "spec": { "drivers": [] }
        });
        mock.inner
            .put(
                "/registry/storage.k8s.io/csinodes/node-occ",
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        let state = crate::state::AppState::new(
            Arc::clone(&mock),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Arm after state construction (which seeds namespaces through the store) so the
        // next put() injects RevisionMismatch.
        mock.arm();

        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "node-occ", "resourceVersion": "1" },
            "status": { "ready": true }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "node-occ".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 409 but handler returned Ok"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "RevisionMismatch must produce 409 Conflict so controllers can retry"
        );
    }

    /// A controller's status apply that read the object just before a client deleted it must
    /// not write it back: the resurrected object has no deletionTimestamp, so the client's
    /// delete appears to have been ignored (a DeviceTaintRule whose delete "never completes"
    /// while the eviction controller applies its status).
    #[tokio::test]
    async fn status_patch_racing_a_delete_does_not_resurrect_cluster_scoped_object() {
        let mock = Arc::new(MockStore::new());
        let key = "/registry/storage.k8s.io/csinodes/node-race";
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "node-race" },
            "spec": { "drivers": [] }
        });
        mock.inner
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            Arc::clone(&mock),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        mock.arm_delete_before_put(key);

        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "node-race".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(r#"{"status":{"ready":true}}"#),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("patching a deleted object must fail, not succeed"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
        assert!(
            mock.inner.get(key).await.unwrap().is_none(),
            "a status patch must not recreate an object deleted after it was read"
        );
    }

    /// Namespaced sibling of the cluster-scoped resurrection test above.
    #[tokio::test]
    async fn status_patch_racing_a_delete_does_not_resurrect_namespaced_object() {
        let mock = Arc::new(MockStore::new());
        let key = "/registry/apps/deployments/default/race";
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "race", "namespace": "default" },
            "spec": { "replicas": 1, "selector": {"matchLabels": {"app": "race"}}, "template": {} }
        });
        mock.inner
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            Arc::clone(&mock),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        mock.arm_delete_before_put(key);

        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "race".into(),
            )),
            Some(axum::Extension(test_user())),
            merge_patch_headers(),
            bytes::Bytes::from(r#"{"status":{"replicas":3,"readyReplicas":1}}"#),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("patching a deleted object must fail, not succeed"),
        };
        assert_eq!(err.0, axum::http::StatusCode::NOT_FOUND);
        assert!(
            mock.inner.get(key).await.unwrap().is_none(),
            "a status patch must not recreate an object deleted after it was read"
        );
    }

    /// put_namespaced_resource_status returns 409 Conflict when the store rejects
    /// the write with RevisionMismatch.
    ///
    /// Same OCC contract as the cluster-scoped variant above, but exercising the
    /// namespaced code path which has its own lookup and put call.
    #[tokio::test]
    async fn put_namespaced_resource_status_returns_409_on_revision_mismatch() {
        let mock = Arc::new(MockStore::new());
        // Seed a Deployment via the inner store.
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "myapp", "namespace": "default" },
            "spec": { "replicas": 1, "selector": {"matchLabels": {"app": "myapp"}}, "template": {} }
        });
        mock.inner
            .put(
                "/registry/apps/deployments/default/myapp",
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();

        let state = crate::state::AppState::new(
            Arc::clone(&mock),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Arm after state construction (which seeds namespaces through the store) so the
        // next put() injects RevisionMismatch.
        mock.arm();

        let body = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "myapp", "namespace": "default", "resourceVersion": "1" },
            "status": { "replicas": 3, "readyReplicas": 1 }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "myapp".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected 409 but handler returned Ok"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "RevisionMismatch must produce 409 Conflict so controllers can retry"
        );
    }

    /// Regression test: PATCH /status on a ValidatingAdmissionPolicy must return
    /// exactly what the client sent in the patch, not a hardcoded Ready condition injected by
    /// write_vap_status.
    ///
    /// The conformance test at validatingadmissionpolicy.go:601 PATCHes status.conditions with a
    /// custom condition (PatchStatusFailed) and immediately reads the response body. If
    /// write_vap_status overwrites status after the store write, the client sees Ready instead of
    /// PatchStatusFailed and the conformance test fails.
    #[tokio::test]
    async fn vap_patch_status_preserves_client_conditions_not_overwritten_by_write_vap_status() {
        use axum::body::to_bytes;
        use axum::response::IntoResponse;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let vap = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingAdmissionPolicy",
            "metadata": {
                "name": "test-vap",
                "generation": 1
            },
            "spec": {
                "validations": [{"expression": "true"}]
            },
            "status": {}
        });
        let key = "/registry/admissionregistration.k8s.io/validatingadmissionpolicies/test-vap";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&vap).unwrap()),
                None,
            )
            .await
            .unwrap();

        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Patch with a custom condition — exactly what the conformance test does.
        let patch = serde_json::json!({
            "status": {
                "conditions": [{"type": "PatchStatusFailed", "status": "False", "reason": "Test", "lastTransitionTime": "2024-01-01T00:00:00Z"}]
            }
        });
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "admissionregistration.k8s.io".into(),
                "v1".into(),
                "validatingadmissionpolicies".into(),
                "test-vap".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let resp = match result {
            Ok(r) => r.into_response(),
            Err(e) => panic!("PATCH /status on VAP must succeed, got: {e:?}"),
        };
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let conditions = v["status"]["conditions"]
            .as_array()
            .expect("status.conditions must be an array in the response");
        assert_eq!(
            conditions.len(), 1,
            "conformance test polls for a custom status condition after PATCH /status; \
             if write_vap_status overwrites it the test sees Ready instead of PatchStatusFailed and fails"
        );
        assert_eq!(
            conditions[0]["type"], "PatchStatusFailed",
            "conformance test polls for a custom status condition after PATCH /status; \
             if write_vap_status overwrites it the test sees Ready instead of PatchStatusFailed and fails"
        );
    }

    /// PUT /status with metadata.annotations must persist the annotation.
    /// Controllers (e.g. CronJob) set annotations via /status; dropping them causes
    /// the CronJob conformance test to fail because it asserts the annotation is present
    /// after the PUT returns 200.
    #[tokio::test]
    async fn put_namespaced_status_persists_metadata_annotations() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let cronjob = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {
                "name": "test-cj",
                "namespace": "default",
                "uid": "abc-123",
                "resourceVersion": "1"
            },
            "spec": { "schedule": "* * * * *" },
            "status": {}
        });
        let key = "/registry/batch/cronjobs/default/test-cj";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&cronjob).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {
                "name": "test-cj",
                "namespace": "default",
                "annotations": { "patchedstatus": "true" }
            },
            "status": { "active": [] }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "batch".into(),
                "v1".into(),
                "default".into(),
                "cronjobs".into(),
                "test-cj".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "PUT /status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["annotations"]["patchedstatus"], "true",
            "annotation set via PUT /status must be stored; \
             dropping it breaks CronJob conformance which sets annotations this way"
        );
        assert_eq!(
            v["status"]["active"],
            serde_json::json!([]),
            "status must be updated"
        );
        assert_eq!(
            v["spec"]["schedule"], "* * * * *",
            "spec must not be modified by /status PUT"
        );
        assert_eq!(
            v["metadata"]["uid"], "abc-123",
            "uid must not change via /status PUT"
        );
    }

    /// PATCH /status (merge-patch) with metadata.annotations must persist the annotation.
    /// Same contract as PUT; this is the path taken by kubectl patch --subresource=status.
    #[tokio::test]
    async fn patch_namespaced_status_persists_metadata_annotations() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let cronjob = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {
                "name": "ann-cj",
                "namespace": "default",
                "uid": "def-456",
                "resourceVersion": "1"
            },
            "spec": { "schedule": "*/5 * * * *" },
            "status": {}
        });
        let key = "/registry/batch/cronjobs/default/ann-cj";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&cronjob).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({
            "metadata": { "annotations": { "xzmpcheck": "ok" } },
            "status": { "lastScheduleTime": "2024-01-01T00:00:00Z" }
        });
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "batch".into(),
                "v1".into(),
                "default".into(),
                "cronjobs".into(),
                "ann-cj".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "PATCH /status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["annotations"]["xzmpcheck"], "ok",
            "annotation set via PATCH /status must be stored; \
             dropping it breaks kubectl patch --subresource=status and CronJob conformance"
        );
        assert_eq!(
            v["status"]["lastScheduleTime"], "2024-01-01T00:00:00Z",
            "status must also be updated alongside metadata"
        );
        assert_eq!(
            v["spec"]["schedule"], "*/5 * * * *",
            "spec must not change from /status PATCH"
        );
        assert_eq!(
            v["metadata"]["uid"], "def-456",
            "uid must not change via /status PATCH"
        );
    }

    /// Upstream resets `metadata.labels` on a status write for Deployment only, so a
    /// merge-patch to any other kind's /status (CronJob here) must apply labels. Blocking
    /// them silently drops labels a controller with only `<resource>/status` rights sets.
    #[tokio::test]
    async fn patch_namespaced_status_merge_patch_applies_labels_for_non_deployment_kinds() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let cronjob = serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {
                "name": "label-cj",
                "namespace": "default",
                "resourceVersion": "1"
            },
            "spec": { "schedule": "* * * * *" },
            "status": {}
        });
        let key = "/registry/batch/cronjobs/default/label-cj";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&cronjob).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({
            "metadata": { "labels": { "team": "a" } },
            "status": { "lastScheduleTime": "2024-01-01T00:00:00Z" }
        });
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "batch".into(),
                "v1".into(),
                "default".into(),
                "cronjobs".into(),
                "label-cj".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "a merge-patch to /status must still succeed — the label change is dropped, \
             not rejected"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["labels"]["team"], "a",
            "only Deployment's status strategy resets labels"
        );
        assert_eq!(
            v["status"]["lastScheduleTime"], "2024-01-01T00:00:00Z",
            "the legitimate status change in the same patch must still apply"
        );
    }

    /// Unlike every other kind, a merge-patch to `/api/v1/nodes/{name}/status` MUST apply
    /// `metadata.labels`. kubelet holds only `nodes/status` RBAC (never bare `nodes` write
    /// access) and relies on exactly this path — upstream's `nodeinfomanager.go` calls
    /// `PatchNodeStatus`, which bundles a labels change into a status-subresource patch —
    /// to publish CSI topology labels once a driver registers. If this endpoint dropped
    /// labels the way the generic protection above does for every other resource, the
    /// external-provisioner sidecar could never find a node carrying the driver's topology
    /// key, so every PVC using that storage class would stay Pending forever (confirmed via
    /// a live conformance repro: CSINode.spec.drivers populated correctly, but the Node
    /// object's labels never gained the topology key, and `external-provisioner` logged
    /// "topologyKeys ... were not found on any nodes" for the full 5-minute bind wait).
    #[tokio::test]
    async fn patch_resource_status_merge_patch_allows_metadata_labels_for_node() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": { "name": "worker-1", "resourceVersion": "1" },
            "spec": {},
            "status": {}
        });
        let key = "/registry/nodes/worker-1";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&node).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({
            "metadata": { "labels": { "topology.hostpath.csi/node": "worker-1" } },
            "status": { "nodeInfo": { "architecture": "arm64" } }
        });
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path(("".into(), "v1".into(), "nodes".into(), "worker-1".into())),
            // A genuine kubelet identity: proves the NodeRestriction label check added
            // alongside this test (which blocks node-restriction.kubernetes.io/* labels)
            // does not also block the CSI topology labels kubelet legitimately publishes.
            axum::Extension(node_user("worker-1")),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "a merge-patch to node/status must still succeed"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["labels"]["topology.hostpath.csi/node"], "worker-1",
            "CSI topology labels published via node/status must persist — kubelet has no \
             other RBAC-permitted way to set them, and without this label \
             external-provisioner can never bind a PVC to this node's storage class"
        );
        assert_eq!(
            v["status"]["nodeInfo"]["architecture"], "arm64",
            "the legitimate status change in the same patch must still apply"
        );
    }

    /// Unlike the CSI topology label above, a `node-restriction.kubernetes.io/*` label exists
    /// precisely so an RBAC-holding human/controller can place a trust marker a compromised
    /// kubelet cannot forge for itself. `merge_incoming_metadata`'s Node exception lets ALL
    /// labels through on /status (needed for the CSI case), so without a NodeRestriction-style
    /// check on this path specifically, a `system:node:<name>` identity — which upstream only
    /// ever grants `nodes/status` RBAC, never plain `nodes` write — could set this label on
    /// itself via /status even though the main-resource PATCH/PUT already blocks it.
    #[tokio::test]
    async fn patch_resource_status_denies_node_restriction_label_for_node() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": { "name": "worker-1", "resourceVersion": "1" },
            "spec": {},
            "status": {}
        });
        let key = "/registry/nodes/worker-1";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&node).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({
            "metadata": { "labels": {
                "node-restriction.kubernetes.io/trusted": "true"
            } },
            "status": { "nodeInfo": { "architecture": "arm64" } }
        });
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path(("".into(), "v1".into(), "nodes".into(), "worker-1".into())),
            axum::Extension(node_user("worker-1")),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "a system:node identity setting a node-restriction.kubernetes.io/* label via \
                 nodes/status must be rejected — this label namespace exists so it can't be \
                 forged by the node itself"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::FORBIDDEN,
            "the label rejection must surface as 403, matching the main-resource PATCH/PUT \
             behavior for the same label"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert!(
            v["metadata"]["labels"]["node-restriction.kubernetes.io/trusted"].is_null(),
            "the rejected patch must not have been persisted"
        );
    }

    /// PATCH /status must NOT apply spec even if the body contains a spec field.
    /// A controller that accidentally includes spec in its /status PATCH must not
    /// corrupt the stored spec — spec isolation is what makes the status subresource safe.
    #[tokio::test]
    async fn patch_namespaced_status_ignores_spec_in_body() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "safe-deploy", "namespace": "default", "resourceVersion": "1" },
            "spec": { "replicas": 3 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/safe-deploy";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({
            "spec": { "replicas": 99 },
            "status": { "replicas": 3, "readyReplicas": 3 }
        });
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "safe-deploy".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "PATCH /status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["spec"]["replicas"], 3,
            "spec must be unchanged after PATCH /status even when spec is in the patch body; \
             status subresource isolation prevents controllers from corrupting spec"
        );
        assert_eq!(v["status"]["readyReplicas"], 3, "status must be updated");
    }

    /// PUT /status must NOT apply spec from the incoming body.
    /// The stored spec must survive — status subresource writes only touch status+metadata.
    #[tokio::test]
    async fn put_resource_status_ignores_spec_in_body() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "PersistentVolume",
            "metadata": { "name": "specguard-node", "resourceVersion": "1" },
            "spec": { "storageClassName": "keep" }
        });
        let key = "/registry/persistentvolumes/specguard-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "PersistentVolume",
            "metadata": { "name": "specguard-node", "annotations": { "x": "y" }, "resourceVersion": "1" },
            "spec": { "storageClassName": "overwritten" },
            "status": { "phase": "Bound" }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "persistentvolumes".into(),
                "specguard-node".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "PUT /status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["spec"]["storageClassName"], "keep",
            "spec from the stored object must survive a PUT /status that contains a different spec"
        );
        assert_eq!(
            v["metadata"]["annotations"]["x"], "y",
            "annotation from PUT body must be applied"
        );
        assert_eq!(v["status"]["phase"], "Bound", "status must be updated");
    }

    /// PUT /status must not let a status write overwrite immutable identity (uid).
    /// If uid could be changed via /status, a compromised controller could silently
    /// re-point a resource to a different object identity, breaking GC and admission.
    #[tokio::test]
    async fn put_namespaced_status_does_not_overwrite_uid() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "uid-guard", "namespace": "default", "uid": "real-uid-1", "resourceVersion": "1" },
            "spec": { "replicas": 1 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/uid-guard";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "uid-guard", "namespace": "default", "uid": "attacker-uid", "annotations": { "safe": "yes" } },
            "status": { "replicas": 3, "readyReplicas": 1 }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "uid-guard".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert_eq!(
            result.err().map(|e| e.0),
            Some(axum::http::StatusCode::CONFLICT),
            "a PUT /status naming another incarnation's uid is the storage precondition's 409"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["uid"], "real-uid-1",
            "allowing uid changes via /status would break GC and object identity guarantees"
        );
        assert!(
            v["metadata"]["annotations"]["safe"].is_null(),
            "a refused /status write must persist nothing, including its annotations"
        );
    }

    /// The /status PUT that echoes the stored uid is the normal controller path: identity is
    /// kept and the non-identity annotations in the body still land.
    #[tokio::test]
    async fn put_namespaced_status_with_matching_uid_applies_annotations() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "uid-ok", "namespace": "default", "uid": "real-uid-1", "resourceVersion": "1" },
            "spec": { "replicas": 1 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/uid-ok";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "uid-ok", "namespace": "default", "uid": "real-uid-1", "annotations": { "safe": "yes" } },
            "status": { "replicas": 3, "readyReplicas": 1 }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "uid-ok".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "PUT /status echoing the stored uid must succeed"
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(v["metadata"]["uid"], "real-uid-1");
        assert_eq!(
            v["metadata"]["annotations"]["safe"], "yes",
            "non-identity annotations must still land"
        );
        assert_eq!(v["status"]["readyReplicas"], 1);
    }

    /// PUT /status on a cluster-scoped resource must not overwrite finalizers or deletionTimestamp.
    /// A status PUT that clears finalizers can race with a peer controller that just removed a
    /// finalizer, restoring it and causing the object to be stuck Terminating forever (livelock).
    #[tokio::test]
    async fn put_resource_status_preserves_finalizers_and_deletion_timestamp() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": {
                "name": "fin-node",
                "resourceVersion": "1",
                "finalizers": ["storage.kubernetes.io/csinode-protection"],
                "deletionTimestamp": "2024-01-01T00:00:00Z"
            },
            "spec": { "drivers": [] }
        });
        let key = "/registry/storage.k8s.io/csinodes/fin-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": {
                "name": "fin-node",
                "resourceVersion": "1",
                "finalizers": [],
                "deletionTimestamp": "2099-12-31T00:00:00Z"
            },
            "status": { "ready": true }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "fin-node".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "PUT /status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["finalizers"][0], "storage.kubernetes.io/csinode-protection",
            "finalizers must survive PUT /status — a status PUT that clears finalizers can \
             restore a just-removed finalizer causing the object to be stuck Terminating forever (livelock)"
        );
        assert_eq!(
            v["metadata"]["deletionTimestamp"], "2024-01-01T00:00:00Z",
            "deletionTimestamp must survive PUT /status — changing it via status would allow \
             a controller to bypass the graceful deletion lifecycle"
        );
    }

    /// PUT /status on a namespaced resource must not overwrite finalizers or deletionTimestamp.
    /// Same livelock risk as the cluster-scoped path: if a controller PUT /status and the body
    /// reflects an older version of the object that still has a finalizer a peer just removed,
    /// the finalizer is restored and the object is stuck Terminating forever.
    #[tokio::test]
    async fn put_namespaced_resource_status_preserves_finalizers_and_deletion_timestamp() {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        let obj = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "fin-deploy",
                "namespace": "default",
                "resourceVersion": "1",
                "finalizers": ["foregroundDeletion"],
                "deletionTimestamp": "2024-06-01T00:00:00Z"
            },
            "spec": { "replicas": 1 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/fin-deploy";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let put_body = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "fin-deploy",
                "namespace": "default",
                "finalizers": [],
                "deletionTimestamp": "2099-01-01T00:00:00Z"
            },
            "status": { "replicas": 3, "readyReplicas": 1 }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "fin-deploy".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(result.is_ok(), "PUT /status must succeed");

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["metadata"]["finalizers"][0], "foregroundDeletion",
            "finalizers must survive PUT /namespaced/status — a status PUT that clears finalizers \
             can restore a just-removed finalizer causing the object to be stuck Terminating forever (livelock)"
        );
        assert_eq!(
            v["metadata"]["deletionTimestamp"], "2024-06-01T00:00:00Z",
            "deletionTimestamp must survive PUT /namespaced/status"
        );
    }

    // ---------------------------------------------------------------------------
    // PVC status.conditions must be persisted via /status subresource
    // ---------------------------------------------------------------------------

    /// PATCH /pvc/status with conditions must persist the conditions so they are
    /// present on subsequent GET.
    ///
    /// The conformance spec '[sig-storage] PersistentVolumes CSI Conformance should
    /// apply changes to a pv/pvc status [Conformance]' (storage/persistent_volumes.go:789)
    /// patches PVC /status with a condition {type: "StatusUpdated"} and then reads it
    /// back.  If the condition is not persisted, the test fails with
    /// "got conditions=nil, expected StatusUpdated".
    ///
    /// This test fails if the merge_patch path in patch_namespaced_resource_status
    /// does not propagate status.conditions to the stored object.
    #[tokio::test]
    async fn pvc_status_conditions_persisted_via_patch() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));

        // Seed a PVC with initial status.phase=Pending (as apply_defaults would set).
        let pvc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": "my-pvc",
                "namespace": "default",
                "resourceVersion": "1"
            },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": { "requests": { "storage": "1Gi" } }
            },
            "status": { "phase": "Pending" }
        });
        let key = "/registry/persistentvolumeclaims/default/my-pvc";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pvc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // PATCH /pvc/status with a CSI condition.
        let patch = serde_json::json!({
            "status": {
                "conditions": [
                    {
                        "type": "StatusUpdated",
                        "status": "True",
                        "reason": "CSITest",
                        "message": "applied by conformance test"
                    }
                ]
            }
        });

        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "persistentvolumeclaims".into(),
                "my-pvc".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "PATCH /pvc/status must succeed — got: {:?}",
            result.err()
        );

        // Verify the conditions are now stored.
        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();

        let conditions = v["status"]["conditions"].as_array().expect(
            "status.conditions must be an array after PATCH /pvc/status — \
                 the conformance test '[sig-storage] PersistentVolumes CSI Conformance should \
                 apply changes to a pv/pvc status' checks conditions != nil after the patch; \
                 nil conditions means the PATCH did not persist",
        );
        assert_eq!(
            conditions.len(),
            1,
            "exactly one condition must be stored after PATCH"
        );
        assert_eq!(
            conditions[0]["type"], "StatusUpdated",
            "condition type must be StatusUpdated — if this fails, patch_namespaced_resource_status \
             is not merging status.conditions into the stored PVC object"
        );

        // The original phase must still be present (merge-patch preserves existing keys).
        assert_eq!(
            v["status"]["phase"], "Pending",
            "status.phase must survive the PATCH — merge-patch must not wipe existing status keys"
        );

        // Spec must be untouched.
        assert_eq!(
            v["spec"]["accessModes"][0], "ReadWriteOnce",
            "spec must be unchanged after PATCH /pvc/status"
        );
    }

    /// PUT /pvc/status with conditions replaces status and conditions are readable.
    ///
    /// The CSI provisioner may use PUT instead of PATCH to set PVC status conditions.
    /// If PUT /pvc/status doesn't persist conditions, CSI provisioning status is invisible.
    ///
    /// This test fails if put_namespaced_resource_status does not replace the status
    /// field with the incoming value when that value contains conditions.
    #[tokio::test]
    async fn pvc_status_conditions_persisted_via_put() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));

        let pvc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": {
                "name": "put-pvc",
                "namespace": "default",
                "resourceVersion": "1"
            },
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "resources": { "requests": { "storage": "2Gi" } }
            },
            "status": { "phase": "Pending" }
        });
        let key = "/registry/persistentvolumeclaims/default/put-pvc";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pvc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // PUT /pvc/status with phase=Bound and conditions.
        let put_body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "PersistentVolumeClaim",
            "metadata": { "name": "put-pvc", "namespace": "default" },
            "status": {
                "phase": "Bound",
                "conditions": [
                    { "type": "StatusUpdated", "status": "True" }
                ]
            }
        });

        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "".into(),
                "v1".into(),
                "default".into(),
                "persistentvolumeclaims".into(),
                "put-pvc".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "PUT /pvc/status must succeed — got: {:?}",
            result.err()
        );

        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();

        assert_eq!(
            v["status"]["phase"], "Bound",
            "status.phase must be Bound after PUT /pvc/status"
        );
        let conditions = v["status"]["conditions"].as_array().expect(
            "status.conditions must be present after PUT /pvc/status — \
             if nil, the PUT did not replace status with the incoming value",
        );
        assert_eq!(
            conditions[0]["type"], "StatusUpdated",
            "condition type must be StatusUpdated after PUT /pvc/status"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests: subresource PUT CAS must use the INCOMING
    // body's resourceVersion, not the stored object's.  Without this fix, a writer
    // holding a stale RV can overwrite a newer write (concurrent clobber) instead
    // of receiving 409 Conflict and retrying from a fresh GET.
    // ---------------------------------------------------------------------------

    /// put_resource_status with a stale resourceVersion in the body must return 409 Conflict.
    ///
    /// Without this fix the handler used the stored object's RV as the CAS token, making
    /// every PUT unconditional — a controller holding stale state would silently overwrite
    /// a peer's concurrent write instead of receiving 409 and retrying from a fresh GET.
    #[tokio::test]
    async fn put_resource_status_stale_rv_returns_409_else_concurrent_writers_clobber() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "rv-test-node" },
            "spec": { "drivers": [] }
        });
        let key = "/registry/storage.k8s.io/csinodes/rv-test-node";
        // First write gives rv=1.
        let rv1 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        // Second write advances to rv=2 (simulates a concurrent writer actually changing the
        // object — the store now suppresses no-op writes, so the payload must genuinely differ
        // from what's stored or the revision would correctly stay at rv1).
        let mut obj2 = obj.clone();
        obj2["metadata"]["resourceVersion"] = serde_json::json!(rv1.to_string());
        obj2["spec"]["drivers"] = serde_json::json!([{"name": "example-driver"}]);
        let rv2 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj2).unwrap()),
                Some(rv1),
            )
            .await
            .unwrap();
        assert!(rv2 > rv1, "rv must advance after second write");

        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // PUT body carries the now-stale rv1 — must be rejected with 409.
        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "rv-test-node", "resourceVersion": rv1.to_string() },
            "status": { "ready": true }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "rv-test-node".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "stale-rv PUT to put_resource_status must return 409 — \
                 without this check concurrent controllers silently clobber each other"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "stale resourceVersion in PUT /status body must produce 409 Conflict, \
             not 200 — controllers must retry from a fresh GET when they lose the CAS race"
        );
    }

    /// put_resource_status with an absent resourceVersion is 422 for kinds whose upstream
    /// strategy forbids unconditional update (a blind overwrite would clobber concurrent writers).
    #[tokio::test]
    async fn put_resource_status_absent_rv_is_422_when_kind_forbids_unconditional_update() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let obj = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "no-rv-node" },
            "spec": { "drivers": [] }
        });
        let key = "/registry/storage.k8s.io/csinodes/no-rv-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Body has no resourceVersion — must succeed (unconditional write).
        let body = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "no-rv-node" },
            "status": { "ready": false }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "no-rv-node".into(),
            )),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = result.err().expect(
            "CSINode's strategy forbids unconditional update, so a status PUT without \
             resourceVersion must be rejected",
        );
        assert_eq!(err.0, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err.1.message.contains("must be specified for an update"));
    }

    /// put_resource_status against an EXISTING object with an explicit `resourceVersion: "0"`
    /// in the body must succeed, not fail with 409 AlreadyExists.
    ///
    /// This is the sig-scheduling node-status conformance scenario: the test's BeforeEach
    /// does `nodeCopy.ResourceVersion = "0"; cs.CoreV1().Nodes().UpdateStatus(...)` on an
    /// already-existing node to force the write through regardless of the node's current
    /// (possibly stale) resourceVersion — real kube-apiserver treats resourceVersion 0 on an
    /// Update as "unconditional", not as "must not exist". Before the fix,
    /// parse_resource_version mapped "0" to `Some(0)`, which `Store::put` interprets as
    /// create-only, so writing status onto an existing node spuriously 409'd with
    /// "Node already exists" and broke both the BeforeEach and the mirrored AfterEach cleanup.
    #[tokio::test]
    async fn put_resource_status_explicit_zero_rv_is_unconditional_write_on_existing_object() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": { "name": "lima-node-5" },
            "status": { "capacity": { "cpu": "4" } }
        });
        let key = "/registry/nodes/lima-node-5";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&node).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Mirrors predicates.go: fetch, set ResourceVersion="0", PUT the full status back
        // with an extended resource added to capacity.
        let body = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": { "name": "lima-node-5", "resourceVersion": "0" },
            "status": { "capacity": { "cpu": "4", "example.com/beardsecond": "1000" } }
        });
        let result = put_resource_status(
            axum::extract::State(state),
            axum::extract::Path(("".into(), "v1".into(), "nodes".into(), "lima-node-5".into())),
            axum::Extension(test_user()),
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        assert!(
            result.is_ok(),
            "resourceVersion \"0\" against an existing node must be treated as an \
             unconditional update, not rejected with 409 AlreadyExists: {:?}",
            result.err().map(|e| e.0)
        );
    }

    /// put_namespaced_resource_status with a stale resourceVersion in the body must return 409.
    ///
    /// This is the PDB conformance scenario: the DisruptionController holds a snapshot at rv=R0,
    /// the test's UpdateStatus advances the store to R1, then the controller's stale PUT (still
    /// body rv=R0) must get 409 so it retries with a fresh GET and preserves disruptedPods.
    /// Without this fix the controller's write was accepted unconditionally, wiping disruptedPods.
    #[tokio::test]
    async fn put_namespaced_resource_status_stale_rv_returns_409_else_concurrent_writers_clobber() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let pdb = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": { "name": "cas-pdb", "namespace": "default" },
            "spec": { "minAvailable": 1 }
        });
        let key = "/registry/policy/poddisruptionbudgets/default/cas-pdb";
        let rv1 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pdb).unwrap()),
                None,
            )
            .await
            .unwrap();
        // Advance the store to rv2 (peer writer succeeded with a genuine change — the store
        // suppresses no-op writes, so disruptedPods must actually differ from the first write).
        let mut pdb2 = pdb.clone();
        pdb2["metadata"]["resourceVersion"] = serde_json::json!(rv1.to_string());
        pdb2["status"] = serde_json::json!({"disruptedPods": {"pod-a": "2024-01-01T00:00:00Z"}});
        let rv2 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pdb2).unwrap()),
                Some(rv1),
            )
            .await
            .unwrap();
        assert!(rv2 > rv1, "rv must advance after second write");

        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // PUT body carries the now-stale rv1 — must be rejected with 409.
        let body = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": { "name": "cas-pdb", "namespace": "default", "resourceVersion": rv1.to_string() },
            "status": { "disruptedPods": {}, "disruptionsAllowed": 1 }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "policy".into(),
                "v1".into(),
                "default".into(),
                "poddisruptionbudgets".into(),
                "cas-pdb".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "stale-rv PUT to put_namespaced_resource_status must return 409 — \
                 the PDB conformance test fails when the DisruptionController's stale write \
                 is accepted unconditionally and wipes disruptedPods"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "stale resourceVersion in namespaced PUT /status body must produce 409 — \
             controllers must retry from fresh GET, not silently clobber concurrent writes"
        );
    }

    /// put_namespaced_resource_status with an absent resourceVersion is 422 for kinds whose
    /// upstream strategy forbids unconditional update.
    #[tokio::test]
    async fn put_namespaced_resource_status_absent_rv_is_422_when_kind_forbids_unconditional_update(
    ) {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let pdb = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": { "name": "norev-pdb", "namespace": "default" },
            "spec": { "minAvailable": 1 }
        });
        let key = "/registry/policy/poddisruptionbudgets/default/norev-pdb";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&pdb).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // No resourceVersion in body — must succeed unconditionally.
        let body = serde_json::json!({
            "apiVersion": "policy/v1",
            "kind": "PodDisruptionBudget",
            "metadata": { "name": "norev-pdb", "namespace": "default" },
            "status": { "disruptionsAllowed": 2 }
        });
        let result = put_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "policy".into(),
                "v1".into(),
                "default".into(),
                "poddisruptionbudgets".into(),
                "norev-pdb".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await;
        let err = result.err().expect(
            "PodDisruptionBudget's strategy forbids unconditional update, so a status PUT \
             without resourceVersion must be rejected",
        );
        assert_eq!(err.0, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err.1.message.contains("must be specified for an update"));
    }

    fn json_patch_headers() -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json-patch+json"),
        );
        h
    }

    /// JSON Patch on /status with a spec-targeting op must be rejected 422.
    ///
    /// A client that has `patch <resource>/status` RBAC must not be able to write
    /// spec fields by sending a JSON Patch with path "/spec/...". Without this guard,
    /// privilege escalation allows overwriting the resource spec via the /status route.
    #[tokio::test]
    async fn patch_resource_status_json_patch_targeting_spec_is_rejected_422() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "spec-guard-node" },
            "spec": { "drivers": [{"name": "original.csi.io"}] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/spec-guard-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!([
            {"op": "replace", "path": "/spec/drivers/0/name", "value": "attacker.csi.io"}
        ]);
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "spec-guard-node".into(),
            )),
            axum::Extension(test_user()),
            json_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "JSON Patch with /spec path on /status subresource must be rejected — \
                 a client with only patch status RBAC must not be able to overwrite spec"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "spec-targeting JSON Patch on /status must return 422 — \
             privilege escalation: patch status can write spec without this guard"
        );

        // Confirm spec was NOT modified.
        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["spec"]["drivers"][0]["name"], "original.csi.io",
            "spec.drivers must not be modified by a /status JSON Patch with a /spec path"
        );
    }

    /// JSON Patch on /status with a /status/* op succeeds.
    ///
    /// Legitimate controllers that PATCH /status with JSON Patch using /status/* paths
    /// must continue to work after the path-isolation guard is added.
    #[tokio::test]
    async fn patch_resource_status_json_patch_targeting_status_succeeds() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "status-ok-node" },
            "spec": { "drivers": [] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/status-ok-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!([
            {"op": "add", "path": "/status/ready", "value": true}
        ]);
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "status-ok-node".into(),
            )),
            axum::Extension(test_user()),
            json_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        assert!(
            result.is_ok(),
            "JSON Patch with /status/* path on /status subresource must succeed — \
             the path-isolation guard must not block legitimate status writes"
        );
    }

    /// JSON Patch on namespaced /status with a spec-targeting op must be rejected 422.
    ///
    /// Same privilege-escalation guard as the cluster-scoped variant, applied to the
    /// namespaced code path. A client with `patch deployments/status` must not write spec.
    #[tokio::test]
    async fn patch_namespaced_resource_status_json_patch_targeting_spec_is_rejected_422() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "guarded-deploy", "namespace": "default" },
            "spec": { "replicas": 3 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/guarded-deploy";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!([
            {"op": "replace", "path": "/spec/replicas", "value": 0}
        ]);
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "guarded-deploy".into(),
            )),
            None,
            json_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "JSON Patch with /spec path on namespaced /status subresource must be rejected — \
                 a client with only patch deployments/status RBAC must not overwrite spec.replicas"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "spec-targeting JSON Patch on namespaced /status must return 422 — \
             without this guard, patch status RBAC can silently scale down a Deployment"
        );

        // Confirm spec.replicas was NOT modified.
        let stored = store.get(key).await.unwrap().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        assert_eq!(
            v["spec"]["replicas"], 3,
            "spec.replicas must not be modified by a /status JSON Patch with /spec path"
        );
    }

    /// JSON Patch on namespaced /status with a /status/* op succeeds.
    ///
    /// The guard must permit legitimate status writes via /status/* paths.
    #[tokio::test]
    async fn patch_namespaced_resource_status_json_patch_targeting_status_succeeds() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "status-write-deploy", "namespace": "default" },
            "spec": { "replicas": 1 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/status-write-deploy";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!([
            {"op": "add", "path": "/status/replicas", "value": 1}
        ]);
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "status-write-deploy".into(),
            )),
            None,
            json_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        assert!(
            result.is_ok(),
            "JSON Patch with /status/* path on namespaced /status subresource must succeed — \
             the guard must not block legitimate controller status writes"
        );
    }

    // ---------------------------------------------------------------------------
    // Regression tests for PATCH /status CAS (the PUT sibling was fixed but PATCH
    // was left reading the stored object's RV — unconditional writes).
    // ---------------------------------------------------------------------------

    /// PATCH cluster-scoped /status with a stale resourceVersion must return 409 Conflict.
    ///
    /// Without this fix, patch_resource_status used current.resource_version() (the stored
    /// object's RV, just fetched) as the CAS token — always matches, making every PATCH
    /// unconditional. A controller holding a stale snapshot silently clobbers concurrent writes.
    #[tokio::test]
    async fn patch_resource_status_stale_rv_returns_409_else_concurrent_controllers_clobber() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "stale-node" },
            "spec": { "drivers": [] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/stale-node";
        let rv1 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Advance to rv2 (simulates a concurrent controller write).
        let mut csinode2 = csinode.clone();
        csinode2["status"]["ready"] = serde_json::json!(true);
        let rv2 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode2).unwrap()),
                Some(rv1),
            )
            .await
            .unwrap();
        assert!(rv2 > rv1, "rv must advance");

        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Patch carries the stale rv1 in metadata.resourceVersion.
        let patch = serde_json::json!({
            "metadata": { "resourceVersion": rv1.to_string() },
            "status": { "phase": "Failed" }
        });
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "stale-node".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "PATCH /status with stale resourceVersion must return 409 — \
                 without CAS, concurrent controllers silently overwrite each other's status"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "stale resourceVersion in PATCH cluster-scoped /status must return 409 — \
             controllers must retry from a fresh GET when their snapshot is stale"
        );
    }

    /// PATCH cluster-scoped /status with no resourceVersion succeeds unconditionally.
    ///
    /// Clients that omit metadata.resourceVersion must not be broken by the PATCH CAS fix.
    #[tokio::test]
    async fn patch_resource_status_absent_rv_is_unconditional_write() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let csinode = serde_json::json!({
            "apiVersion": "storage.k8s.io/v1",
            "kind": "CSINode",
            "metadata": { "name": "norev-node" },
            "spec": { "drivers": [] },
            "status": {}
        });
        let key = "/registry/storage.k8s.io/csinodes/norev-node";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&csinode).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({"status": {"phase": "Ready"}});
        let result = patch_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "storage.k8s.io".into(),
                "v1".into(),
                "csinodes".into(),
                "norev-node".into(),
            )),
            axum::Extension(test_user()),
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        assert!(
            result.is_ok(),
            "PATCH cluster-scoped /status without metadata.resourceVersion must succeed — \
             the PATCH CAS fix must not break clients that omit the resourceVersion"
        );
    }

    /// PATCH namespaced /status with a stale resourceVersion must return 409 Conflict.
    ///
    /// Same OCC contract as the cluster-scoped variant, applied to the namespaced path.
    /// Without this fix, a controller updating deployments/status with a stale snapshot
    /// silently clobbers the Deployment controller's concurrent status write.
    #[tokio::test]
    async fn patch_namespaced_resource_status_stale_rv_returns_409_else_concurrent_controllers_clobber(
    ) {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "stale-status-deploy", "namespace": "default" },
            "spec": { "replicas": 1 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/stale-status-deploy";
        let rv1 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();

        // Advance to rv2 (simulates a concurrent Deployment controller write).
        let mut deploy2 = deploy.clone();
        deploy2["status"]["readyReplicas"] = serde_json::json!(1);
        let rv2 = store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy2).unwrap()),
                Some(rv1),
            )
            .await
            .unwrap();
        assert!(rv2 > rv1, "rv must advance");

        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Patch carries the stale rv1.
        let patch = serde_json::json!({
            "metadata": { "resourceVersion": rv1.to_string() },
            "status": { "replicas": 3, "readyReplicas": 0 }
        });
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "stale-status-deploy".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!(
                "PATCH namespaced /status with stale resourceVersion must return 409 — \
                 without CAS, a controller with a stale snapshot silently clobbers concurrent writes"
            ),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::CONFLICT,
            "stale resourceVersion in PATCH namespaced /status must return 409 — \
             controllers must retry from a fresh GET; without this they silently lose updates"
        );
    }

    /// PATCH namespaced /status with no resourceVersion succeeds unconditionally.
    ///
    /// Clients that omit metadata.resourceVersion must not be broken by the PATCH CAS fix.
    #[tokio::test]
    async fn patch_namespaced_resource_status_absent_rv_is_unconditional_write() {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let deploy = serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": { "name": "norev-status-deploy", "namespace": "default" },
            "spec": { "replicas": 1 },
            "status": {}
        });
        let key = "/registry/apps/deployments/default/norev-status-deploy";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = crate::state::AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let patch = serde_json::json!({"status": {"replicas": 3, "readyReplicas": 1}});
        let result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "norev-status-deploy".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await;

        assert!(
            result.is_ok(),
            "PATCH namespaced /status without metadata.resourceVersion must succeed — \
             the PATCH CAS fix must not break controllers that omit the resourceVersion"
        );
    }

    /// PUT and PATCH on /status must stamp kind/apiVersion on the response even when the
    /// request body (and the stored object) omit them.
    ///
    /// UpdateStatus() in typed and dynamic clients decodes the response body and requires
    /// TypeMeta to resolve the object's Go type; without kind/apiVersion the client returns
    /// "Object 'Kind' is missing", which is exactly what breaks the
    /// '[sig-apps] Deployment should run the lifecycle of a Deployment' conformance test
    /// (it calls UpdateStatus on the Deployment after mutating replicas).
    ///
    /// This test fails if the inject_type_meta call is removed from either status handler.
    #[tokio::test]
    async fn status_put_and_patch_responses_always_include_type_meta() {
        use axum::body::to_bytes;
        use axum::response::IntoResponse;

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = crate::state::AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        // Stored object omits kind/apiVersion, simulating a client that never set TypeMeta.
        let deploy_without_type_meta = serde_json::json!({
            "metadata": { "name": "notm-deploy", "namespace": "default", "resourceVersion": "1" },
            "spec": { "replicas": 1 }
        });
        let key = "/registry/apps/deployments/default/notm-deploy";
        store
            .put(
                key,
                bytes::Bytes::from(serde_json::to_vec(&deploy_without_type_meta).unwrap()),
                None,
            )
            .await
            .unwrap();

        // PUT body also omits kind/apiVersion — the server must stamp TypeMeta regardless.
        let put_body = serde_json::json!({
            "metadata": { "name": "notm-deploy", "namespace": "default" },
            "status": { "replicas": 3, "readyReplicas": 1 }
        });
        let put_result = put_namespaced_resource_status(
            axum::extract::State(state.clone()),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "notm-deploy".into(),
            )),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&put_body).unwrap()),
        )
        .await
        .expect("PUT /status must succeed")
        .into_response();
        let put_body_bytes = to_bytes(put_result.into_body(), usize::MAX).await.unwrap();
        let put_json: serde_json::Value = serde_json::from_slice(&put_body_bytes).unwrap();
        assert_eq!(
            put_json["kind"], "Deployment",
            "PUT /status response must include kind even when the request and stored body omit it; \
             UpdateStatus() clients reject responses missing TypeMeta"
        );
        assert_eq!(
            put_json["apiVersion"], "apps/v1",
            "PUT /status response must include apiVersion even when the request and stored body omit it"
        );

        // PATCH body also omits kind/apiVersion.
        let patch = serde_json::json!({"status": {"replicas": 3, "readyReplicas": 2}});
        let patch_result = patch_namespaced_resource_status(
            axum::extract::State(state),
            axum::extract::Path((
                "apps".into(),
                "v1".into(),
                "default".into(),
                "deployments".into(),
                "notm-deploy".into(),
            )),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        )
        .await
        .expect("PATCH /status must succeed")
        .into_response();
        let patch_body_bytes = to_bytes(patch_result.into_body(), usize::MAX)
            .await
            .unwrap();
        let patch_json: serde_json::Value = serde_json::from_slice(&patch_body_bytes).unwrap();
        assert_eq!(
            patch_json["kind"], "Deployment",
            "PATCH /status response must include kind even when the request and stored body omit it; \
             UpdateStatus() clients reject responses missing TypeMeta"
        );
        assert_eq!(
            patch_json["apiVersion"], "apps/v1",
            "PATCH /status response must include apiVersion even when the request and stored body omit it"
        );
    }

    /// Every PUT status-subresource handler must reject a non-object (scalar/array) status
    /// before persisting it, or a corrupted status crashes the apiserver the next time any
    /// in-place status stamper (`apply_delete_policy`, `merge_approval_conditions`, ...)
    /// indexes it. Two prior review rounds each missed a subset of these handlers by
    /// checking only the ones a reviewer happened to look at — round 1 fixed the
    /// merge-patch handlers, round 2 fixed two more PATCH sites plus DiD sweep guards, and
    /// still missed the entire PUT path. Rather than trust a human to re-enumerate every
    /// handler by hand a fourth time, this test greps every `.rs` file under
    /// `src/handlers/` for the naming convention every PUT status handler in this codebase
    /// follows (`fn put_..._status` / `fn replace_..._status`) and fails the moment a new
    /// one is added without calling the shared guard.
    #[test]
    fn every_status_put_handler_guards_against_non_object_status() {
        // put_namespace_status and replace_pod_status are exempt from calling the guard
        // directly: both round-trip the incoming status through a typed struct
        // (`decode_status_put` -> `serde_json::from_value::<T>` then `serde_json::to_value`)
        // before ever assigning it back, so a scalar/array status is structurally impossible
        // to produce there — `to_value` on a struct always yields a JSON object.
        //
        // put_namespaced_resource_status is a thin delegate to
        // `put_namespaced_resource_status_guarded`, which is scanned itself.
        const TYPED_SAFE: &[&str] = &[
            "put_namespace_status",
            "replace_pod_status",
            "put_namespaced_resource_status",
        ];

        let handlers_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers");
        let mut checked = Vec::new();
        let mut unguarded = Vec::new();

        for entry in std::fs::read_dir(&handlers_dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", handlers_dir.display()))
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            for (name, body) in status_put_handler_bodies(&source) {
                checked.push(name.clone());
                if TYPED_SAFE.contains(&name.as_str()) {
                    continue;
                }
                if !body.contains("reject_non_object_status(")
                    && !body.contains("replace_status_field(")
                    && !body.contains("replace_status_field_dynamic(")
                {
                    unguarded.push(format!("{name} in {}", path.display()));
                }
            }
        }

        assert!(
            checked.len() >= 6,
            "sanity check: expected at least 6 status-subresource PUT handlers \
             (put_resource_status, put_namespaced_resource_status, put_cr_status, \
             put_crd_status, replace_pod_status, put_namespace_status), found {} — did the \
             put_/replace_ + \"status\" naming convention change (this test would otherwise \
             pass vacuously)?",
            checked.len()
        );
        assert!(
            unguarded.is_empty(),
            "status-subresource PUT handler(s) persist a raw status value without \
             rejecting a non-object (scalar/array) status first: {unguarded:?} — a scalar \
             status corrupts the object's schema and panics the next in-place status \
             stamper, crashing the apiserver for every other request in flight. Call \
             replace_status_field, replace_status_field_dynamic, or reject_non_object_status \
             before persisting, or add the handler to TYPED_SAFE with a comment proving it \
             structurally cannot store a non-object status."
        );
    }

    /// A guard call *inside* only one patch-content-type branch is not enough: round 3
    /// added `reject_non_object_status` inside the merge/strategic-merge arm and the
    /// `PatchType::Json` arm right next to it stayed unguarded, because
    /// `validate_status_json_patch_paths` explicitly permits a whole-`/status` replace and
    /// nothing re-checked the result afterward. Every PATCH status-subresource handler must
    /// call the guard (directly, or as the dispatch-miss fallback inside
    /// `decode_status_patch`'s own convergence point) somewhere textually AFTER the
    /// `match patch_type { ... }` block closes, so it is reached no matter which arm ran,
    /// rather than nested inside one specific arm.
    #[test]
    fn every_status_patch_handler_guards_non_object_status_outside_any_branch() {
        let handlers_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers");
        let mut checked = Vec::new();
        let mut unguarded = Vec::new();

        for entry in std::fs::read_dir(&handlers_dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", handlers_dir.display()))
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            for (name, body) in patch_status_handler_bodies(&source) {
                // Only handlers that dispatch on PatchType::Json are exposed to this bug
                // class — e.g. patch_pod_status rejects every content-type but
                // merge/strategic-merge with 415, so it never reaches a JSON Patch arm.
                if !body.contains("PatchType::Json") {
                    continue;
                }
                checked.push(name.clone());

                let guarded = match text_after_match_patch_type_block(&body) {
                    Some(tail) => {
                        tail.contains("reject_non_object_status(")
                            || tail.contains("replace_status_field(")
                    }
                    None => false,
                };
                if !guarded {
                    unguarded.push(format!("{name} in {}", path.display()));
                }
            }
        }

        assert!(
            checked.len() >= 4,
            "sanity check: expected at least 4 JSON-Patch-capable PATCH status-subresource \
             handlers (patch_resource_status, patch_namespaced_resource_status, \
             patch_cr_status, patch_crd_status), found {} — did the patch_ + \"status\" \
             naming convention or the PatchType::Json dispatch change (this test would \
             otherwise pass vacuously)?",
            checked.len()
        );
        assert!(
            unguarded.is_empty(),
            "PATCH status-subresource handler(s) guard a non-object status only inside one \
             patch-content-type branch (or not at all), not at a shared convergence point \
             reached by every branch: {unguarded:?} — a per-branch guard has been missed for \
             a different content-type in three review rounds running. Call \
             reject_non_object_status (or replace_status_field) as its own top-level \
             statement right after the `match patch_type` block, before the store write, so \
             JSON Patch, merge, and strategic-merge patches are all covered by the same \
             check."
        );
    }

    /// Rounds 1-4 closed every `/status` subresource hole this bug class hid in — round 5's
    /// independent re-enumeration then found it hiding on the OTHER axis: `patch_namespace`,
    /// the MAIN `/api/v1/namespaces/{name}` PATCH handler (not `/status`), applied a
    /// merge-patch to the whole stored object body and restored only `metadata.uid`. A body
    /// `{"status":"x"}` therefore persisted a scalar status using only ordinary `namespaces`
    /// `patch` rights — no `namespaces/status` rights needed — corrupting the object exactly
    /// like the four `/status` holes did, just reached through a different endpoint.
    ///
    /// This test covers that other axis: every MAIN-resource (non-status) handler that
    /// itself persists a write (calls `.put(`, as opposed to a thin wrapper delegating to an
    /// already-covered handler like `do_patch`) must restore whatever status is already
    /// stored rather than trust the request body — following the `stored_status` naming
    /// convention `do_patch` (resource.rs) established, which every fixed site in this repo
    /// (including this round's `patch_namespace`/`replace_crd`/`patch_crd` fixes) already
    /// uses. A handler that never touches `status` at all is listed in SAFE with a comment
    /// proving it structurally cannot.
    #[test]
    fn every_main_resource_write_handler_preserves_stored_status() {
        // Verified by reading each one: `patch_ephemeral_containers` only ever writes
        // `spec.ephemeralContainers` and never reads `incoming["status"]`; `patch_approval`
        // only ever writes `status.conditions` from a typed `CertificateSigningRequestStatus`
        // round-trip (a scalar body value fails to deserialize and is silently ignored via
        // `.ok()`), and unconditionally restores `spec`/`status.certificate` regardless of
        // patch type; `patch_pod_resize`'s `apply_resize_patch` never reads
        // `incoming["status"]` either, only stamping the fixed leaf `status.resize` behind
        // its own is-object-or-null guard (not the `stored_status` convention, but not a
        // whole-body clobber this test is about).
        const SAFE: &[&str] = &[
            "patch_ephemeral_containers",
            "patch_approval",
            "patch_pod_resize",
        ];

        let handlers_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/handlers");
        let mut checked = Vec::new();
        let mut unguarded = Vec::new();

        for entry in std::fs::read_dir(&handlers_dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", handlers_dir.display()))
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            for (name, body) in main_resource_handler_bodies(&source) {
                // A handler whose own body never calls a Store write entry point doesn't
                // persist anything itself — it's a thin wrapper delegating to an
                // already-checked handler (patch_resource/patch_namespaced_resource ->
                // do_patch, the core.rs/certificates.rs wrappers -> resource.rs, the scale
                // PATCH handlers -> their shared *_impl). Nothing new to check.
                if !calls_store_write_entry_point(&body) {
                    continue;
                }
                checked.push(name.clone());
                if SAFE.contains(&name.as_str()) {
                    continue;
                }
                if !body.contains("stored_status") {
                    unguarded.push(format!("{name} in {}", path.display()));
                }
            }
        }

        assert!(
            checked.len() >= 10,
            "sanity check: expected at least 10 main-resource write handlers (replace_namespace, \
             patch_namespace, replace_resource, replace_namespaced_resource, replace_cr, \
             replace_cr_namespaced, patch_cr, patch_cr_namespaced, replace_crd, patch_crd, \
             replace_pod, patch_pod, ...), found {} — did the replace_/patch_ naming \
             convention change (this test would otherwise pass vacuously)?",
            checked.len()
        );
        assert!(
            unguarded.is_empty(),
            "main-resource (non-status) write handler(s) can persist the request body's \
             `status` field without restoring the stored value first: {unguarded:?} — a \
             caller holding only ordinary (non-status-subresource) write rights could \
             persist a scalar status and later panic the next in-place status stamper, \
             crashing the apiserver for every other request in flight. Capture \
             `stored_status` before applying the patch/replace and restore it after (see \
             do_patch in resource.rs), or add the handler to SAFE with a comment proving it \
             structurally cannot touch status."
        );
    }

    /// Extracts `(function_name, body)` for every top-level `pub`/`pub(crate)` function in
    /// `source` whose name satisfies `matches_name`. Deliberately requires the signature to
    /// start at column 0 (`line.starts_with("pub")`) so indented `#[tokio::test] async fn
    /// ..._status_...()` test functions inside `mod tests` are never mistaken for a
    /// production handler.
    fn handler_bodies_matching(
        source: &str,
        matches_name: impl Fn(&str) -> bool,
    ) -> Vec<(String, String)> {
        let mut results = Vec::new();
        let lines: Vec<&str> = source.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if let Some(name) = line
                .starts_with("pub")
                .then(|| line.find("fn "))
                .flatten()
                .map(|fn_idx| {
                    let after = &line[fn_idx + 3..];
                    let end = after
                        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .unwrap_or(after.len());
                    after[..end].to_string()
                })
            {
                if matches_name(&name) {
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
            }
            i += 1;
        }
        results
    }

    /// Naming convention every status-subresource PUT handler in this codebase follows.
    fn status_put_handler_bodies(source: &str) -> Vec<(String, String)> {
        handler_bodies_matching(source, |name| {
            (name.starts_with("put_") || name.starts_with("replace_")) && name.contains("status")
        })
    }

    /// Naming convention every status-subresource PATCH handler in this codebase follows.
    fn patch_status_handler_bodies(source: &str) -> Vec<(String, String)> {
        handler_bodies_matching(source, |name| {
            name.starts_with("patch_") && name.contains("status")
        })
    }

    /// Returns the text of `body` starting right after the closing `}` of its first
    /// `match patch_type { ... }` block, or `None` if no such block is found. Used to prove a
    /// guard call is reached regardless of which `PatchType` arm ran, without hard-coding the
    /// exact indentation the guard call sits at — the guard may itself be wrapped in an
    /// unrelated `if`/`match` (e.g. a dispatch-first-then-fallback structure), which pushes
    /// it deeper than a bare top-level statement without making it per-branch.
    fn text_after_match_patch_type_block(body: &str) -> Option<&str> {
        let start = body.find("match patch_type")?;
        let open = start + body[start..].find('{')?;
        let mut depth = 0i32;
        let mut started = false;
        for (i, ch) in body[open..].char_indices() {
            if ch == '{' {
                depth += 1;
                started = true;
            } else if ch == '}' {
                depth -= 1;
                if started && depth == 0 {
                    return Some(&body[open + i + 1..]);
                }
            }
        }
        None
    }

    /// Naming convention every MAIN-resource (non-status) mutating handler in this codebase
    /// follows: a full-object PUT is always named `replace_*`, a PATCH is always `patch_*`.
    fn main_resource_handler_bodies(source: &str) -> Vec<(String, String)> {
        handler_bodies_matching(source, |name| {
            (name.starts_with("patch_") || name.starts_with("replace_")) && !name.contains("status")
        })
    }

    /// Every `Store` method that actually persists new object bytes, as called from
    /// handler source text. `create_if_namespace_active` wraps `put` internally (see
    /// `Store::create_if_namespace_active`'s default impl in store/src/lib.rs) — listed
    /// separately here because a handler persisting solely through it has no literal
    /// `.put(` substring in its own body and would otherwise be silently skipped by
    /// `every_main_resource_write_handler_preserves_stored_status`.
    fn calls_store_write_entry_point(body: &str) -> bool {
        const STORE_WRITE_ENTRY_POINTS: &[&str] = &[
            ".put(",
            ".create_if_namespace_active(",
            ".commit(",
            ".pending(",
        ];
        STORE_WRITE_ENTRY_POINTS
            .iter()
            .any(|entry_point| body.contains(entry_point))
    }

    /// `every_main_resource_write_handler_preserves_stored_status` only inspects handlers
    /// whose body trips this detector — a future handler that persists solely through
    /// `create_if_namespace_active` (skipping `put` entirely) must not be silently exempted
    /// from the stored_status check just because that method's name doesn't contain the
    /// literal substring `.put(`. Fails on revert: narrowing `calls_store_write_entry_point`
    /// back to only `.put(` makes the `create_if_namespace_active`-only case below return
    /// false.
    #[test]
    fn calls_store_write_entry_point_catches_create_if_namespace_active_only_handlers() {
        assert!(
            calls_store_write_entry_point("state.store.put(&key, bytes, None).await"),
            "a handler calling .put( directly must be detected"
        );
        assert!(
            calls_store_write_entry_point(
                "state.store.create_if_namespace_active(Some(&ns_key), &key, bytes).await"
            ),
            "a handler persisting solely via create_if_namespace_active (which wraps put \
             internally) must still be detected, not silently skipped by the completeness \
             scan just because its body lacks the literal substring \".put(\""
        );
        assert!(
            !calls_store_write_entry_point("state.store.get(&key).await"),
            "a handler that only reads from the store must not be flagged as a write handler"
        );
    }

    /// Upstream validates a status write after mutating admission, so a webhook that rewrites
    /// the status into something invalid must be refused rather than persisted; validating
    /// only the pre-mutation body would let the Job carry a negative count.
    #[tokio::test]
    async fn job_status_write_is_validated_after_mutating_webhooks() {
        use base64::Engine as _;
        let router = axum::Router::new().route(
            "/webhook",
            axum::routing::post(|| async {
                let patch = serde_json::json!([
                    {"op": "add", "path": "/status/active", "value": -1}
                ]);
                let patch_b64 = base64::engine::general_purpose::STANDARD
                    .encode(serde_json::to_string(&patch).unwrap());
                axum::Json(serde_json::json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {"uid": "u", "allowed": true,
                                 "patch": patch_b64, "patchType": "JSONPatch"}
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = crate::handlers::test_support::make_state_with_store(store.clone());
        let mwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "MutatingWebhookConfiguration",
            "metadata": {"name": "bad-status"},
            "webhooks": [{
                "name": "bad-status.example.com",
                "clientConfig": {"url": format!("http://{addr}/webhook")},
                "rules": [{"apiGroups": ["batch"], "apiVersions": ["v1"],
                           "resources": ["jobs/status"], "operations": ["UPDATE"]}],
                "failurePolicy": "Fail",
                "sideEffects": "None",
                "admissionReviewVersions": ["v1"]
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/mutatingwebhookconfigurations/bad-status",
                bytes::Bytes::from(serde_json::to_vec(&mwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let old = serde_json::json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "j", "namespace": "default"},
            "spec": {"completions": 1, "parallelism": 1, "completionMode": "NonIndexed"},
            "status": {}
        });
        let mut new = old.clone();
        new["status"] = serde_json::json!({"active": 1});
        let err = admit_status_write(
            &state,
            &AdmissionTarget {
                group: "batch",
                version: "v1",
                resource: "jobs/status",
                name: "j",
                namespace: Some("default"),
                user: None,
                dry_run: false,
            },
            &old,
            new,
            "Job",
        )
        .await
        .expect_err("a webhook-produced negative status.active must be rejected");
        assert!(
            err.1.message.contains("status.active"),
            "wrong error: {}",
            err.1.message
        );
    }

    async fn quota_state() -> AppState<SqliteStore> {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let quota = serde_json::json!({
            "apiVersion": "v1",
            "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "ns" },
            "spec": { "hard": { "pods": "2" } }
        });
        store
            .put(
                "/registry/resourcequotas/ns/q",
                bytes::Bytes::from(serde_json::to_vec(&quota).unwrap()),
                None,
            )
            .await
            .unwrap();
        AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        )
    }

    fn quota_path() -> axum::extract::Path<(String, String, String, String, String)> {
        axum::extract::Path((
            "".into(),
            "v1".into(),
            "ns".into(),
            "resourcequotas".into(),
            "q".into(),
        ))
    }

    /// A pod create persists the pod and only then adds it to `status.used`, all under the
    /// namespace's quota lock. A controller status write that landed in between would carry the
    /// persisted pod, and the adjustment would count it a second time: the next create is
    /// refused for a quota that still has room.
    #[tokio::test]
    async fn quota_status_put_waits_for_the_namespace_quota_lock() {
        let state = quota_state().await;
        let held = state.quota_admission_locks.lock("ns").await;
        let body = serde_json::json!({
            "apiVersion": "v1", "kind": "ResourceQuota",
            "metadata": { "name": "q", "namespace": "ns" },
            "status": { "used": { "pods": "1" } }
        });
        let put = put_namespaced_resource_status(
            axum::extract::State(state.clone()),
            quota_path(),
            None,
            json_headers(),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        );
        tokio::pin!(put);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut put)
                .await
                .is_err(),
            "a ResourceQuota status PUT completed while a pod create held the namespace lock"
        );
        drop(held);
        assert!(
            put.await.is_ok(),
            "the PUT must proceed once the lock is free"
        );
    }

    #[tokio::test]
    async fn quota_status_patch_waits_for_the_namespace_quota_lock() {
        let state = quota_state().await;
        let held = state.quota_admission_locks.lock("ns").await;
        let patch = serde_json::json!({ "status": { "used": { "pods": "1" } } });
        let patch = patch_namespaced_resource_status(
            axum::extract::State(state.clone()),
            quota_path(),
            None,
            merge_patch_headers(),
            bytes::Bytes::from(serde_json::to_vec(&patch).unwrap()),
        );
        tokio::pin!(patch);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut patch)
                .await
                .is_err(),
            "a ResourceQuota status PATCH completed while a pod create held the namespace lock"
        );
        drop(held);
        assert!(
            patch.await.is_ok(),
            "the PATCH must proceed once the lock is free"
        );
    }

    #[tokio::test]
    async fn status_write_to_other_kinds_ignores_the_quota_lock() {
        let state = quota_state().await;
        let _held = state.quota_admission_locks.lock("ns").await;
        assert!(quota_status_lock(&state, "", "pods", "ns").await.is_none());
    }
}
