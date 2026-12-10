//! Hub-and-spoke conversion between served versions of one stored kind.
//!
//! Every external version converts only to and from the hub, never directly to another
//! version, so a kind with N served versions needs N spokes. The hub is a [`Hub`] newtype over
//! `serde_json::Value` so an external-version body cannot be passed where a hub is required, while
//! metadata and fields no spoke models still pass through untouched.
//!
//! Spokes are registered under `(group, kind, version)`, the same composite key
//! `status_dispatch` uses. A kind with no entry is identity: callers keep the stored bytes.

mod event;
mod hpa;

use crate::handlers::storage_versions::storage_gv;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

/// Version-neutral object. Only a spoke's `to_hub` constructs one.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Hub(Value);

impl Hub {
    #[cfg(test)]
    pub(crate) fn as_value(&self) -> &Value {
        &self.0
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct ConvertError(pub(crate) String);

impl fmt::Display for ConvertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One external version of a hub kind.
pub(crate) struct Spoke {
    pub(crate) resource: &'static str,
    /// The body at this version is already the hub shape, so serving a stored row at its own
    /// version skips the decode.
    pub(crate) identity: bool,
    /// Per-version defaulting, run on the external-version body before `to_hub`.
    pub(crate) default: fn(&mut Value),
    pub(crate) to_hub: fn(Value) -> Result<Hub, ConvertError>,
    /// Renders the hub at this version, stamping its `apiVersion`.
    pub(crate) from_hub: fn(&Hub) -> Value,
}

type Key = (&'static str, &'static str, &'static str);

fn spokes() -> &'static HashMap<Key, &'static Spoke> {
    static SPOKES: OnceLock<HashMap<Key, &'static Spoke>> = OnceLock::new();
    SPOKES.get_or_init(|| {
        let mut m: HashMap<Key, &'static Spoke> = HashMap::new();
        m.insert(("autoscaling", "HorizontalPodAutoscaler", "v1"), &hpa::V1);
        m.insert(("autoscaling", "HorizontalPodAutoscaler", "v2"), &hpa::V2);
        m.insert(("", "Event", "v1"), &event::CORE_V1);
        m.insert(("events.k8s.io", "Event", "v1"), &event::EVENTS_V1);
        m
    })
}

/// Splits `apiVersion` into `(group, version)`; core `v1` has group `""`.
fn split_api_version(api_version: &str) -> (&str, &str) {
    api_version.split_once('/').unwrap_or(("", api_version))
}

pub(crate) fn spoke(group: &str, kind: &str, version: &str) -> Option<&'static Spoke> {
    spokes()
        .iter()
        .find(|((g, k, v), _)| *g == group && *k == kind && *v == version)
        .map(|(_, s)| *s)
}

fn is_hub_kind(group: &str, kind: &str) -> bool {
    spokes().keys().any(|(g, k, _)| *g == group && *k == kind)
}

fn resource_of(group: &str, kind: &str) -> Option<&'static str> {
    spokes()
        .iter()
        .find(|((g, k, _), _)| *g == group && *k == kind)
        .map(|(_, s)| s.resource)
}

fn stored_identity(obj: &Value) -> (&str, &str, &str) {
    let api_version = obj.get("apiVersion").and_then(Value::as_str).unwrap_or("");
    let (group, version) = split_api_version(api_version);
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    (group, kind, version)
}

/// Decodes a stored row by its own `apiVersion`, with no shape heuristics.
///
/// `Ok(None)` for a kind with no spokes (identity). A hub kind stamped with a version that has no
/// spoke is an error rather than a guess.
pub(crate) fn decode_stored(stored: Value) -> Result<Option<Hub>, ConvertError> {
    let (group, kind, version) = stored_identity(&stored);
    if !is_hub_kind(group, kind) {
        return Ok(None);
    }
    match spoke(group, kind, version) {
        Some(s) => (s.to_hub)(stored).map(Some),
        None => Err(ConvertError(format!(
            "no conversion for stored {kind} at apiVersion {:?}",
            stored.get("apiVersion")
        ))),
    }
}

/// Renders `hub` at `version`; `None` when that version has no spoke.
pub(crate) fn encode(group: &str, kind: &str, version: &str, hub: &Hub) -> Option<Value> {
    spoke(group, kind, version).map(|s| (s.from_hub)(hub))
}

/// Why a hub conversion between two versions failed.
#[derive(Debug)]
pub(crate) enum BetweenError {
    /// One of the versions has no spoke: it is not served.
    MissingVersion,
    Convert(ConvertError),
}

/// Renders `obj`, a `kind` at `from` (`apiVersion`), as `to` through the hub. `Ok(None)` for a
/// kind with no spokes, which has nothing to convert.
pub(crate) fn between(
    kind: &str,
    from: &str,
    to: &str,
    obj: &Value,
) -> Result<Option<Value>, BetweenError> {
    let (from_group, from_version) = split_api_version(from);
    let (to_group, to_version) = split_api_version(to);
    if !is_hub_kind(from_group, kind) {
        return Ok(None);
    }
    // The managed-fields converter never crosses an API group: a real apiserver reports the
    // other group's version as missing, which drops its managers and skips pruning.
    if from_group != to_group {
        return Err(BetweenError::MissingVersion);
    }
    let (Some(src), Some(dst)) = (
        spoke(from_group, kind, from_version),
        spoke(to_group, kind, to_version),
    ) else {
        return Err(BetweenError::MissingVersion);
    };
    let hub = (src.to_hub)(obj.clone()).map_err(BetweenError::Convert)?;
    Ok(Some((dst.from_hub)(&hub)))
}

/// Renders `hub` at the kind's storage version.
pub(crate) fn encode_storage(group: &str, kind: &str, hub: &Hub) -> Option<Value> {
    let (storage_group, storage_version) = storage_gv(group, resource_of(group, kind)?)?;
    encode(storage_group, kind, storage_version, hub)
}

/// Whether `plural` in `group` is a kind served through spokes.
pub(crate) fn is_hub_resource(group: &str, plural: &str) -> bool {
    kind_of(group, plural).is_some()
}

fn kind_of(group: &str, plural: &str) -> Option<&'static str> {
    spokes()
        .iter()
        .find(|((g, _, _), s)| *g == group && s.resource == plural)
        .map(|((_, k, _), _)| *k)
}

/// Defaults a body at the version the request addressed; the body's own `apiVersion` is never
/// consulted, so a missing or mismatched one cannot select another version's defaults.
pub(crate) fn default_for_request(group: &str, version: &str, plural: &str, obj: &mut Value) {
    let Some(kind) = kind_of(group, plural) else {
        return;
    };
    if let Some(s) = spoke(group, kind, version) {
        (s.default)(obj);
    }
}

/// The write head: renders a request-version body as the row to persist, at the storage version.
///
/// `body` must already be defaulted at the request version. `None` for a kind with no spokes
/// (identity: the caller stores `body` as is). With `spec_from` (a stored row), only the hub's
/// `status` and metadata come from `body`; the spec stays the stored hub's, so a status write
/// cannot rewrite spec through a lossy version view.
pub(crate) fn to_storage(
    group: &str,
    plural: &str,
    version: &str,
    body: &Value,
    spec_from: Option<&Value>,
) -> Result<Option<Value>, ConvertError> {
    let Some(kind) = kind_of(group, plural) else {
        return Ok(None);
    };
    let spoke = spoke(group, kind, version)
        .ok_or_else(|| ConvertError(format!("no {kind} conversion from {group}/{version}")))?;
    let mut hub = (spoke.to_hub)(body.clone())?;
    if let Some(stored) = spec_from {
        let stored_hub = decode_stored(stored.clone())?
            .ok_or_else(|| ConvertError(format!("{group}/{plural} has no hub conversion")))?;
        if let (Some(root), Some(spec)) = (hub.0.as_object_mut(), stored_hub.0.get("spec")) {
            root.insert("spec".into(), spec.clone());
        }
    }
    hub.0["kind"] = Value::String(kind.to_string());
    encode_storage(group, kind, &hub)
        .map(Some)
        .ok_or_else(|| ConvertError(format!("no storage version for {kind}")))
}

/// A stored row (at any version it was ever stored at) re-rendered at the storage version, for
/// writes that edit the row in place without a request-version body. Identity for a kind with no
/// spokes.
pub(crate) fn restamp_stored(
    group: &str,
    plural: &str,
    stored: Value,
) -> Result<Value, ConvertError> {
    let Some(kind) = kind_of(group, plural) else {
        return Ok(stored);
    };
    let hub = decode_stored(stored)?
        .ok_or_else(|| ConvertError(format!("{group}/{plural} has no hub conversion")))?;
    encode_storage(group, kind, &hub)
        .ok_or_else(|| ConvertError(format!("no storage version for {kind}")))
}

/// A request-version body as its hub value, for validation that upstream runs on the internal
/// object. A body that cannot convert (not an object) comes back unchanged.
pub(crate) fn hub_value(group: &str, kind: &str, version: &str, body: &Value) -> Value {
    spoke(group, kind, version)
        .and_then(|s| (s.to_hub)(body.clone()).ok())
        .map_or_else(|| body.clone(), |hub| hub.0)
}

/// The patch/PUT base: renders a stored row at the version the request addressed so patch paths,
/// merge keys and replace semantics are request-version shaped. Identity for kinds with no
/// spokes.
pub(crate) fn to_request_version(
    group: &str,
    plural: &str,
    version: &str,
    obj: &mut Value,
) -> Result<(), ConvertError> {
    let Some(kind) = kind_of(group, plural) else {
        return Ok(());
    };
    let hub = decode_stored(obj.take())?
        .ok_or_else(|| ConvertError(format!("{group}/{plural} has no hub conversion")))?;
    *obj = encode(group, kind, version, &hub)
        .ok_or_else(|| ConvertError(format!("no {kind} conversion to {group}/{version}")))?;
    Ok(())
}

/// Every served `(group, version)` of the resource `plural` in `group`, in a stable order: the
/// set `matchPolicy: Equivalent` ranges over. Empty for a kind with no spokes.
pub(crate) fn equivalent_gvs(group: &str, plural: &str) -> Vec<(&'static str, &'static str)> {
    let Some(kind) = kind_of(group, plural) else {
        return Vec::new();
    };
    let mut gvs: Vec<_> = spokes()
        .iter()
        .filter(|((_, k, _), s)| *k == kind && s.resource == plural)
        .map(|((g, _, v), _)| (*g, *v))
        .collect();
    gvs.sort_unstable();
    gvs
}

/// Whether `obj` is the hub kind of `plural` in `group` stamped with an `apiVersion` other than
/// `to`. An unstamped body counts as already at the version the request addressed.
pub(crate) fn is_stamped_elsewhere(
    group: &str,
    plural: &str,
    obj: &Value,
    to: (&str, &str),
) -> bool {
    let Some(kind) = kind_of(group, plural) else {
        return false;
    };
    obj.get("kind").and_then(Value::as_str) == Some(kind)
        && obj
            .get("apiVersion")
            .and_then(Value::as_str)
            .is_some_and(|av| split_api_version(av) != to)
}

/// Renders an admission-time object at `to`. The source version is the body's own `apiVersion`
/// when a spoke serves it, otherwise the version the request addressed (`group`/`version`).
/// Anything that is not the hub kind of `plural` (a `Null` object, a Scale) comes back as is.
pub(crate) fn convert_object(
    group: &str,
    version: &str,
    plural: &str,
    to: (&str, &str),
    obj: &Value,
) -> Result<Value, ConvertError> {
    let Some(kind) = kind_of(group, plural) else {
        return Ok(obj.clone());
    };
    if obj
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|k| k != kind)
        || !obj.is_object()
    {
        return Ok(obj.clone());
    }
    let from = obj
        .get("apiVersion")
        .and_then(Value::as_str)
        .map(split_api_version)
        .filter(|(g, v)| spoke(g, kind, v).is_some())
        .unwrap_or((group, version));
    if from == to {
        return Ok(obj.clone());
    }
    let source = spoke(from.0, kind, from.1)
        .ok_or_else(|| ConvertError(format!("no {kind} conversion from {}/{}", from.0, from.1)))?;
    let hub = (source.to_hub)(obj.clone())?;
    encode(to.0, kind, to.1, &hub)
        .ok_or_else(|| ConvertError(format!("no {kind} conversion to {}/{}", to.0, to.1)))
}

/// The single read tail: turns a stored row into the object served at `api_version`.
///
/// A hub kind is defaulted at the row's own stored version, decoded to the hub and rendered at
/// the requested version. Every kind gets its version-blind defaults. `api_version` of `None`
/// serves a hub kind at its storage version and leaves type meta alone.
pub(crate) fn read_tail(
    group: &str,
    plural: &str,
    kind: &str,
    api_version: Option<&str>,
    obj: &mut Value,
) -> Result<(), ConvertError> {
    crate::handlers::defaults::apply_defaults(group, plural, obj);
    if let Some(hub_kind) = kind_of(group, plural) {
        obj["kind"] = Value::String(hub_kind.to_string());
        let stored_version = obj
            .get("apiVersion")
            .and_then(Value::as_str)
            .map_or("", |av| split_api_version(av).1)
            .to_string();
        if let Some(s) = spoke(group, hub_kind, &stored_version) {
            (s.default)(obj);
        }
        let (target_group, target_version) = match api_version {
            Some(av) => split_api_version(av),
            None => storage_gv(group, plural)
                .ok_or_else(|| ConvertError(format!("{group}/{plural} has no storage version")))?,
        };
        let stored_group = obj
            .get("apiVersion")
            .and_then(Value::as_str)
            .map_or("", |av| split_api_version(av).0)
            .to_string();
        let already_served = (stored_group.as_str(), stored_version.as_str())
            == (target_group, target_version)
            && spoke(target_group, hub_kind, target_version).is_some_and(|s| s.identity);
        if already_served {
            if let Some(av) = api_version {
                obj["kind"] = Value::String(kind.to_string());
                obj["apiVersion"] = Value::String(av.to_string());
            }
            return Ok(());
        }
        let hub = decode_stored(obj.take())?
            .ok_or_else(|| ConvertError(format!("{group}/{plural} has no hub conversion")))?;
        *obj = encode(target_group, hub_kind, target_version, &hub).ok_or_else(|| {
            ConvertError(format!(
                "no {hub_kind} conversion to {target_group}/{target_version}"
            ))
        })?;
    }
    if let Some(av) = api_version {
        obj["kind"] = Value::String(kind.to_string());
        obj["apiVersion"] = Value::String(av.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unregistered_kind_is_identity_so_single_version_resources_keep_their_bytes() {
        let pod = json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"}});
        assert_eq!(decode_stored(pod).unwrap(), None);
    }

    #[test]
    fn stored_row_decodes_by_its_own_api_version_not_by_shape() {
        // A v1-stamped row must go through the v1 spoke even though it is stored under the v2
        // storage version; sniffing shape would misread a mixed row.
        let v1_row = json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h"},
            "spec": {"scaleTargetRef": {"kind": "Deployment", "name": "d"},
                     "maxReplicas": 5, "targetCPUUtilizationPercentage": 55}
        });
        let hub = decode_stored(v1_row).unwrap().unwrap();
        assert_eq!(
            hub.as_value()["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"],
            55,
            "a v1 row's CPU target must surface as a v2 metric; reading it as v2 would lose it"
        );

        let v2_row = json!({
            "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h"},
            "spec": {"maxReplicas": 5, "targetCPUUtilizationPercentage": 55}
        });
        let hub = decode_stored(v2_row).unwrap().unwrap();
        assert_eq!(
            hub.as_value()["spec"]["targetCPUUtilizationPercentage"],
            55,
            "a v2 row is not reinterpreted by the v1 spoke"
        );
        assert!(hub.as_value()["spec"].get("metrics").is_none());
    }

    #[test]
    fn hub_kind_at_unknown_version_is_an_error_not_a_guess() {
        let row = json!({"apiVersion": "autoscaling/v3", "kind": "HorizontalPodAutoscaler"});
        assert!(decode_stored(row).is_err());
    }

    #[test]
    fn storage_encode_uses_the_storage_version_table() {
        let hub = decode_stored(json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h"}, "spec": {"maxReplicas": 3}
        }))
        .unwrap()
        .unwrap();
        let stored = encode_storage("autoscaling", "HorizontalPodAutoscaler", &hub).unwrap();
        assert_eq!(
            stored["apiVersion"], "autoscaling/v2",
            "rows are persisted at the v2 storage version regardless of the writer's version"
        );
    }

    #[test]
    fn status_write_keeps_the_stored_hub_spec_not_the_lossy_version_view() {
        // A v1 view of a v2 row drops v2-only spec detail; a status write built on it must not
        // persist that loss.
        let stored = json!({
            "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h"},
            "spec": {"maxReplicas": 5, "metrics": [{"type": "ContainerResource",
                "containerResource": {"name": "cpu", "container": "c",
                    "target": {"type": "Utilization", "averageUtilization": 10}}}]}
        });
        let status_write = json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h"}, "spec": {"maxReplicas": 1},
            "status": {"currentReplicas": 2, "desiredReplicas": 2}
        });
        let row = to_storage(
            "autoscaling",
            "horizontalpodautoscalers",
            "v1",
            &status_write,
            Some(&stored),
        )
        .unwrap()
        .unwrap();
        assert_eq!(row["spec"], stored["spec"]);
        assert_eq!(row["status"]["currentReplicas"], 2);
        assert_eq!(row["apiVersion"], "autoscaling/v2");
    }

    #[test]
    fn identity_kinds_are_not_converted_on_write() {
        let pod = json!({"kind": "Pod", "metadata": {"name": "p"}});
        assert_eq!(to_storage("", "pods", "v1", &pod, None).unwrap(), None);
    }

    #[test]
    fn request_version_picks_the_defaults_not_the_body_apiversion() {
        // A body claiming v2 sent to the v1 endpoint must get v1 defaults: the v2 default CPU
        // metric would otherwise leak into a v1 object and be converted to a v1 CPU target.
        let mut claims_v2 = json!({"apiVersion": "autoscaling/v2", "spec": {"maxReplicas": 3}});
        default_for_request(
            "autoscaling",
            "v1",
            "horizontalpodautoscalers",
            &mut claims_v2,
        );
        assert_eq!(claims_v2["spec"]["minReplicas"], 1);
        assert!(claims_v2["spec"].get("metrics").is_none());

        // Missing or foreign-group apiVersion must not fall back to the storage version.
        for body in [
            json!({"spec": {"maxReplicas": 3}}),
            json!({"apiVersion": "other/v2", "spec": {"maxReplicas": 3}}),
        ] {
            let mut v1 = body.clone();
            default_for_request("autoscaling", "v1", "horizontalpodautoscalers", &mut v1);
            assert!(v1["spec"].get("metrics").is_none(), "{body}");
            let mut v2 = body;
            default_for_request("autoscaling", "v2", "horizontalpodautoscalers", &mut v2);
            assert_eq!(v2["spec"]["metrics"][0]["resource"]["name"], "cpu");
        }
    }

    fn v2_row() -> Value {
        json!({
            "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h", "namespace": "d"},
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "x"},
                "minReplicas": 2, "maxReplicas": 9,
                "metrics": [
                    {"type": "Resource", "resource": {"name": "cpu",
                        "target": {"type": "Utilization", "averageUtilization": 60}}},
                    {"type": "Pods", "pods": {"metric": {"name": "qps"},
                        "target": {"type": "AverageValue", "averageValue": "10"}}}
                ],
                "behavior": {"scaleUp": {"stabilizationWindowSeconds": 0}}
            },
            "status": {
                "currentReplicas": 2, "desiredReplicas": 3,
                "currentMetrics": [{"type": "Resource", "resource": {"name": "cpu",
                    "current": {"averageUtilization": 40, "averageValue": "400m"}}}],
                "conditions": [{"type": "AbleToScale", "status": "True"}]
            }
        })
    }

    #[test]
    fn read_tail_serves_a_v2_row_at_v1_with_cpu_fields_and_annotations() {
        let mut obj = v2_row();
        read_tail(
            "autoscaling",
            "horizontalpodautoscalers",
            "HorizontalPodAutoscaler",
            Some("autoscaling/v1"),
            &mut obj,
        )
        .unwrap();
        assert_eq!(obj["apiVersion"], "autoscaling/v1");
        assert_eq!(
            obj["spec"]["targetCPUUtilizationPercentage"], 60,
            "kubectl at v1 reads the CPU target from this field"
        );
        assert_eq!(obj["status"]["currentCPUUtilizationPercentage"], 40);
        assert!(obj["spec"].get("metrics").is_none());
        for ann in ["metrics", "current-metrics", "behavior", "conditions"] {
            assert!(
                obj["metadata"]["annotations"][format!("autoscaling.alpha.kubernetes.io/{ann}")]
                    .is_string(),
                "v1 clients recover non-CPU state from the {ann} annotation"
            );
        }
    }

    #[test]
    fn read_tail_reads_a_legacy_v1_row_at_both_versions() {
        let legacy = json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h", "namespace": "d"},
            "spec": {"scaleTargetRef": {"kind": "Deployment", "name": "x"},
                     "maxReplicas": 5, "targetCPUUtilizationPercentage": 55}
        });
        let mut at_v1 = legacy.clone();
        read_tail(
            "autoscaling",
            "horizontalpodautoscalers",
            "HorizontalPodAutoscaler",
            Some("autoscaling/v1"),
            &mut at_v1,
        )
        .unwrap();
        assert_eq!(at_v1["spec"]["targetCPUUtilizationPercentage"], 55);
        assert_eq!(at_v1["spec"]["minReplicas"], 1);

        let mut at_v2 = legacy;
        read_tail(
            "autoscaling",
            "horizontalpodautoscalers",
            "HorizontalPodAutoscaler",
            Some("autoscaling/v2"),
            &mut at_v2,
        )
        .unwrap();
        assert_eq!(at_v2["apiVersion"], "autoscaling/v2");
        assert_eq!(
            at_v2["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"], 55,
            "a v1-stamped row must be decoded by the v1 spoke, not read as v2"
        );
    }

    #[test]
    fn read_tail_without_target_serves_the_storage_version() {
        let mut obj = json!({
            "apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "h"}, "spec": {"maxReplicas": 5, "targetCPUUtilizationPercentage": 55}
        });
        read_tail(
            "autoscaling",
            "horizontalpodautoscalers",
            "HorizontalPodAutoscaler",
            None,
            &mut obj,
        )
        .unwrap();
        assert_eq!(obj["apiVersion"], "autoscaling/v2");
    }

    #[test]
    fn read_tail_stamps_identity_kinds_without_converting() {
        let mut pod = json!({"metadata": {"name": "p"}});
        read_tail("", "pods", "Pod", Some("v1"), &mut pod).unwrap();
        assert_eq!(pod["apiVersion"], "v1");
        assert_eq!(pod["kind"], "Pod");
    }
}
