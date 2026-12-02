//! The live Job as the controller reads it on every sync: the spec fields it acts on and the
//! whole status, which it rewrites. Status round-trips losslessly, so a PUT never drops a field.

use crate::{
    controllers::{
        pod_gc::rfc3339,
        replicaset::types::{IntoSelector, LabelSelector, Selector},
    },
    time::parse_time,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

pub const TRACKING_FINALIZER: &str = "batch.kubernetes.io/job-tracking";
pub const COMPLETION_INDEX: &str = "batch.kubernetes.io/job-completion-index";
pub const INDEX_FAILURE_COUNT: &str = "batch.kubernetes.io/job-index-failure-count";
pub const INDEX_IGNORED_FAILURE_COUNT: &str = "batch.kubernetes.io/job-index-ignored-failure-count";

pub const COMPLETE: &str = "Complete";
pub const FAILED: &str = "Failed";
pub const SUSPENDED: &str = "Suspended";
pub const FAILURE_TARGET: &str = "FailureTarget";
pub const SUCCESS_CRITERIA_MET: &str = "SuccessCriteriaMet";

/// Seconds since the epoch, on the wire an RFC 3339 string.
mod secs {
    use super::*;

    pub fn serialize<S: Serializer>(t: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
        match t {
            Some(t) => s.serialize_str(&rfc3339(*t)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
        let s: Option<String> = Deserialize::deserialize(d)?;
        Ok(s.as_deref().and_then(parse_time))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(rename = "type")]
    pub type_: String,
    pub status: String,
    #[serde(default, with = "secs", skip_serializing_if = "Option::is_none")]
    pub last_probe_time: Option<i64>,
    #[serde(default, with = "secs", skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
}

impl Condition {
    pub fn new(type_: &str, status: &str, reason: &str, message: &str, now: i64) -> Condition {
        Condition {
            type_: type_.into(),
            status: status.into(),
            last_probe_time: Some(now),
            last_transition_time: Some(now),
            reason: reason.into(),
            message: message.into(),
        }
    }

    pub fn is_true(&self, type_: &str) -> bool {
        self.type_ == type_ && self.status == "True"
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uncounted {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub succeeded: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JobStatus {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    #[serde(with = "secs", skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    #[serde(with = "secs", skip_serializing_if = "Option::is_none")]
    pub completion_time: Option<i64>,
    pub active: i32,
    pub succeeded: i32,
    pub failed: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminating: Option<i32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub completed_indexes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_indexes: Option<String>,
    pub uncounted_terminated_pods: Uncounted,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ready: Option<i32>,
}

impl JobStatus {
    pub fn condition(&self, type_: &str) -> Option<&Condition> {
        self.conditions.iter().find(|c| c.type_ == type_)
    }

    pub fn has_true(&self, type_: &str) -> bool {
        self.conditions.iter().any(|c| c.is_true(type_))
    }

    /// Whether the Job has a Complete or Failed condition that is True.
    pub fn finished(&self) -> bool {
        self.has_true(COMPLETE) || self.has_true(FAILED)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitCodes {
    pub container_name: Option<String>,
    pub operator: String,
    #[serde(default)]
    pub values: Vec<i32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PodConditionPattern {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default = "true_status")]
    pub status: String,
}

fn true_status() -> String {
    "True".into()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureRule {
    pub action: String,
    pub on_exit_codes: Option<ExitCodes>,
    pub on_pod_conditions: Option<Vec<PodConditionPattern>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PodFailurePolicy {
    #[serde(default)]
    pub rules: Vec<FailureRule>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuccessRule {
    pub succeeded_indexes: Option<String>,
    pub succeeded_count: Option<i32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SuccessPolicy {
    #[serde(default)]
    pub rules: Vec<SuccessRule>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Spec {
    pub parallelism: Option<i32>,
    pub completions: Option<i32>,
    pub active_deadline_seconds: Option<i64>,
    pub backoff_limit: Option<i32>,
    pub backoff_limit_per_index: Option<i32>,
    pub max_failed_indexes: Option<i32>,
    pub completion_mode: Option<String>,
    pub suspend: Option<bool>,
    pub pod_failure_policy: Option<PodFailurePolicy>,
    pub success_policy: Option<SuccessPolicy>,
    pub pod_replacement_policy: Option<String>,
    pub managed_by: Option<String>,
    pub template: Option<Value>,
}

impl Spec {
    pub fn parallelism(&self) -> i32 {
        self.parallelism.unwrap_or(1)
    }

    /// The API default is 6, or unbounded when each index has its own limit.
    pub fn backoff_limit(&self) -> i32 {
        self.backoff_limit
            .unwrap_or(match self.backoff_limit_per_index {
                Some(_) => i32::MAX,
                None => 6,
            })
    }

    pub fn indexed(&self) -> bool {
        self.completion_mode.as_deref() == Some("Indexed")
    }

    /// Neither mode the controller knows.
    pub fn unknown_completion_mode(&self) -> bool {
        !matches!(
            self.completion_mode.as_deref(),
            None | Some("NonIndexed" | "Indexed")
        )
    }

    pub fn suspended(&self) -> bool {
        self.suspend == Some(true)
    }

    /// Another controller owns this Job's pods and status.
    pub fn externally_managed(&self) -> bool {
        self.managed_by
            .as_deref()
            .is_some_and(|m| m != crate::narrow::JOB_CONTROLLER_NAME)
    }

    pub fn per_index_backoff(&self) -> bool {
        self.backoff_limit_per_index.is_some()
    }

    /// `podReplacementPolicy: Failed`: replace a pod only once it has failed, not while it
    /// terminates.
    pub fn replace_failed_only(&self) -> bool {
        self.pod_replacement_policy.as_deref() == Some("Failed")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    name: String,
    namespace: Option<String>,
    uid: Option<String>,
    resource_version: Option<String>,
    deletion_timestamp: Option<String>,
}

#[derive(Deserialize)]
struct RawLive {
    metadata: RawMeta,
    spec: Spec,
    #[serde(default)]
    status: JobStatus,
}

/// The Job as just read from the apiserver.
#[derive(Clone, Debug)]
pub struct Live {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub resource_version: String,
    pub deleting: bool,
    /// `None` if absent or invalid: such a Job is left alone, as a nil selector would otherwise
    /// release or adopt every pod.
    pub selector: Option<Selector>,
    pub spec: Spec,
    pub status: JobStatus,
    /// The object as read: a status write puts the new status onto it.
    pub raw: Value,
}

impl Live {
    pub fn parse(v: Value) -> Result<Live, String> {
        let selector = serde_json::from_value::<LabelSelector>(v["spec"]["selector"].clone())
            .ok()
            .and_then(IntoSelector::into_selector)
            .filter(|s| !s.is_empty());
        let r: RawLive =
            serde_json::from_value(v.clone()).map_err(|e| format!("unreadable Job: {e}"))?;
        Ok(Live {
            raw: v,
            name: r.metadata.name,
            namespace: r.metadata.namespace.unwrap_or_default(),
            uid: r.metadata.uid.unwrap_or_default(),
            resource_version: r.metadata.resource_version.unwrap_or_default(),
            deleting: r.metadata.deletion_timestamp.is_some(),
            selector,
            spec: r.spec,
            status: r.status,
        })
    }

    pub fn key(&self) -> String {
        format!("{}/{}", self.namespace, self.name)
    }
}
