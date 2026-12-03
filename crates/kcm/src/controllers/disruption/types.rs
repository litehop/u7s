//! The PodDisruptionBudget fields the controller reads, decoded at watch time.

use crate::{
    informer::Object,
    selector::{IntoSelector, LabelSelector, Selector},
};
use serde::Deserialize;
use std::collections::BTreeMap;

/// `minAvailable` / `maxUnavailable`: an integer or a string such as `"30%"`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum IntOrString {
    Int(i32),
    Str(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    pub observed_generation: i64,
    pub last_transition_time: String,
    pub reason: String,
    pub message: String,
}

/// `disrupted_pods` maps a pod name to the RFC 3339 time the apiserver recorded its eviction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub current_healthy: i32,
    pub desired_healthy: i32,
    pub expected_pods: i32,
    pub disruptions_allowed: i32,
    pub observed_generation: i64,
    pub disrupted_pods: BTreeMap<String, String>,
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug)]
pub struct Budget {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub generation: i64,
    pub min_available: Option<IntOrString>,
    pub max_unavailable: Option<IntOrString>,
    /// `None` for an absent selector, which selects nothing; an empty one selects every pod.
    pub selector: Option<Selector>,
    pub status: Status,
}

impl Budget {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    generation: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSpec {
    min_available: Option<IntOrString>,
    max_unavailable: Option<IntOrString>,
    selector: Option<LabelSelector>,
}

#[derive(Deserialize)]
struct Raw {
    metadata: RawMeta,
    spec: Option<RawSpec>,
    status: Option<Status>,
}

impl<'de> Deserialize<'de> for Budget {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = Raw::deserialize(d)?;
        let spec = r.spec;
        Ok(Budget {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            generation: r.metadata.generation.unwrap_or(0),
            min_available: spec.as_ref().and_then(|s| s.min_available.clone()),
            max_unavailable: spec.as_ref().and_then(|s| s.max_unavailable.clone()),
            selector: spec
                .and_then(|s| s.selector)
                .and_then(IntoSelector::into_selector),
            status: r.status.unwrap_or_default(),
        })
    }
}

impl Object for Budget {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}
