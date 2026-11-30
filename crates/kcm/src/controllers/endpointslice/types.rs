//! Shapes of the Services and EndpointSlices the controller reads. A Slice is also what it
//! writes back, so it round-trips every field the controller owns.

use crate::informer::Object;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const LABEL_SERVICE_NAME: &str = "kubernetes.io/service-name";
pub const LABEL_MANAGED_BY: &str = "endpointslice.kubernetes.io/managed-by";
pub const LABEL_HEADLESS: &str = "service.kubernetes.io/headless";
pub const ANNOTATION_TOPOLOGY_MODE: &str = "service.kubernetes.io/topology-mode";
pub const ANNOTATION_TOPOLOGY_AWARE_HINTS: &str = "service.kubernetes.io/topology-aware-hints";

/// A list or map the server may send as `null`, which is not the same as absent to serde.
pub(in crate::controllers) fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum IntOrString {
    Int(i32),
    Str(String),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServicePort {
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    pub protocol: Option<String>,
    pub app_protocol: Option<String>,
    pub port: i32,
    pub target_port: Option<IntOrString>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceSpec {
    #[serde(rename = "type")]
    pub type_: Option<String>,
    pub selector: Option<BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "nullable")]
    pub ports: Vec<ServicePort>,
    #[serde(rename = "clusterIP")]
    pub cluster_ip: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub ip_families: Vec<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub publish_not_ready_addresses: bool,
    pub traffic_distribution: Option<String>,
}

/// Only the topology annotations matter, and Services often carry a large
/// `last-applied-configuration`, so everything else is dropped. The deprecated key wins when both
/// are set.
fn topology_auto<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let a: Option<BTreeMap<String, String>> = Deserialize::deserialize(d)?;
    let a = a.unwrap_or_default();
    let v = a
        .get(ANNOTATION_TOPOLOGY_AWARE_HINTS)
        .or_else(|| a.get(ANNOTATION_TOPOLOGY_MODE));
    Ok(matches!(v.map(String::as_str), Some("Auto" | "auto")))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
    #[serde(rename = "annotations", default, deserialize_with = "topology_auto")]
    pub topology_hints_requested: bool,
    pub deletion_timestamp: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Service {
    pub metadata: ServiceMeta,
    #[serde(default, deserialize_with = "nullable")]
    pub spec: ServiceSpec,
}

impl Object for Service {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

impl Service {
    pub fn cluster_ip(&self) -> &str {
        self.spec.cluster_ip.as_deref().unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SliceOwner {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_owner_deletion: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SliceMeta {
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "String::is_empty"
    )]
    pub name: String,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "String::is_empty"
    )]
    pub generate_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_version: Option<String>,
    #[serde(default, skip_serializing)]
    pub generation: Option<i64>,
    #[serde(default, skip_serializing)]
    pub deletion_timestamp: Option<String>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub labels: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub annotations: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub owner_references: Vec<SliceOwner>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Conditions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminating: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ObjectRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ForName {
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hints {
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub for_zones: Vec<ForName>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub for_nodes: Vec<ForName>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Endpoint {
    #[serde(default, deserialize_with = "nullable")]
    pub addresses: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Conditions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_ref: Option<ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hints: Option<Hints>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlicePort {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_protocol: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Slice {
    pub metadata: SliceMeta,
    #[serde(default, deserialize_with = "nullable")]
    pub address_type: String,
    #[serde(default, deserialize_with = "nullable")]
    pub endpoints: Vec<Endpoint>,
    #[serde(default, deserialize_with = "nullable")]
    pub ports: Vec<SlicePort>,
}

impl Object for Slice {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

impl Slice {
    /// The Service this slice belongs to, per its label.
    pub fn service_name(&self) -> Option<&str> {
        self.metadata
            .labels
            .get(LABEL_SERVICE_NAME)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn managed_by(&self) -> Option<&str> {
        self.metadata
            .labels
            .get(LABEL_MANAGED_BY)
            .map(String::as_str)
    }

    /// The request body: this slice with its type metadata.
    pub fn body(&self) -> String {
        let mut v = serde_json::to_value(self).expect("slice serializes");
        v["apiVersion"] = json!("discovery.k8s.io/v1");
        v["kind"] = json!("EndpointSlice");
        Value::to_string(&v)
    }

    /// The update request body: the `live` object with only what this controller owns replaced
    /// (endpoints, ports, addressType, labels). Finalizers, annotations and anything else other
    /// writers put on the slice survive. The resourceVersion stays the planned slice's, so a
    /// write based on a stale cache conflicts and retries instead of overwriting newer state.
    pub fn update_body(&self, live: &str) -> Result<String, String> {
        let mut live: Value =
            serde_json::from_str(live).map_err(|e| format!("decoding live slice: {e}"))?;
        let planned: Value = serde_json::from_str(&self.body()).expect("body is JSON");
        for k in ["endpoints", "ports", "addressType"] {
            live[k] = planned[k].clone();
        }
        live["metadata"]["labels"] = planned["metadata"]["labels"].clone();
        if let Some(rv) = planned["metadata"].get("resourceVersion") {
            live["metadata"]["resourceVersion"] = rv.clone();
        }
        Ok(live.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_keeps_finalizers_and_annotations_other_writers_put_on_the_slice() {
        let live = json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {
                "name": "s-abc", "namespace": "d", "resourceVersion": "9",
                "labels": {"stale": "1"},
                "annotations": {"foreign.io/note": "keep"},
                "finalizers": ["foreign.io/hold"],
            },
            "addressType": "IPv4",
            "endpoints": [{"addresses": ["10.0.0.9"]}],
            "ports": [],
        });
        let mut planned: Slice = serde_json::from_value(json!({
            "metadata": {"name": "s-abc", "namespace": "d", "resourceVersion": "7",
                         "labels": {LABEL_SERVICE_NAME: "s"}},
            "addressType": "IPv4",
            "endpoints": [{"addresses": ["10.0.0.1"]}],
            "ports": [{"port": 80}],
        }))
        .unwrap();
        planned.metadata.annotations.clear();

        let out: Value =
            serde_json::from_str(&planned.update_body(&live.to_string()).unwrap()).unwrap();
        assert_eq!(
            out["metadata"]["finalizers"],
            json!(["foreign.io/hold"]),
            "a full PUT of the projection would drop the finalizer and unblock deletion early"
        );
        assert_eq!(
            out["metadata"]["annotations"],
            json!({"foreign.io/note": "keep"})
        );
        assert_eq!(out["endpoints"], json!([{"addresses": ["10.0.0.1"]}]));
        assert_eq!(out["ports"], json!([{"port": 80}]));
        assert_eq!(out["metadata"]["labels"], json!({LABEL_SERVICE_NAME: "s"}));
        assert_eq!(
            out["metadata"]["resourceVersion"], "7",
            "the cache's version is what makes a stale plan conflict"
        );
    }
}
