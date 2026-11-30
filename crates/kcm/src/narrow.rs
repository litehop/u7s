//! Narrow object shapes: only the fields controllers read, so each cached
//! object stays small. Unknown fields are dropped at decode time.

use crate::informer::Object;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnerRef {
    pub api_version: String,
    pub kind: String,
    pub name: String,
    pub uid: String,
    pub controller: Option<bool>,
    pub block_owner_deletion: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
    pub resource_version: Option<String>,
    pub labels: Option<BTreeMap<String, String>>,
    pub owner_references: Option<Vec<OwnerRef>>,
}

impl Meta {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace.as_deref().unwrap_or(""), self.name)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Cond {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PodStatus {
    pub phase: Option<String>,
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowPod {
    pub metadata: Meta,
    pub status: Option<PodStatus>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RsSpec {
    pub replicas: Option<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowRs {
    pub metadata: Meta,
    pub spec: Option<RsSpec>,
}

impl Object for NarrowPod {
    fn key(&self) -> String {
        self.metadata.key()
    }
}

impl Object for NarrowRs {
    fn key(&self) -> String {
        self.metadata.key()
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NsStatus {
    pub phase: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowNs {
    pub metadata: Meta,
    pub status: Option<NsStatus>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CmMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub annotations: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowCm {
    pub metadata: CmMeta,
    pub data: Option<BTreeMap<String, String>>,
}

impl Object for NarrowNs {
    fn key(&self) -> String {
        self.metadata.key()
    }
}

impl Object for NarrowCm {
    fn key(&self) -> String {
        format!(
            "{}/{}",
            self.metadata.namespace.as_deref().unwrap_or(""),
            self.metadata.name
        )
    }
}

/// The pod fields pod-gc reads; everything else is dropped at decode time.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcPodMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
    pub generation: Option<i64>,
    pub creation_timestamp: Option<String>,
    pub deletion_timestamp: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcPodSpec {
    pub node_name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GcPodStatus {
    pub phase: Option<String>,
    pub reason: Option<String>,
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GcPod {
    pub metadata: GcPodMeta,
    pub spec: Option<GcPodSpec>,
    pub status: Option<GcPodStatus>,
}

impl Object for GcPod {
    fn key(&self) -> String {
        format!(
            "{}/{}",
            self.metadata.namespace.as_deref().unwrap_or(""),
            self.metadata.name
        )
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Taint {
    pub key: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GcNodeSpec {
    pub taints: Option<Vec<Taint>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct GcNodeStatus {
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GcNodeMeta {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GcNode {
    pub metadata: GcNodeMeta,
    pub spec: Option<GcNodeSpec>,
    pub status: Option<GcNodeStatus>,
}

impl Object for GcNode {
    fn key(&self) -> String {
        format!("/{}", self.metadata.name)
    }
}
