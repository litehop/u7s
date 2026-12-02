use super::{
    logic::{
        self, apply_delta, decide, format_schedule, job_body, job_name, jobs_to_prune, scan_jobs,
        Decision, Delta, Idle, Missed, Work,
    },
    schedule,
    types::{ActiveRef, CronJob},
};
use crate::narrow::Job;
use jiff::tz::TimeZone;
use serde_json::{json, Value};
use std::sync::Arc;

/// 2016-05-19T10:00:00Z, a Thursday: upstream's `topOfTheHour` test fixture.
const T0: i64 = 1_463_652_000;
const MIN: i64 = 60;
const HOUR: i64 = 3600;

fn ms(secs: i64) -> i64 {
    secs * 1000
}

fn cron_job(spec: Value, status: Value) -> CronJob {
    let mut spec_full = json!({
        "schedule": "* * * * *",
        "jobTemplate": {"spec": {"template": {"spec": {"containers": [{"name": "c", "image": "i"}]}}}},
    });
    for (k, v) in spec.as_object().unwrap() {
        spec_full[k] = v.clone();
    }
    serde_json::from_value(json!({
        "metadata": {"name": "cj", "namespace": "ns", "uid": "cj-uid",
                     "creationTimestamp": "2016-05-19T10:00:00Z"},
        "spec": spec_full,
        "status": status,
    }))
    .unwrap()
}

fn job(
    name: &str,
    uid: &str,
    conds: &[(&str, &str)],
    start: Option<&str>,
    completed: Option<&str>,
) -> Arc<Job> {
    Arc::new(
        serde_json::from_value(json!({
            "metadata": {"name": name, "namespace": "ns", "uid": uid, "resourceVersion": "1",
                         "ownerReferences": [{"kind": "CronJob", "name": "cj", "uid": "cj-uid", "controller": true}]},
            "status": {
                "conditions": conds.iter().map(|(t, s)| json!({"type": t, "status": s})).collect::<Vec<_>>(),
                "startTime": start, "completionTime": completed,
            },
        }))
        .unwrap(),
    )
}

fn active(uid: &str) -> Value {
    json!({"name": format!("job-{uid}"), "namespace": "ns", "uid": uid})
}

fn start_decision(cj: &CronJob, now_secs: i64) -> logic::Plan {
    decide(cj, ms(now_secs), &TimeZone::UTC)
}

#[test]
fn forbid_does_not_start_a_second_job_while_one_is_running() {
    let status = json!({"lastScheduleTime": "2016-05-19T10:00:00Z", "active": [active("running")]});
    let forbid = cron_job(json!({"concurrencyPolicy": "Forbid"}), status.clone());
    let plan = start_decision(&forbid, T0 + MIN + 5);
    assert!(
        matches!(
            plan.decision,
            Decision::Idle {
                why: Idle::ForbiddenWhileActive,
                requeue_after_ms: Some(_)
            }
        ),
        "Forbid with an active Job must skip this run but keep the CronJob scheduled: {plan:?}"
    );
    let allow = cron_job(json!({"concurrencyPolicy": "Allow"}), status);
    assert_eq!(
        start_decision(&allow, T0 + MIN + 5).decision,
        Decision::Start {
            scheduled_ms: ms(T0 + MIN),
            replace: false
        },
        "Allow runs jobs side by side"
    );
}

#[test]
fn replace_asks_for_the_running_job_to_be_deleted_before_starting() {
    let status = json!({"lastScheduleTime": "2016-05-19T10:00:00Z", "active": [active("running")]});
    let replace = cron_job(json!({"concurrencyPolicy": "Replace"}), status);
    assert_eq!(
        start_decision(&replace, T0 + MIN + 5).decision,
        Decision::Start {
            scheduled_ms: ms(T0 + MIN),
            replace: true
        }
    );
}

#[test]
fn a_backlog_of_over_100_missed_runs_starts_only_the_latest_and_is_flagged() {
    let cj = cron_job(json!({}), json!({}));
    let plan = start_decision(&cj, T0 + 150 * MIN + 10);
    assert!(
        plan.too_many_missed,
        "a clock fault must be reported, not silently absorbed"
    );
    assert_eq!(
        plan.decision,
        Decision::Start {
            scheduled_ms: ms(T0 + 150 * MIN),
            replace: false
        },
        "one job for the latest schedule time, not 150"
    );
    let few = start_decision(&cj, T0 + 50 * MIN + 10);
    assert!(!few.too_many_missed, "50 missed runs is under the guard");
}

#[test]
fn starting_deadline_drops_runs_missed_before_the_window() {
    let cj = cron_job(
        json!({"schedule": "0 * * * *", "startingDeadlineSeconds": 600}),
        json!({"lastScheduleTime": "2016-05-19T10:00:00Z"}),
    );
    let plan = start_decision(&cj, T0 + 3 * HOUR + 30 * MIN);
    assert!(
        matches!(plan.decision, Decision::Idle { why: Idle::NoUnmetStartTime, .. }),
        "the 01:00, 02:00 and 03:00 runs are older than the 10 minute window and must not start: {plan:?}"
    );
    let within = start_decision(&cj, T0 + 3 * HOUR + 5 * MIN);
    assert_eq!(
        within.decision,
        Decision::Start {
            scheduled_ms: ms(T0 + 3 * HOUR),
            replace: false
        },
        "the 03:00 run is 5 minutes late, inside the window"
    );
}

#[test]
fn suspended_bad_zone_and_bad_schedule_wait_for_a_spec_change() {
    let wake = |cj: &CronJob| match start_decision(cj, T0 + 5 * MIN).decision {
        Decision::Idle {
            requeue_after_ms,
            why,
        } => (why, requeue_after_ms),
        d => panic!("must not start: {d:?}"),
    };
    assert_eq!(
        wake(&cron_job(json!({"suspend": true}), json!({}))),
        (Idle::Suspended, None)
    );
    assert_eq!(
        wake(&cron_job(json!({"timeZone": "Not/AZone"}), json!({}))),
        (Idle::InvalidTimeZone, None)
    );
    let (why, requeue) = wake(&cron_job(json!({"schedule": "99 * * * *"}), json!({})));
    assert!(matches!(why, Idle::UnparseableSchedule(_)) && requeue.is_none());
    let (why, requeue) = wake(&cron_job(json!({"schedule": "0 0 31 2 *"}), json!({})));
    assert!(matches!(why, Idle::InvalidSchedule(_)) && requeue.is_none());
}

#[test]
fn a_schedule_time_already_started_is_not_started_again() {
    let cj = cron_job(
        json!({}),
        json!({"lastScheduleTime": "2016-05-19T10:05:00Z"}),
    );
    let plan = start_decision(&cj, T0 + 5 * MIN + 1);
    assert!(
        matches!(
            plan.decision,
            Decision::Idle {
                why: Idle::NoUnmetStartTime,
                ..
            }
        ),
        "restarting the controller must not repeat the 00:05 run: {plan:?}"
    );
    let by_name = cron_job(
        json!({}),
        json!({"active": [{"name": job_name("cj", ms(T0 + 5 * MIN)), "namespace": "ns", "uid": "u"}]}),
    );
    let plan = start_decision(&by_name, T0 + 5 * MIN + 1);
    assert!(
        matches!(
            plan.decision,
            Decision::Idle {
                why: Idle::AlreadyProcessed,
                ..
            }
        ),
        "{plan:?}"
    );
}

#[test]
fn job_name_is_the_schedule_time_in_minutes_so_a_retry_collides_instead_of_duplicating() {
    assert_eq!(
        job_name("backup", ms(T0 + 90)),
        format!("backup-{}", (T0 + 60) / 60)
    );
    assert_eq!(
        job_name("backup", ms(T0)),
        job_name("backup", ms(T0) + 59_999)
    );
}

#[test]
fn history_limits_delete_the_oldest_finished_jobs_per_outcome() {
    let ok = |n: &str, start: &str| job(n, n, &[("Complete", "True")], Some(start), Some(start));
    let bad = |n: &str, start: &str| job(n, n, &[("Failed", "True")], Some(start), None);
    let running = job(
        "running",
        "running",
        &[],
        Some("2016-05-19T10:00:00Z"),
        None,
    );
    let jobs = vec![
        ok("s3", "2016-05-19T10:03:00Z"),
        ok("s1", "2016-05-19T10:01:00Z"),
        ok("s2", "2016-05-19T10:02:00Z"),
        bad("f2", "2016-05-19T10:02:30Z"),
        bad("f1", "2016-05-19T10:01:30Z"),
        running,
    ];
    let names = |v: Vec<Arc<Job>>| v.iter().map(|j| j.name.clone()).collect::<Vec<_>>();
    assert_eq!(
        names(jobs_to_prune(&jobs, Some(1), Some(1))),
        ["s1", "s2", "f1"]
    );
    assert_eq!(
        names(jobs_to_prune(&jobs, Some(3), Some(2))),
        Vec::<String>::new()
    );
    assert_eq!(
        names(jobs_to_prune(&jobs, Some(0), None)),
        ["s1", "s2", "s3"],
        "limit 0 keeps no successful jobs; an unset failed limit keeps every failed one"
    );
    assert!(
        jobs_to_prune(&jobs, None, None).is_empty(),
        "no limits, no pruning"
    );
}

#[test]
fn history_pruning_breaks_start_time_ties_by_name_and_drops_unstarted_jobs_last() {
    let done = |n: &str, start: Option<&str>| job(n, n, &[("Complete", "True")], start, None);
    let jobs = vec![
        done("b", Some("2016-05-19T10:00:00Z")),
        done("a", Some("2016-05-19T10:00:00Z")),
        done("z", None),
    ];
    let pruned: Vec<_> = jobs_to_prune(&jobs, Some(1), None)
        .iter()
        .map(|j| j.name.clone())
        .collect();
    assert_eq!(
        pruned,
        ["a", "b"],
        "ties go by name; a Job with no start time is kept longest"
    );
}

#[test]
fn finished_job_leaves_active_and_advances_last_successful_time() {
    let cj = cron_job(
        json!({}),
        json!({"active": [active("done"), active("running")], "lastSuccessfulTime": "2016-05-19T10:00:00Z"}),
    );
    let mut work = Work::new(&cj);
    let jobs = vec![
        job(
            "job-done",
            "done",
            &[("Complete", "True")],
            None,
            Some("2016-05-19T10:10:00Z"),
        ),
        job("job-running", "running", &[], None, None),
        job("stray", "stray", &[], None, None),
    ];
    let unknown = scan_jobs(&mut work, &jobs);
    assert_eq!(
        work.cj.status.active.len(),
        1,
        "a finished Job must stop counting as active (Forbid would block forever)"
    );
    assert_eq!(work.cj.status.active[0].uid, "running");
    assert_eq!(work.cj.status.last_successful_time, Some(T0 + 10 * MIN));
    assert_eq!(
        unknown.iter().map(|j| j.uid.as_str()).collect::<Vec<_>>(),
        ["stray"]
    );
    assert_eq!(work.delta.remove_active, ["done"]);
    assert_eq!(work.delta.last_successful_secs, Some(T0 + 10 * MIN));
}

#[test]
fn a_job_deleted_behind_the_cache_is_reported_as_active_without_a_job() {
    let cj = cron_job(json!({}), json!({"active": [active("a"), active("b")]}));
    let work = Work::new(&cj);
    let jobs = vec![job("job-a", "a", &[], None, None)];
    let missing: Vec<_> = logic::active_without_job(&work, &jobs)
        .into_iter()
        .map(|a| a.uid)
        .collect();
    assert_eq!(missing, ["b"]);
}

#[test]
fn status_delta_cannot_erase_what_another_sync_added_or_move_last_successful_back() {
    let mut live = json!({"status": {
        "active": [active("added-meanwhile"), active("finished")],
        "lastScheduleTime": "2016-05-19T10:00:00Z",
        "lastSuccessfulTime": "2016-05-19T10:20:00Z",
    }});
    let delta = Delta {
        remove_active: vec!["finished".into()],
        add_active: vec![json!({"name": "n", "namespace": "ns", "uid": "new"})],
        last_schedule_secs: Some(T0 + 5 * MIN),
        last_successful_secs: Some(T0 + 10 * MIN),
    };
    apply_delta(&mut live, &delta);
    apply_delta(&mut live, &delta);
    let uids: Vec<_> = live["status"]["active"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["uid"].as_str().unwrap())
        .collect();
    assert_eq!(
        uids,
        ["added-meanwhile", "new"],
        "applied twice (a retried 409) it is idempotent"
    );
    assert_eq!(live["status"]["lastScheduleTime"], "2016-05-19T10:05:00Z");
    assert_eq!(live["status"]["lastSuccessfulTime"], "2016-05-19T10:20:00Z");
}

#[test]
fn emptied_active_list_is_omitted_like_upstream() {
    let mut live = json!({"status": {"active": [active("only")]}});
    apply_delta(
        &mut live,
        &Delta {
            remove_active: vec!["only".into()],
            ..Delta::default()
        },
    );
    assert!(live["status"].get("active").is_none());
}

#[test]
fn spec_time_zone_prefixes_the_schedule_unless_the_schedule_names_its_own() {
    let with = |schedule: &str, tz: Option<&str>| {
        format_schedule(&cron_job(
            json!({"schedule": schedule, "timeZone": tz}),
            json!({}),
        ))
    };
    assert_eq!(
        with("0 9 * * *", Some("America/New_York")),
        "TZ=America/New_York 0 9 * * *"
    );
    assert_eq!(
        with("CRON_TZ=Asia/Tokyo 0 9 * * *", Some("America/New_York")),
        "CRON_TZ=Asia/Tokyo 0 9 * * *"
    );
    assert_eq!(with("0 9 * * *", Some("Not/AZone")), "0 9 * * *");
    assert_eq!(with("0 9 * * *", None), "0 9 * * *");
}

#[test]
fn spec_time_zone_moves_the_fire_time_and_the_job_annotation() {
    let ny = cron_job(
        json!({"schedule": "0 9 * * *", "timeZone": "America/New_York"}),
        json!({"lastScheduleTime": "2016-05-19T10:00:00Z"}),
    );
    // 09:00 EDT on 2016-05-19 is 13:00Z.
    let plan = start_decision(&ny, T0 + 3 * HOUR + 30);
    assert_eq!(
        plan.decision,
        Decision::Start {
            scheduled_ms: ms(T0 + 3 * HOUR),
            replace: false
        }
    );
    let body = job_body(&ny, ms(T0 + 3 * HOUR), &TimeZone::UTC).unwrap();
    assert_eq!(
        body["metadata"]["annotations"][logic::SCHEDULED_ANNOTATION],
        "2016-05-19T09:00:00-04:00",
        "the annotation carries the schedule time in the CronJob's zone"
    );
    let utc = job_body(&cron_job(json!({}), json!({})), ms(T0), &TimeZone::UTC).unwrap();
    assert_eq!(
        utc["metadata"]["annotations"][logic::SCHEDULED_ANNOTATION],
        "2016-05-19T10:00:00Z"
    );
}

#[test]
fn created_job_is_owned_by_the_cron_job_and_carries_the_template() {
    let cj = cron_job(
        json!({"jobTemplate": {
            "metadata": {"labels": {"app": "x"}, "annotations": {"a": "b"}},
            "spec": {"parallelism": 2, "template": {"spec": {"containers": [{"name": "c", "image": "i"}]}}},
        }}),
        json!({}),
    );
    let body = job_body(&cj, ms(T0 + 120), &TimeZone::UTC).unwrap();
    assert_eq!(body["metadata"]["name"], format!("cj-{}", (T0 + 120) / 60));
    assert_eq!(body["metadata"]["labels"]["app"], "x");
    assert_eq!(body["metadata"]["annotations"]["a"], "b");
    let owner = &body["metadata"]["ownerReferences"][0];
    assert_eq!(
        (
            owner["kind"].as_str(),
            owner["uid"].as_str(),
            owner["controller"].as_bool()
        ),
        (Some("CronJob"), Some("cj-uid"), Some(true))
    );
    assert_eq!(body["spec"]["parallelism"], 2);
}

// The cases below are the upstream `TestMostRecentScheduleTime` rows (pkg/controller/cronjob/utils_test.go),
// with `topOfTheHour` = T0 and the CronJob created at topOfTheHour.

fn recent(cj: &CronJob, now: i64) -> Result<(i64, Option<i64>, Missed), String> {
    let sched = schedule::parse(&format_schedule(cj), &TimeZone::UTC).unwrap();
    logic::most_recent_schedule_time(cj, ms(now), &sched, true)
        .map(|(e, r, m)| (e / 1000, r.map(|t| t / 1000), m))
}

#[test]
fn upstream_most_recent_schedule_time_rows() {
    let c = cron_job(json!({"schedule": "0 * * * *"}), json!({}));
    assert_eq!(
        recent(&c, T0 + 30).unwrap(),
        (T0, None, Missed::None),
        "now before next schedule"
    );
    assert_eq!(
        recent(&c, T0 + 61 * MIN).unwrap(),
        (T0, Some(T0 + HOUR), Missed::None),
        "now just after next schedule"
    );
    assert_eq!(
        recent(&c, T0 + 301 * MIN).unwrap(),
        (T0, Some(T0 + 300 * MIN), Missed::Few),
        "missed 5 schedules"
    );

    let complex = |schedule: &str| {
        cron_job(
            json!({"schedule": schedule}),
            json!({"lastScheduleTime": "2016-05-19T10:30:00Z"}),
        )
    };
    let c = complex("30 6-16/4 * * 1-5");
    assert_eq!(
        recent(&c, T0 + 24 * HOUR + 31 * MIN).unwrap(),
        (T0 + 30 * MIN, Some(T0 + 24 * HOUR + 30 * MIN), Missed::Few),
        "complex schedule"
    );
    assert_eq!(
        recent(&c, T0 + 96 * HOUR + 31 * MIN).unwrap(),
        (T0 + 30 * MIN, Some(T0 + 96 * HOUR + 30 * MIN), Missed::Few),
        "complex schedule with longer diff between executions"
    );
    let c = complex("30 10,11,12 * * 1-5");
    assert_eq!(
        recent(&c, T0 + 30 * HOUR + 30 * MIN).unwrap(),
        (T0 + 30 * MIN, None, Missed::Few),
        "another complex schedule"
    );

    let every = cron_job(
        json!({"schedule": "@every 1h"}),
        json!({"lastScheduleTime": "2016-05-19T10:01:00Z"}),
    );
    assert_eq!(
        recent(&every, T0 + 7 * 24 * HOUR).unwrap(),
        (
            T0 + MIN,
            Some(T0 + 6 * 24 * HOUR + 23 * HOUR + MIN),
            Missed::Many
        ),
        "@every schedule"
    );
    assert!(
        recent(
            &cron_job(json!({"schedule": "59 23 31 2 *"}), json!({})),
            T0 + HOUR
        )
        .is_err(),
        "rogue cronjob"
    );

    let five = |deadline: Option<i64>| {
        cron_job(
            json!({"schedule": "*/5 * * * *", "startingDeadlineSeconds": deadline}),
            json!({"lastScheduleTime": "2016-05-19T10:30:00Z"}),
        )
    };
    assert_eq!(
        recent(&five(None), T0 + 31 * MIN).unwrap().0,
        T0 + 30 * MIN,
        "earliest is LastScheduleTime"
    );
    assert_eq!(
        recent(&five(Some(600)), T0 + 31 * MIN).unwrap().0,
        T0 + 30 * MIN,
        "within StartingDeadlineSeconds"
    );
    assert_eq!(
        recent(&five(Some(60)), T0 + 32 * MIN).unwrap().0,
        T0 + 31 * MIN,
        "outside StartingDeadlineSeconds"
    );
}

#[test]
fn upstream_next_schedule_time_rows() {
    let sched = schedule::parse("0 * * * *", &TimeZone::UTC).unwrap();
    let cj = cron_job(
        json!({"schedule": "0 * * * *"}),
        json!({"lastScheduleTime": "2016-05-19T10:00:00Z"}),
    );
    let t = |now: i64| {
        logic::next_schedule_time(&cj, ms(now), &sched)
            .unwrap()
            .0
            .map(|t| t / 1000)
    };
    assert_eq!(
        t(T0 + 30 * MIN),
        None,
        "known LastScheduleTime, no start needed"
    );
    assert_eq!(
        t(T0 + HOUR + MIN),
        Some(T0 + HOUR),
        "known LastScheduleTime, a start needed"
    );
    assert_eq!(
        t(T0 + 2 * HOUR + MIN),
        Some(T0 + 2 * HOUR),
        "two starts needed: the latest is returned"
    );
    let rogue = cron_job(json!({"schedule": "59 23 31 2 *"}), json!({}));
    let s = schedule::parse("59 23 31 2 *", &TimeZone::UTC).unwrap();
    assert!(
        logic::next_schedule_time(&rogue, ms(T0 + HOUR), &s).is_err(),
        "the error from mostRecentScheduleTime is surfaced"
    );
}

#[test]
fn wake_up_is_the_next_schedule_time_plus_100ms() {
    let sched = schedule::parse("0 * * * *", &TimeZone::UTC).unwrap();
    let cj = cron_job(
        json!({"schedule": "0 * * * *"}),
        json!({"lastScheduleTime": "2016-05-19T10:00:00Z"}),
    );
    assert_eq!(
        logic::next_schedule_delay_ms(&cj, ms(T0 + 30 * MIN), &sched),
        30 * 60 * 1000 + 100
    );
}

#[test]
fn active_ref_round_trips_through_the_cache_shape() {
    let cj = cron_job(json!({}), json!({"active": [active("u1")]}));
    assert_eq!(
        cj.status.active,
        [ActiveRef {
            name: "job-u1".into(),
            namespace: "ns".into(),
            uid: "u1".into()
        }]
    );
}

fn note_lines(plan: &logic::Plan) -> Vec<(&'static str, &'static str, String)> {
    plan.notes
        .iter()
        .map(|n| {
            let kind = match n.kind {
                crate::events::Kind::Normal => "Normal",
                crate::events::Kind::Warning => "Warning",
            };
            (kind, n.reason, n.message.clone())
        })
        .collect()
}

#[test]
fn every_reason_that_idles_a_sync_leaves_an_event_so_describe_explains_why_no_job_started() {
    let one = |spec: Value, status: Value, now: i64| {
        let notes = note_lines(&start_decision(&cron_job(spec, status), now));
        assert_eq!(notes.len(), 1, "{notes:?}");
        notes.into_iter().next().unwrap()
    };
    assert_eq!(
        one(json!({"timeZone": "Not/AZone"}), json!({}), T0 + 5 * MIN),
        (
            "Warning",
            "UnknownTimeZone",
            "invalid timeZone: \"Not/AZone\": unknown time zone Not/AZone".into()
        )
    );
    let (kind, reason, msg) = one(json!({"schedule": "99 * * * *"}), json!({}), T0 + 5 * MIN);
    assert_eq!((kind, reason), ("Warning", "UnparseableSchedule"));
    assert!(
        msg.starts_with("unparseable schedule: \"99 * * * *\" : "),
        "{msg}"
    );
    let (kind, reason, msg) = one(json!({"schedule": "0 0 31 2 *"}), json!({}), T0 + 5 * MIN);
    assert_eq!((kind, reason), ("Warning", "InvalidSchedule"));
    assert!(msg.starts_with("invalid schedule: 0 0 31 2 * : "), "{msg}");
    assert_eq!(
        one(
            json!({"concurrencyPolicy": "Forbid"}),
            json!({"lastScheduleTime": "2016-05-19T10:00:00Z", "active": [active("running")]}),
            T0 + MIN + 5
        ),
        (
            "Normal",
            "JobAlreadyActive",
            "Not starting job because prior execution is running and concurrency policy is Forbid"
                .into()
        )
    );
}

#[test]
fn a_started_job_and_a_suspended_cronjob_record_no_decision_event() {
    let cj = cron_job(
        json!({}),
        json!({"lastScheduleTime": "2016-05-19T10:00:00Z"}),
    );
    assert!(note_lines(&start_decision(&cj, T0 + MIN + 5)).is_empty());
    let cj = cron_job(json!({"suspend": true}), json!({}));
    assert!(note_lines(&start_decision(&cj, T0 + MIN + 5)).is_empty());
}

#[test]
fn a_tz_prefixed_schedule_warns_it_is_unsupported_like_upstream() {
    let cj = cron_job(json!({"schedule": "CRON_TZ=UTC * * * * *"}), json!({}));
    let notes = note_lines(&start_decision(&cj, T0 + MIN + 5));
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].1, "UnsupportedSchedule");
}

#[test]
fn finished_active_job_leaves_a_saw_completed_job_event_with_its_condition() {
    let cj = cron_job(json!({}), json!({"active": [active("bad")]}));
    let mut work = Work::new(&cj);
    scan_jobs(
        &mut work,
        &[job("job-bad", "bad", &[("Failed", "True")], None, None)],
    );
    assert_eq!(work.notes.len(), 1);
    assert_eq!(work.notes[0].reason, "SawCompletedJob");
    assert_eq!(
        work.notes[0].message,
        "Saw completed job: job-bad, condition: Failed"
    );
}
