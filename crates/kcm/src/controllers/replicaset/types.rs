//! The one shape both ReplicaSets and ReplicationControllers decode into, so a single
//! controller drives either kind. Only the fields the controller reads are kept.

use crate::{informer::Object, narrow::PackedLabels, time::parse_time};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Op {
    In,
    NotIn,
    Exists,
    DoesNotExist,
}

#[derive(Clone, Debug)]
struct Requirement {
    key: String,
    op: Op,
    values: Vec<String>,
}

/// A pod selector. Built only from a valid API selector: a nil or unparseable one is `None`
/// on the owner, which the controller leaves alone.
#[derive(Clone, Debug, Default)]
pub struct Selector {
    labels: Vec<(String, String)>,
    exprs: Vec<Requirement>,
}

#[derive(Deserialize)]
struct RawExpr {
    key: String,
    operator: String,
    values: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelSelector {
    match_labels: Option<BTreeMap<String, String>>,
    match_expressions: Option<Vec<RawExpr>>,
}

/// Turns a wire selector into a `Selector`, `None` if it is not a valid one.
pub trait IntoSelector {
    fn into_selector(self) -> Option<Selector>;
}

impl IntoSelector for LabelSelector {
    fn into_selector(self) -> Option<Selector> {
        let mut exprs = Vec::new();
        for e in self.match_expressions.into_iter().flatten() {
            let values = e.values.unwrap_or_default();
            let (op, ok) = match e.operator.as_str() {
                "In" => (Op::In, !values.is_empty()),
                "NotIn" => (Op::NotIn, !values.is_empty()),
                "Exists" => (Op::Exists, values.is_empty()),
                "DoesNotExist" => (Op::DoesNotExist, values.is_empty()),
                _ => return None,
            };
            if !ok {
                return None;
            }
            exprs.push(Requirement {
                key: e.key,
                op,
                values,
            });
        }
        Some(Selector {
            labels: self.match_labels.unwrap_or_default().into_iter().collect(),
            exprs,
        })
    }
}

/// A ReplicationController selector is a plain label map.
impl IntoSelector for BTreeMap<String, String> {
    fn into_selector(self) -> Option<Selector> {
        Some(Selector {
            labels: self.into_iter().collect(),
            exprs: Vec::new(),
        })
    }
}

impl Selector {
    pub fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.exprs.is_empty()
    }

    pub fn matches(&self, labels: &PackedLabels) -> bool {
        self.labels
            .iter()
            .all(|(k, v)| labels.get(k) == Some(v.as_str()))
            && self.exprs.iter().all(|r| {
                let have = labels.get(&r.key);
                match r.op {
                    Op::In => have.is_some_and(|v| r.values.iter().any(|w| w == v)),
                    Op::NotIn => !have.is_some_and(|v| r.values.iter().any(|w| w == v)),
                    Op::Exists => have.is_some(),
                    Op::DoesNotExist => have.is_none(),
                }
            })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    pub last_transition_time: Option<String>,
    pub reason: Option<String>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub replicas: i32,
    pub fully_labeled_replicas: i32,
    pub ready_replicas: i32,
    pub available_replicas: i32,
    pub terminating_replicas: Option<i32>,
    pub observed_generation: i64,
    pub conditions: Vec<Condition>,
}

#[derive(Clone, Debug)]
pub struct Owner {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub generation: i64,
    pub deleting: bool,
    /// UID of the controller that owns this owner (a Deployment, for a ReplicaSet).
    pub owner_uid: Option<String>,
    pub owner_kind: Option<String>,
    pub owner_name: Option<String>,
    pub resource_version: String,
    /// Seconds since the epoch; 0 when absent.
    pub creation: i64,
    pub labels: PackedLabels,
    /// In key order.
    pub annotations: Vec<(Box<str>, Box<str>)>,
    pub replicas: i32,
    pub min_ready_seconds: i32,
    pub selector: Option<Selector>,
    /// The pod template, kept as sent so pods are created from exactly what the user wrote.
    pub template: Option<Box<str>>,
    pub template_labels: Vec<(Box<str>, Box<str>)>,
    pub status: Status,
}

impl Owner {
    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }

    pub fn annotation(&self, key: &str) -> Option<&str> {
        self.annotations
            .iter()
            .find(|(k, _)| &**k == key)
            .map(|(_, v)| &**v)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOwnerRef {
    uid: String,
    kind: Option<String>,
    name: Option<String>,
    controller: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    resource_version: Option<String>,
    generation: Option<i64>,
    creation_timestamp: Option<String>,
    deletion_timestamp: Option<String>,
    #[serde(default)]
    labels: PackedLabels,
    annotations: Option<BTreeMap<String, String>>,
    owner_references: Option<Vec<RawOwnerRef>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", bound = "S: Deserialize<'de>")]
struct RawSpec<S> {
    replicas: Option<i32>,
    min_ready_seconds: Option<i32>,
    selector: Option<S>,
    template: Option<Value>,
}

#[derive(Deserialize)]
#[serde(bound = "S: Deserialize<'de>")]
pub struct Raw<S> {
    metadata: RawMeta,
    spec: Option<RawSpec<S>>,
    status: Option<Status>,
}

impl<S: IntoSelector> From<Raw<S>> for Owner {
    fn from(r: Raw<S>) -> Owner {
        let spec = r.spec;
        let controller = r
            .metadata
            .owner_references
            .into_iter()
            .flatten()
            .find(|o| o.controller == Some(true));
        Owner {
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            resource_version: r.metadata.resource_version.unwrap_or_default(),
            generation: r.metadata.generation.unwrap_or(0),
            creation: r
                .metadata
                .creation_timestamp
                .as_deref()
                .and_then(parse_time)
                .unwrap_or(0),
            deleting: r.metadata.deletion_timestamp.is_some(),
            labels: r.metadata.labels,
            annotations: r
                .metadata
                .annotations
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            owner_kind: controller.as_ref().and_then(|c| c.kind.clone()),
            owner_name: controller.as_ref().and_then(|c| c.name.clone()),
            owner_uid: controller.map(|o| o.uid),
            replicas: spec.as_ref().and_then(|s| s.replicas).unwrap_or(1),
            min_ready_seconds: spec.as_ref().and_then(|s| s.min_ready_seconds).unwrap_or(0),
            template_labels: spec
                .as_ref()
                .and_then(|s| s.template.as_ref())
                .and_then(|t| t.pointer("/metadata/labels")?.as_object())
                .map(|l| {
                    l.iter()
                        .filter_map(|(k, v)| Some((k.as_str().into(), v.as_str()?.into())))
                        .collect()
                })
                .unwrap_or_default(),
            template: spec
                .as_ref()
                .and_then(|s| s.template.as_ref())
                .map(|t| t.to_string().into()),
            selector: spec
                .and_then(|s| s.selector)
                .and_then(IntoSelector::into_selector),
            status: r.status.unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(from = "Raw<LabelSelector>")]
pub struct ReplicaSet(pub Owner);

#[derive(Clone, Debug, Deserialize)]
#[serde(from = "Raw<BTreeMap<String, String>>")]
pub struct ReplicationController(pub Owner);

impl From<Raw<LabelSelector>> for ReplicaSet {
    fn from(r: Raw<LabelSelector>) -> Self {
        ReplicaSet(r.into())
    }
}

impl From<Raw<BTreeMap<String, String>>> for ReplicationController {
    fn from(r: Raw<BTreeMap<String, String>>) -> Self {
        ReplicationController(r.into())
    }
}

macro_rules! owner_object {
    ($($t:ty),+) => {$(
        impl Object for $t {
            fn namespace(&self) -> &str {
                &self.0.namespace
            }
            fn name(&self) -> &str {
                &self.0.name
            }
        }
    )+};
}
owner_object!(ReplicaSet, ReplicationController);
