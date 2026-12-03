//! `metadata.labels`, `metadata.annotations` and `metadata.ownerReferences` validation, matching
//! apimachinery's `ValidateLabels` / `ValidateAnnotations` / `ValidateOwnerReferences`.

use serde_json::Value;

use crate::admission::AdmissionContext;
use crate::cel_runtime::format::Format;
use crate::status::{Status, StatusError};

const TOTAL_ANNOTATION_SIZE_LIMIT_B: usize = 256 * (1 << 10);

fn invalid(path: &str, value: &str, msg: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_default();
    format!("{path}: Invalid value: {quoted}: {msg}")
}

/// Decodes a request body's `metadata`, treating an absent one as empty. A field of the wrong
/// type is a 400 (upstream's decode error); falling back to defaults would store the object
/// with all its metadata silently dropped, and unvalidated.
pub(crate) fn decode_request_meta(meta: &Value) -> Result<crate::types::ObjectMeta, StatusError> {
    if meta.is_null() {
        return Ok(Default::default());
    }
    serde::Deserialize::deserialize(meta)
        .map_err(|e| Status::bad_request(format!("invalid metadata: {e}")))
}

/// Violations of `meta`'s labels and annotations, reported under `prefix` + `labels` /
/// `annotations` (`metadata.` for an object, `spec.template.` for a pod template).
fn meta_violations(meta: &Value, prefix: &str) -> Vec<String> {
    let mut errs = Vec::new();
    if let Some(labels) = meta["labels"].as_object() {
        let path = format!("{prefix}labels");
        for (k, v) in labels {
            for m in Format::QualifiedName.validate(k) {
                errs.push(invalid(&path, k, &m));
            }
            if let Some(v) = v.as_str() {
                for m in Format::LabelValue.validate(v) {
                    errs.push(invalid(&path, v, &m));
                }
            }
        }
    }
    if let Some(annotations) = meta["annotations"].as_object() {
        let path = format!("{prefix}annotations");
        let mut total = 0usize;
        for (k, v) in annotations {
            total += k.len() + v.as_str().map_or(0, str::len);
            for m in Format::QualifiedName.validate(&k.to_lowercase()) {
                errs.push(invalid(&path, k, &m));
            }
        }
        if total > TOTAL_ANNOTATION_SIZE_LIMIT_B {
            errs.push(format!(
                "{path}: Too long: may not be more than {TOTAL_ANNOTATION_SIZE_LIMIT_B} bytes"
            ));
        }
    }
    errs
}

/// `ValidateOwnerReferences`: `path` is `metadata.ownerReferences`.
fn owner_reference_violations(refs: &[Value], path: &str) -> Vec<String> {
    let str_of = |r: &Value, k: &str| r[k].as_str().unwrap_or("").to_string();
    let mut errs = Vec::new();
    let mut first_controller: Option<String> = None;
    for (i, r) in refs.iter().enumerate() {
        let at = format!("{path}[{i}]");
        let api_version = str_of(r, "apiVersion");
        let kind = str_of(r, "kind");
        let required = |field: &str| format!("{at}.{field}: Required value: must not be empty");
        let slashes = api_version.matches('/').count();
        let (group, version) = api_version.split_once('/').unwrap_or(("", &api_version));
        if api_version.is_empty() {
            errs.push(required("apiVersion"));
        } else if slashes > 1 || version.is_empty() {
            errs.push(invalid(
                &format!("{at}.apiVersion"),
                &api_version,
                "must be <group>/<version> or <version>",
            ));
        }
        for field in ["kind", "name", "uid"] {
            if str_of(r, field).is_empty() {
                errs.push(required(field));
            }
        }
        if group.is_empty() && version == "v1" && kind == "Event" {
            errs.push(format!(
                "{at}: Invalid value: {r}: /v1, Kind=Event is disallowed from being an owner"
            ));
        }
        if r["controller"].as_bool() == Some(true) {
            let cur = format!("{kind}/{}", str_of(r, "name"));
            match &first_controller {
                Some(first) => errs.push(format!(
                    "{path}: Invalid value: {}: Only one reference can have Controller set to true. Found \"true\" in references for {first} and {cur}",
                    Value::Array(refs.to_vec())
                )),
                None => first_controller = Some(cur),
            }
        }
    }
    errs
}

/// Where a workload kind embeds its pod template, as the JSON path from the object root and
/// upstream's field-path prefix (`ValidatePodTemplateSpec` reports `<path>.labels`).
fn pod_template_location(
    group: &str,
    resource: &str,
) -> Option<(&'static [&'static str], &'static str)> {
    // Upstream's status and scale strategies reset the spec to the stored one and never
    // validate the template, so a stored object with a bad template must stay writable there.
    let (resource, sub) = resource.split_once('/').unwrap_or((resource, ""));
    if matches!(sub, "status" | "scale") {
        return None;
    }
    match (group, resource) {
        ("apps", "deployments" | "replicasets" | "statefulsets" | "daemonsets")
        | ("batch", "jobs")
        | ("", "replicationcontrollers") => Some((&["spec", "template"], "spec.template.")),
        ("batch", "cronjobs") => Some((
            &["spec", "jobTemplate", "spec", "template"],
            "spec.jobTemplate.spec.template.",
        )),
        ("", "podtemplates") => Some((&["template"], "template.")),
        _ => None,
    }
}

/// Violations in upstream's wording, labels before annotations; empty when the object conforms.
/// Workload kinds also have their pod template's labels and annotations checked.
pub(crate) fn metadata_violations(object: &Value, group: &str, resource: &str) -> Vec<String> {
    let mut errs = meta_violations(&object["metadata"], "metadata.");
    if let Some(refs) = object["metadata"]["ownerReferences"].as_array() {
        errs.extend(owner_reference_violations(refs, "metadata.ownerReferences"));
    }
    if let Some((path, prefix)) = pod_template_location(group, resource) {
        let template = path.iter().fold(object, |v, key| &v[*key]);
        errs.extend(meta_violations(&template["metadata"], prefix));
    }
    errs
}

/// Rejects a CREATE/UPDATE body whose labels or annotations upstream's `ValidateObjectMeta`
/// would refuse. Every write path reaches this through the validating admission chain, so no
/// kind (built-in, CRD instance, Node) or verb (PUT, PATCH, apply, subresource) can store
/// a label the kubelet or a selector could never round-trip.
pub(crate) fn validate_write(
    ctx: &AdmissionContext<'_>,
    object: &Value,
) -> Result<(), StatusError> {
    if ctx.operation != "CREATE" && ctx.operation != "UPDATE" {
        return Ok(());
    }
    // `managedFields: [{}]` is upstream's documented ownership reset and is resolved by the
    // field manager, so it is not part of what must decode here.
    let mut meta = object["metadata"].clone();
    if let Some(m) = meta.as_object_mut() {
        m.remove("managedFields");
    }
    decode_request_meta(&meta)?;
    let errs = metadata_violations(object, ctx.group, ctx.resource);
    if errs.is_empty() {
        return Ok(());
    }
    let kind = object["kind"].as_str().unwrap_or(ctx.resource);
    let kind = if ctx.group.is_empty() {
        kind.to_string()
    } else {
        format!("{kind}.{}", ctx.group)
    };
    let name = object["metadata"]["name"].as_str().unwrap_or(ctx.name);
    let detail = match errs.as_slice() {
        [only] => only.clone(),
        _ => format!("[{}]", errs.join(", ")),
    };
    Err(Status::unprocessable_entity(format!(
        "{kind} \"{name}\" is invalid: {detail}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn label_value_over_63_chars_is_rejected_like_upstream() {
        let v = "a".repeat(64);
        let errs =
            metadata_violations(&json!({"metadata": {"labels": {"k": v}}}), "", "configmaps");
        assert_eq!(
            errs,
            vec![format!(
                "metadata.labels: Invalid value: \"{v}\": must be no more than 63 characters"
            )]
        );
    }

    #[test]
    fn nul_in_label_key_or_value_is_rejected_so_kcm_nul_packing_cannot_be_forged() {
        for labels in [json!({"k": "x\u{0}app\u{0}web"}), json!({"k\u{0}x": "v"})] {
            let errs = metadata_violations(&json!({"metadata": {"labels": labels}}), "", "pods");
            assert!(!errs.is_empty(), "NUL label accepted: {labels}");
        }
    }

    fn owner(patch: Value) -> Value {
        let mut r =
            json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "rs", "uid": "u1"});
        for (k, v) in patch.as_object().unwrap() {
            if v.is_null() {
                r.as_object_mut().unwrap().remove(k);
            } else {
                r[k] = v.clone();
            }
        }
        r
    }

    fn owner_errs(refs: Vec<Value>) -> Vec<String> {
        metadata_violations(
            &json!({"metadata": {"ownerReferences": refs}}),
            "",
            "configmaps",
        )
    }

    #[test]
    fn conforming_owner_references_pass_so_gc_and_adoption_keep_working() {
        let errs = owner_errs(vec![
            owner(json!({"controller": true})),
            owner(json!({"apiVersion": "v1", "kind": "Pod", "name": "p2", "uid": "u2"})),
        ]);
        assert!(errs.is_empty(), "{errs:?}");
    }

    #[test]
    fn owner_reference_missing_required_fields_are_rejected_with_upstream_paths() {
        for field in ["apiVersion", "kind", "name", "uid"] {
            assert_eq!(
                owner_errs(vec![owner(json!({field: null}))]),
                vec![format!(
                    "metadata.ownerReferences[0].{field}: Required value: must not be empty"
                )],
                "{field}"
            );
        }
        let errs = owner_errs(vec![owner(json!({})), owner(json!({"uid": ""}))]);
        assert_eq!(
            errs,
            vec!["metadata.ownerReferences[1].uid: Required value: must not be empty".to_string()]
        );
    }

    #[test]
    fn owner_reference_api_version_must_be_group_version_or_version() {
        for bad in ["a/b/c", "apps/"] {
            let errs = owner_errs(vec![owner(json!({"apiVersion": bad}))]);
            assert_eq!(
                errs,
                vec![format!(
                    "metadata.ownerReferences[0].apiVersion: Invalid value: \"{bad}\": must be <group>/<version> or <version>"
                )]
            );
        }
        for ok in ["v1", "apps/v1", "/v1"] {
            assert!(
                owner_errs(vec![owner(json!({"apiVersion": ok}))]).is_empty(),
                "{ok}"
            );
        }
    }

    #[test]
    fn at_most_one_controller_owner_so_two_controllers_cannot_both_claim_a_pod() {
        let errs = owner_errs(vec![
            owner(json!({"controller": true, "name": "a"})),
            owner(json!({"controller": false, "name": "b"})),
            owner(json!({"controller": true, "name": "c", "uid": "u3"})),
        ]);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].starts_with("metadata.ownerReferences: Invalid value: [")
                && errs[0].ends_with(
                    "Only one reference can have Controller set to true. Found \"true\" in references for ReplicaSet/a and ReplicaSet/c"
                ),
            "{errs:?}"
        );
    }

    #[test]
    fn v1_event_is_banned_as_an_owner() {
        let errs = owner_errs(vec![owner(
            json!({"apiVersion": "v1", "kind": "Event", "name": "e"}),
        )]);
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].starts_with("metadata.ownerReferences[0]: Invalid value: ")
                && errs[0].ends_with("/v1, Kind=Event is disallowed from being an owner"),
            "{errs:?}"
        );
        assert!(owner_errs(vec![owner(json!({"apiVersion": "x/v1", "kind": "Event"}))]).is_empty());
    }

    #[test]
    fn label_key_must_be_a_qualified_name() {
        let errs = metadata_violations(
            &json!({"metadata": {"labels": {"bad key": "v"}}}),
            "",
            "configmaps",
        );
        assert_eq!(errs.len(), 1);
        assert!(
            errs[0].starts_with("metadata.labels: Invalid value: \"bad key\": name part must"),
            "{errs:?}"
        );
    }

    #[test]
    fn conforming_labels_and_mixed_case_annotation_keys_pass() {
        let obj = json!({"metadata": {
            "labels": {"app.kubernetes.io/name": "x-1", "empty": ""},
            "annotations": {"Example.COM/Mixed": "anything at all"},
        }});
        assert!(metadata_violations(&obj, "", "configmaps").is_empty());
    }

    #[test]
    fn annotation_total_size_over_256kib_is_rejected() {
        let obj =
            json!({"metadata": {"annotations": {"a": "x".repeat(TOTAL_ANNOTATION_SIZE_LIMIT_B)}}});
        assert_eq!(
            metadata_violations(&obj, "", "configmaps"),
            vec!["metadata.annotations: Too long: may not be more than 262144 bytes".to_string()]
        );
    }

    #[test]
    fn annotation_key_with_invalid_chars_is_rejected() {
        let errs = metadata_violations(
            &json!({"metadata": {"annotations": {"a b": "v"}}}),
            "",
            "configmaps",
        );
        assert_eq!(errs.len(), 1, "{errs:?}");
    }
}
