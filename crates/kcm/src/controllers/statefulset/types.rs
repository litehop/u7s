//! The StatefulSet fields the controller reads. A StatefulSet is cached once per KCM, so
//! `kubectl.kubernetes.io/last-applied-configuration` is dropped at decode.

use crate::{
    controllers::deployment::types::IntOrStr,
    informer::Object,
    selector::{IntoSelector, LabelSelector, Selector},
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

pub const POD_NAME_LABEL: &str = "statefulset.kubernetes.io/pod-name";
pub const POD_INDEX_LABEL: &str = "apps.kubernetes.io/pod-index";
/// Pods carry the name of their revision here.
pub const REVISION_LABEL: &str = "controller-revision-hash";
/// ControllerRevisions carry the hash their name is built from here.
pub const REVISION_HASH_LABEL: &str = "controller.kubernetes.io/hash";
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
/// The apiserver defaults `revisionHistoryLimit` to this.
const DEFAULT_REVISION_HISTORY_LIMIT: i32 = 10;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub observed_generation: i64,
    pub replicas: i32,
    pub ready_replicas: i32,
    pub current_replicas: i32,
    pub updated_replicas: i32,
    pub available_replicas: i32,
    pub current_revision: String,
    pub update_revision: String,
    pub collision_count: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retention {
    Retain,
    Delete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub when_deleted: Retention,
    pub when_scaled: Retention,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrategyType {
    RollingUpdate,
    OnDelete,
    Unknown(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rolling {
    pub partition: i32,
    pub max_unavailable: Option<IntOrStr>,
}

/// A `volumeClaimTemplates` entry. Kept as the JSON text it arrived as, parsed only to create a
/// claim: a parsed `Value` costs several times more per cached set.
#[derive(Clone, Debug)]
pub struct ClaimTemplate {
    pub name: Box<str>,
    pub json: Box<str>,
}

#[derive(Clone, Debug)]
pub struct StatefulSet {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub resource_version: Option<String>,
    pub generation: i64,
    pub deleting: bool,
    pub annotations: BTreeMap<String, String>,
    pub replicas: i32,
    pub service_name: String,
    /// `None` when absent or not a valid selector.
    pub selector: Option<Selector>,
    pub match_labels: BTreeMap<String, String>,
    pub template: Box<str>,
    pub volume_claim_templates: Vec<ClaimTemplate>,
    pub parallel: bool,
    pub strategy: StrategyType,
    /// `spec.updateStrategy.rollingUpdate`; `None` when the section is absent.
    pub rolling: Option<Rolling>,
    pub revision_history_limit: i32,
    pub min_ready_seconds: i32,
    pub retention: RetentionPolicy,
    pub start_ordinal: i32,
    pub status: Status,
}

impl StatefulSet {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }

    /// The highest ordinal this set controls, inclusive.
    pub fn end_ordinal(&self) -> i32 {
        (i64::from(self.start_ordinal) + i64::from(self.replicas) - 1)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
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
    partition: Option<i32>,
    max_unavailable: Option<IntOrStr>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStrategy {
    #[serde(rename = "type")]
    type_: Option<String>,
    rolling_update: Option<RawRolling>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRetention {
    when_deleted: Option<String>,
    when_scaled: Option<String>,
}

#[derive(Deserialize)]
struct RawOrdinals {
    start: Option<i32>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawSpec {
    replicas: Option<i32>,
    service_name: Option<String>,
    selector: Option<Value>,
    template: Option<Value>,
    volume_claim_templates: Option<Vec<Value>>,
    pod_management_policy: Option<String>,
    update_strategy: Option<RawStrategy>,
    revision_history_limit: Option<i32>,
    min_ready_seconds: Option<i32>,
    persistent_volume_claim_retention_policy: Option<RawRetention>,
    ordinals: Option<RawOrdinals>,
}

#[derive(Deserialize)]
struct Raw {
    metadata: RawMeta,
    spec: Option<RawSpec>,
    status: Option<Status>,
}

fn retention(s: Option<&str>) -> Retention {
    match s {
        Some("Delete") => Retention::Delete,
        _ => Retention::Retain,
    }
}

impl<'de> Deserialize<'de> for StatefulSet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = Raw::deserialize(d)?;
        let spec = r.spec.unwrap_or_default();
        let mut annotations = r.metadata.annotations.unwrap_or_default();
        annotations.remove(LAST_APPLIED);
        let match_labels = spec
            .selector
            .as_ref()
            .and_then(|s| s.get("matchLabels"))
            .and_then(|m| serde_json::from_value(m.clone()).ok())
            .unwrap_or_default();
        let strategy = spec.update_strategy.unwrap_or(RawStrategy {
            type_: None,
            rolling_update: None,
        });
        let policy = spec.persistent_volume_claim_retention_policy;
        Ok(StatefulSet {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            resource_version: r.metadata.resource_version,
            generation: r.metadata.generation.unwrap_or(0),
            deleting: r.metadata.deletion_timestamp.is_some(),
            annotations,
            replicas: spec.replicas.unwrap_or(1),
            service_name: spec.service_name.unwrap_or_default(),
            selector: spec
                .selector
                .and_then(|v| serde_json::from_value::<LabelSelector>(v).ok())
                .and_then(IntoSelector::into_selector),
            match_labels,
            template: spec
                .template
                .map(|t| t.to_string())
                .unwrap_or_else(|| "null".into())
                .into(),
            volume_claim_templates: spec
                .volume_claim_templates
                .unwrap_or_default()
                .iter()
                .map(|v| ClaimTemplate {
                    name: v["metadata"]["name"].as_str().unwrap_or("").into(),
                    json: v.to_string().into(),
                })
                .collect(),
            parallel: spec.pod_management_policy.as_deref() == Some("Parallel"),
            strategy: match strategy.type_.as_deref() {
                None | Some("RollingUpdate") => StrategyType::RollingUpdate,
                Some("OnDelete") => StrategyType::OnDelete,
                Some(other) => StrategyType::Unknown(other.to_owned()),
            },
            rolling: strategy.rolling_update.map(|r| Rolling {
                partition: r.partition.unwrap_or(0),
                max_unavailable: r.max_unavailable,
            }),
            revision_history_limit: spec
                .revision_history_limit
                .unwrap_or(DEFAULT_REVISION_HISTORY_LIMIT),
            min_ready_seconds: spec.min_ready_seconds.unwrap_or(0),
            retention: RetentionPolicy {
                when_deleted: retention(policy.as_ref().and_then(|p| p.when_deleted.as_deref())),
                when_scaled: retention(policy.as_ref().and_then(|p| p.when_scaled.as_deref())),
            },
            start_ordinal: spec.ordinals.and_then(|o| o.start).unwrap_or(0),
            status: r.status.unwrap_or_default(),
        })
    }
}

impl Object for StatefulSet {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}
