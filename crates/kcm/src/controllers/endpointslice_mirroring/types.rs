//! Shape of the Endpoints this controller reads. Annotations that are never mirrored are dropped
//! while decoding, so a large `last-applied-configuration` is never cached.

use crate::{controllers::endpointslice::types::nullable, informer::Object};
use serde::{Deserialize, Deserializer};
use std::collections::BTreeMap;

pub const LABEL_SKIP_MIRROR: &str = "endpointslice.kubernetes.io/skip-mirror";
const ANNOTATION_LEADER: &str = "control-plane.alpha.kubernetes.io/leader";
const ANNOTATION_LAST_CHANGE_TRIGGER: &str = "endpoints.kubernetes.io/last-change-trigger-time";
const ANNOTATION_LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";

/// The annotations a mirrored slice carries, and whether the Endpoints is a leader-election lock.
#[derive(Clone, Debug, Default)]
pub struct Annotations {
    pub mirrored: BTreeMap<String, String>,
    pub leader_election: bool,
}

fn annotations<'de, D: Deserializer<'de>>(d: D) -> Result<Annotations, D::Error> {
    let all: Option<BTreeMap<String, String>> = Deserialize::deserialize(d)?;
    let mut out = Annotations::default();
    for (k, v) in all.unwrap_or_default() {
        if k == ANNOTATION_LEADER {
            out.leader_election = true;
        }
        if k != ANNOTATION_LAST_CHANGE_TRIGGER && k != ANNOTATION_LAST_APPLIED {
            out.mirrored.insert(k, v);
        }
    }
    Ok(out)
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointsMeta {
    pub name: String,
    pub namespace: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub uid: String,
    #[serde(default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "annotations")]
    pub annotations: Annotations,
    pub deletion_timestamp: Option<String>,
    pub resource_version: Option<String>,
}

/// What a slice endpoint keeps of an address's `targetRef`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct TargetRef {
    pub kind: Option<String>,
    pub namespace: Option<String>,
    pub name: Option<String>,
    pub uid: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Address {
    pub ip: String,
    #[serde(default, deserialize_with = "nullable")]
    pub hostname: String,
    pub node_name: Option<String>,
    pub target_ref: Option<TargetRef>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Port {
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(default)]
    pub port: i32,
    pub protocol: Option<String>,
    pub app_protocol: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subset {
    #[serde(default, deserialize_with = "nullable")]
    pub addresses: Vec<Address>,
    #[serde(default, deserialize_with = "nullable")]
    pub not_ready_addresses: Vec<Address>,
    #[serde(default, deserialize_with = "nullable")]
    pub ports: Vec<Port>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Endpoints {
    pub metadata: EndpointsMeta,
    #[serde(default, deserialize_with = "nullable")]
    pub subsets: Vec<Subset>,
}

impl Object for Endpoints {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

impl Endpoints {
    /// Upstream's `shouldMirror`, minus the nil check: opted out by label, or a leader-election
    /// lock that components rewrite constantly.
    pub fn should_mirror(&self) -> bool {
        self.metadata
            .labels
            .get(LABEL_SKIP_MIRROR)
            .map(String::as_str)
            != Some("true")
            && !self.metadata.annotations.leader_election
    }
}
