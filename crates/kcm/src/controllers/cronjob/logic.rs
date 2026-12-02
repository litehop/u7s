//! The CronJob controller's decisions as pure functions of the CronJob, its Jobs and the clock, so
//! that the failure and skip paths (a missed window, Forbid, a runaway backlog, history pruning)
//! are tested without an apiserver. Times are milliseconds since the epoch unless named `secs`.

use super::{
    schedule::{self, Schedule},
    types::{ActiveRef, ConcurrencyPolicy, CronJob},
};
use crate::{
    events::Kind,
    narrow::{Finished, Job},
};
use jiff::{tz::TimeZone, Timestamp};
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub const SCHEDULED_ANNOTATION: &str = "batch.kubernetes.io/cronjob-scheduled-timestamp";
/// Added to the next schedule time so a clock a little behind does not wake the controller just
/// before the schedule and find nothing to do.
const NEXT_SCHEDULE_DELTA_MS: i64 = 100;
/// More missed start times than this means a clock or creation-time fault, not a busy day.
const MANY_MISSED: i64 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missed {
    None,
    Few,
    Many,
}

fn next_ms(s: &Schedule, after_ms: i64) -> Option<i64> {
    s.next(after_ms.div_euclid(1000)).map(|t| t * 1000)
}

/// Upstream `formatSchedule`: a schedule that names its own zone is used as is, otherwise
/// `spec.timeZone` becomes its prefix.
pub fn format_schedule(cj: &CronJob) -> String {
    if cj.schedule.contains("TZ") {
        return cj.schedule.clone();
    }
    match &cj.time_zone {
        Some(tz) if schedule::zone_valid(tz) => format!("TZ={tz} {}", cj.schedule),
        _ => cj.schedule.clone(),
    }
}

/// Upstream `mostRecentScheduleTime`: the earliest time to count from, the latest schedule time at
/// or before `now` (if any), and how many were missed.
pub fn most_recent_schedule_time(
    cj: &CronJob,
    now_ms: i64,
    sched: &Schedule,
    include_starting_deadline: bool,
) -> Result<(i64, Option<i64>, Missed), String> {
    let mut earliest = cj.status.last_schedule_time.unwrap_or(cj.creation) * 1000;
    if let (true, Some(d)) = (include_starting_deadline, cj.starting_deadline_seconds) {
        let deadline = now_ms.saturating_sub(d.saturating_mul(1000));
        if deadline > earliest {
            earliest = deadline;
        }
    }
    let too_close = || "time difference between two schedules is less than 1 second".to_string();
    let t1 = next_ms(sched, earliest);
    if t1.is_some_and(|t1| now_ms < t1) {
        return Ok((earliest, None, Missed::None));
    }
    let (t1, t2) = match t1.and_then(|t1| next_ms(sched, t1).map(|t2| (t1, t2))) {
        Some(p) => p,
        None => return Err(too_close()),
    };
    if now_ms < t2 {
        return Ok((earliest, Some(t1), Missed::None));
    }
    let between_secs = (t2 - t1) / 1000;
    if between_secs < 1 {
        return Err(too_close());
    }
    let missed = (now_ms - t1) / 1000 / between_secs + 1;
    // Counting back from the number of intervals that fit, rather than walking every schedule
    // since `earliest`, keeps `@every` and sparse schedules cheap; one extra interval back lets an
    // irregular schedule (30 6-16/4 * * 1-5) find its true previous time.
    let potential_earliest = t1 + (missed - 2) * between_secs * 1000;
    let mut recent = None;
    let mut t = next_ms(sched, potential_earliest);
    while let Some(at) = t.filter(|at| *at <= now_ms) {
        recent = Some(at);
        t = next_ms(sched, at);
    }
    let flag = if missed > MANY_MISSED {
        Missed::Many
    } else {
        Missed::Few
    };
    Ok((earliest, recent, flag))
}

/// Upstream `nextScheduleTimeDuration`: milliseconds until the controller should look again.
/// May be negative.
pub fn next_schedule_delay_ms(cj: &CronJob, now_ms: i64, sched: &Schedule) -> i64 {
    let from = match most_recent_schedule_time(cj, now_ms, sched, false) {
        Err(_) => now_ms,
        Ok((earliest, None, Missed::None)) => earliest,
        Ok((_, None, _)) => now_ms,
        Ok((_, Some(t), _)) => t,
    };
    match next_ms(sched, from) {
        Some(t) => t + NEXT_SCHEDULE_DELTA_MS - now_ms,
        None => 0,
    }
}

/// Upstream `nextScheduleTime`: the schedule time to start a Job for, if one is due.
pub fn next_schedule_time(
    cj: &CronJob,
    now_ms: i64,
    sched: &Schedule,
) -> Result<(Option<i64>, Missed), String> {
    let (_, recent, missed) = most_recent_schedule_time(cj, now_ms, sched, true)?;
    Ok(match recent {
        Some(t) if t <= now_ms => (Some(t), missed),
        _ => (None, missed),
    })
}

/// Why a sync starts nothing.
#[derive(Debug, PartialEq, Eq)]
pub enum Idle {
    InvalidTimeZone,
    Suspended,
    UnparseableSchedule(String),
    InvalidSchedule(String),
    NoUnmetStartTime,
    MissedStartingDeadline,
    AlreadyProcessed,
    ForbiddenWhileActive,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Start nothing. `requeue_after_ms` is `None` when the CronJob needs no wake-up until its
    /// spec changes.
    Idle {
        why: Idle,
        requeue_after_ms: Option<i64>,
    },
    /// Create the Job for `scheduled_ms`, first deleting every active Job if `replace`.
    Start { scheduled_ms: i64, replace: bool },
}

/// An Event the sync wants recorded on the CronJob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub kind: Kind,
    pub reason: &'static str,
    pub message: String,
}

pub fn warning(reason: &'static str, message: String) -> Note {
    Note {
        kind: Kind::Warning,
        reason,
        message,
    }
}

pub fn normal(reason: &'static str, message: String) -> Note {
    Note {
        kind: Kind::Normal,
        reason,
        message,
    }
}

/// Go's `time.RFC1123Z` in UTC.
fn rfc1123z(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .map(|t| t.strftime("%a, %d %b %Y %H:%M:%S %z").to_string())
        .unwrap_or_default()
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub decision: Decision,
    /// More than 100 start times were missed; upstream warns and starts only the latest.
    pub too_many_missed: bool,
    /// Events upstream records on the way to `decision`.
    pub notes: Vec<Note>,
}

pub fn job_name(cj_name: &str, scheduled_ms: i64) -> String {
    format!("{cj_name}-{}", scheduled_ms / 1000 / 60)
}

/// The tail of upstream `syncCronJob`, from the time zone check to the concurrency policy, for a
/// CronJob that is not being deleted.
pub fn decide(cj: &CronJob, now_ms: i64, local: &TimeZone) -> Plan {
    let mut notes = Vec::new();
    let idle = |why, requeue_after_ms, notes| Plan {
        decision: Decision::Idle {
            why,
            requeue_after_ms,
        },
        too_many_missed: false,
        notes,
    };
    if let Some(tz) = cj
        .time_zone
        .as_deref()
        .filter(|tz| !schedule::zone_valid(tz))
    {
        notes.push(warning(
            "UnknownTimeZone",
            format!("invalid timeZone: {tz:?}: unknown time zone {tz}"),
        ));
        return idle(Idle::InvalidTimeZone, None, notes);
    }
    if cj.suspend {
        return idle(Idle::Suspended, None, notes);
    }
    if cj.schedule.contains("TZ") {
        notes.push(warning(
            "UnsupportedSchedule",
            format!("CRON_TZ or TZ used in schedule {:?} is not officially supported, see https://kubernetes.io/docs/concepts/workloads/controllers/cron-jobs/ for more details", cj.schedule),
        ));
    }
    let sched = match schedule::parse(&format_schedule(cj), local) {
        Ok(s) => s,
        Err(e) => {
            notes.push(warning(
                "UnparseableSchedule",
                format!("unparseable schedule: {:?} : {e}", cj.schedule),
            ));
            return idle(Idle::UnparseableSchedule(e), None, notes);
        }
    };
    let wait = || Some(next_schedule_delay_ms(cj, now_ms, &sched));
    let (scheduled, missed) = match next_schedule_time(cj, now_ms, &sched) {
        Ok(r) => r,
        Err(e) => {
            notes.push(warning(
                "InvalidSchedule",
                format!("invalid schedule: {} : {e}", cj.schedule),
            ));
            return idle(Idle::InvalidSchedule(e), None, notes);
        }
    };
    let too_many_missed = missed == Missed::Many;
    let plan = |decision, notes| Plan {
        decision,
        too_many_missed,
        notes,
    };
    let Some(scheduled_ms) = scheduled else {
        return plan(
            Decision::Idle {
                why: Idle::NoUnmetStartTime,
                requeue_after_ms: wait(),
            },
            notes,
        );
    };
    if too_many_missed {
        notes.push(warning(
            "TooManyMissedTimes",
            "too many missed start times. Set or decrease .spec.startingDeadlineSeconds or check clock skew".into(),
        ));
    }
    let too_late = cj
        .starting_deadline_seconds
        .is_some_and(|d| scheduled_ms.saturating_add(d.saturating_mul(1000)) < now_ms);
    if too_late {
        notes.push(warning(
            "MissSchedule",
            format!(
                "Missed scheduled time to start a job: {}",
                rfc1123z(scheduled_ms)
            ),
        ));
        return plan(
            Decision::Idle {
                why: Idle::MissedStartingDeadline,
                requeue_after_ms: wait(),
            },
            notes,
        );
    }
    let name = job_name(&cj.name, scheduled_ms);
    let by_name = cj
        .status
        .active
        .iter()
        .any(|a| a.name == name && a.namespace == cj.namespace);
    if by_name || cj.status.last_schedule_time == Some(scheduled_ms / 1000) {
        return plan(
            Decision::Idle {
                why: Idle::AlreadyProcessed,
                requeue_after_ms: wait(),
            },
            notes,
        );
    }
    if cj.concurrency_policy == ConcurrencyPolicy::Forbid && !cj.status.active.is_empty() {
        notes.push(normal(
            "JobAlreadyActive",
            "Not starting job because prior execution is running and concurrency policy is Forbid"
                .into(),
        ));
        return plan(
            Decision::Idle {
                why: Idle::ForbiddenWhileActive,
                requeue_after_ms: wait(),
            },
            notes,
        );
    }
    plan(
        Decision::Start {
            scheduled_ms,
            replace: cj.concurrency_policy == ConcurrencyPolicy::Replace,
        },
        notes,
    )
}

/// Upstream `removeOldestJobs` for both history limits: the finished Jobs beyond the limits,
/// oldest first. A Job that has not started sorts last, ties break on name.
pub fn jobs_to_prune(
    jobs: &[Arc<Job>],
    successful_limit: Option<i32>,
    failed_limit: Option<i32>,
) -> Vec<Arc<Job>> {
    let oldest_beyond = |kind: Finished, limit: Option<i32>| {
        let Some(limit) = limit else {
            return Vec::new();
        };
        let mut of_kind: Vec<Arc<Job>> = jobs
            .iter()
            .filter(|j| j.finished == Some(kind))
            .cloned()
            .collect();
        of_kind.sort_by(|a, b| {
            (a.start_time.is_none(), a.start_time, &a.name).cmp(&(
                b.start_time.is_none(),
                b.start_time,
                &b.name,
            ))
        });
        let excess = of_kind.len().saturating_sub(limit.max(0) as usize);
        of_kind.truncate(excess);
        of_kind
    };
    let mut out = oldest_beyond(Finished::Complete, successful_limit);
    out.extend(oldest_beyond(Finished::Failed, failed_limit));
    out
}

/// What a sync changes in `status`, applied to the live object so a decision made from a lagging
/// cache cannot drop an entry another sync just added.
#[derive(Debug, Default, PartialEq)]
pub struct Delta {
    pub remove_active: Vec<String>,
    pub add_active: Vec<Value>,
    pub last_schedule_secs: Option<i64>,
    pub last_successful_secs: Option<i64>,
}

impl Delta {
    pub fn is_empty(&self) -> bool {
        *self == Delta::default()
    }
}

/// The CronJob as this sync sees it (its `status` updated as the sync decides), and the changes to
/// write back.
pub struct Work {
    pub cj: CronJob,
    pub delta: Delta,
    pub notes: Vec<Note>,
}

impl Work {
    pub fn new(cj: &CronJob) -> Self {
        Work {
            cj: cj.clone(),
            delta: Delta::default(),
            notes: Vec::new(),
        }
    }

    pub fn remove_active(&mut self, uid: &str) {
        if self.in_active(uid) {
            self.cj.status.active.retain(|a| a.uid != uid);
            self.delta.remove_active.push(uid.to_owned());
        }
    }

    pub fn add_active(&mut self, job_ref: ActiveRef, resource_version: &str, scheduled_secs: i64) {
        self.delta.add_active.push(json!({
            "apiVersion": "batch/v1", "kind": "Job", "name": job_ref.name,
            "namespace": job_ref.namespace, "uid": job_ref.uid,
            "resourceVersion": resource_version,
        }));
        self.cj.status.active.push(job_ref);
        self.cj.status.last_schedule_time = Some(scheduled_secs);
        self.delta.last_schedule_secs = Some(scheduled_secs);
    }

    /// An entry the live CronJob lists that the cache has not caught up to.
    pub fn adopt_active(&mut self, job_ref: ActiveRef) {
        self.cj.status.active.push(job_ref);
    }

    pub fn in_active(&self, uid: &str) -> bool {
        self.cj.status.active.iter().any(|a| a.uid == uid)
    }
}

/// The Jobs that are unfinished and not in `status.active`: the live CronJob decides whether they
/// are ours or strays.
pub fn scan_jobs(work: &mut Work, jobs: &[Arc<Job>]) -> Vec<Arc<Job>> {
    let mut unknown = Vec::new();
    for j in jobs {
        let found = work.in_active(&j.uid);
        if j.finished.is_none() {
            if !found {
                unknown.push(j.clone());
            }
            continue;
        }
        if found {
            work.remove_active(&j.uid);
            let condition = match j.finished {
                Some(Finished::Failed) => "Failed",
                _ => "Complete",
            };
            work.notes.push(normal(
                "SawCompletedJob",
                format!("Saw completed job: {}, condition: {condition}", j.name),
            ));
        }
        if j.succeeded {
            let last = work.cj.status.last_successful_time;
            let newer = match (j.completion_time, last) {
                (Some(c), None) => Some(c),
                (Some(c), Some(l)) if c > l => Some(c),
                _ => None,
            };
            if let Some(c) = newer {
                work.cj.status.last_successful_time = Some(c);
                work.delta.last_successful_secs = Some(c);
            }
        }
    }
    unknown
}

/// Active entries whose Job is not among the CronJob's Jobs; each is checked against the
/// apiserver before being dropped, since the Job cache may lag.
pub fn active_without_job(work: &Work, jobs: &[Arc<Job>]) -> Vec<ActiveRef> {
    work.cj
        .status
        .active
        .iter()
        .filter(|a| !jobs.iter().any(|j| j.uid == a.uid))
        .cloned()
        .collect()
}

fn rfc3339_secs(secs: i64) -> String {
    Timestamp::from_second(secs)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// Go's `time.Time.Format(time.RFC3339)` in `tz`.
pub fn format_in_zone(secs: i64, tz: &jiff::tz::TimeZone) -> String {
    let Ok(ts) = Timestamp::from_second(secs) else {
        return String::new();
    };
    let offset = tz.to_offset(ts);
    let dt = tz.to_datetime(ts);
    let s = offset.seconds();
    let zone = if s == 0 {
        "Z".to_owned()
    } else {
        let sign = if s < 0 { '-' } else { '+' };
        format!("{sign}{:02}:{:02}", s.abs() / 3600, s.abs() % 3600 / 60)
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{zone}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

/// Upstream `getJobFromTemplate2`: the Job a schedule time produces, named from the schedule
/// time so a second attempt for the same time collides instead of running twice.
pub fn job_body(cj: &CronJob, scheduled_ms: i64, local: &TimeZone) -> Result<Value, String> {
    let template: Value = serde_json::from_str(&cj.job_template)
        .map_err(|e| format!("job template is unreadable: {e}"))?;
    let tz = schedule::load_zone(cj.time_zone.as_deref().unwrap_or(""), local)?;
    let mut metadata = Map::new();
    metadata.insert("name".into(), json!(job_name(&cj.name, scheduled_ms)));
    let copy = |key: &str| -> Map<String, Value> {
        template["metadata"][key]
            .as_object()
            .cloned()
            .unwrap_or_default()
    };
    let labels = copy("labels");
    if !labels.is_empty() {
        metadata.insert("labels".into(), Value::Object(labels));
    }
    let mut annotations = copy("annotations");
    annotations.insert(
        SCHEDULED_ANNOTATION.into(),
        json!(format_in_zone(scheduled_ms / 1000, &tz)),
    );
    metadata.insert("annotations".into(), Value::Object(annotations));
    metadata.insert(
        "ownerReferences".into(),
        json!([{
            "apiVersion": "batch/v1", "kind": "CronJob", "name": cj.name, "uid": cj.uid,
            "controller": true, "blockOwnerDeletion": true,
        }]),
    );
    Ok(json!({
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": metadata,
        "spec": template["spec"],
    }))
}

/// Applies `delta` to a CronJob's `status` as read from the apiserver.
pub fn apply_delta(live: &mut Value, delta: &Delta) {
    let status = &mut live["status"];
    if !status.is_object() {
        *status = json!({});
    }
    let mut active: Vec<Value> = status["active"].as_array().cloned().unwrap_or_default();
    active.retain(|a| {
        !a["uid"]
            .as_str()
            .is_some_and(|u| delta.remove_active.iter().any(|r| r == u))
    });
    for a in &delta.add_active {
        if !active.iter().any(|e| e["uid"] == a["uid"]) {
            active.push(a.clone());
        }
    }
    if active.is_empty() {
        status.as_object_mut().unwrap().remove("active");
    } else {
        status["active"] = Value::Array(active);
    }
    if let Some(t) = delta.last_schedule_secs {
        status["lastScheduleTime"] = json!(rfc3339_secs(t));
    }
    if let Some(t) = delta.last_successful_secs {
        let newer = status["lastSuccessfulTime"]
            .as_str()
            .and_then(crate::time::parse_time)
            .is_none_or(|live_t| t > live_t);
        if newer {
            status["lastSuccessfulTime"] = json!(rfc3339_secs(t));
        }
    }
}
