//! Validation for PersistentVolume, PersistentVolumeClaim and VolumeAttachment, mirroring
//! upstream release-1.37 `pkg/apis/core/validation` (`ValidatePersistentVolumeSpec`,
//! `ValidatePersistentVolumeClaimSpec`) and `pkg/apis/storage/validation`
//! (`validateVolumeAttachmentSpec`). Each returns every error, like a `field.ErrorList`. On
//! update, values upstream grandfathers (a PV node affinity label value, a PVC selector label
//! value, a PVC dataSource apiGroup) stay allowed when the stored object already held one.
//!
//! CSIDriver has nothing to add: upstream's required `attachRequired`, `podInfoOnMount` and
//! `storageCapacity` are filled by defaulting before validation, so a spec-less CSIDriver is valid.

use super::storage_validation_sources::{
    cleans_to_root, csi_driver_name_errors, invalid_each, is_blank, is_empty_list,
    label_selector_errors, node_selector_errors, node_selector_has_invalid_label_value,
    range_error, text, validate_pv_source,
};
use crate::cel_runtime::format::{is_dns1123_label, is_dns1123_subdomain};
use crate::cel_runtime::quantity::{go_syntax, Quantity};
use crate::field_manager::go_quote;
use crate::status::FieldError;
use serde_json::Value;

const ACCESS_MODES: [&str; 4] = [
    "ReadOnlyMany",
    "ReadWriteMany",
    "ReadWriteOnce",
    "ReadWriteOncePod",
];
const RECLAIM_POLICIES: [&str; 3] = ["Delete", "Recycle", "Retain"];
const VOLUME_MODES: [&str; 2] = ["Block", "Filesystem"];
const MAX_ATTACHED_VOLUME_METADATA_SIZE: usize = 256 * (1 << 10);
const MAX_VOLUME_ERROR_MESSAGE_SIZE: usize = 1024;

fn quoted_list(items: &[&str]) -> String {
    items
        .iter()
        .map(|i| go_quote(i))
        .collect::<Vec<_>>()
        .join(", ")
}

fn name_errors(obj: &Value, errs: &mut Vec<FieldError>) {
    let name = text(&obj["metadata"]["name"]);
    if !name.is_empty() {
        invalid_each(errs, "metadata.name", name, is_dns1123_subdomain(name));
    }
}

fn quantity_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The `accessModes` enum and the ReadWriteOncePod mixing rule.
fn access_mode_errors(errs: &mut Vec<FieldError>, modes: &Value, path: &str) {
    let (mut rwop, mut other) = (false, false);
    for mode in modes.as_array().into_iter().flatten() {
        let mode = text(mode);
        let supported = ACCESS_MODES.contains(&mode);
        if !supported {
            errs.push(FieldError::not_supported(
                path,
                go_quote(mode),
                &quoted_list(&ACCESS_MODES),
            ));
        }
        if mode == "ReadWriteOncePod" {
            rwop = true;
        } else if supported {
            other = true;
        }
    }
    if rwop && other {
        errs.push(FieldError::forbidden(
            path,
            "may not use ReadWriteOncePod with other access modes",
        ));
    }
}

fn nonpositive_errors(errs: &mut Vec<FieldError>, path: &str, raw: &str) {
    if Quantity::parse(raw).is_ok_and(|q| q.sign() <= 0) {
        errs.push(FieldError::invalid(
            path,
            go_quote(raw),
            "must be greater than zero",
        ));
    }
}

/// `%#v` of the `core.ResourceList` upstream reports for an unsupported capacity.
fn resource_list_syntax(capacity: &Value) -> String {
    let Some(map) = capacity.as_object() else {
        return "core.ResourceList(nil)".into();
    };
    if map.is_empty() {
        return "core.ResourceList{}".into();
    }
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by_key(|(k, _)| k.as_str());
    let items: Vec<String> = entries
        .iter()
        .map(|(k, v)| {
            let raw = quantity_text(v).unwrap_or_default();
            format!(
                "{}:{}",
                go_quote(k),
                go_syntax(&raw).unwrap_or_else(|| go_quote(&raw))
            )
        })
        .collect();
    format!("core.ResourceList{{{}}}", items.join(", "))
}

fn capacity_errors(errs: &mut Vec<FieldError>, capacity: &Value) {
    let entries: Vec<_> = capacity.as_object().into_iter().flatten().collect();
    if entries.is_empty() {
        errs.push(FieldError::required("spec.capacity", ""));
    }
    if !entries.iter().any(|(k, _)| k.as_str() == "storage") || entries.len() > 1 {
        errs.push(FieldError::not_supported(
            "spec.capacity",
            resource_list_syntax(capacity),
            "\"storage\"",
        ));
    }
    let mut entries = entries;
    entries.sort_by_key(|(k, _)| k.as_str());
    for (key, value) in entries {
        let path = format!("spec.capacity[{key}]");
        let Some(raw) = quantity_text(value) else {
            continue;
        };
        let Ok(q) = Quantity::parse(&raw) else {
            continue;
        };
        if q.sign() < 0 {
            errs.push(FieldError::invalid(
                &path,
                q.value(),
                "must be a valid resource quantity",
            ));
        }
        nonpositive_errors(errs, &path, &raw);
    }
}

/// `ValidatePersistentVolumeSpec`. `inline` is the VolumeAttachment `inlineVolumeSpec` context.
fn validate_pv_spec(
    spec: &Value,
    pv_name: &str,
    inline: bool,
    path: &str,
    allow_invalid_label_value: bool,
    volume_attributes_class: bool,
) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let at = |key: &str| format!("{path}.{key}");
    const INLINE: &str = "in the context of inline volumes";
    if inline {
        if !spec["claimRef"].is_null() {
            errs.push(FieldError::forbidden(
                &at("claimRef"),
                &format!("may not be specified {INLINE}"),
            ));
        }
        if spec["capacity"].as_object().is_some_and(|m| !m.is_empty()) {
            errs.push(FieldError::forbidden(
                &at("capacity"),
                &format!("may not be specified {INLINE}"),
            ));
        }
        if spec["csi"].is_null() {
            errs.push(FieldError::required(
                &at("csi"),
                &format!("has to be specified {INLINE}"),
            ));
        }
    }
    if is_empty_list(&spec["accessModes"]) {
        errs.push(FieldError::required(&at("accessModes"), ""));
    }
    access_mode_errors(&mut errs, &spec["accessModes"], &at("accessModes"));
    if !inline {
        capacity_errors(&mut errs, &spec["capacity"]);
    }

    let policy = text(&spec["persistentVolumeReclaimPolicy"]);
    if !policy.is_empty() {
        if inline {
            if policy != "Retain" {
                errs.push(FieldError::forbidden(
                    &at("persistentVolumeReclaimPolicy"),
                    &format!("may only be Retain {INLINE}"),
                ));
            }
        } else if !RECLAIM_POLICIES.contains(&policy) {
            errs.push(FieldError::not_supported(
                &at("persistentVolumeReclaimPolicy"),
                go_quote(policy),
                &quoted_list(&RECLAIM_POLICIES),
            ));
        }
    }

    let node_affinity = &spec["nodeAffinity"];
    if !node_affinity.is_null() {
        if inline {
            errs.push(FieldError::forbidden(
                &at("nodeAffinity"),
                &format!("may not be specified {INLINE}"),
            ));
        } else if node_affinity["required"].is_null() {
            errs.push(FieldError::required(
                &at("nodeAffinity.required"),
                "must specify required node constraints",
            ));
        } else {
            errs.extend(node_selector_errors(
                &node_affinity["required"],
                allow_invalid_label_value,
                &at("nodeAffinity.required"),
            ));
        }
    }
    let node_affinity_specified = !inline && !node_affinity.is_null();

    let mut volumes = 0;
    for (key, reported) in PV_SOURCES {
        let source = &spec[key];
        if source.is_null() {
            continue;
        }
        if volumes > 0 && key != "flexVolume" {
            errs.push(FieldError::forbidden(
                &at(reported),
                "may not specify more than 1 volume type",
            ));
            continue;
        }
        volumes += 1;
        errs.extend(validate_pv_source(key, source, path, pv_name));
        if key == "local" && !node_affinity_specified {
            errs.push(FieldError::required(
                &at("nodeAffinity"),
                "Local volume requires node affinity",
            ));
        }
    }
    if volumes == 0 {
        errs.push(FieldError::required(path, "must specify a volume type"));
    }

    if spec["hostPath"]["path"]
        .as_str()
        .is_some_and(cleans_to_root)
        && policy == "Recycle"
    {
        errs.push(FieldError::forbidden(
            &at("persistentVolumeReclaimPolicy"),
            "may not be 'recycle' for a hostPath mount of '/'",
        ));
    }

    let class = text(&spec["storageClassName"]);
    if !class.is_empty() {
        if inline {
            errs.push(FieldError::forbidden(
                &at("storageClassName"),
                &format!("may not be specified {INLINE}"),
            ));
        } else {
            invalid_each(
                &mut errs,
                &at("storageClassName"),
                class,
                is_dns1123_subdomain(class),
            );
        }
    }
    if let Some(mode) = spec["volumeMode"].as_str() {
        if inline {
            if mode != "Filesystem" {
                errs.push(FieldError::forbidden(
                    &at("volumeMode"),
                    &format!("may not specify volumeMode other than Filesystem {INLINE}"),
                ));
            }
        } else if !VOLUME_MODES.contains(&mode) {
            errs.push(FieldError::not_supported(
                &at("volumeMode"),
                go_quote(mode),
                &quoted_list(&VOLUME_MODES),
            ));
        }
    }
    if let (Some(vac), true) = (
        spec["volumeAttributesClassName"].as_str(),
        volume_attributes_class,
    ) {
        if vac.is_empty() {
            errs.push(FieldError::required(
                &at("volumeAttributesClassName"),
                "an empty string is disallowed",
            ));
        } else {
            invalid_each(
                &mut errs,
                &at("volumeAttributesClassName"),
                vac,
                is_dns1123_subdomain(vac),
            );
        }
        if spec["csi"].is_null() {
            errs.push(FieldError::required(
                &at("csi"),
                "has to be specified when using volumeAttributesClassName",
            ));
        }
    }
    errs
}

/// `(JSON key, path segment upstream reports)` in `ValidatePersistentVolumeSpec` order.
const PV_SOURCES: [(&str, &str); 22] = [
    ("hostPath", "hostPath"),
    ("gcePersistentDisk", "gcePersistentDisk"),
    ("awsElasticBlockStore", "awsElasticBlockStore"),
    ("glusterfs", "glusterfs"),
    ("flocker", "flocker"),
    ("nfs", "nfs"),
    ("rbd", "rbd"),
    ("quobyte", "quobyte"),
    ("cephfs", "cephFS"),
    ("iscsi", "iscsi"),
    ("cinder", "cinder"),
    ("fc", "fc"),
    ("flexVolume", "flexVolume"),
    ("azureFile", "azureFile"),
    ("vsphereVolume", "vsphereVolume"),
    ("photonPersistentDisk", "photonPersistentDisk"),
    ("portworxVolume", "portworxVolume"),
    ("azureDisk", "azureDisk"),
    ("scaleIO", "scaleIO"),
    ("local", "local"),
    ("storageos", "storageos"),
    ("csi", "csi"),
];

/// `ValidationOptionsForPersistentVolume`.
fn allow_invalid_node_affinity_value(old: Option<&Value>) -> bool {
    old.is_some_and(|o| {
        let required = &o["spec"]["nodeAffinity"]["required"];
        !required.is_null() && node_selector_has_invalid_label_value(required)
    })
}

fn validate_persistent_volume(obj: &Value, old: Option<&Value>) -> Vec<FieldError> {
    let mut errs = Vec::new();
    name_errors(obj, &mut errs);
    errs.extend(validate_pv_spec(
        &obj["spec"],
        text(&obj["metadata"]["name"]),
        false,
        "spec",
        allow_invalid_node_affinity_value(old),
        true,
    ));
    errs
}

fn data_source_errors(errs: &mut Vec<FieldError>, source: &Value, path: &str, allow_group: bool) {
    let kind = text(&source["kind"]);
    if is_blank(&source["name"]) {
        errs.push(FieldError::required(&format!("{path}.name"), ""));
    }
    if kind.is_empty() {
        errs.push(FieldError::required(&format!("{path}.kind"), ""));
    }
    let group = text(&source["apiGroup"]);
    if group.is_empty() && kind != "PersistentVolumeClaim" {
        errs.push(FieldError::invalid(
            path,
            go_quote(kind),
            "must be 'PersistentVolumeClaim' when referencing the default apiGroup",
        ));
    }
    if !group.is_empty() && !allow_group {
        invalid_each(
            errs,
            &format!("{path}.apiGroup"),
            group,
            is_dns1123_subdomain(group),
        );
    }
    let ns = text(&source["namespace"]);
    if !ns.is_empty() {
        invalid_each(errs, &format!("{path}.namespace"), ns, is_dns1123_label(ns));
    }
}

fn validate_persistent_volume_claim(obj: &Value, old: Option<&Value>) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    name_errors(obj, &mut errs);
    if is_empty_list(&spec["accessModes"]) {
        errs.push(FieldError::required(
            "spec.accessModes",
            "at least 1 access mode is required",
        ));
    }
    if !spec["selector"].is_null() {
        let allow_invalid_value = old.is_some_and(|o| {
            !o["spec"]["selector"].is_null()
                && !label_selector_errors(&o["spec"]["selector"], false, "").is_empty()
        });
        errs.extend(label_selector_errors(
            &spec["selector"],
            allow_invalid_value,
            "spec.selector",
        ));
    }
    access_mode_errors(&mut errs, &spec["accessModes"], "spec.accessModes");

    let storage = &spec["resources"]["requests"]["storage"];
    match quantity_text(storage) {
        None => errs.push(FieldError::required("spec.resources[storage]", "")),
        Some(raw) => nonpositive_errors(&mut errs, "spec.resources[storage]", &raw),
    }

    let class = text(&spec["storageClassName"]);
    if !class.is_empty() {
        invalid_each(
            &mut errs,
            "spec.storageClassName",
            class,
            is_dns1123_subdomain(class),
        );
    }
    if let Some(mode) = spec["volumeMode"].as_str() {
        if !VOLUME_MODES.contains(&mode) {
            errs.push(FieldError::not_supported(
                "spec.volumeMode",
                go_quote(mode),
                &quoted_list(&VOLUME_MODES),
            ));
        }
    }

    let allow_group = old.is_some_and(|o| {
        !o["spec"]["dataSource"]["apiGroup"].is_null()
            || !o["spec"]["dataSourceRef"]["apiGroup"].is_null()
    });
    let (source, source_ref) = (&spec["dataSource"], &spec["dataSourceRef"]);
    if !source.is_null() {
        data_source_errors(&mut errs, source, "spec.dataSource", allow_group);
    }
    if !source_ref.is_null() {
        data_source_errors(&mut errs, source_ref, "spec.dataSourceRef", allow_group);
    }
    if !source_ref.is_null() && !is_blank(&source_ref["namespace"]) {
        if !source.is_null() {
            errs.push(FieldError::invalid(
                "spec",
                "spec.dataSource",
                "may not be specified when dataSourceRef.namespace is specified",
            ));
        }
    } else if !source.is_null()
        && !source_ref.is_null()
        && (source["apiGroup"] != source_ref["apiGroup"]
            || source["kind"] != source_ref["kind"]
            || source["name"] != source_ref["name"])
    {
        errs.push(FieldError::invalid(
            "spec",
            "spec.dataSource",
            "must match dataSourceRef",
        ));
    }
    if let Some(vac) = spec["volumeAttributesClassName"]
        .as_str()
        .filter(|v| !v.is_empty())
    {
        invalid_each(
            &mut errs,
            "spec.volumeAttributesClassName",
            vac,
            is_dns1123_subdomain(vac),
        );
    }
    errs
}

fn volume_error(errs: &mut Vec<FieldError>, e: &Value, path: &str) {
    if e.is_null() {
        return;
    }
    if text(&e["message"]).len() > MAX_VOLUME_ERROR_MESSAGE_SIZE {
        errs.push(FieldError::too_long(
            &format!("{path}.message"),
            MAX_VOLUME_ERROR_MESSAGE_SIZE,
        ));
    }
    if let Some(code) = e["errorCode"].as_i64().filter(|c| *c < 0) {
        errs.push(FieldError::invalid(
            &format!("{path}.errorCode"),
            code,
            range_error(0, i64::from(i32::MAX)),
        ));
    }
}

fn validate_volume_attachment(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    name_errors(obj, &mut errs);
    csi_driver_name_errors(&mut errs, "spec.attacher", text(&spec["attacher"]));
    let source = &spec["source"];
    let inline = !source["inlineVolumeSpec"].is_null();
    let pv_name = &source["persistentVolumeName"];
    const EXACTLY_ONE: &str =
        "must specify exactly one of inlineVolumeSpec and persistentVolumeName";
    match (inline, !pv_name.is_null()) {
        (false, false) => errs.push(FieldError::required("spec.source", EXACTLY_ONE)),
        (true, true) => errs.push(FieldError::forbidden("spec.source", EXACTLY_ONE)),
        (false, true) if is_blank(pv_name) => errs.push(FieldError::required(
            "spec.source.persistentVolumeName",
            "must specify non empty persistentVolumeName",
        )),
        (true, false) => errs.extend(validate_pv_spec(
            &source["inlineVolumeSpec"],
            "",
            true,
            "spec.source.inlineVolumeSpec",
            false,
            false,
        )),
        _ => {}
    }
    invalid_each(
        &mut errs,
        "spec.nodeName",
        text(&spec["nodeName"]),
        is_dns1123_subdomain(text(&spec["nodeName"])),
    );

    let status = &obj["status"];
    let metadata_size: usize = status["attachmentMetadata"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| k.len() + text(v).len())
        .sum();
    if metadata_size > MAX_ATTACHED_VOLUME_METADATA_SIZE {
        errs.push(FieldError::too_long(
            "status.attachmentMetadata",
            MAX_ATTACHED_VOLUME_METADATA_SIZE,
        ));
    }
    volume_error(&mut errs, &status["attachError"], "status.attachError");
    volume_error(&mut errs, &status["detachError"], "status.detachError");

    if let Some(name) = pv_name.as_str() {
        invalid_each(
            &mut errs,
            "spec.source.persistentVolumeName",
            name,
            is_dns1123_subdomain(name),
        );
    }
    errs
}

/// Field errors for the kinds validated here; `None` when `(group, plural)` is not one. `old`
/// is the stored object on update.
pub(crate) fn validate(
    group: &str,
    plural: &str,
    old: Option<&Value>,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    Some(match (group, plural) {
        ("", "persistentvolumes") => ("PersistentVolume", validate_persistent_volume(obj, old)),
        ("", "persistentvolumeclaims") => (
            "PersistentVolumeClaim",
            validate_persistent_volume_claim(obj, old),
        ),
        ("storage.k8s.io", "volumeattachments") => {
            ("VolumeAttachment", validate_volume_attachment(obj))
        }
        _ => return None,
    })
}
