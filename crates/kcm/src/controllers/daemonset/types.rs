//! The DaemonSet and ControllerRevision fields the controller reads. A DaemonSet is cached once
//! per KCM, so `kubectl.kubernetes.io/last-applied-configuration` is dropped at decode; a
//! ControllerRevision keeps only its template, canonicalised, since that is all that is compared.

use crate::{
    controllers::{
        deployment::{template::normalize, types::IntOrStr},
        replicaset::types::{IntoSelector, LabelSelector, Selector},
    },
    informer::Object,
    narrow::PackedLabels,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

pub const HASH_LABEL: &str = "controller-revision-hash";
pub const TEMPLATE_GENERATION_LABEL: &str = "pod-template-generation";
const TEMPLATE_GENERATION_ANNOTATION: &str = "deprecated.daemonset.template.generation";
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
/// The apiserver defaults `revisionHistoryLimit` to this.
const DEFAULT_REVISION_HISTORY_LIMIT: i32 = 10;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub current_number_scheduled: i32,
    pub number_misscheduled: i32,
    pub desired_number_scheduled: i32,
    pub number_ready: i32,
    pub observed_generation: i64,
    pub updated_number_scheduled: i32,
    pub number_available: i32,
    pub number_unavailable: i32,
    pub collision_count: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrategyType {
    RollingUpdate,
    OnDelete,
    Unknown(String),
}

/// `spec.updateStrategy.rollingUpdate` as sent; a nil bound is an error only when it is read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rolling {
    pub max_unavailable: Option<IntOrStr>,
    pub max_surge: Option<IntOrStr>,
}

#[derive(Clone, Debug)]
pub struct Strategy {
    pub type_: StrategyType,
    pub rolling: Option<Rolling>,
}

#[derive(Clone, Debug)]
pub struct DaemonSet {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub generation: i64,
    pub deleting: bool,
    pub annotations: BTreeMap<String, String>,
    pub min_ready_seconds: i32,
    pub revision_history_limit: i32,
    /// `None` when absent or not a valid selector.
    pub selector: Option<Selector>,
    pub strategy: Strategy,
    pub template: Box<str>,
    pub status: Status,
}

impl DaemonSet {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }

    /// The generation in the deprecated template-generation annotation. `None` when absent or
    /// unparseable: pods are then matched by hash alone.
    pub fn template_generation(&self) -> Option<i64> {
        self.annotations
            .get(TEMPLATE_GENERATION_ANNOTATION)?
            .parse()
            .ok()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    generation: Option<i64>,
    deletion_timestamp: Option<String>,
    annotations: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRolling {
    max_unavailable: Option<IntOrStr>,
    max_surge: Option<IntOrStr>,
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
    min_ready_seconds: Option<i32>,
    revision_history_limit: Option<i32>,
    selector: Option<Value>,
    update_strategy: Option<RawStrategy>,
    template: Option<Value>,
}

#[derive(Deserialize)]
struct Raw {
    metadata: RawMeta,
    spec: Option<RawSpec>,
    status: Option<Status>,
}

impl<'de> Deserialize<'de> for DaemonSet {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = Raw::deserialize(d)?;
        let spec = r.spec.unwrap_or_default();
        let strategy = spec.update_strategy.unwrap_or(RawStrategy {
            type_: None,
            rolling_update: None,
        });
        let mut annotations = r.metadata.annotations.unwrap_or_default();
        annotations.remove(LAST_APPLIED);
        Ok(DaemonSet {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            generation: r.metadata.generation.unwrap_or(0),
            deleting: r.metadata.deletion_timestamp.is_some(),
            annotations,
            min_ready_seconds: spec.min_ready_seconds.unwrap_or(0),
            revision_history_limit: spec
                .revision_history_limit
                .unwrap_or(DEFAULT_REVISION_HISTORY_LIMIT),
            selector: spec
                .selector
                .and_then(|v| serde_json::from_value::<LabelSelector>(v).ok())
                .and_then(IntoSelector::into_selector),
            strategy: Strategy {
                type_: match strategy.type_.as_deref() {
                    None | Some("RollingUpdate") => StrategyType::RollingUpdate,
                    Some("OnDelete") => StrategyType::OnDelete,
                    Some(other) => StrategyType::Unknown(other.to_owned()),
                },
                rolling: strategy.rolling_update.map(|r| Rolling {
                    max_unavailable: r.max_unavailable,
                    max_surge: r.max_surge,
                }),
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

impl Object for DaemonSet {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}

#[derive(Deserialize)]
struct RawOwnerRef {
    kind: Option<String>,
    name: Option<String>,
    uid: String,
    controller: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRevisionMeta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    deletion_timestamp: Option<String>,
    #[serde(default)]
    labels: PackedLabels,
    owner_references: Option<Vec<RawOwnerRef>>,
}

#[derive(Deserialize)]
struct RawRevision {
    metadata: RawRevisionMeta,
    revision: Option<i64>,
    data: Option<Value>,
}

/// A ControllerRevision's controller reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controller {
    pub kind: String,
    pub name: String,
    pub uid: String,
}

#[derive(Clone, Debug)]
pub struct ControllerRevision {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub deleting: bool,
    pub labels: PackedLabels,
    pub controller: Option<Controller>,
    /// The `controller-revision-hash` label; a revision without one is labelled by name.
    pub hash: Option<Box<str>>,
    pub revision: i64,
    /// The pod template the revision restores, canonicalised for comparison with a DaemonSet's.
    /// `None` when the revision carries no readable template, so it never matches.
    pub template: Option<Box<str>>,
}

impl<'de> Deserialize<'de> for ControllerRevision {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = RawRevision::deserialize(d)?;
        let controller = r
            .metadata
            .owner_references
            .into_iter()
            .flatten()
            .find(|o| o.controller == Some(true))
            .map(|o| Controller {
                kind: o.kind.unwrap_or_default(),
                name: o.name.unwrap_or_default(),
                uid: o.uid,
            });
        let template = r.data.and_then(|mut d| {
            let t = d.pointer_mut("/spec/template")?;
            if let Some(m) = t.as_object_mut() {
                m.remove("$patch");
            }
            Some(canonical(t))
        });
        Ok(ControllerRevision {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            deleting: r.metadata.deletion_timestamp.is_some(),
            hash: r.metadata.labels.get(HASH_LABEL).map(Into::into),
            labels: r.metadata.labels,
            controller,
            revision: r.revision.unwrap_or(0),
            template,
        })
    }
}

impl Object for ControllerRevision {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}

/// A pod template as Go's typed equality sees it, as a string.
pub fn canonical(template: &Value) -> Box<str> {
    let mut t = template.clone();
    normalize(&mut t);
    t.to_string().into()
}
