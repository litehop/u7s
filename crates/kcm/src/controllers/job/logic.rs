//! The Job controller's decisions as pure functions of the live Job and its pods: which pods
//! count, when the Job is finished, which pods to create or delete, and which pods' tracking
//! finalizers may go. Matches upstream `pkg/controller/job` (release-1.37).
//!
//! Time is whole seconds since the epoch (as the API stores it) or milliseconds (the clock).

use super::types::*;
use crate::{
    controllers::replicaset::logic::{is_ready, node_name, phase_ordinal, ready_since},
    narrow::{Phase, Pod},
};
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
};

/// Most UIDs one sync adds to `uncountedTerminatedPods`, keeping the status under about 20 KB.
pub const MAX_UNCOUNTED_PODS: usize = 500;
/// Most pods one sync creates or deletes.
pub const MAX_POD_CREATE_DELETE: usize = 500;
pub const POD_FAILURE_BACKOFF_MS: i64 = 10_000;
pub const MAX_POD_FAILURE_BACKOFF_MS: i64 = 600_000;

pub const UNKNOWN_INDEX: i32 = -1;

pub fn index_of(p: &Pod) -> i32 {
    p.metadata.annotations.completion_index
}

pub fn uid_of(p: &Pod) -> &str {
    p.metadata.uid.as_deref().unwrap_or("")
}

fn phase_of(p: &Pod) -> Phase {
    p.status.as_ref().map_or(Phase::Other, |s| s.phase)
}

pub fn pod_key(p: &Pod) -> String {
    format!(
        "{}/{}",
        p.metadata.namespace.as_deref().unwrap_or(""),
        p.metadata.name
    )
}

pub fn is_active(p: &Pod) -> bool {
    !matches!(phase_of(p), Phase::Succeeded | Phase::Failed)
        && p.metadata.deletion_timestamp.is_none()
}

pub fn is_terminating(p: &Pod) -> bool {
    !matches!(phase_of(p), Phase::Succeeded | Phase::Failed)
        && p.metadata.deletion_timestamp.is_some()
}

/// A pod that failed, or (unless only failed pods are replaced) one deleted before it could
/// finish, so an orphan that never reaches `Failed` still counts.
pub fn is_pod_failed(p: &Pod, replace_failed_only: bool) -> bool {
    if phase_of(p) == Phase::Failed {
        return true;
    }
    if replace_failed_only {
        return false;
    }
    p.metadata.deletion_timestamp.is_some() && phase_of(p) != Phase::Succeeded
}

/// Completion indexes as sorted, non-adjacent `[first, last]` intervals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Intervals(Vec<(i32, i32)>);

impl Intervals {
    /// Parses `1,3-5,7`; indexes at or beyond `completions` are dropped and malformed
    /// intervals skipped.
    pub fn parse(s: &str, completions: i32) -> Intervals {
        let mut out: Vec<(i32, i32)> = Vec::new();
        if s.is_empty() {
            return Intervals(out);
        }
        for part in s.split(',') {
            let mut limits = part.split('-');
            let Some(Ok(first)) = limits.next().map(str::parse::<i32>) else {
                continue;
            };
            if first >= completions {
                break;
            }
            let last = match limits.next() {
                Some(l) => match l.parse::<i32>() {
                    Ok(l) => l.min(completions - 1),
                    Err(_) => continue,
                },
                None => first,
            };
            match out.last_mut() {
                Some(prev) if prev.1 == first - 1 => prev.1 = last,
                _ => out.push((first, last)),
            }
        }
        Intervals(out)
    }

    pub fn total(&self) -> i32 {
        self.0.iter().map(|(f, l)| l - f + 1).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has(&self, ix: i32) -> bool {
        self.0.iter().any(|(f, l)| *f <= ix && ix <= *l)
    }

    fn merge(&self, other: &Intervals) -> Intervals {
        let (mut i, mut j) = (0, 0);
        let mut out: Vec<(i32, i32)> = Vec::new();
        let mut push = |iv: (i32, i32)| match out.last_mut() {
            Some(last) if iv.0 <= last.1 + 1 => last.1 = last.1.max(iv.1),
            _ => out.push(iv),
        };
        while i < self.0.len() && j < other.0.len() {
            if self.0[i].0 < other.0[j].0 {
                push(self.0[i]);
                i += 1;
            } else {
                push(other.0[j]);
                j += 1;
            }
        }
        self.0[i..]
            .iter()
            .chain(&other.0[j..])
            .for_each(|iv| push(*iv));
        Intervals(out)
    }

    /// These intervals plus `indexes`, which must be in increasing order.
    pub fn with_ordered(&self, indexes: &[i32]) -> Intervals {
        self.merge(&Intervals(indexes.iter().map(|i| (*i, *i)).collect()))
    }
}

impl fmt::Display for Intervals {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (n, (first, last)) in self.0.iter().enumerate() {
            if n > 0 {
                f.write_str(",")?;
            }
            write!(f, "{first}")?;
            if last > first {
                f.write_str(if *last == first + 1 { "," } else { "-" })?;
                write!(f, "{last}")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Ignore,
    FailJob,
    FailIndex,
    Count,
}

pub struct Match {
    /// Set when a `FailJob` rule matched.
    pub fail_message: Option<String>,
    /// Whether the failure counts toward `backoffLimit`; false only for `Ignore`.
    pub count: bool,
    pub action: Option<Action>,
}

fn matched(action: &str, message: impl FnOnce() -> String) -> Option<Match> {
    let (action, fail_message) = match action {
        "Ignore" => (Action::Ignore, None),
        "FailIndex" => (Action::FailIndex, None),
        "Count" => (Action::Count, None),
        "FailJob" => (Action::FailJob, Some(message())),
        _ => return None,
    };
    Some(Match {
        fail_message,
        count: action != Action::Ignore,
        action: Some(action),
    })
}

/// Upstream `matchPodFailurePolicy`: the first rule that matches decides; a pod no rule
/// matches counts as an ordinary failure.
pub fn match_pod_failure_policy(policy: Option<&PodFailurePolicy>, pod: &Pod) -> Match {
    let none = Match {
        fail_message: None,
        count: true,
        action: None,
    };
    let Some(policy) = policy else { return none };
    let ns = pod.metadata.namespace.as_deref().unwrap_or("");
    let status = pod.status.as_ref();
    for (index, rule) in policy.rules.iter().enumerate() {
        if let Some(req) = &rule.on_exit_codes {
            let hit = status.and_then(|s| {
                s.terminated.iter().find(|c| {
                    c.exit_code != 0
                        && req.container_name.as_deref().is_none_or(|n| n == &*c.name)
                        && match req.operator.as_str() {
                            "In" => req.values.contains(&c.exit_code),
                            "NotIn" => !req.values.contains(&c.exit_code),
                            _ => false,
                        }
                })
            });
            if let Some(c) = hit {
                if let Some(m) = matched(&rule.action, || {
                    format!(
                        "Container {} for pod {ns}/{} failed with exit code {} matching {} rule at index {index}",
                        c.name, pod.metadata.name, c.exit_code, rule.action
                    )
                }) {
                    return m;
                }
            }
        } else if let Some(patterns) = &rule.on_pod_conditions {
            let hit = status.and_then(|s| {
                patterns
                    .iter()
                    .find(|p| s.conditions.has(&p.type_, &p.status))
            });
            if let Some(p) = hit {
                if let Some(m) = matched(&rule.action, || {
                    format!(
                        "Pod {ns}/{} has condition {} matching {} rule at index {index}",
                        pod.metadata.name, p.type_, rule.action
                    )
                }) {
                    return m;
                }
            }
        }
    }
    none
}

/// The message of the first rule that fails the Job, if a failed pod matches one.
pub fn fail_job_message(spec: &Spec, pods: &[Arc<Pod>]) -> Option<String> {
    spec.pod_failure_policy.as_ref()?;
    pods.iter()
        .filter(|p| is_pod_failed(p, spec.replace_failed_only()))
        .find_map(|p| match_pod_failure_policy(spec.pod_failure_policy.as_ref(), p).fail_message)
}

/// Upstream `matchSuccessPolicy`: the message of the first rule the succeeded indexes satisfy.
pub fn match_success_policy(
    policy: &SuccessPolicy,
    completions: i32,
    succeeded: &Intervals,
) -> Option<String> {
    if succeeded.is_empty() {
        return None;
    }
    for (index, rule) in policy.rules.iter().enumerate() {
        let hit = match (&rule.succeeded_indexes, rule.succeeded_count) {
            (Some(s), count) => {
                let wanted = Intervals::parse(s, completions);
                !wanted.is_empty() && rule_matches(&wanted, succeeded, count)
            }
            (None, Some(c)) => succeeded.total() >= c,
            (None, None) => false,
        };
        if hit {
            return Some(format!("Matched rules at index {index}"));
        }
    }
    None
}

fn rule_matches(rule: &Intervals, succeeded: &Intervals, count: Option<i32>) -> bool {
    let (mut contains, mut s, mut r) = (0, 0, 0);
    while r < rule.0.len() && s < succeeded.0.len() {
        let (rf, rl) = rule.0[r];
        let (sf, sl) = succeeded.0[s];
        let overlap = rl.min(sl) - rf.max(sf) + 1;
        if overlap > 0 {
            contains += overlap;
        }
        match sl.cmp(&rl) {
            Ordering::Less => s += 1,
            Ordering::Greater => r += 1,
            Ordering::Equal => {
                s += 1;
                r += 1;
            }
        }
    }
    contains == rule.total() || count.is_some_and(|c| contains >= c)
}

/// Consecutive failures since the last success and when the last one finished; delays the
/// replacement pod exponentially.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    pub failures: i32,
    pub last_failure_ms: Option<i64>,
}

impl Backoff {
    /// Folds the pods that finished since the last sync into the record.
    pub fn with_finished(&self, succeeded: &[Arc<Pod>], failed: &[Arc<Pod>]) -> Backoff {
        let by_finish = |pods: &[Arc<Pod>]| {
            let mut v: Vec<i64> = pods.iter().map(|p| p.finished_at() * 1000).collect();
            v.sort_unstable();
            v
        };
        let (s, f) = (by_finish(succeeded), by_finish(failed));
        let mut b = self.clone();
        match (s.last(), f.last()) {
            (None, None) => {}
            (None, Some(last)) => {
                b.failures += f.len() as i32;
                b.last_failure_ms = Some(*last);
            }
            (Some(_), None) => b = Backoff::default(),
            (Some(last_success), Some(_)) => {
                b = Backoff::default();
                for t in f.iter().rev() {
                    if t <= last_success {
                        break;
                    }
                    b.last_failure_ms.get_or_insert(*t);
                    b.failures += 1;
                }
            }
        }
        b
    }

    pub fn remaining_ms(&self, now_ms: i64) -> i64 {
        remaining_ms(self.failures, self.last_failure_ms, now_ms)
    }
}

pub fn remaining_ms(failures: i32, last_failure_ms: Option<i64>, now_ms: i64) -> i64 {
    let Some(last) = last_failure_ms.filter(|_| failures > 0) else {
        return 0;
    };
    let mut delay = POD_FAILURE_BACKOFF_MS;
    for _ in 1..failures {
        delay *= 2;
        if delay >= MAX_POD_FAILURE_BACKOFF_MS {
            delay = MAX_POD_FAILURE_BACKOFF_MS;
            break;
        }
    }
    (delay - (now_ms - last)).max(0)
}

/// Everything one sync works out before it changes anything.
pub struct Eval {
    pub job: Live,
    pub pods: Vec<Arc<Pod>>,
    pub active_pods: Vec<Arc<Pod>>,
    pub finished: Option<Condition>,
    pub succeeded: i32,
    pub failed: i32,
    pub prev_succeeded_indexes: Intervals,
    pub succeeded_indexes: Intervals,
    pub failed_indexes: Option<Intervals>,
    pub backoff: Backoff,
    /// Pods whose finalizer removal this controller already requested.
    pub expected_rm_finalizers: HashSet<String>,
    /// `status.uncountedTerminatedPods` as it was read: later additions go to `job.status` only.
    pub uncounted_succeeded: HashSet<String>,
    pub uncounted_failed: HashSet<String>,
    pub delayed_deletion: HashMap<i32, Arc<Pod>>,
    pub terminating: i32,
    pub ready: i32,
    pub now_ms: i64,
    /// When the active deadline next needs a sync.
    pub deadline_in_ms: Option<i64>,
}

impl Eval {
    pub fn now(&self) -> i64 {
        self.now_ms.div_euclid(1000)
    }

    fn completions(&self) -> i32 {
        self.job.spec.completions.unwrap_or(0)
    }

    fn condition(&self, type_: &str, status: &str, reason: &str, msg: &str) -> Condition {
        Condition::new(type_, status, reason, msg, self.now())
    }

    fn failure(&self, reason: &str, msg: &str) -> Condition {
        self.condition(FAILURE_TARGET, "True", reason, msg)
    }

    /// Upstream `syncJob` up to the point it acts: counts the pods, decides whether the Job is
    /// finished, and starts its clock.
    pub fn new(
        job: Live,
        pods: Vec<Arc<Pod>>,
        old_backoff: &Backoff,
        expected_rm_finalizers: HashSet<String>,
        now_ms: i64,
    ) -> Eval {
        let active_pods: Vec<_> = pods.iter().filter(|p| is_active(p)).cloned().collect();
        let uncounted = &job.status.uncounted_terminated_pods;
        let (uncounted_succeeded, uncounted_failed) = (
            uncounted.succeeded.iter().cloned().collect(),
            uncounted.failed.iter().cloned().collect(),
        );
        let mut e = Eval {
            ready: active_pods.iter().filter(|p| is_ready(p)).count() as i32,
            terminating: pods.iter().filter(|p| is_terminating(p)).count() as i32,
            uncounted_succeeded,
            uncounted_failed,
            active_pods,
            expected_rm_finalizers,
            finished: None,
            succeeded: 0,
            failed: 0,
            prev_succeeded_indexes: Intervals::default(),
            succeeded_indexes: Intervals::default(),
            failed_indexes: None,
            backoff: Backoff::default(),
            delayed_deletion: HashMap::new(),
            deadline_in_ms: None,
            now_ms,
            pods,
            job,
        };
        let (new_succeeded, new_failed) = e.new_finished_pods();
        e.succeeded = e.job.status.succeeded
            + new_succeeded.len() as i32
            + e.uncounted_succeeded.len() as i32;
        e.failed = e.job.status.failed
            + e.non_ignored_failures(&new_failed)
            + e.uncounted_failed.len() as i32;
        if e.job.status.start_time.is_none() && !e.job.spec.suspended() {
            e.job.status.start_time = Some(e.now());
        }
        e.backoff = old_backoff.with_finished(&new_succeeded, &new_failed);
        e.decide_end_state();
        e
    }

    fn non_ignored_failures(&self, failed: &[Arc<Pod>]) -> i32 {
        let policy = self.job.spec.pod_failure_policy.as_ref();
        failed
            .iter()
            .filter(|p| match_pod_failure_policy(policy, p).count)
            .count() as i32
    }

    /// Pods that finished but are in neither the counters nor the uncounted lists: they still
    /// carry the finalizer and, for an Indexed Job, a valid completion index.
    fn valid_pods_with(
        &self,
        uncounted: Option<&HashSet<String>>,
        filter: impl Fn(&Pod) -> bool,
    ) -> Vec<Arc<Pod>> {
        self.pods
            .iter()
            .filter(|p| {
                p.metadata.job_finalizer
                    && !uncounted.is_some_and(|u| u.contains(uid_of(p)))
                    && !self.expected_rm_finalizers.contains(uid_of(p))
            })
            .filter(|p| !self.job.spec.indexed() || (0..self.completions()).contains(&index_of(p)))
            .filter(|p| filter(p))
            .cloned()
            .collect()
    }

    fn new_finished_pods(&self) -> (Vec<Arc<Pod>>, Vec<Arc<Pod>>) {
        let rf = self.job.spec.replace_failed_only();
        (
            self.valid_pods_with(Some(&self.uncounted_succeeded), |p| {
                phase_of(p) == Phase::Succeeded
            }),
            self.valid_pods_with(Some(&self.uncounted_failed), |p| is_pod_failed(p, rf)),
        )
    }

    fn decide_end_state(&mut self) {
        let spec = &self.job.spec;
        let exceeds_backoff_limit = self.failed > spec.backoff_limit();
        self.finished = self
            .job
            .status
            .conditions
            .iter()
            .find(|c| c.is_true(SUCCESS_CRITERIA_MET))
            .cloned();
        if self.finished.is_none() {
            if let Some(ft) = self
                .job
                .status
                .conditions
                .iter()
                .find(|c| c.is_true(FAILURE_TARGET))
            {
                self.finished = Some(failed_from_target(ft, self.now()));
            } else if let Some(msg) = fail_job_message(spec, &self.pods) {
                self.finished = Some(self.failure("PodFailurePolicy", &msg));
            }
        }
        if self.finished.is_none() {
            if exceeds_backoff_limit || self.past_backoff_limit_on_failure() {
                self.finished = Some(self.failure(
                    "BackoffLimitExceeded",
                    "Job has reached the specified backoff limit",
                ));
            } else if self.past_active_deadline() {
                self.finished = Some(self.failure(
                    "DeadlineExceeded",
                    "Job was active longer than specified deadline",
                ));
            } else if let (Some(ads), Some(start), false) = (
                spec.active_deadline_seconds,
                self.job.status.start_time,
                spec.suspended(),
            ) {
                self.deadline_in_ms = Some(ads * 1000 - (self.now_ms - start * 1000));
            }
        }
        if !self.job.spec.indexed() {
            return;
        }
        let completions = self.completions();
        self.prev_succeeded_indexes =
            Intervals::parse(&self.job.status.completed_indexes, completions);
        self.succeeded_indexes = self.calculate_succeeded_indexes();
        self.succeeded = self.succeeded_indexes.total();
        if self.job.spec.per_index_backoff() {
            let failed = self.calculate_failed_indexes();
            if self.finished.is_none() {
                let n = failed.total();
                if self.job.spec.max_failed_indexes.is_some_and(|m| n > m) {
                    self.finished = Some(self.failure(
                        "MaxFailedIndexesExceeded",
                        "Job has exceeded the specified maximal number of failed indexes",
                    ));
                } else if n > 0 && n + self.succeeded_indexes.total() >= completions {
                    self.finished = Some(self.failure("FailedIndexes", "Job has failed indexes"));
                }
            }
            self.failed_indexes = Some(failed);
            self.delayed_deletion = self.pods_with_delayed_deletion();
        }
        if self.finished.is_none() {
            if let Some(policy) = &self.job.spec.success_policy {
                if let Some(msg) =
                    match_success_policy(policy, completions, &self.succeeded_indexes)
                {
                    self.finished =
                        Some(self.condition(SUCCESS_CRITERIA_MET, "True", "SuccessPolicy", &msg));
                }
            }
        }
    }

    /// `restartPolicy: OnFailure` restarts containers in place, so failures show up as restarts
    /// of pods that are still live, not as failed pods.
    fn past_backoff_limit_on_failure(&self) -> bool {
        let on_failure = self
            .job
            .spec
            .template
            .as_ref()
            .and_then(|t| t.pointer("/spec/restartPolicy")?.as_str())
            == Some("OnFailure");
        if !on_failure {
            return false;
        }
        let restarts: i64 = self
            .pods
            .iter()
            .filter(|p| matches!(phase_of(p), Phase::Running | Phase::Pending))
            .filter_map(|p| p.status.as_ref())
            .map(|s| i64::from(s.total_restarts))
            .sum();
        let limit = self.job.spec.backoff_limit();
        if limit == 0 {
            restarts > 0
        } else {
            restarts >= i64::from(limit)
        }
    }

    fn past_active_deadline(&self) -> bool {
        match (
            self.job.spec.active_deadline_seconds,
            self.job.status.start_time,
        ) {
            (Some(ads), Some(start)) if !self.job.spec.suspended() => {
                self.now_ms - start * 1000 >= ads * 1000
            }
            _ => false,
        }
    }

    fn calculate_succeeded_indexes(&self) -> Intervals {
        let completions = self.completions();
        let mut new: Vec<i32> = self
            .pods
            .iter()
            .filter(|p| {
                phase_of(p) == Phase::Succeeded
                    && (0..completions).contains(&index_of(p))
                    && p.metadata.job_finalizer
            })
            .map(|p| index_of(p))
            .collect();
        new.sort_unstable();
        new.dedup();
        self.prev_succeeded_indexes.with_ordered(&new)
    }

    fn calculate_failed_indexes(&self) -> Intervals {
        let completions = self.completions();
        let prev = self
            .job
            .status
            .failed_indexes
            .as_deref()
            .map(|s| Intervals::parse(s, completions))
            .unwrap_or_default();
        let mut new: Vec<i32> = self
            .pods
            .iter()
            .filter(|p| {
                (0..completions).contains(&index_of(p))
                    && p.metadata.job_finalizer
                    && self.is_index_failed(p)
            })
            .map(|p| index_of(p))
            .collect();
        new.sort_unstable();
        new.dedup();
        prev.with_ordered(&new)
    }

    fn is_index_failed(&self, pod: &Pod) -> bool {
        let spec = &self.job.spec;
        let mut counted = false;
        if is_pod_failed(pod, spec.replace_failed_only()) {
            let m = match_pod_failure_policy(spec.pod_failure_policy.as_ref(), pod);
            if m.action == Some(Action::FailIndex) {
                return true;
            }
            counted = m.count;
        }
        counted
            && spec
                .backoff_limit_per_index
                .is_some_and(|limit| pod.metadata.annotations.index_failures >= limit)
    }

    /// The failed pod per index whose finalizer stays until the replacement exists, so the
    /// replacement can inherit the index's failure count.
    fn pods_with_delayed_deletion(&self) -> HashMap<i32, Arc<Pod>> {
        let rf = self.job.spec.replace_failed_only();
        let active: HashSet<i32> = self.active_pods.iter().map(|p| index_of(p)).collect();
        let empty = Intervals::default();
        let failed_indexes = self.failed_indexes.as_ref().unwrap_or(&empty);
        let mut out: HashMap<i32, Arc<Pod>> = HashMap::new();
        for p in self.valid_pods_with(None, |p| is_pod_failed(p, rf)) {
            let ix = index_of(&p);
            if ix == UNKNOWN_INDEX
                || self.succeeded_indexes.has(ix)
                || failed_indexes.has(ix)
                || active.contains(&ix)
            {
                continue;
            }
            let better = out.get(&ix).is_none_or(|last| {
                absolute_failures(last) <= absolute_failures(&p)
                    && p.finished_at() >= last.finished_at()
            });
            if better {
                out.insert(ix, p);
            }
        }
        out
    }

    pub fn expected_active(&self) -> i32 {
        let active = self.active_pods.len() as i32;
        let parallelism = self.job.spec.parallelism();
        match self.job.spec.completions {
            None if self.succeeded > 0 => active,
            None => parallelism,
            Some(c) => (c - self.succeeded).clamp(0, parallelism.max(0)),
        }
    }

    /// Upstream `manageJob`: what to do about the number of running pods.
    pub fn plan_manage(&self) -> Manage {
        let active = self.active_pods.len() as i32;
        if self.job.spec.suspended() {
            return Manage::Delete(self.pods_for_removal(active as usize));
        }
        let want = self.expected_active();
        let remove = self.pods_for_removal((active - want).max(0) as usize);
        let mut remove = remove;
        remove.truncate(MAX_POD_CREATE_DELETE);
        if !remove.is_empty() {
            return Manage::Delete(remove);
        }
        let terminating = if self.job.spec.replace_failed_only() {
            self.terminating
        } else {
            0
        };
        let mut diff = want - terminating - active;
        if diff <= 0 {
            return Manage::Nothing;
        }
        let per_index = self.job.spec.per_index_backoff();
        let wait = if per_index {
            0
        } else {
            self.backoff.remaining_ms(self.now_ms)
        };
        if wait > 0 {
            return Manage::Wait(wait);
        }
        diff = diff.min(MAX_POD_CREATE_DELETE as i32);
        if !self.job.spec.indexed() {
            return Manage::Create(vec![None; diff as usize]);
        }
        let mut indexes = self.first_pending_indexes(diff as usize);
        if per_index {
            let (now, wait) = self.indexes_creatable_now(&indexes);
            if now.is_empty() && wait > 0 {
                return Manage::Wait(wait);
            }
            indexes = now;
        }
        Manage::Create(indexes.into_iter().map(Some).collect())
    }

    /// `count` indexes below `completions` that no active pod, success, failure (or, when only
    /// failed pods are replaced, terminating pod) covers.
    pub fn first_pending_indexes(&self, count: usize) -> Vec<i32> {
        if count == 0 {
            return Vec::new();
        }
        let mut active: Vec<i32> = self
            .active_pods
            .iter()
            .map(|p| index_of(p))
            .filter(|i| *i != UNKNOWN_INDEX)
            .collect();
        active.sort_unstable();
        active.dedup();
        let mut non_pending = self.succeeded_indexes.with_ordered(&active);
        if self.job.spec.replace_failed_only() {
            let mut t: Vec<i32> = self
                .pods
                .iter()
                .filter(|p| is_terminating(p))
                .map(|p| index_of(p))
                .filter(|i| *i != UNKNOWN_INDEX)
                .collect();
            t.sort_unstable();
            t.dedup();
            non_pending = non_pending.with_ordered(&t);
        }
        if let Some(f) = &self.failed_indexes {
            non_pending = non_pending.merge(f);
        }
        let completions = self.completions();
        let mut out = Vec::with_capacity(count);
        let mut candidate = 0;
        for (first, last) in &non_pending.0 {
            while candidate < completions && out.len() < count && candidate < *first {
                out.push(candidate);
                candidate += 1;
            }
            candidate = candidate.max(last + 1);
        }
        while candidate < completions && out.len() < count {
            out.push(candidate);
            candidate += 1;
        }
        out
    }

    /// Of the pending indexes, those whose own backoff has elapsed; if none, the shortest wait.
    fn indexes_creatable_now(&self, pending: &[i32]) -> (Vec<i32>, i64) {
        let mut now = Vec::new();
        let mut min_wait: Option<i64> = None;
        for ix in pending {
            let wait = match self.delayed_deletion.get(ix) {
                None => 0,
                Some(p) => remaining_ms(
                    absolute_failures(p) + 1,
                    Some(p.finished_at() * 1000),
                    self.now_ms,
                ),
            };
            if wait == 0 {
                now.push(*ix);
            } else if min_wait.is_none_or(|m| wait < m) {
                min_wait = Some(wait);
            }
        }
        if now.is_empty() {
            (now, min_wait.unwrap_or(0))
        } else {
            (now, 0)
        }
    }

    /// At least `at_least` active pods to remove, least useful first; for an Indexed Job also
    /// every duplicate, out-of-range or index-less pod.
    pub fn pods_for_removal(&self, at_least: usize) -> Vec<Arc<Pod>> {
        let mut rm = Vec::new();
        let mut left = Vec::new();
        let mut pods = self.active_pods.clone();
        if self.job.spec.indexed() {
            duplicate_index_pods(&mut rm, &mut left, &mut pods, self.completions());
        } else {
            left = pods;
        }
        if rm.len() < at_least {
            left.sort_by(active_pods_order);
            rm.extend(left.into_iter().take(at_least - rm.len()));
        }
        rm
    }
}

pub enum Manage {
    Nothing,
    /// Delete these pods, finalizer first.
    Delete(Vec<Arc<Pod>>),
    /// Replacement pods are still backing off; look again after this many milliseconds.
    Wait(i64),
    /// Create one pod each; `Some(i)` pins the completion index of an Indexed Job.
    Create(Vec<Option<i32>>),
}

fn absolute_failures(p: &Pod) -> i32 {
    p.metadata.annotations.index_failures + p.metadata.annotations.index_ignored_failures
}

pub fn failed_from_target(target: &Condition, now: i64) -> Condition {
    Condition::new(FAILED, "True", &target.reason, &target.message, now)
}

/// Upstream `ActivePods.Less`: the pod to delete first sorts first.
pub fn active_pods_order(i: &Arc<Pod>, j: &Arc<Pod>) -> Ordering {
    if active_pods_less(i, j) {
        Ordering::Less
    } else if active_pods_less(j, i) {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

fn after_or_zero(a: Option<i64>, b: Option<i64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a > b,
        (a, _) => a.is_none(),
    }
}

fn active_pods_less(i: &Pod, j: &Pod) -> bool {
    let (ni, nj) = (node_name(i), node_name(j));
    if ni != nj && (ni.is_empty() || nj.is_empty()) {
        return ni.is_empty();
    }
    if phase_ordinal(i) != phase_ordinal(j) {
        return phase_ordinal(i) < phase_ordinal(j);
    }
    if is_ready(i) != is_ready(j) {
        return !is_ready(i);
    }
    if is_ready(i) && is_ready(j) {
        let (ri, rj) = (ready_since(i), ready_since(j));
        if ri != rj {
            return after_or_zero(ri, rj);
        }
    }
    let restarts = |p: &Pod| p.status.as_ref().map_or(0, |s| s.max_restarts);
    if restarts(i) != restarts(j) {
        return restarts(i) > restarts(j);
    }
    let (ci, cj) = (i.metadata.creation_timestamp, j.metadata.creation_timestamp);
    if ci != cj {
        return after_or_zero(ci, cj);
    }
    false
}

/// Upstream `appendDuplicatedIndexPodsForRemoval`: of the pods sharing an index all but the
/// most useful go to `rm`, as do pods without an index or beyond `completions`.
fn duplicate_index_pods(
    rm: &mut Vec<Arc<Pod>>,
    left: &mut Vec<Arc<Pod>>,
    pods: &mut [Arc<Pod>],
    completions: i32,
) {
    pods.sort_by_key(|p| index_of(p));
    let (mut last_index, mut first_repeat, mut looped) = (UNKNOWN_INDEX, 0, 0);
    for i in 0..pods.len() {
        let ix = index_of(&pods[i]);
        if ix >= completions {
            rm.extend(pods[i..].iter().cloned());
            break;
        }
        if ix != last_index {
            same_index(rm, left, &mut pods[first_repeat..i], last_index);
            first_repeat = i;
            last_index = ix;
        }
        looped += 1;
    }
    same_index(rm, left, &mut pods[first_repeat..looped], last_index);
}

fn same_index(rm: &mut Vec<Arc<Pod>>, left: &mut Vec<Arc<Pod>>, pods: &mut [Arc<Pod>], ix: i32) {
    if ix == UNKNOWN_INDEX {
        rm.extend(pods.iter().cloned());
        return;
    }
    if pods.len() == 1 {
        left.push(pods[0].clone());
        return;
    }
    pods.sort_by(active_pods_order);
    if let Some((keep, drop)) = pods.split_last() {
        rm.extend(drop.iter().cloned());
        left.push(keep.clone());
    }
}

/// What the tracking pass decided before it writes anything.
pub struct Tracking {
    /// Pods whose finalizer may be removed (they are recorded in `uncountedTerminatedPods` first).
    pub to_remove: Vec<Arc<Pod>>,
    /// UIDs of pods that carry the finalizer and are not already being removed.
    pub uids_with_finalizer: HashSet<String>,
    pub needs_flush: bool,
    /// The pass stopped at `MAX_UNCOUNTED_PODS`; more pods wait for the next sync.
    pub reached_max: bool,
}

/// Moves the UIDs whose finalizer is gone from `uncountedTerminatedPods` into the counters.
/// Returns whether anything changed.
pub fn clean_uncounted(status: &mut JobStatus, uids_with_finalizer: &HashSet<String>) -> bool {
    let mut changed = false;
    let u = &mut status.uncounted_terminated_pods;
    let before = u.succeeded.len();
    u.succeeded.retain(|id| uids_with_finalizer.contains(id));
    if u.succeeded.len() != before {
        changed = true;
        status.succeeded += (before - u.succeeded.len()) as i32;
    }
    let before = u.failed.len();
    u.failed.retain(|id| uids_with_finalizer.contains(id));
    if u.failed.len() != before {
        changed = true;
        status.failed += (before - u.failed.len()) as i32;
    }
    changed
}

impl Eval {
    /// Upstream `canRemoveFinalizer`.
    fn can_remove_finalizer(&self, pod: &Pod, considered_failed: bool) -> bool {
        if self.job.deleting || self.finished.is_some() || phase_of(pod) == Phase::Succeeded {
            return true;
        }
        if !considered_failed {
            return false;
        }
        if self.job.spec.per_index_backoff() {
            let ix = index_of(pod);
            if ix != UNKNOWN_INDEX
                && self
                    .delayed_deletion
                    .get(&ix)
                    .is_some_and(|p| uid_of(p) == uid_of(pod))
            {
                return false;
            }
        }
        true
    }

    /// The first half of upstream `trackJobStatusAndRemoveFinalizers`: record finished pods in
    /// `uncountedTerminatedPods` (or the completed indexes), choose the pods whose finalizer can
    /// go, and turn the end-state decision into the conditions to write.
    pub fn plan_tracking(&mut self, mut needs_flush: bool) -> Tracking {
        let indexed = self.job.spec.indexed();
        let completions = self.completions();
        if indexed {
            self.pods.sort_by_key(|p| index_of(p));
        }
        let uids_with_finalizer: HashSet<String> = self
            .pods
            .iter()
            .filter(|p| {
                p.metadata.job_finalizer && !self.expected_rm_finalizers.contains(uid_of(p))
            })
            .map(|p| uid_of(p).to_owned())
            .collect();
        needs_flush |= clean_uncounted(&mut self.job.status, &uids_with_finalizer);

        let mut to_remove = Vec::new();
        let mut new_succeeded_indexes = Vec::new();
        let mut reached_max = false;
        let pods = self.pods.clone();
        let rf = self.job.spec.replace_failed_only();
        let policy = self.job.spec.pod_failure_policy.clone();
        for pod in &pods {
            let uid = uid_of(pod);
            if !pod.metadata.job_finalizer || self.expected_rm_finalizers.contains(uid) {
                continue;
            }
            let considered_failed = is_pod_failed(pod, rf);
            if !self.can_remove_finalizer(pod, considered_failed) {
                continue;
            }
            to_remove.push(pod.clone());
            let ix = index_of(pod);
            let valid_index = ix != UNKNOWN_INDEX && ix < completions;
            let status = &mut self.job.status;
            if phase_of(pod) == Phase::Succeeded && !self.uncounted_failed.contains(uid) {
                if indexed {
                    if valid_index && !self.prev_succeeded_indexes.has(ix) {
                        new_succeeded_indexes.push(ix);
                        needs_flush = true;
                    }
                } else if !self.uncounted_succeeded.contains(uid) {
                    needs_flush = true;
                    status
                        .uncounted_terminated_pods
                        .succeeded
                        .push(uid.to_owned());
                }
            } else if (considered_failed
                || self
                    .finished
                    .as_ref()
                    .is_some_and(|c| !c.is_true(SUCCESS_CRITERIA_MET)))
                && !self.uncounted_failed.contains(uid)
                && (!indexed || valid_index)
                && match_pod_failure_policy(policy.as_ref(), pod).count
            {
                needs_flush = true;
                status.uncounted_terminated_pods.failed.push(uid.to_owned());
            }
            let u = &status.uncounted_terminated_pods;
            if new_succeeded_indexes.len() + u.succeeded.len() + u.failed.len()
                >= MAX_UNCOUNTED_PODS
            {
                reached_max = true;
                break;
            }
        }
        if indexed {
            self.succeeded_indexes = self.succeeded_indexes.with_ordered(&new_succeeded_indexes);
            let s = self.succeeded_indexes.to_string();
            if s != self.job.status.completed_indexes {
                needs_flush = true;
            }
            self.job.status.succeeded = self.succeeded_indexes.total();
            self.job.status.completed_indexes = s;
            let failed = self.failed_indexes.as_ref().map(Intervals::to_string);
            if self.job.status.failed_indexes != failed {
                self.job.status.failed_indexes = failed;
                needs_flush = true;
            }
        }
        if let Some(fin) = self.finished.clone() {
            if fin.type_ == FAILURE_TARGET {
                self.job.status.conditions.push(fin.clone());
                needs_flush = true;
                self.finished = Some(failed_from_target(&fin, self.now()));
            } else if fin.is_true(SUCCESS_CRITERIA_MET) {
                if !self.job.status.has_true(SUCCESS_CRITERIA_MET) {
                    self.job.status.conditions.push(fin.clone());
                    needs_flush = true;
                }
                self.finished = Some(Condition::new(
                    COMPLETE,
                    "True",
                    &fin.reason,
                    &fin.message,
                    self.now(),
                ));
            }
        }
        Tracking {
            to_remove,
            uids_with_finalizer,
            needs_flush,
            reached_max,
        }
    }

    /// Upstream `enactJobFinished`: writes the Complete or Failed condition, but only once no
    /// pod is left uncounted or terminating. Returns whether the Job is now finished.
    pub fn enact_finished(&mut self) -> bool {
        let Some(fin) = self.finished.clone() else {
            return false;
        };
        let u = &self.job.status.uncounted_terminated_pods;
        if !u.succeeded.is_empty() || !u.failed.is_empty() || self.terminating > 0 {
            return false;
        }
        let now = self.now();
        ensure_condition(
            &mut self.job.status.conditions,
            &fin.type_,
            &fin.status,
            &fin.reason,
            &fin.message,
            now,
        );
        if fin.type_ == COMPLETE {
            self.job.status.completion_time = fin.last_transition_time;
        }
        true
    }
}

/// Appends or updates the condition of `type_`; a new condition whose status is False is not
/// appended (nothing to Falsify). Returns whether the list changed.
pub fn ensure_condition(
    list: &mut Vec<Condition>,
    type_: &str,
    status: &str,
    reason: &str,
    message: &str,
    now: i64,
) -> bool {
    match list.iter_mut().find(|c| c.type_ == type_) {
        Some(c) => {
            if c.status == status && c.reason == reason && c.message == message {
                return false;
            }
            *c = Condition::new(type_, status, reason, message, now);
            true
        }
        None if status != "False" => {
            list.push(Condition::new(type_, status, reason, message, now));
            true
        }
        None => false,
    }
}

fn completion_env() -> Value {
    json!({"name": "JOB_COMPLETION_INDEX",
        "valueFrom": {"fieldRef": {"fieldPath": format!("metadata.labels['{COMPLETION_INDEX}']")}}})
}

/// `generateName` of an Indexed Job's pod: `<job>-<index>-`, the job name cut so the whole
/// prefix leaves room for the 5 random characters within 63.
fn indexed_generate_name(job: &str, index: i32) -> String {
    const MAX: usize = 58;
    let suffix = format!("-{index}-");
    let prefix = format!("{job}{suffix}");
    if prefix.len() > MAX {
        let cut = MAX.saturating_sub(suffix.len());
        let mut end = cut.min(job.len());
        while !job.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}{suffix}", &job[..end])
    } else {
        prefix
    }
}

/// The Pod to create from the Job's template: template labels, annotations and finalizers plus
/// the tracking finalizer, a controller reference to the Job, and `generateName`. An Indexed Job's
/// pod also gets its index (annotation, label, hostname, `JOB_COMPLETION_INDEX`) and, with
/// `backoffLimitPerIndex`, the failure counts carried over from the pod it replaces.
pub fn pod_from_template(
    job: &Live,
    index: Option<i32>,
    replacing: Option<&Pod>,
) -> Result<Value, String> {
    let template = job
        .spec
        .template
        .as_ref()
        .ok_or("the pod template is missing")?;
    let meta = |k: &str| template.pointer(&format!("/metadata/{k}")).cloned();
    let labels = meta("labels").filter(|l| l.as_object().is_some_and(|o| !o.is_empty()));
    let Some(mut labels) = labels else {
        return Err("unable to create pods, no labels".into());
    };
    let mut annotations = meta("annotations").unwrap_or_else(|| json!({}));
    let mut finalizers = meta("finalizers")
        .and_then(|f| f.as_array().cloned())
        .unwrap_or_default();
    if !finalizers.iter().any(|f| f == TRACKING_FINALIZER) {
        finalizers.push(json!(TRACKING_FINALIZER));
    }
    let mut spec = template.get("spec").cloned().unwrap_or(Value::Null);
    let generate_name = match index {
        None if job.name.len() + 1 > 253 => job.name.clone(),
        None => format!("{}-", job.name),
        Some(ix) => {
            let ix_str = ix.to_string();
            annotations[COMPLETION_INDEX] = json!(ix_str);
            labels[COMPLETION_INDEX] = json!(ix_str);
            spec["hostname"] = json!(format!("{}-{ix}", job.name));
            for list in ["initContainers", "containers"] {
                for c in spec
                    .get_mut(list)
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                {
                    let env = c["env"].as_array().cloned().unwrap_or_default();
                    if !env.iter().any(|e| e["name"] == "JOB_COMPLETION_INDEX") {
                        let mut env = env;
                        env.push(completion_env());
                        c["env"] = Value::Array(env);
                    }
                }
            }
            if job.spec.per_index_backoff() {
                let (failures, ignored) = next_index_failure_counts(&job.spec, replacing);
                annotations[INDEX_FAILURE_COUNT] = json!(failures.to_string());
                if ignored > 0 {
                    annotations[INDEX_IGNORED_FAILURE_COUNT] = json!(ignored.to_string());
                }
            }
            indexed_generate_name(&job.name, ix)
        }
    };
    Ok(json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {
            "generateName": generate_name,
            "labels": labels,
            "annotations": annotations,
            "finalizers": finalizers,
            "ownerReferences": [{
                "apiVersion": "batch/v1", "kind": "Job", "name": job.name, "uid": job.uid,
                "controller": true, "blockOwnerDeletion": true,
            }],
        },
        "spec": spec,
    }))
}

/// The failure counts the replacement of `replaced` starts with: its own, plus one in the
/// column its failure counts toward.
fn next_index_failure_counts(spec: &Spec, replaced: Option<&Pod>) -> (i32, i32) {
    let Some(p) = replaced else { return (0, 0) };
    let (failures, ignored) = (
        p.metadata.annotations.index_failures,
        p.metadata.annotations.index_ignored_failures,
    );
    if match_pod_failure_policy(spec.pod_failure_policy.as_ref(), p).count {
        (failures + 1, ignored)
    } else {
        (failures, ignored + 1)
    }
}

pub fn adopt_patch(job: &Live, pod_uid: &str) -> Value {
    json!({"metadata": {
        "ownerReferences": [{
            "apiVersion": "batch/v1", "kind": "Job", "name": job.name, "uid": job.uid,
            "controller": true, "blockOwnerDeletion": true,
        }],
        "uid": pod_uid,
        "finalizers": [TRACKING_FINALIZER],
    }})
}

/// Releasing a pod also drops the tracking finalizer: the Job no longer counts it.
pub fn release_patch(job: &Live, pod_uid: &str) -> Value {
    json!({"metadata": {
        "ownerReferences": [{"$patch": "delete", "uid": job.uid}],
        "$deleteFromPrimitiveList/finalizers": [TRACKING_FINALIZER],
        "uid": pod_uid,
    }})
}

/// Whether a pod's tracking finalizer must go because no running Job will count the pod:
/// `controller` is the pod's controller reference as `(apiVersion, kind)`, and `job` the
/// `(finished, externally managed)` state of the Job it resolves to, if that Job exists.
pub fn orphan_finalizer_should_go(
    controller: Option<(&str, &str)>,
    job: Option<(bool, bool)>,
) -> bool {
    if let Some((api_version, kind)) = controller {
        if kind != "Job" || api_version != "batch/v1" {
            return false;
        }
        if let Some((finished, external)) = job {
            if external || !finished {
                return false;
            }
        }
    }
    true
}

pub fn remove_finalizer_patch() -> Value {
    json!({"metadata": {"$deleteFromPrimitiveList/finalizers": [TRACKING_FINALIZER]}})
}

#[cfg(test)]
mod tests;
