//! Hub-and-spoke conversion between served versions of one stored kind.
//!
//! Every external version converts only to and from the hub, never directly to another
//! version, so a kind with N served versions needs N spokes. The hub is a [`Hub`] newtype over
//! `serde_json::Value` so an external-version body cannot be passed where a hub is required, while
//! metadata and fields no spoke models still pass through untouched.
//!
//! Spokes are registered under `(group, kind, version)`, the same composite key
//! `status_dispatch` uses. A kind with no entry is identity: callers keep the stored bytes.

// Handlers are not wired to the codec yet.
#![allow(dead_code)]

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
    pub(crate) fn as_value(&self) -> &Value {
        &self.0
    }

    pub(crate) fn into_value(self) -> Value {
        self.0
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

/// Renders `hub` at the kind's storage version.
pub(crate) fn encode_storage(group: &str, kind: &str, hub: &Hub) -> Option<Value> {
    let (storage_group, storage_version) = storage_gv(group, resource_of(group, kind)?)?;
    encode(storage_group, kind, storage_version, hub)
}

/// Defaults a body at its own `apiVersion`; a body whose version has no spoke is defaulted at the
/// storage version.
pub(crate) fn default_stored(group: &str, kind: &str, obj: &mut Value) {
    let (body_group, _, body_version) = stored_identity(obj);
    let version = if body_group == group {
        body_version
    } else {
        ""
    };
    let at_version = spoke(group, kind, version).or_else(|| {
        let (_, storage_version) = storage_gv(group, resource_of(group, kind)?)?;
        spoke(group, kind, storage_version)
    });
    if let Some(s) = at_version {
        (s.default)(obj);
    }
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
    fn default_stored_dispatches_on_the_body_version() {
        let mut v1 = json!({"apiVersion": "autoscaling/v1", "kind": "HorizontalPodAutoscaler",
            "spec": {"maxReplicas": 3}});
        default_stored("autoscaling", "HorizontalPodAutoscaler", &mut v1);
        assert_eq!(v1["spec"]["minReplicas"], 1);
        assert!(
            v1["spec"].get("metrics").is_none(),
            "v1 has no metrics field; the v2 default must not leak into a v1 body"
        );

        let mut v2 = json!({"apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "spec": {"maxReplicas": 3}});
        default_stored("autoscaling", "HorizontalPodAutoscaler", &mut v2);
        assert_eq!(v2["spec"]["metrics"][0]["resource"]["name"], "cpu");
    }
}
