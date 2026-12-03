//! The one shape both ReplicaSets and ReplicationControllers decode into, so a single
//! controller drives either kind. Only the fields the controller reads are kept.

use crate::{
    informer::Object,
    narrow::PackedLabels,
    selector::{IntoSelector, LabelSelector, Selector},
    time::parse_time,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;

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
