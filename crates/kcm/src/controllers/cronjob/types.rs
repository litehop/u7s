//! The CronJob and Job fields the controller reads. Both are cached once per KCM, so a Job (whose
//! pod template is by far its largest part) is cut down to ownership, completion and timing, and a
//! CronJob keeps its Job template as the text it was sent in.

use crate::{informer::Object, time::parse_time};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConcurrencyPolicy {
    Allow,
    Forbid,
    Replace,
}

/// A `status.active` entry: the Job a CronJob started that it has not seen finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRef {
    pub name: String,
    pub namespace: String,
    pub uid: String,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub active: Vec<ActiveRef>,
    pub last_schedule_time: Option<i64>,
    pub last_successful_time: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct CronJob {
    pub name: String,
    pub namespace: String,
    pub uid: String,
    pub creation: i64,
    pub deleting: bool,
    pub schedule: String,
    pub time_zone: Option<String>,
    pub starting_deadline_seconds: Option<i64>,
    pub concurrency_policy: ConcurrencyPolicy,
    pub suspend: bool,
    pub successful_jobs_history_limit: Option<i32>,
    pub failed_jobs_history_limit: Option<i32>,
    /// `spec.jobTemplate` as sent.
    pub job_template: Arc<str>,
    pub status: Status,
}

impl CronJob {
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
    creation_timestamp: Option<String>,
    deletion_timestamp: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawSpec {
    schedule: String,
    time_zone: Option<String>,
    starting_deadline_seconds: Option<i64>,
    concurrency_policy: Option<String>,
    suspend: Option<bool>,
    successful_jobs_history_limit: Option<i32>,
    failed_jobs_history_limit: Option<i32>,
    job_template: Option<Value>,
}

#[derive(Deserialize)]
struct RawRef {
    name: Option<String>,
    namespace: Option<String>,
    uid: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawStatus {
    active: Vec<RawRef>,
    last_schedule_time: Option<String>,
    last_successful_time: Option<String>,
}

#[derive(Deserialize)]
struct Raw {
    metadata: RawMeta,
    spec: Option<RawSpec>,
    status: Option<RawStatus>,
}

impl<'de> Deserialize<'de> for CronJob {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let r = Raw::deserialize(d)?;
        let spec = r.spec.unwrap_or_default();
        let status = r.status.unwrap_or_default();
        let namespace = r.metadata.namespace.unwrap_or_default();
        Ok(CronJob {
            name: r.metadata.name,
            uid: r.metadata.uid.unwrap_or_default(),
            creation: r
                .metadata
                .creation_timestamp
                .as_deref()
                .and_then(parse_time)
                .unwrap_or(0),
            deleting: r.metadata.deletion_timestamp.is_some(),
            schedule: spec.schedule,
            time_zone: spec.time_zone,
            starting_deadline_seconds: spec.starting_deadline_seconds,
            concurrency_policy: match spec.concurrency_policy.as_deref() {
                Some("Forbid") => ConcurrencyPolicy::Forbid,
                Some("Replace") => ConcurrencyPolicy::Replace,
                _ => ConcurrencyPolicy::Allow,
            },
            suspend: spec.suspend.unwrap_or(false),
            successful_jobs_history_limit: spec.successful_jobs_history_limit,
            failed_jobs_history_limit: spec.failed_jobs_history_limit,
            job_template: spec
                .job_template
                .map(|t| t.to_string())
                .unwrap_or_else(|| "null".into())
                .into(),
            status: Status {
                active: status
                    .active
                    .into_iter()
                    .map(|a| ActiveRef {
                        name: a.name.unwrap_or_default(),
                        namespace: a.namespace.unwrap_or_else(|| namespace.clone()),
                        uid: a.uid.unwrap_or_default(),
                    })
                    .collect(),
                last_schedule_time: status.last_schedule_time.as_deref().and_then(parse_time),
                last_successful_time: status.last_successful_time.as_deref().and_then(parse_time),
            },
            namespace,
        })
    }
}

impl Object for CronJob {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    fn name(&self) -> &str {
        &self.name
    }
}
