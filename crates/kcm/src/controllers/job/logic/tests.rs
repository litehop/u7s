use super::*;
use crate::controllers::pod_gc::rfc3339;
use serde_json::json;

const NOW_MS: i64 = 1_800_000_000_000;
const NOW: i64 = NOW_MS / 1000;

fn merge(base: &mut Value, over: Value) {
    for (k, v) in over.as_object().unwrap() {
        match (base.get_mut(k), v) {
            (Some(b), Value::Object(_)) if b.is_object() => merge(b, v.clone()),
            _ => base[k] = v.clone(),
        }
    }
}

fn job_with(spec: Value, status: Value) -> Live {
    let mut v = json!({
        "metadata": {"name": "j", "namespace": "ns", "uid": "job-uid", "resourceVersion": "5"},
        "spec": {"parallelism": 2, "completions": 4, "backoffLimit": 2,
            "selector": {"matchLabels": {"job": "j"}},
            "template": {"metadata": {"labels": {"job": "j"}},
                "spec": {"restartPolicy": "Never", "containers": [{"name": "c", "image": "i"}]}}},
        "status": {"startTime": rfc3339(NOW - 5)},
    });
    merge(&mut v, json!({"spec": spec, "status": status}));
    Live::parse(v).unwrap()
}

fn job(spec: Value) -> Live {
    job_with(spec, json!({}))
}

struct P(Value);

fn pod(name: &str, phase: &str) -> P {
    P(json!({
        "metadata": {"name": name, "namespace": "ns", "uid": format!("uid-{name}"),
            "labels": {"job": "j"},
            "creationTimestamp": rfc3339(NOW - 100),
            "finalizers": [TRACKING_FINALIZER],
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "Job", "name": "j",
                "uid": "job-uid", "controller": true}]},
        "spec": {"nodeName": "n1"},
        "status": {"phase": phase},
    }))
}

impl P {
    fn set(mut self, path: &str, v: Value) -> P {
        let (head, tail) = path.split_once('/').unwrap();
        merge(&mut self.0, json!({ head: { tail: v } }));
        self
    }
    fn index(self, ix: i32) -> P {
        self.set(
            "metadata/annotations",
            json!({ COMPLETION_INDEX: ix.to_string() }),
        )
    }
    fn no_finalizer(self) -> P {
        self.set("metadata/finalizers", json!([]))
    }
    fn deleting(self) -> P {
        self.set("metadata/deletionTimestamp", json!(rfc3339(NOW - 1)))
    }
    fn ready(self) -> P {
        self.set(
            "status/conditions",
            json!([{"type": "Ready", "status": "True", "lastTransitionTime": rfc3339(NOW - 30)}]),
        )
    }
    fn exit(self, name: &str, code: i32) -> P {
        self.set(
            "status/containerStatuses",
            json!([{"name": name, "state": {"terminated": {"exitCode": code,
                "finishedAt": rfc3339(NOW - 10)}}}]),
        )
    }
    fn condition(self, type_: &str, status: &str) -> P {
        self.set(
            "status/conditions",
            json!([{"type": type_, "status": status}]),
        )
    }
    fn build(self) -> Arc<Pod> {
        Arc::new(serde_json::from_value(self.0).unwrap())
    }
}

fn eval(job: Live, pods: Vec<P>) -> Eval {
    Eval::new(
        job,
        pods.into_iter().map(P::build).collect(),
        &Backoff::default(),
        HashSet::new(),
        NOW_MS,
    )
}

fn finished(e: &Eval) -> Option<(&str, &str)> {
    e.finished
        .as_ref()
        .map(|c| (c.type_.as_str(), c.reason.as_str()))
}

#[test]
fn intervals_round_trip_and_compress_like_the_status_field() {
    let i = Intervals::parse("0,2-4,7", 10);
    assert_eq!(i.to_string(), "0,2-4,7");
    assert_eq!(i.total(), 5);
    assert!(i.has(3) && !i.has(5) && i.has(7));
    assert_eq!(
        Intervals::parse("1-2", 10).to_string(),
        "1,2",
        "a pair is written as two indexes, as upstream's status does"
    );
    assert_eq!(
        Intervals::parse("0-3,4-6", 10).to_string(),
        "0-6",
        "adjacent intervals merge so a status never grows from re-parsing"
    );
    assert_eq!(
        Intervals::parse("0-20", 5).to_string(),
        "0-4",
        "an interval is cut at completions: a Job scaled down must not keep indexes it no longer has"
    );
    assert_eq!(Intervals::parse("1,x,3,9", 5).to_string(), "1,3");
    assert_eq!(Intervals::parse("", 5).total(), 0);
}

#[test]
fn adding_indexes_merges_with_existing_intervals() {
    let i = Intervals::parse("0-1,5", 10).with_ordered(&[2, 4, 6, 8]);
    assert_eq!(i.to_string(), "0-2,4-6,8");
    let dup = Intervals::parse("3", 10).with_ordered(&[3, 3]);
    assert_eq!(dup.total(), 1, "two pods of one index are one completion");
}

fn rule(action: &str, rest: Value) -> Value {
    let mut r = json!({ "action": action });
    merge(&mut r, rest);
    r
}

fn policy(rules: Vec<Value>) -> Value {
    json!({"podFailurePolicy": {"rules": rules}})
}

#[test]
fn exit_code_rule_matches_only_the_named_container_with_a_non_zero_code() {
    let j = job(policy(vec![rule(
        "FailJob",
        json!({"onExitCodes": {"containerName": "main", "operator": "In", "values": [42]}}),
    )]));
    let p = pod("a", "Failed").exit("main", 42).build();
    let m = match_pod_failure_policy(j.spec.pod_failure_policy.as_ref(), &p);
    assert_eq!(m.action, Some(Action::FailJob));
    assert_eq!(
        m.fail_message.as_deref(),
        Some(
            "Container main for pod ns/a failed with exit code 42 matching FailJob rule at index 0"
        )
    );
    let other = pod("b", "Failed").exit("sidecar", 42).build();
    assert_eq!(
        match_pod_failure_policy(j.spec.pod_failure_policy.as_ref(), &other).action,
        None,
        "a rule naming a container must not fire for another container"
    );
    let zero = job(policy(vec![rule(
        "FailJob",
        json!({"onExitCodes": {"operator": "In", "values": [0]}}),
    )]));
    assert_eq!(
        match_pod_failure_policy(
            zero.spec.pod_failure_policy.as_ref(),
            &pod("c", "Failed").exit("main", 0).build()
        )
        .action,
        None,
        "exit code 0 is a success and never matches a failure rule"
    );
}

#[test]
fn not_in_rule_matches_every_other_non_zero_code() {
    let j = job(policy(vec![rule(
        "Ignore",
        json!({"onExitCodes": {"operator": "NotIn", "values": [1]}}),
    )]));
    let ignored = match_pod_failure_policy(
        j.spec.pod_failure_policy.as_ref(),
        &pod("a", "Failed").exit("c", 2).build(),
    );
    assert!(!ignored.count, "Ignore must not count toward backoffLimit");
    let counted = match_pod_failure_policy(
        j.spec.pod_failure_policy.as_ref(),
        &pod("b", "Failed").exit("c", 1).build(),
    );
    assert!(counted.count && counted.action.is_none());
}

#[test]
fn pod_condition_rule_needs_the_exact_status_and_first_rule_wins() {
    let j = job(policy(vec![
        rule(
            "Ignore",
            json!({"onPodConditions": [{"type": "DisruptionTarget", "status": "True"}]}),
        ),
        rule(
            "FailJob",
            json!({"onExitCodes": {"operator": "In", "values": [1]}}),
        ),
    ]));
    let both = pod("a", "Failed")
        .condition("DisruptionTarget", "True")
        .exit("c", 1)
        .build();
    let m = match_pod_failure_policy(j.spec.pod_failure_policy.as_ref(), &both);
    assert_eq!(
        m.action,
        Some(Action::Ignore),
        "rules are tried in order: an evicted pod is ignored, not failed, so a preempted pod never kills the Job"
    );
    let false_cond = pod("b", "Failed")
        .condition("DisruptionTarget", "False")
        .build();
    assert_eq!(
        match_pod_failure_policy(j.spec.pod_failure_policy.as_ref(), &false_cond).action,
        None
    );
}

#[test]
fn fail_job_rule_fails_the_job_through_failure_target() {
    let j = job(policy(vec![rule(
        "FailJob",
        json!({"onExitCodes": {"operator": "In", "values": [7]}}),
    )]));
    let e = eval(j, vec![pod("a", "Failed").exit("c", 7)]);
    assert_eq!(finished(&e), Some((FAILURE_TARGET, "PodFailurePolicy")));
}

#[test]
fn ignored_failures_do_not_count_toward_backoff_limit() {
    let j = job(json!({"backoffLimit": 0,
        "podFailurePolicy": {"rules": [{"action": "Ignore",
            "onExitCodes": {"operator": "In", "values": [9]}}]}}));
    let e = eval(j, vec![pod("a", "Failed").exit("c", 9)]);
    assert_eq!(e.failed, 0);
    assert_eq!(
        finished(&e),
        None,
        "an Ignore-d failure must leave a backoffLimit 0 Job running, or node drains would fail Jobs"
    );
}

#[test]
fn backoff_limit_exceeded_fails_the_job() {
    let e = eval(
        job(json!({"backoffLimit": 1})),
        vec![pod("a", "Failed"), pod("b", "Failed")],
    );
    assert_eq!(e.failed, 2);
    assert_eq!(finished(&e), Some((FAILURE_TARGET, "BackoffLimitExceeded")));
    let at_limit = eval(
        job(json!({"backoffLimit": 2})),
        vec![pod("a", "Failed"), pod("b", "Failed")],
    );
    assert_eq!(
        finished(&at_limit),
        None,
        "backoffLimit is the number of retries: failing exactly that many times is still allowed"
    );
}

#[test]
fn counted_failures_in_status_and_uncounted_lists_both_add_up() {
    let j = job_with(
        json!({"backoffLimit": 3}),
        json!({"failed": 2, "uncountedTerminatedPods": {"failed": ["uid-old"]}}),
    );
    let e = eval(j, vec![pod("new", "Failed")]);
    assert_eq!(
        e.failed, 4,
        "already counted + uncounted-but-finalizer-held + newly seen must all be tallied or backoffLimit is never reached"
    );
    assert_eq!(finished(&e), Some((FAILURE_TARGET, "BackoffLimitExceeded")));
}

#[test]
fn on_failure_restart_policy_counts_container_restarts_of_live_pods() {
    let j = job(json!({"backoffLimit": 3,
        "template": {"spec": {"restartPolicy": "OnFailure"}}}));
    let restarted = |n: i32| {
        pod("a", "Running").set(
            "status/containerStatuses",
            json!([{"name": "c", "restartCount": n}]),
        )
    };
    assert_eq!(finished(&eval(j.clone(), vec![restarted(2)])), None);
    assert_eq!(
        finished(&eval(j, vec![restarted(3)])),
        Some((FAILURE_TARGET, "BackoffLimitExceeded")),
        "OnFailure pods restart in place and never reach Failed, so restarts are the failures"
    );
}

#[test]
fn deadline_fails_the_job_and_is_never_applied_to_a_suspended_one() {
    let started = |secs: i64| json!({"startTime": rfc3339(NOW - secs)});
    let over = eval(
        job_with(json!({"activeDeadlineSeconds": 60}), started(61)),
        vec![],
    );
    assert_eq!(finished(&over), Some((FAILURE_TARGET, "DeadlineExceeded")));
    let before = eval(
        job_with(json!({"activeDeadlineSeconds": 60}), started(20)),
        vec![],
    );
    assert_eq!(finished(&before), None);
    assert_eq!(
        before.deadline_in_ms,
        Some(40_000),
        "the controller must wake exactly when the deadline passes: nothing else will"
    );
    let suspended = eval(
        job_with(
            json!({"activeDeadlineSeconds": 60, "suspend": true}),
            started(600),
        ),
        vec![],
    );
    assert_eq!(finished(&suspended), None);
}

#[test]
fn start_time_is_set_on_first_sync_unless_suspended() {
    let mut v = json!({"metadata": {"name": "j", "namespace": "ns", "uid": "u"},
        "spec": {"selector": {"matchLabels": {"a": "b"}}, "template": {}}});
    let running = Eval::new(
        Live::parse(v.clone()).unwrap(),
        vec![],
        &Backoff::default(),
        HashSet::new(),
        NOW_MS,
    );
    assert_eq!(running.job.status.start_time, Some(NOW));
    v["spec"]["suspend"] = json!(true);
    let suspended = Eval::new(
        Live::parse(v).unwrap(),
        vec![],
        &Backoff::default(),
        HashSet::new(),
        NOW_MS,
    );
    assert_eq!(
        suspended.job.status.start_time, None,
        "the deadline clock must not run while the Job is suspended"
    );
}

#[test]
fn existing_failure_target_wins_and_becomes_failed() {
    let j = job_with(
        json!({}),
        json!({"conditions": [{"type": "FailureTarget", "status": "True",
            "reason": "PodFailurePolicy", "message": "m"}]}),
    );
    let e = eval(j, vec![]);
    assert_eq!(
        finished(&e),
        Some((FAILED, "PodFailurePolicy")),
        "once FailureTarget is recorded the outcome is fixed, whatever the pods look like now"
    );
}

fn indexed(spec: Value) -> Live {
    let mut base = json!({"completionMode": "Indexed", "completions": 5, "parallelism": 5});
    merge(&mut base, spec);
    job(base)
}

#[test]
fn indexed_job_counts_distinct_succeeded_indexes_not_pods() {
    let e = eval(
        indexed(json!({})),
        vec![
            pod("a", "Succeeded").index(1),
            pod("b", "Succeeded").index(1),
            pod("c", "Succeeded").index(3),
            pod("d", "Succeeded").index(9),
            pod("e", "Succeeded"),
        ],
    );
    assert_eq!(e.succeeded_indexes.to_string(), "1,3");
    assert_eq!(
        e.succeeded, 2,
        "duplicate, out-of-range and index-less pods must not complete an Indexed Job"
    );
}

#[test]
fn indexed_pods_already_in_status_are_kept_without_their_pods() {
    let e = eval(indexed(json!({})), vec![pod("a", "Succeeded").index(4)]);
    assert_eq!(e.succeeded_indexes.to_string(), "4");
    let e = eval(
        job_with(
            json!({"completionMode": "Indexed", "completions": 5}),
            json!({"completedIndexes": "0-2"}),
        ),
        vec![pod("a", "Succeeded").index(4).no_finalizer()],
    );
    assert_eq!(
        e.succeeded_indexes.to_string(),
        "0-2",
        "a succeeded pod without its finalizer was already counted: it must not be added again"
    );
}

#[test]
fn first_pending_indexes_skip_active_succeeded_and_failed() {
    let j = job_with(
        json!({"completionMode": "Indexed", "completions": 8, "parallelism": 8,
            "backoffLimitPerIndex": 1}),
        json!({"completedIndexes": "0,5", "failedIndexes": "1"}),
    );
    let e = eval(
        j,
        vec![pod("a", "Running").index(2), pod("b", "Pending").index(6)],
    );
    assert_eq!(e.first_pending_indexes(10), vec![3, 4, 7]);
    assert_eq!(e.first_pending_indexes(2), vec![3, 4]);
}

#[test]
fn replacing_only_failed_pods_also_holds_the_index_of_a_terminating_pod() {
    let j = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3,
        "podReplacementPolicy": "Failed"}),
    );
    let e = eval(j, vec![pod("a", "Running").index(0).deleting()]);
    assert_eq!(
        e.first_pending_indexes(5),
        vec![1, 2],
        "with podReplacementPolicy Failed a terminating pod still owns its index, or two pods would run for it"
    );
}

#[test]
fn indexes_that_fail_their_own_limit_are_failed_and_end_the_job_when_all_are_decided() {
    let j = job_with(
        json!({"completionMode": "Indexed", "completions": 2, "parallelism": 2,
            "backoffLimitPerIndex": 1}),
        json!({"completedIndexes": "0"}),
    );
    let failed_once = pod("a", "Failed").index(1).set(
        "metadata/annotations",
        json!({ COMPLETION_INDEX: "1", INDEX_FAILURE_COUNT: "0" }),
    );
    assert_eq!(finished(&eval(j.clone(), vec![failed_once])), None);
    let exhausted = pod("b", "Failed").index(1).set(
        "metadata/annotations",
        json!({ COMPLETION_INDEX: "1", INDEX_FAILURE_COUNT: "1" }),
    );
    let e = eval(j, vec![exhausted]);
    assert_eq!(e.failed_indexes.as_ref().unwrap().to_string(), "1");
    assert_eq!(
        finished(&e),
        Some((FAILURE_TARGET, "FailedIndexes")),
        "one failed and the rest succeeded: nothing is left to run, so the Job has failed"
    );
}

#[test]
fn too_many_failed_indexes_fail_the_job_early() {
    let j = job(
        json!({"completionMode": "Indexed", "completions": 5, "parallelism": 5,
        "backoffLimitPerIndex": 0, "maxFailedIndexes": 1}),
    );
    let e = eval(
        j,
        vec![pod("a", "Failed").index(0), pod("b", "Failed").index(1)],
    );
    assert_eq!(
        finished(&e),
        Some((FAILURE_TARGET, "MaxFailedIndexesExceeded"))
    );
}

#[test]
fn fail_index_action_fails_the_index_without_waiting_for_the_limit() {
    let j = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3,
        "backoffLimitPerIndex": 5,
        "podFailurePolicy": {"rules": [{"action": "FailIndex",
            "onExitCodes": {"operator": "In", "values": [3]}}]}}),
    );
    let e = eval(j, vec![pod("a", "Failed").index(2).exit("c", 3)]);
    assert_eq!(e.failed_indexes.unwrap().to_string(), "2");
}

#[test]
fn failed_pod_of_an_index_keeps_its_finalizer_until_the_replacement_exists() {
    let j = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3,
        "backoffLimitPerIndex": 3}),
    );
    let mut e = eval(j, vec![pod("a", "Failed").index(1)]);
    assert!(e.delayed_deletion.contains_key(&1));
    let plan = e.plan_tracking(false);
    assert!(
        plan.to_remove.is_empty(),
        "removing the failed pod's finalizer before its replacement exists would lose the index failure count"
    );
    let j = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3,
        "backoffLimitPerIndex": 3}),
    );
    let mut e = eval(
        j,
        vec![pod("a", "Failed").index(1), pod("b", "Running").index(1)],
    );
    assert!(e.delayed_deletion.is_empty());
    assert_eq!(e.plan_tracking(false).to_remove.len(), 1);
}

#[test]
fn replacement_pod_inherits_the_index_failure_count() {
    let j = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3,
        "backoffLimitPerIndex": 3}),
    );
    let failed = pod("a", "Failed").index(1).set(
        "metadata/annotations",
        json!({ COMPLETION_INDEX: "1", INDEX_FAILURE_COUNT: "1" }),
    );
    let body = pod_from_template(&j, Some(1), Some(&failed.build())).unwrap();
    assert_eq!(body["metadata"]["annotations"][INDEX_FAILURE_COUNT], "2");
    assert!(body["metadata"]["annotations"][INDEX_IGNORED_FAILURE_COUNT].is_null());
    let first = pod_from_template(&j, Some(2), None).unwrap();
    assert_eq!(first["metadata"]["annotations"][INDEX_FAILURE_COUNT], "0");
}

#[test]
fn ignored_failure_is_carried_in_its_own_counter() {
    let j = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3,
        "backoffLimitPerIndex": 3,
        "podFailurePolicy": {"rules": [{"action": "Ignore",
            "onExitCodes": {"operator": "In", "values": [5]}}]}}),
    );
    let failed = pod("a", "Failed").index(0).exit("c", 5);
    let body = pod_from_template(&j, Some(0), Some(&failed.build())).unwrap();
    assert_eq!(body["metadata"]["annotations"][INDEX_FAILURE_COUNT], "0");
    assert_eq!(
        body["metadata"]["annotations"][INDEX_IGNORED_FAILURE_COUNT], "1",
        "an Ignore-d failure must not consume the index's backoff limit"
    );
}

fn success_policy(rules: Value, spec: Value) -> Live {
    let mut s = json!({"completionMode": "Indexed", "completions": 5, "parallelism": 5,
        "successPolicy": {"rules": rules}});
    merge(&mut s, spec);
    job(s)
}

#[test]
fn success_policy_by_count_completes_the_job_before_all_indexes_finish() {
    let j = success_policy(json!([{"succeededCount": 2}]), json!({}));
    let e = eval(
        j,
        vec![
            pod("a", "Succeeded").index(0),
            pod("b", "Succeeded").index(3),
            pod("c", "Running").index(1),
        ],
    );
    assert_eq!(finished(&e), Some((SUCCESS_CRITERIA_MET, "SuccessPolicy")));
    assert_eq!(
        e.finished.as_ref().unwrap().message,
        "Matched rules at index 0"
    );
}

#[test]
fn success_policy_by_indexes_needs_every_listed_index_unless_a_count_is_met() {
    let policy = |rule: Value| {
        match_success_policy(
            &serde_json::from_value(json!({"rules": [rule]})).unwrap(),
            10,
            &Intervals::parse("0,2-3", 10),
        )
    };
    assert!(policy(json!({"succeededIndexes": "0,2-3"})).is_some());
    assert!(
        policy(json!({"succeededIndexes": "0-4"})).is_none(),
        "index 1 and 4 have not succeeded"
    );
    assert!(
        policy(json!({"succeededIndexes": "0-4", "succeededCount": 3})).is_some(),
        "succeededCount relaxes an indexes rule to 'at least this many of them'"
    );
    assert!(policy(json!({"succeededIndexes": "0-4", "succeededCount": 4})).is_none());
    assert!(policy(json!({"succeededIndexes": "garbage"})).is_none());
}

#[test]
fn failure_decisions_take_precedence_over_the_success_policy() {
    let j = success_policy(json!([{"succeededCount": 1}]), json!({"backoffLimit": 0}));
    let e = eval(
        j,
        vec![pod("a", "Succeeded").index(0), pod("b", "Failed").index(1)],
    );
    assert_eq!(
        finished(&e),
        Some((FAILURE_TARGET, "BackoffLimitExceeded")),
        "a Job that has already exhausted its retries must not be reported successful"
    );
}

#[test]
fn backoff_doubles_per_failure_and_caps() {
    let b = |failures, ago_s: i64| remaining_ms(failures, Some(NOW_MS - ago_s * 1000), NOW_MS);
    assert_eq!(b(0, 0), 0);
    assert_eq!(b(1, 3), 7_000);
    assert_eq!(b(2, 3), 17_000);
    assert_eq!(b(3, 0), 40_000);
    assert_eq!(b(30, 0), MAX_POD_FAILURE_BACKOFF_MS);
    assert_eq!(
        b(1, 11),
        0,
        "the delay is measured from the failure, not the sync"
    );
}

#[test]
fn backoff_record_resets_on_success_and_counts_only_failures_after_it() {
    let at = |name: &str, phase: &str, secs_ago: i64| {
        pod(name, phase)
            .set(
                "status/containerStatuses",
                json!([{"name": "c", "state": {"terminated": {"exitCode": 1,
                    "finishedAt": rfc3339(NOW - secs_ago)}}}]),
            )
            .build()
    };
    let old = Backoff {
        failures: 4,
        last_failure_ms: Some(NOW_MS - 100_000),
    };
    let b = old.with_finished(&[], &[at("f1", "Failed", 20), at("f2", "Failed", 10)]);
    assert_eq!(
        (b.failures, b.last_failure_ms),
        (6, Some((NOW - 10) * 1000)),
        "failures accumulate across syncs"
    );
    let b = old.with_finished(
        &[at("s", "Succeeded", 15)],
        &[at("f1", "Failed", 20), at("f2", "Failed", 10)],
    );
    assert_eq!(
        b.failures, 1,
        "only the failure after the last success still counts, or a Job that is recovering keeps waiting out an old backoff"
    );
    assert_eq!(
        old.with_finished(&[at("s", "Succeeded", 15)], &[]),
        Backoff::default()
    );
}

#[test]
fn creates_wait_out_the_backoff_but_not_for_independent_indexes() {
    let recent = Backoff {
        failures: 1,
        last_failure_ms: Some(NOW_MS - 2_000),
    };
    let mut e = eval(job(json!({"parallelism": 2, "completions": 4})), vec![]);
    e.backoff = recent;
    assert!(matches!(e.plan_manage(), Manage::Wait(8_000)));
}

#[test]
fn plan_creates_up_to_the_remaining_completions_and_never_beyond_parallelism() {
    let e = eval(job(json!({"parallelism": 3, "completions": 10})), vec![]);
    assert!(matches!(e.plan_manage(), Manage::Create(v) if v.len() == 3));
    let e = eval(
        job_with(
            json!({"parallelism": 3, "completions": 4}),
            json!({"succeeded": 3, "uncountedTerminatedPods": {}}),
        ),
        vec![],
    );
    assert!(
        matches!(e.plan_manage(), Manage::Create(v) if v.len() == 1),
        "only one completion remains, so only one pod may run"
    );
    let e = eval(
        job(json!({"parallelism": 3, "completions": 10})),
        vec![pod("a", "Running"), pod("b", "Running")],
    );
    assert!(matches!(e.plan_manage(), Manage::Create(v) if v.len() == 1));
}

#[test]
fn work_queue_job_runs_parallelism_pods_until_the_first_success() {
    let j = job(json!({"parallelism": 3, "completions": null}));
    let e = eval(j.clone(), vec![pod("a", "Running")]);
    assert!(matches!(e.plan_manage(), Manage::Create(v) if v.len() == 2));
    let e = eval(j, vec![pod("a", "Running"), pod("b", "Succeeded")]);
    assert!(
        matches!(e.plan_manage(), Manage::Nothing),
        "once one pod has succeeded the rest are left to finish, and no new ones start"
    );
}

#[test]
fn surplus_pods_are_deleted_least_useful_first() {
    let j = job(json!({"parallelism": 1, "completions": 5}));
    let e = eval(
        j,
        vec![
            pod("ready", "Running").ready(),
            pod("pending", "Pending"),
            pod("running", "Running"),
        ],
    );
    let Manage::Delete(rm) = e.plan_manage() else {
        panic!("expected a delete");
    };
    let names: Vec<_> = rm.iter().map(|p| &*p.metadata.name).collect();
    assert_eq!(
        names,
        ["pending", "running"],
        "pending before running before ready: keep the pods that have done the most work"
    );
}

#[test]
fn suspending_deletes_every_active_pod_and_creates_none() {
    let j = job(json!({"suspend": true}));
    let e = eval(j, vec![pod("a", "Running"), pod("b", "Pending")]);
    assert!(matches!(e.plan_manage(), Manage::Delete(v) if v.len() == 2));
    let e = eval(job(json!({"suspend": true})), vec![]);
    assert!(matches!(e.plan_manage(), Manage::Delete(v) if v.is_empty()));
}

#[test]
fn indexed_job_removes_duplicate_and_unindexed_active_pods() {
    let j = indexed(json!({"parallelism": 5}));
    let e = eval(
        j,
        vec![
            pod("keep", "Running").index(0).ready(),
            pod("dup", "Pending").index(0),
            pod("none", "Running"),
            pod("far", "Running").index(7),
            pod("ok", "Running").index(1),
        ],
    );
    let Manage::Delete(rm) = e.plan_manage() else {
        panic!("expected a delete");
    };
    let mut names: Vec<_> = rm.iter().map(|p| p.metadata.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        ["dup", "far", "none"],
        "two pods for one index would run the same shard twice"
    );
}

#[test]
fn an_indexed_job_creates_the_lowest_missing_indexes() {
    let j = indexed(json!({"parallelism": 3}));
    let e = eval(
        j,
        vec![pod("a", "Running").index(0), pod("b", "Succeeded").index(1)],
    );
    let Manage::Create(slots) = e.plan_manage() else {
        panic!("expected creates");
    };
    assert_eq!(slots, vec![Some(2), Some(3)]);
}

#[test]
fn pod_comes_from_the_template_with_the_tracking_finalizer_and_a_controller_reference() {
    let j =
        job(json!({"template": {"metadata": {"finalizers": ["x/y"], "annotations": {"a": "b"}}}}));
    let body = pod_from_template(&j, None, None).unwrap();
    assert_eq!(body["metadata"]["generateName"], "j-");
    assert_eq!(
        body["metadata"]["finalizers"],
        json!(["x/y", TRACKING_FINALIZER]),
        "without the finalizer a finished pod could vanish before it is counted"
    );
    assert_eq!(body["metadata"]["annotations"]["a"], "b");
    let r = &body["metadata"]["ownerReferences"][0];
    assert_eq!(
        (
            r["kind"].as_str(),
            r["uid"].as_str(),
            r["controller"].as_bool(),
            r["blockOwnerDeletion"].as_bool()
        ),
        (Some("Job"), Some("job-uid"), Some(true), Some(true))
    );
    assert_eq!(body["spec"]["containers"][0]["name"], "c");
}

#[test]
fn indexed_pod_carries_its_index_in_name_hostname_labels_and_env() {
    let j = indexed(json!({"template": {"spec": {
        "initContainers": [{"name": "i", "image": "x",
            "env": [{"name": "JOB_COMPLETION_INDEX", "value": "mine"}]}]}}}));
    let body = pod_from_template(&j, Some(3), None).unwrap();
    assert_eq!(body["metadata"]["generateName"], "j-3-");
    assert_eq!(body["metadata"]["annotations"][COMPLETION_INDEX], "3");
    assert_eq!(body["metadata"]["labels"][COMPLETION_INDEX], "3");
    assert_eq!(body["spec"]["hostname"], "j-3");
    let env = &body["spec"]["containers"][0]["env"][0];
    assert_eq!(env["name"], "JOB_COMPLETION_INDEX");
    assert_eq!(
        env["valueFrom"]["fieldRef"]["fieldPath"],
        format!("metadata.labels['{COMPLETION_INDEX}']")
    );
    assert_eq!(
        body["spec"]["initContainers"][0]["env"],
        json!([{"name": "JOB_COMPLETION_INDEX", "value": "mine"}]),
        "a user-set JOB_COMPLETION_INDEX is left alone"
    );
}

#[test]
fn indexed_generate_name_leaves_room_for_the_random_suffix() {
    let long = "a".repeat(80);
    let n = indexed_generate_name(&long, 12);
    assert_eq!(n.len(), 58);
    assert!(n.ends_with("-12-"));
    assert_eq!(indexed_generate_name("short", 0), "short-0-");
}

#[test]
fn a_template_without_labels_is_refused() {
    let mut v = job(json!({})).raw;
    v["spec"]["template"]["metadata"] = json!({});
    let j = Live::parse(v).unwrap();
    assert!(pod_from_template(&j, None, None)
        .unwrap_err()
        .contains("no labels"));
}

#[test]
fn status_survives_a_round_trip_so_a_put_never_drops_a_field() {
    let wire = json!({
        "conditions": [{"type": "Suspended", "status": "False", "reason": "JobResumed",
            "message": "Job resumed", "lastProbeTime": "2026-01-02T03:04:05Z",
            "lastTransitionTime": "2026-01-02T03:04:05Z"}],
        "startTime": "2026-01-02T03:04:05Z", "completionTime": "2026-01-02T03:05:05Z",
        "active": 1, "succeeded": 2, "failed": 3, "terminating": 4, "ready": 1,
        "completedIndexes": "0-1", "failedIndexes": "3",
        "uncountedTerminatedPods": {"succeeded": ["a"], "failed": ["b"]},
    });
    let s: JobStatus = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&s).unwrap(), wire);
    let empty = serde_json::to_value(JobStatus::default()).unwrap();
    assert_eq!(
        empty["uncountedTerminatedPods"],
        json!({}),
        "the field is always written, as the controller owns it"
    );
}

#[test]
fn ensure_condition_updates_in_place_and_never_adds_a_false_one() {
    let mut l = Vec::new();
    assert!(!ensure_condition(&mut l, SUSPENDED, "False", "r", "m", 1));
    assert!(
        l.is_empty(),
        "a Job that was never suspended has nothing to un-suspend"
    );
    assert!(ensure_condition(&mut l, SUSPENDED, "True", "r", "m", 1));
    assert!(!ensure_condition(&mut l, SUSPENDED, "True", "r", "m", 2));
    assert_eq!(l[0].last_transition_time, Some(1));
    assert!(ensure_condition(&mut l, SUSPENDED, "False", "r2", "m", 3));
    assert_eq!((l.len(), l[0].status.as_str()), (1, "False"));
}

#[test]
fn orphan_cleanup_leaves_other_controllers_and_counting_jobs_alone() {
    let go = orphan_finalizer_should_go;
    assert!(
        go(None, None),
        "an unowned pod's tracking finalizer must go"
    );
    assert!(
        go(Some(("batch/v1", "Job")), None),
        "the Job is gone: nobody will ever remove the finalizer"
    );
    assert!(go(Some(("batch/v1", "Job")), Some((true, false))));
    assert!(
        !go(Some(("batch/v1", "Job")), Some((false, false))),
        "adopted by a live Job"
    );
    assert!(
        !go(Some(("batch/v1", "Job")), Some((true, true))),
        "managed by an external controller"
    );
    assert!(!go(Some(("apps/v1", "ReplicaSet")), None));
    assert!(!go(Some(("example.com/v1", "Job")), None));
}

// The finalizer accounting: every way a pod can end must remove its tracking finalizer exactly
// once and add it to the Job's counters exactly once (or, for a pod the Job does not count,
// zero times). `Sim` plays the controller's track step against a pod store that reflects each
// write immediately, so a double count or a double removal shows in the totals.

struct SimPod {
    name: String,
    phase: &'static str,
    finalizer: bool,
    deleting: bool,
    owned: bool,
    index: Option<i32>,
}

struct Sim {
    job: Live,
    pods: Vec<SimPod>,
    removals: HashMap<String, usize>,
}

impl Sim {
    fn new(spec: Value, pods: Vec<(&str, &'static str)>) -> Sim {
        Sim {
            job: job(spec),
            pods: pods
                .into_iter()
                .map(|(name, phase)| SimPod {
                    name: name.into(),
                    phase,
                    finalizer: true,
                    deleting: false,
                    owned: true,
                    index: None,
                })
                .collect(),
            removals: HashMap::new(),
        }
    }

    fn pod_mut(&mut self, name: &str) -> &mut SimPod {
        self.pods.iter_mut().find(|p| p.name == name).unwrap()
    }

    fn cache(&self) -> Vec<Arc<Pod>> {
        self.pods
            .iter()
            .filter(|p| p.owned)
            .map(|p| {
                let mut b = pod(&p.name, p.phase);
                if !p.finalizer {
                    b = b.no_finalizer();
                }
                if p.deleting {
                    b = b.deleting();
                }
                if let Some(ix) = p.index {
                    b = b.index(ix);
                }
                b.build()
            })
            .collect()
    }

    /// One sync's tracking pass. `fail_removal` makes every finalizer PATCH fail.
    fn sync(&mut self, fail_removal: bool) {
        let pods = self.cache();
        let mut e = Eval::new(
            self.job.clone(),
            pods,
            &Backoff::default(),
            HashSet::new(),
            NOW_MS,
        );
        if e.finished.is_some() {
            // The controller deletes the active pods first, keeping their finalizers; they are
            // still terminating when the Job's status is written.
            for p in e.active_pods.clone() {
                self.pod_mut(p.metadata.name.as_ref()).deleting = true;
            }
            e.terminating += e.active_pods.len() as i32;
        }
        let complete = match e.job.spec.completions {
            None => e.succeeded > 0 && e.active_pods.is_empty(),
            Some(c) => e.succeeded >= c && e.active_pods.is_empty(),
        };
        if e.finished.is_none() && complete {
            e.finished = Some(Condition::new(
                SUCCESS_CRITERIA_MET,
                "True",
                "CompletionsReached",
                "",
                NOW,
            ));
        }
        let plan = e.plan_tracking(false);
        // The status flush lands before any finalizer is removed.
        self.job.status = e.job.status.clone();
        let mut with_finalizer = plan.uids_with_finalizer;
        for p in &plan.to_remove {
            if fail_removal {
                continue;
            }
            let name = p.metadata.name.to_string();
            let sp = self.pod_mut(&name);
            assert!(sp.finalizer, "{name}: finalizer removed twice");
            sp.finalizer = false;
            *self.removals.entry(name.clone()).or_default() += 1;
            with_finalizer.remove(uid_of(p));
            let sp = self.pod_mut(&name);
            if sp.deleting {
                sp.owned = false;
            }
        }
        clean_uncounted(&mut e.job.status, &with_finalizer);
        e.enact_finished();
        self.job.status = e.job.status;
    }

    fn settle(&mut self) {
        for _ in 0..4 {
            self.sync(false);
        }
    }

    fn counted(&self) -> (i32, i32) {
        (self.job.status.succeeded, self.job.status.failed)
    }

    fn removals_of(&self, name: &str) -> usize {
        self.removals.get(name).copied().unwrap_or(0)
    }
}

#[test]
fn matrix_succeeded_pod_is_counted_once_and_released_once() {
    let mut s = Sim::new(json!({"completions": 3}), vec![("a", "Succeeded")]);
    s.settle();
    assert_eq!(s.counted(), (1, 0));
    assert_eq!(s.removals_of("a"), 1);
}

#[test]
fn matrix_failed_pod_is_counted_once_and_released_once() {
    let mut s = Sim::new(json!({}), vec![("a", "Failed")]);
    s.settle();
    assert_eq!(s.counted(), (0, 1));
    assert_eq!(s.removals_of("a"), 1);
}

#[test]
fn matrix_pod_deleted_while_running_counts_as_one_failure() {
    let mut s = Sim::new(json!({}), vec![("a", "Running")]);
    s.pod_mut("a").deleting = true;
    s.settle();
    assert_eq!(
        s.counted(),
        (0, 1),
        "a pod deleted before it could finish never reaches Failed but is a failure"
    );
    assert_eq!(s.removals_of("a"), 1);
    assert!(
        !s.pods[0].owned,
        "with its finalizer gone the deleted pod can finally disappear"
    );
}

#[test]
fn matrix_pod_deleted_while_running_is_not_a_failure_when_only_failed_pods_are_replaced() {
    let mut s = Sim::new(
        json!({"podReplacementPolicy": "Failed"}),
        vec![("a", "Running")],
    );
    s.pod_mut("a").deleting = true;
    s.settle();
    assert_eq!(s.counted(), (0, 0));
    assert_eq!(
        s.removals_of("a"),
        0,
        "the pod is still terminating; it becomes Failed or Succeeded later and is counted then"
    );
    s.pod_mut("a").phase = "Failed";
    s.settle();
    assert_eq!((s.counted(), s.removals_of("a")), ((0, 1), 1));
}

#[test]
fn matrix_active_pods_of_a_failed_job_are_counted_failed_once() {
    let mut s = Sim::new(
        json!({"backoffLimit": 0}),
        vec![("f", "Failed"), ("r", "Running")],
    );
    let e = Eval::new(
        s.job.clone(),
        s.cache(),
        &Backoff::default(),
        HashSet::new(),
        NOW_MS,
    );
    assert_eq!(finished(&e), Some((FAILURE_TARGET, "BackoffLimitExceeded")));
    s.settle();
    assert_eq!(s.removals_of("f"), 1);
    assert_eq!(s.removals_of("r"), 1);
    assert_eq!(
        s.counted().1,
        2,
        "the running pod killed because the Job failed is one more failure, not zero and not two"
    );
    assert!(s.job.status.finished(), "{:?}", s.job.status.conditions);
    assert!(s.job.status.has_true(FAILED));
}

#[test]
fn matrix_job_is_not_finished_while_a_pod_is_still_terminating() {
    let mut s = Sim::new(
        json!({"backoffLimit": 0}),
        vec![("f", "Failed"), ("r", "Running")],
    );
    s.sync(false);
    assert!(
        !s.job.status.finished(),
        "Failed must wait until the live pod is gone, or its finalizer would be orphaned"
    );
    assert!(s.job.status.has_true(FAILURE_TARGET));
}

#[test]
fn matrix_adopted_pod_is_tracked_like_an_owned_one() {
    let j = job(json!({}));
    let patch = adopt_patch(&j, "uid-a");
    assert_eq!(
        patch["metadata"]["finalizers"],
        json!([TRACKING_FINALIZER]),
        "an adopted pod must gain the finalizer in the same patch or its termination goes uncounted"
    );
    assert_eq!(patch["metadata"]["ownerReferences"][0]["controller"], true);
    // Once claimed the pod carries the finalizer, so its failure is counted and released once.
    let mut s = Sim::new(json!({}), vec![("a", "Failed")]);
    s.settle();
    assert_eq!((s.counted(), s.removals_of("a")), ((0, 1), 1));
}

#[test]
fn matrix_pod_released_by_a_selector_change_loses_its_finalizer_and_is_not_counted() {
    let j = job(json!({}));
    let patch = release_patch(&j, "uid-a");
    assert_eq!(
        patch["metadata"]["$deleteFromPrimitiveList/finalizers"],
        json!([TRACKING_FINALIZER]),
        "the release patch itself drops the finalizer: nothing else will, the Job no longer sees the pod"
    );
    assert_eq!(patch["metadata"]["ownerReferences"][0]["$patch"], "delete");
    let mut s = Sim::new(json!({}), vec![("a", "Running"), ("b", "Running")]);
    s.pod_mut("a").owned = false;
    s.pod_mut("a").finalizer = false;
    s.settle();
    assert_eq!(s.counted(), (0, 0));
}

#[test]
fn matrix_pod_released_after_being_recorded_as_uncounted_is_counted_once() {
    let mut s = Sim::new(json!({}), vec![("a", "Failed")]);
    s.sync(true);
    assert_eq!(s.job.status.uncounted_terminated_pods.failed, ["uid-a"]);
    assert_eq!(s.counted(), (0, 0));
    // The selector changes before the removal is retried: the release patch removes the finalizer.
    s.pod_mut("a").owned = false;
    s.pod_mut("a").finalizer = false;
    s.settle();
    assert_eq!(
        s.counted(),
        (0, 1),
        "the failure was recorded as uncounted, so it is counted once its finalizer is gone"
    );
    assert!(s.job.status.uncounted_terminated_pods.failed.is_empty());
}

#[test]
fn matrix_surplus_pods_lose_their_finalizer_without_being_counted() {
    let j = job(json!({"parallelism": 1, "completions": 5}));
    let e = eval(j, vec![pod("a", "Running"), pod("b", "Running")]);
    let Manage::Delete(rm) = e.plan_manage() else {
        panic!("expected a delete");
    };
    assert_eq!(rm.len(), 1);
    assert!(
        rm[0].metadata.job_finalizer,
        "manage_job removes this finalizer itself before deleting: the pod is not a failure"
    );
    let mut s = Sim::new(json!({}), vec![("a", "Running")]);
    s.pod_mut("a").owned = false;
    s.pod_mut("a").finalizer = false;
    s.settle();
    assert_eq!(s.counted(), (0, 0));
}

#[test]
fn matrix_deleted_orphan_loses_its_finalizer_once_and_is_never_counted() {
    assert!(
        orphan_finalizer_should_go(None, None),
        "a pod that lost its owner and is being deleted would be stuck Terminating forever"
    );
    assert!(orphan_finalizer_should_go(Some(("batch/v1", "Job")), None));
    let mut s = Sim::new(json!({}), vec![("a", "Running")]);
    s.pod_mut("a").owned = false;
    s.settle();
    assert_eq!(s.counted(), (0, 0));
    assert_eq!(
        s.removals_of("a"),
        0,
        "the Job does not touch pods it does not own"
    );
}

#[test]
fn matrix_deleting_job_releases_every_pod_it_tracks() {
    let mut j = job(json!({}));
    j.deleting = true;
    let mut e = eval(
        j,
        vec![
            pod("a", "Running"),
            pod("b", "Succeeded"),
            pod("c", "Failed"),
        ],
    );
    let plan = e.plan_tracking(false);
    let mut names: Vec<_> = plan
        .to_remove
        .iter()
        .map(|p| p.metadata.name.to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["a", "b", "c"],
        "a Job being deleted must free its pods or foreground deletion hangs"
    );
}

#[test]
fn matrix_removal_failure_keeps_the_uid_uncounted_until_the_finalizer_is_gone() {
    let mut s = Sim::new(json!({}), vec![("a", "Succeeded"), ("b", "Failed")]);
    for _ in 0..3 {
        s.sync(true);
        assert_eq!(
            s.counted(),
            (0, 0),
            "counting a pod whose finalizer is still there would count it again on retry"
        );
    }
    assert_eq!(s.job.status.uncounted_terminated_pods.succeeded, ["uid-a"]);
    assert_eq!(s.job.status.uncounted_terminated_pods.failed, ["uid-b"]);
    s.settle();
    assert_eq!(s.counted(), (1, 1));
    assert_eq!((s.removals_of("a"), s.removals_of("b")), (1, 1));
}

#[test]
fn matrix_a_finalizer_removal_the_cache_has_not_shown_yet_is_not_repeated_or_recounted() {
    let j = job_with(
        json!({}),
        json!({"uncountedTerminatedPods": {"succeeded": ["uid-a"]}}),
    );
    // The finalizer PATCH went through, but the pod in the cache still has it.
    let expected: HashSet<String> = ["uid-a".to_owned()].into();
    let mut e = Eval::new(
        j,
        vec![pod("a", "Succeeded").build()],
        &Backoff::default(),
        expected,
        NOW_MS,
    );
    assert_eq!(
        e.succeeded, 1,
        "uncounted pods are part of the running total"
    );
    let plan = e.plan_tracking(false);
    assert!(
        plan.to_remove.is_empty(),
        "a second PATCH for a finalizer already removed is wasted"
    );
    assert!(!plan.uids_with_finalizer.contains("uid-a"));
    assert!(plan.needs_flush);
    assert_eq!(
        (
            e.job.status.succeeded,
            e.job.status.uncounted_terminated_pods.succeeded.len()
        ),
        (1, 0),
        "the stale cache entry must not stop the pod being counted"
    );
}

#[test]
fn matrix_uid_recorded_as_succeeded_is_never_also_counted_failed() {
    let j = job_with(
        json!({}),
        json!({"uncountedTerminatedPods": {"failed": ["uid-a"]}}),
    );
    let mut e = eval(j, vec![pod("a", "Succeeded")]);
    let plan = e.plan_tracking(false);
    assert!(e.job.status.uncounted_terminated_pods.succeeded.is_empty());
    assert!(
        e.job.status.uncounted_terminated_pods.failed == ["uid-a"],
        "the first recorded outcome stands"
    );
    assert_eq!(plan.to_remove.len(), 1);
}

#[test]
fn indexed_success_is_recorded_by_index_not_by_uid() {
    let mut s = Sim::new(
        json!({"completionMode": "Indexed", "completions": 2, "parallelism": 2}),
        vec![("a", "Succeeded"), ("b", "Succeeded")],
    );
    s.pods[0].index = Some(0);
    s.pods[1].index = Some(1);
    s.settle();
    assert_eq!(s.job.status.completed_indexes, "0,1");
    assert_eq!(s.counted().0, 2);
    assert!(s.job.status.uncounted_terminated_pods.succeeded.is_empty());
    assert!(s.job.status.has_true(COMPLETE));
    assert!(s.job.status.completion_time.is_some());
}

#[test]
fn completion_marks_the_job_complete_only_after_success_criteria_met() {
    let mut s = Sim::new(
        json!({"completions": 1, "parallelism": 1}),
        vec![("a", "Succeeded")],
    );
    s.sync(false);
    assert!(
        s.job.status.has_true(SUCCESS_CRITERIA_MET) && s.job.status.has_true(COMPLETE),
        "{:?}",
        s.job.status.conditions
    );
    let types: Vec<_> = s
        .job
        .status
        .conditions
        .iter()
        .map(|c| c.type_.as_str())
        .collect();
    assert_eq!(types, [SUCCESS_CRITERIA_MET, COMPLETE]);
}

#[test]
fn tracking_stops_at_the_uncounted_cap_so_the_status_stays_small() {
    let pods: Vec<_> = (0..MAX_UNCOUNTED_PODS + 20)
        .map(|i| pod(&format!("p{i}"), "Failed"))
        .collect();
    let mut e = eval(job(json!({"backoffLimit": 100_000})), pods);
    let plan = e.plan_tracking(false);
    assert!(plan.reached_max);
    assert_eq!(
        e.job.status.uncounted_terminated_pods.failed.len(),
        MAX_UNCOUNTED_PODS,
        "one sync must not write an unbounded status or hold the worker on one Job"
    );
    assert_eq!(plan.to_remove.len(), MAX_UNCOUNTED_PODS);
}

#[test]
fn active_pod_order_deletes_unassigned_then_pending_then_unready_then_newest() {
    let order = |mut v: Vec<Arc<Pod>>| {
        v.sort_by(active_pods_order);
        v.iter()
            .map(|p| p.metadata.name.to_string())
            .collect::<Vec<_>>()
    };
    let unassigned = pod("unassigned", "Pending").set("spec/nodeName", json!(""));
    let pending = pod("pending", "Pending");
    let unready = pod("unready", "Running");
    let old_ready = pod("old", "Running").ready().set(
        "status/conditions",
        json!([
        {"type": "Ready", "status": "True", "lastTransitionTime": rfc3339(NOW - 500)}]),
    );
    let new_ready = pod("new", "Running").ready();
    assert_eq!(
        order(vec![
            new_ready.build(),
            old_ready.build(),
            unready.build(),
            pending.build(),
            unassigned.build()
        ]),
        ["unassigned", "pending", "unready", "new", "old"],
        "keep the pods that have been serving longest"
    );
}

#[test]
fn indexed_pod_without_init_containers_gets_no_null_init_containers_key() {
    let j = indexed(json!({}));
    let body = pod_from_template(&j, Some(0), None).unwrap();
    assert!(
        body["spec"].get("initContainers").is_none(),
        "a null initContainers would be sent to the apiserver on every Indexed Job pod create"
    );
}
