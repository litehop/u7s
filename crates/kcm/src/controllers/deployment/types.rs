//! The Deployment fields the controller reads. A Deployment is cached once per KCM, so
//! `kubectl.kubernetes.io/last-applied-configuration` (which can be large and is never copied to
//! a ReplicaSet) is dropped at decode.

use crate::{
    controllers::replicaset::types::{IntoSelector, LabelSelector, Selector},
    informer::Object,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum IntOrStr {
    Int(i32),
    Str(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    pub last_update_time: Option<String>,
    pub last_transition_time: Option<String>,
    pub reason: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub observed_generation: i64,
    pub replicas: i32,
    pub updated_replicas: i32,
    pub ready_replicas: i32,
    pub available_replicas: i32,
    pub unavailable_replicas: i32,
    pub terminating_replicas: Option<i32>,
    pub collision_count: Option<i32>,
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrategyType {
    RollingUpdate,
    Recreate,
    Unknown(String),
}

#[derive(Clone, Debug)]
pub struct Strategy {
    pub type_: StrategyType,
    pub max_surge: Option<IntOrStr>,
    pub max_unavailable: Option<IntOrStr>,
}

#[derive(Clone, Debug)]
pub struct Deployment {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub resource_version: String,
    pub generation: i64,
    pub deleting: bool,
    pub annotations: BTreeMap<String, String>,
    pub replicas: i32,
    pub min_ready_seconds: i32,
    pub paused: bool,
    pub revision_history_limit: Option<i32>,
    pub progress_deadline_seconds: Option<i32>,
    /// `None` when absent or not a valid selector.
    pub selector: Option<Selector>,
    /// The selector as sent, extended with the pod-template-hash for a new ReplicaSet.
    pub selector_json: Option<Value>,
    pub strategy: Strategy,
    pub template: Box<str>,
    pub status: Status,
}

impl Deployment {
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
    resource_version: Option<String>,
    generation: Option<i64>,
    deletion_timestamp: Option<String>,
    annotations: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRolling {
    max_surge: Option<IntOrStr>,
    max_unavailable: Option<IntOrStr>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStrategy {
    #[serde(rename = "type")]
    type_: Option<String>,
    rolling_update: Option<RawRolling>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawSpec {
    replicas: Option<i32>,
    min_ready_seconds: Option<i32>,
    paused: Option<bool>,
    revision_history_limit: Option<i32>,
    progress_deadline_seconds: Option<i32>,
    selector: Option<Value>,
    strategy: Option<RawStrategy>,
    template: Option<Value>,
}

#[derive(Deserialize)]
struct Raw {
    metadata: RawMeta,
    spec: Option<RawSpec>,
    status: Option<Status>,
}

impl<'de> Deserialize<'de> for Deployment {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = Raw::deserialize(d)?;
        let spec = r.spec.unwrap_or_default();
        let strategy = spec.strategy.unwrap_or(RawStrategy {
            type_: None,
            rolling_update: None,
        });
        let rolling = strategy.rolling_update.unwrap_or(RawRolling {
            max_surge: None,
            max_unavailable: None,
        });
        let mut annotations = r.metadata.annotations.unwrap_or_default();
        annotations.remove("kubectl.kubernetes.io/last-applied-configuration");
        Ok(Deployment {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            resource_version: r.metadata.resource_version.unwrap_or_default(),
            generation: r.metadata.generation.unwrap_or(0),
            deleting: r.metadata.deletion_timestamp.is_some(),
            annotations,
            replicas: spec.replicas.unwrap_or(1),
            min_ready_seconds: spec.min_ready_seconds.unwrap_or(0),
            paused: spec.paused.unwrap_or(false),
            revision_history_limit: spec.revision_history_limit,
            progress_deadline_seconds: spec.progress_deadline_seconds,
            selector: spec
                .selector
                .clone()
                .and_then(|v| serde_json::from_value::<LabelSelector>(v).ok())
                .and_then(IntoSelector::into_selector),
            selector_json: spec.selector,
            strategy: Strategy {
                type_: match strategy.type_.as_deref() {
                    None | Some("RollingUpdate") => StrategyType::RollingUpdate,
                    Some("Recreate") => StrategyType::Recreate,
                    Some(other) => StrategyType::Unknown(other.to_owned()),
                },
                max_surge: rolling.max_surge,
                max_unavailable: rolling.max_unavailable,
            },
            template: spec
                .template
                .map(|t| t.to_string())
                .unwrap_or_else(|| "null".into())
                .into(),
            status: r.status.unwrap_or_default(),
        })
    }
}

impl Object for Deployment {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}
