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

/// `Object` for a type whose `metadata` has `name` and an optional `namespace`.
macro_rules! namespaced_object {
    ($($t:ty),+) => {$(
        impl Object for $t {
            fn namespace(&self) -> &str {
                self.metadata.namespace.as_deref().unwrap_or("")
            }
            fn name(&self) -> &str {
                &self.metadata.name
            }
        }
    )+};
}
pub(crate) use namespaced_object;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Cond {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NarrowPodStatus {
    pub phase: Option<String>,
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowPod {
    pub metadata: Meta,
    pub status: Option<NarrowPodStatus>,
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

/// Shared projection of `/api/v1/pods`: the union of what every controller reads. The registry
/// holds one shape per resource, so a controller that needs another field adds it here.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PodMeta {
    pub name: String,
    pub namespace: Option<String>,
    pub uid: Option<String>,
    pub generation: Option<i64>,
    pub creation_timestamp: Option<String>,
    pub deletion_timestamp: Option<String>,
    pub labels: Option<BTreeMap<String, String>>,
}

/// A container port that has a name: the only ones a Service `targetPort` can refer to.
#[derive(Clone, Debug)]
pub struct NamedPort {
    pub name: String,
    pub port: i32,
    pub protocol: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPort {
    name: Option<String>,
    container_port: i32,
    protocol: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawContainer {
    ports: Option<Vec<RawPort>>,
    restart_policy: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPodSpec {
    node_name: Option<String>,
    hostname: Option<String>,
    subdomain: Option<String>,
    containers: Option<Vec<RawContainer>>,
    init_containers: Option<Vec<RawContainer>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "RawPodSpec")]
pub struct PodSpec {
    pub node_name: Option<String>,
    pub hostname: Option<String>,
    pub subdomain: Option<String>,
    /// Containers' named ports, then sidecars' (init containers with restartPolicy Always), in
    /// spec order: the lookup order of a Service's named `targetPort`.
    pub named_ports: Vec<NamedPort>,
}

impl From<RawPodSpec> for PodSpec {
    fn from(r: RawPodSpec) -> Self {
        let sidecars = r
            .init_containers
            .into_iter()
            .flatten()
            .filter(|c| c.restart_policy.as_deref() == Some("Always"));
        let named_ports = r
            .containers
            .into_iter()
            .flatten()
            .chain(sidecars)
            .flat_map(|c| c.ports.into_iter().flatten())
            .filter_map(|p| {
                Some(NamedPort {
                    name: p.name.filter(|n| !n.is_empty())?,
                    port: p.container_port,
                    protocol: p.protocol.unwrap_or_else(|| "TCP".into()),
                })
            })
            .collect();
        PodSpec {
            node_name: r.node_name,
            hostname: r.hostname,
            subdomain: r.subdomain,
            named_ports,
        }
    }
}

#[derive(Deserialize)]
struct RawPodIp {
    ip: String,
}

fn pod_ips<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let raw: Option<Vec<RawPodIp>> = Deserialize::deserialize(d)?;
    Ok(raw.into_iter().flatten().map(|p| p.ip).collect())
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PodStatus {
    pub phase: Option<String>,
    pub reason: Option<String>,
    pub conditions: Option<Vec<Cond>>,
    #[serde(default, rename = "podIPs", deserialize_with = "pod_ips")]
    pub pod_ips: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pod {
    pub metadata: PodMeta,
    pub spec: Option<PodSpec>,
    pub status: Option<PodStatus>,
}

impl Object for Pod {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

namespaced_object!(NarrowPod, NarrowRs, NarrowNs, NarrowCm);

/// Shared projection of `/api/v1/nodes`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Taint {
    pub key: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeSpec {
    pub taints: Option<Vec<Taint>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct NodeStatus {
    pub conditions: Option<Vec<Cond>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NodeMeta {
    pub name: String,
    pub labels: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Node {
    pub metadata: NodeMeta,
    pub spec: Option<NodeSpec>,
    pub status: Option<NodeStatus>,
}

impl Object for Node {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}
