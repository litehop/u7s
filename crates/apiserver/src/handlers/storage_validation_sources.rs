//! Per-volume-source, label selector and node selector checks shared by the PersistentVolume,
//! PersistentVolumeClaim and VolumeAttachment validators, mirroring the `validate*VolumeSource`
//! family in upstream release-1.37 `pkg/apis/core/validation` and `ValidateLabelSelector` in
//! apimachinery `meta/v1/validation`.

use crate::cel_runtime::format::{
    is_dns1123_label, is_dns1123_subdomain, is_qualified_name, is_valid_label_value,
};
use crate::field_manager::go_quote;
use crate::status::FieldError;
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

pub(super) fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

pub(super) fn is_blank(v: &Value) -> bool {
    text(v).is_empty()
}

pub(super) fn is_empty_list(v: &Value) -> bool {
    v.as_array().is_none_or(Vec::is_empty)
}

pub(super) fn invalid_each(errs: &mut Vec<FieldError>, path: &str, value: &str, msgs: Vec<String>) {
    errs.extend(
        msgs.into_iter()
            .map(|m| FieldError::invalid(path, go_quote(value), m)),
    );
}

pub(super) fn range_error(lo: i64, hi: i64) -> String {
    format!("must be between {lo} and {hi}, inclusive")
}

fn req_blank(errs: &mut Vec<FieldError>, obj: &Value, path: &str, key: &str) {
    if is_blank(&obj[key]) {
        errs.push(FieldError::required(&format!("{path}.{key}"), ""));
    }
}

fn go_string_slice(v: &Value) -> String {
    let items: Vec<String> = v
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| go_quote(text(s)))
        .collect();
    format!("[]string{{{}}}", items.join(", "))
}

fn quoted_list(items: &[&str]) -> String {
    items
        .iter()
        .map(|i| go_quote(i))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `ValidateLabelName`.
fn label_name_errors(errs: &mut Vec<FieldError>, path: &str, name: &str) {
    invalid_each(errs, path, name, is_qualified_name(name));
}

fn sorted_entries(v: &Value) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = v.as_object().into_iter().flatten().collect();
    entries.sort_by_key(|(k, _)| k.as_str());
    entries
}

/// `ValidateLabelSelector`. `allow_invalid_value` is the ratchet for a stored selector whose
/// matchExpressions values are not valid label values.
pub(super) fn label_selector_errors(
    sel: &Value,
    allow_invalid_value: bool,
    path: &str,
) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let labels_path = format!("{path}.matchLabels");
    for (k, v) in sorted_entries(&sel["matchLabels"]) {
        label_name_errors(&mut errs, &labels_path, k);
        invalid_each(
            &mut errs,
            &labels_path,
            text(v),
            is_valid_label_value(text(v)),
        );
    }
    for (i, expr) in sel["matchExpressions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let p = format!("{path}.matchExpressions[{i}]");
        let values = &expr["values"];
        match text(&expr["operator"]) {
            "In" | "NotIn" => {
                if is_empty_list(values) {
                    errs.push(FieldError::required(
                        &format!("{p}.values"),
                        "must be specified when `operator` is 'In' or 'NotIn'",
                    ));
                }
            }
            "Exists" | "DoesNotExist" => {
                if !is_empty_list(values) {
                    errs.push(FieldError::forbidden(
                        &format!("{p}.values"),
                        "may not be specified when `operator` is 'Exists' or 'DoesNotExist'",
                    ));
                }
            }
            op => errs.push(FieldError::invalid(
                &format!("{p}.operator"),
                go_quote(op),
                "not a valid selector operator",
            )),
        }
        label_name_errors(&mut errs, &format!("{p}.key"), text(&expr["key"]));
        if !allow_invalid_value {
            value_errors(&mut errs, &p, values);
        }
    }
    errs
}

fn value_errors(errs: &mut Vec<FieldError>, requirement_path: &str, values: &Value) {
    for (i, v) in values.as_array().into_iter().flatten().enumerate() {
        invalid_each(
            errs,
            &format!("{requirement_path}.values[{i}]"),
            text(v),
            is_valid_label_value(text(v)),
        );
    }
}

/// `LabelSelectorHasInvalidLabelValue`.
pub(super) fn label_selector_has_invalid_label_value(selector: &Value) -> bool {
    selector["matchExpressions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|e| e["values"].as_array().into_iter().flatten())
        .any(|v| !is_valid_label_value(text(v)).is_empty())
}

/// `helper.HasInvalidLabelValueInNodeSelectorTerms`.
pub(super) fn node_selector_has_invalid_label_value(selector: &Value) -> bool {
    selector["nodeSelectorTerms"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|t| t["matchExpressions"].as_array().into_iter().flatten())
        .flat_map(|e| e["values"].as_array().into_iter().flatten())
        .any(|v| !is_valid_label_value(text(v)).is_empty())
}

/// `ValidateNodeSelector`.
pub(super) fn node_selector_errors(
    selector: &Value,
    allow_invalid_value: bool,
    path: &str,
) -> Vec<FieldError> {
    let terms_path = format!("{path}.nodeSelectorTerms");
    if is_empty_list(&selector["nodeSelectorTerms"]) {
        return vec![FieldError::required(
            &terms_path,
            "must have at least one node selector term",
        )];
    }
    let mut errs = Vec::new();
    for (i, term) in selector["nodeSelectorTerms"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let tp = format!("{terms_path}[{i}]");
        for (j, req) in term["matchExpressions"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            node_requirement_errors(
                &mut errs,
                req,
                allow_invalid_value,
                &format!("{tp}.matchExpressions[{j}]"),
            );
        }
        for (j, req) in term["matchFields"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            node_field_requirement_errors(&mut errs, req, &format!("{tp}.matchFields[{j}]"));
        }
    }
    errs
}

fn node_requirement_errors(
    errs: &mut Vec<FieldError>,
    rq: &Value,
    allow_invalid_value: bool,
    p: &str,
) {
    let values = &rq["values"];
    let n = values.as_array().map_or(0, Vec::len);
    match text(&rq["operator"]) {
        "In" | "NotIn" => {
            if n == 0 {
                errs.push(FieldError::required(
                    &format!("{p}.values"),
                    "must be specified when `operator` is 'In' or 'NotIn'",
                ));
            }
        }
        "Exists" | "DoesNotExist" => {
            if n > 0 {
                errs.push(FieldError::forbidden(
                    &format!("{p}.values"),
                    "may not be specified when `operator` is 'Exists' or 'DoesNotExist'",
                ));
            }
        }
        "Gt" | "Lt" => {
            if n != 1 {
                errs.push(FieldError::required(
                    &format!("{p}.values"),
                    "must be specified single value when `operator` is 'Lt' or 'Gt'",
                ));
            }
        }
        op => errs.push(FieldError::invalid(
            &format!("{p}.operator"),
            go_quote(op),
            "not a valid selector operator",
        )),
    }
    label_name_errors(errs, &format!("{p}.key"), text(&rq["key"]));
    if !allow_invalid_value {
        value_errors(errs, p, values);
    }
}

fn node_field_requirement_errors(errs: &mut Vec<FieldError>, rq: &Value, p: &str) {
    let values = &rq["values"];
    match text(&rq["operator"]) {
        "In" | "NotIn" => {
            if values.as_array().map_or(0, Vec::len) != 1 {
                errs.push(FieldError::required(
                    &format!("{p}.values"),
                    "must be only one value when `operator` is 'In' or 'NotIn' for node field selector",
                ));
            }
        }
        op => errs.push(FieldError::invalid(
            &format!("{p}.operator"),
            go_quote(op),
            "not a valid selector operator",
        )),
    }
    let key = text(&rq["key"]);
    if key == "metadata.name" {
        for (i, v) in values.as_array().into_iter().flatten().enumerate() {
            invalid_each(
                errs,
                &format!("{p}.values[{i}]"),
                text(v),
                is_dns1123_subdomain(text(v)),
            );
        }
    } else {
        errs.push(FieldError::invalid(
            &format!("{p}.key"),
            go_quote(key),
            "not a valid field selector key",
        ));
    }
}

fn path_no_backsteps(errs: &mut Vec<FieldError>, path: &str, target: &str) {
    for part in target.split('/') {
        if part == ".." {
            errs.push(FieldError::invalid(
                path,
                go_quote(target),
                "must not contain '..'",
            ));
        }
    }
}

/// `path.Clean(p) == "/"`.
pub(super) fn cleans_to_root(p: &str) -> bool {
    p.starts_with('/')
        && p.split('/').fold(0i32, |depth, seg| match seg {
            "" | "." => depth,
            ".." => (depth - 1).max(0),
            _ => depth + 1,
        }) == 0
}

/// `net.SplitHostPort` succeeding.
fn splits_host_port(s: &str) -> bool {
    let bad = |h: &str| h.contains(['[', ']']);
    if let Some(rest) = s.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return false;
        };
        let Some(port) = rest[end + 1..].strip_prefix(':') else {
            return false;
        };
        return !bad(port) && !port.contains(':');
    }
    match s.rfind(':') {
        Some(i) => !s[..i].contains(':') && !bad(s),
        None => false,
    }
}

fn iscsi_regex(kind: &str) -> &'static Regex {
    static IQN: OnceLock<Regex> = OnceLock::new();
    static EUI: OnceLock<Regex> = OnceLock::new();
    static NAA: OnceLock<Regex> = OnceLock::new();
    let (cell, re) = match kind {
        "iqn" => (&IQN, r"iqn\.\d{4}-\d{2}\.([[:alnum:]\-.]+)(:[^,;*&$|\s]+)$"),
        "eui" => (&EUI, r"^eui.[[:alnum:]]{16}$"),
        _ => (&NAA, r"^naa.[[:alnum:]]{32}$"),
    };
    cell.get_or_init(|| Regex::new(re).expect("static pattern"))
}

fn iscsi_name_invalid(name: &str) -> bool {
    ["iqn", "eui", "naa"]
        .iter()
        .find(|k| name.starts_with(**k))
        .is_some_and(|k| !iscsi_regex(k).is_match(name))
}

fn has_iscsi_prefix(name: &str) -> bool {
    ["iqn", "eui", "naa"].iter().any(|k| name.starts_with(k))
}

fn validate_iscsi(src: &Value, pv_name: &str, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let portal = text(&src["targetPortal"]);
    if portal.is_empty() {
        errs.push(FieldError::required(&format!("{p}.targetPortal"), ""));
    }
    if !src["initiatorName"].is_null() && format!("{pv_name}:{portal}").len() > 64 {
        errs.push(FieldError::invalid(
            &format!("{p}.targetportal"),
            go_quote(portal),
            "Total length of <volume name>:<iscsi.targetPortal> must be under 64 characters if iscsi.initiatorName is specified.",
        ));
    }
    let iqn = text(&src["iqn"]);
    if iqn.is_empty() {
        errs.push(FieldError::required(&format!("{p}.iqn"), ""));
    } else if !has_iscsi_prefix(iqn) || iscsi_name_invalid(iqn) {
        errs.push(FieldError::invalid(
            &format!("{p}.iqn"),
            go_quote(iqn),
            "must be valid format",
        ));
    }
    let lun = src["lun"].as_i64().unwrap_or(0);
    if !(0..=255).contains(&lun) {
        errs.push(FieldError::invalid(
            &format!("{p}.lun"),
            lun,
            range_error(0, 255),
        ));
    }
    let chap = src["chapAuthDiscovery"].as_bool() == Some(true)
        || src["chapAuthSession"].as_bool() == Some(true);
    if chap && src["secretRef"].is_null() {
        errs.push(FieldError::required(&format!("{p}.secretRef"), ""));
    }
    if !src["secretRef"].is_null() && is_blank(&src["secretRef"]["name"]) {
        errs.push(FieldError::required(&format!("{p}.secretRef.name"), ""));
    }
    if let Some(initiator) = src["initiatorName"].as_str() {
        let path = format!("{p}.initiatorname");
        if !has_iscsi_prefix(initiator) || iscsi_name_invalid(initiator) {
            errs.push(FieldError::invalid(
                &path,
                go_quote(initiator),
                "must be valid format",
            ));
        }
    }
    errs
}

fn validate_fc(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let wwns = &src["targetWWNs"];
    let has_wwns = !is_empty_list(wwns);
    let has_wwids = !is_empty_list(&src["wwids"]);
    if !has_wwns && !has_wwids {
        errs.push(FieldError::required(
            &format!("{p}.targetWWNs"),
            "must specify either targetWWNs or wwids, but not both",
        ));
    }
    if has_wwns && has_wwids {
        errs.push(FieldError::invalid(
            &format!("{p}.targetWWNs"),
            go_string_slice(wwns),
            "targetWWNs and wwids can not be specified simultaneously",
        ));
    }
    if has_wwns {
        match src["lun"].as_i64() {
            None => errs.push(FieldError::required(
                &format!("{p}.lun"),
                "lun is required if targetWWNs is specified",
            )),
            Some(lun) if !(0..=255).contains(&lun) => errs.push(FieldError::invalid(
                &format!("{p}.lun"),
                lun,
                range_error(0, 255),
            )),
            _ => {}
        }
    }
    errs
}

fn validate_flex(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    req_blank(&mut errs, src, p, "driver");
    for (k, _) in sorted_entries(&src["options"]) {
        let namespace = k.split_once('/').map_or(k.as_str(), |(ns, _)| ns);
        let normalized = format!(".{}", namespace.to_lowercase());
        if normalized.ends_with(".kubernetes.io") || normalized.ends_with(".k8s.io") {
            errs.push(FieldError::invalid(
                &format!("{p}.options[{k}]"),
                go_quote(k),
                "kubernetes.io and k8s.io namespaces are reserved",
            ));
        }
    }
    errs
}

fn validate_azure_disk(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    req_blank(&mut errs, src, p, "diskName");
    req_blank(&mut errs, src, p, "diskURI");
    if let Some(mode) = src["cachingMode"].as_str() {
        if !["None", "ReadOnly", "ReadWrite"].contains(&mode) {
            errs.push(FieldError::not_supported(
                &format!("{p}.cachingMode"),
                go_quote(mode),
                &quoted_list(&["None", "ReadOnly", "ReadWrite"]),
            ));
        }
    }
    let uri = text(&src["diskURI"]);
    if let Some(kind) = src["kind"].as_str() {
        if !["Dedicated", "Managed", "Shared"].contains(&kind) {
            errs.push(FieldError::not_supported(
                &format!("{p}.kind"),
                go_quote(kind),
                &quoted_list(&["Dedicated", "Managed", "Shared"]),
            ));
        }
    }
    // Upstream defaults an absent kind to Shared before validating.
    let kind = src["kind"].as_str().unwrap_or("Shared");
    if kind == "Managed" && !uri.starts_with("/subscriptions/") {
        errs.push(FieldError::not_supported(
            &format!("{p}.diskURI"),
            go_quote(uri),
            &quoted_list(&[
                "/subscriptions/{sub-id}/resourcegroups/{group-name}/providers/microsoft.compute/disks/{disk-id}",
            ]),
        ));
    }
    if kind != "Managed" && !uri.starts_with("https://") {
        errs.push(FieldError::not_supported(
            &format!("{p}.diskURI"),
            go_quote(uri),
            &quoted_list(&[
                "https://{account-name}.blob.core.windows.net/{container-name}/{disk-name}.vhd",
            ]),
        ));
    }
    errs
}

fn validate_storageos(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let name = text(&src["volumeName"]);
    if name.is_empty() {
        errs.push(FieldError::required(&format!("{p}.volumeName"), ""));
    } else {
        invalid_each(
            &mut errs,
            &format!("{p}.volumeName"),
            name,
            is_dns1123_label(name),
        );
    }
    let ns = text(&src["volumeNamespace"]);
    if !ns.is_empty() {
        invalid_each(
            &mut errs,
            &format!("{p}.volumeNamespace"),
            ns,
            is_dns1123_label(ns),
        );
    }
    if !src["secretRef"].is_null() {
        req_blank(
            &mut errs,
            &src["secretRef"],
            &format!("{p}.secretRef"),
            "name",
        );
        req_blank(
            &mut errs,
            &src["secretRef"],
            &format!("{p}.secretRef"),
            "namespace",
        );
    }
    errs
}

/// `validatePVSecretReference`.
fn pv_secret_ref_errors(errs: &mut Vec<FieldError>, r: &Value, p: &str) {
    let name = text(&r["name"]);
    if name.is_empty() {
        errs.push(FieldError::required(&format!("{p}.name"), ""));
    } else {
        invalid_each(errs, &format!("{p}.name"), name, is_dns1123_subdomain(name));
    }
    let ns = text(&r["namespace"]);
    if ns.is_empty() {
        errs.push(FieldError::required(&format!("{p}.namespace"), ""));
    } else {
        invalid_each(errs, &format!("{p}.namespace"), ns, is_dns1123_label(ns));
    }
}

/// `ValidateCSIDriverName`.
pub(super) fn csi_driver_name_errors(errs: &mut Vec<FieldError>, path: &str, name: &str) {
    if name.is_empty() {
        errs.push(FieldError::required(path, ""));
        return;
    }
    if name.len() > 63 {
        errs.push(FieldError::too_long(path, 63));
    }
    invalid_each(errs, path, name, is_dns1123_subdomain(&name.to_lowercase()));
}

fn validate_csi(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    csi_driver_name_errors(&mut errs, &format!("{p}.driver"), text(&src["driver"]));
    req_blank(&mut errs, src, p, "volumeHandle");
    for key in [
        "controllerPublishSecretRef",
        "controllerExpandSecretRef",
        "nodePublishSecretRef",
        "nodeExpandSecretRef",
    ] {
        if !src[key].is_null() {
            pv_secret_ref_errors(&mut errs, &src[key], &format!("{p}.{key}"));
        }
    }
    errs
}

fn validate_quobyte(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let registry = text(&src["registry"]);
    const PAIR: &str = "must be a host:port pair or multiple pairs separated by commas";
    if registry.is_empty() {
        errs.push(FieldError::required(&format!("{p}.registry"), PAIR));
    } else if text(&src["tenant"]).len() >= 65 {
        errs.push(FieldError::required(
            &format!("{p}.tenant"),
            "must be a UUID and may not exceed a length of 64 characters",
        ));
    } else {
        for pair in registry.split(',') {
            if !splits_host_port(pair) {
                errs.push(FieldError::invalid(
                    &format!("{p}.registry"),
                    go_quote(registry),
                    PAIR,
                ));
            }
        }
    }
    req_blank(&mut errs, src, p, "volume");
    errs
}

fn validate_glusterfs(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    req_blank(&mut errs, src, p, "endpoints");
    req_blank(&mut errs, src, p, "path");
    if let Some(ns) = src["endpointsNamespace"].as_str() {
        let path = format!("{p}.endpointsNamespace");
        if ns.is_empty() {
            errs.push(FieldError::invalid(
                &path,
                go_quote(ns),
                "if the endpointnamespace is set, it must be a valid namespace name",
            ));
        } else {
            invalid_each(&mut errs, &path, ns, is_dns1123_label(ns));
        }
    }
    errs
}

fn validate_flocker(src: &Value, p: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    let (name, uuid) = (text(&src["datasetName"]), text(&src["datasetUUID"]));
    if name.is_empty() && uuid.is_empty() {
        errs.push(FieldError::required(
            p,
            "one of datasetName and datasetUUID is required",
        ));
    }
    if !name.is_empty() && !uuid.is_empty() {
        errs.push(FieldError::invalid(
            p,
            "\"resource\"",
            "datasetName and datasetUUID can not be specified simultaneously",
        ));
    }
    if name.contains('/') {
        errs.push(FieldError::invalid(
            &format!("{p}.datasetName"),
            go_quote(name),
            "must not contain '/'",
        ));
    }
    errs
}

fn validate_partitioned(src: &Value, p: &str, id_key: &str) -> Vec<FieldError> {
    let mut errs = Vec::new();
    req_blank(&mut errs, src, p, id_key);
    let partition = src["partition"].as_i64().unwrap_or(0);
    if !(0..=255).contains(&partition) {
        errs.push(FieldError::invalid(
            &format!("{p}.partition"),
            partition,
            range_error(1, 255),
        ));
    }
    errs
}

/// Errors for the PV volume source at `spec[key]`, reported under `parent`.
pub(super) fn validate_pv_source(
    key: &str,
    src: &Value,
    parent: &str,
    pv_name: &str,
) -> Vec<FieldError> {
    let p = if key == "gcePersistentDisk" {
        format!("{parent}.persistentDisk")
    } else {
        format!("{parent}.{key}")
    };
    let p = p.as_str();
    let mut errs = Vec::new();
    match key {
        "hostPath" => {
            let path = text(&src["path"]);
            if path.is_empty() {
                errs.push(FieldError::required(&format!("{p}.path"), ""));
                return errs;
            }
            path_no_backsteps(&mut errs, &format!("{p}.path"), path);
            if let Some(ty) = src["type"].as_str() {
                const TYPES: [&str; 8] = [
                    "",
                    "BlockDevice",
                    "CharDevice",
                    "Directory",
                    "DirectoryOrCreate",
                    "File",
                    "FileOrCreate",
                    "Socket",
                ];
                if !TYPES.contains(&ty) {
                    errs.push(FieldError::not_supported(
                        &format!("{p}.type"),
                        go_quote(ty),
                        &quoted_list(&TYPES),
                    ));
                }
            }
        }
        "gcePersistentDisk" => return validate_partitioned(src, p, "pdName"),
        "awsElasticBlockStore" => return validate_partitioned(src, p, "volumeID"),
        "glusterfs" => return validate_glusterfs(src, p),
        "flocker" => return validate_flocker(src, p),
        "nfs" => {
            req_blank(&mut errs, src, p, "server");
            req_blank(&mut errs, src, p, "path");
            let path = text(&src["path"]);
            if !path.starts_with('/') {
                errs.push(FieldError::invalid(
                    &format!("{p}.path"),
                    go_quote(path),
                    "must be an absolute path",
                ));
            }
        }
        "rbd" => {
            if is_empty_list(&src["monitors"]) {
                errs.push(FieldError::required(&format!("{p}.monitors"), ""));
            }
            req_blank(&mut errs, src, p, "image");
        }
        "quobyte" => return validate_quobyte(src, p),
        "cephfs" => {
            if is_empty_list(&src["monitors"]) {
                errs.push(FieldError::required(&format!("{p}.monitors"), ""));
            }
        }
        "iscsi" => return validate_iscsi(src, pv_name, p),
        "cinder" => {
            req_blank(&mut errs, src, p, "volumeID");
            if !src["secretRef"].is_null() {
                let sp = format!("{p}.secretRef");
                req_blank(&mut errs, &src["secretRef"], &sp, "name");
                req_blank(&mut errs, &src["secretRef"], &sp, "namespace");
            }
        }
        "fc" => return validate_fc(src, p),
        "flexVolume" => return validate_flex(src, p),
        "azureFile" => {
            req_blank(&mut errs, src, p, "secretName");
            req_blank(&mut errs, src, p, "shareName");
            if src["secretNamespace"].as_str() == Some("") {
                errs.push(FieldError::required(&format!("{p}.secretNamespace"), ""));
            }
        }
        "vsphereVolume" => req_blank(&mut errs, src, p, "volumePath"),
        "photonPersistentDisk" => req_blank(&mut errs, src, p, "pdID"),
        "portworxVolume" => req_blank(&mut errs, src, p, "volumeID"),
        "azureDisk" => return validate_azure_disk(src, p),
        "scaleIO" => {
            for k in ["gateway", "system", "volumeName"] {
                req_blank(&mut errs, src, p, k);
            }
        }
        "local" => {
            let path = text(&src["path"]);
            if path.is_empty() {
                errs.push(FieldError::required(&format!("{p}.path"), ""));
            } else {
                path_no_backsteps(&mut errs, &format!("{p}.path"), path);
            }
        }
        "storageos" => return validate_storageos(src, p),
        "csi" => return validate_csi(src, p),
        _ => {}
    }
    errs
}
