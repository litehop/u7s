//! Required-field validation for PersistentVolume, PersistentVolumeClaim and VolumeAttachment,
//! mirroring upstream release-1.37 `pkg/apis/core/validation` (`ValidatePersistentVolumeSpec`,
//! `ValidatePersistentVolumeClaimSpec`) and `pkg/apis/storage/validation`
//! (`validateVolumeAttachmentSpec`). Each returns every error, like a `field.ErrorList`. Format,
//! enum, range and per-volume-source checks are not ported.
//!
//! CSIDriver has nothing to add: upstream's required `attachRequired`, `podInfoOnMount` and
//! `storageCapacity` are filled by defaulting before validation, so a spec-less CSIDriver is valid.

use crate::status::FieldError;
use serde_json::Value;

const DNS1123_SUBDOMAIN_MSG: &str = "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character (e.g. 'example.com', regex used for validation is '[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*')";

fn is_blank(v: &Value) -> bool {
    v.as_str().is_none_or(str::is_empty)
}

fn is_empty_list(v: &Value) -> bool {
    v.as_array().is_none_or(Vec::is_empty)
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

fn validate_persistent_volume(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    if is_empty_list(&spec["accessModes"]) {
        errs.push(FieldError::required("spec.accessModes", ""));
    }
    let capacity = &spec["capacity"];
    if capacity.as_object().is_none_or(|m| m.is_empty()) {
        errs.push(FieldError::required("spec.capacity", ""));
        let shown = if capacity.is_object() {
            "core.ResourceList{}"
        } else {
            "core.ResourceList(nil)"
        };
        errs.push(FieldError::not_supported(
            "spec.capacity",
            shown,
            "\"storage\"",
        ));
    }

    let node_affinity = &spec["nodeAffinity"];
    if !node_affinity.is_null() && node_affinity["required"].is_null() {
        errs.push(FieldError::required(
            "spec.nodeAffinity.required",
            "must specify required node constraints",
        ));
    }

    let mut volumes = 0;
    for (key, path) in PV_SOURCES {
        if spec[key].is_null() {
            continue;
        }
        if volumes > 0 && key != "flexVolume" {
            errs.push(FieldError::forbidden(
                &format!("spec.{path}"),
                "may not specify more than 1 volume type",
            ));
            continue;
        }
        volumes += 1;
        if key == "local" && node_affinity.is_null() {
            errs.push(FieldError::required(
                "spec.nodeAffinity",
                "Local volume requires node affinity",
            ));
        }
    }
    if volumes == 0 {
        errs.push(FieldError::required("spec", "must specify a volume type"));
    }
    errs
}

fn validate_persistent_volume_claim(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    if is_empty_list(&spec["accessModes"]) {
        errs.push(FieldError::required(
            "spec.accessModes",
            "at least 1 access mode is required",
        ));
    }
    if spec["resources"]["requests"]["storage"].is_null() {
        errs.push(FieldError::required("spec.resources[storage]", ""));
    }
    errs
}

fn validate_volume_attachment(obj: &Value) -> Vec<FieldError> {
    let spec = &obj["spec"];
    let mut errs = Vec::new();
    if is_blank(&spec["attacher"]) {
        errs.push(FieldError::required("spec.attacher", ""));
    }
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
        _ => {}
    }
    if is_blank(&spec["nodeName"]) {
        errs.push(FieldError::invalid(
            "spec.nodeName",
            "\"\"",
            DNS1123_SUBDOMAIN_MSG,
        ));
    }
    errs
}

/// Field errors for the kinds validated here; `None` when `(group, plural)` is not one.
pub(crate) fn validate(
    group: &str,
    plural: &str,
    obj: &Value,
) -> Option<(&'static str, Vec<FieldError>)> {
    Some(match (group, plural) {
        ("", "persistentvolumes") => ("PersistentVolume", validate_persistent_volume(obj)),
        ("", "persistentvolumeclaims") => (
            "PersistentVolumeClaim",
            validate_persistent_volume_claim(obj),
        ),
        ("storage.k8s.io", "volumeattachments") => {
            ("VolumeAttachment", validate_volume_attachment(obj))
        }
        _ => return None,
    })
}
