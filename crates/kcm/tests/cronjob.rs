//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. There is no Job controller,
//! so a test marks Jobs finished itself. A due run is produced by moving `lastScheduleTime` into
//! the past, which leaves the controller with an unmet schedule time to start immediately.

mod common;

use common::*;
use hyper::Method;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};
use u7s_kcm::controllers::{cronjob, ttl_after_finished};

const WITHIN: Duration = Duration::from_secs(40);
const NS: &str = "default";
const JSON: &str = "application/json";
const MERGE: &str = "application/merge-patch+json";

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        // Both controllers read Jobs: they must agree on one cached Job shape or the process
        // panics at startup.
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args([
                "--controllers",
                &[cronjob::NAME, ttl_after_finished::NAME].join(","),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap())
    }
}

impl Drop for Kcm {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn must(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap_or_else(|e| panic!("{path}: {e:#}"));
    assert!((200..300).contains(&st.as_u16()), "{path}: HTTP {st}: {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn eventually<F, Fut, T: std::fmt::Debug>(what: &str, get: F, ok: impl Fn(&T) -> bool) -> T
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let mut stall = Stall::new(WITHIN);
    loop {
        let v = get().await;
        if ok(&v) {
            return v;
        }
        stall.check(format!("{v:?}"), what, &v);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn minutes_ago(n: i64) -> String {
    Timestamp::from_second(Timestamp::now().as_second() - n * 60)
        .unwrap()
        .to_string()
}

fn cj_path(name: &str) -> String {
    format!("/apis/batch/v1/namespaces/{NS}/cronjobs/{name}")
}

fn job_template() -> Value {
    json!({"spec": {"template": {"spec": {
        "restartPolicy": "Never", "containers": [{"name": "c", "image": "pause:1"}]}}}})
}

async fn create_cron_job(admin: &Admin, name: &str, spec: Value) -> Value {
    let mut body = json!({"apiVersion": "batch/v1", "kind": "CronJob",
        "metadata": {"name": name},
        "spec": {"schedule": "* * * * *", "jobTemplate": job_template()}});
    for (k, v) in spec.as_object().unwrap() {
        body["spec"][k] = v.clone();
    }
    must(
        admin,
        Method::POST,
        &format!("/apis/batch/v1/namespaces/{NS}/cronjobs"),
        Some(body),
        JSON,
    )
    .await
}

async fn get_cron_job(admin: &Admin, name: &str) -> Value {
    must(admin, Method::GET, &cj_path(name), None, JSON).await
}

async fn patch_status(admin: &Admin, name: &str, status: Value) {
    must(
        admin,
        Method::PATCH,
        &format!("{}/status", cj_path(name)),
        Some(json!({"status": status})),
        MERGE,
    )
    .await;
}

async fn jobs(admin: &Admin) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!("/apis/batch/v1/namespaces/{NS}/jobs"),
        None,
        JSON,
    )
    .await;
    v["items"].as_array().cloned().unwrap_or_default()
}

fn job_names(jobs: &[Value]) -> Vec<String> {
    let mut n: Vec<_> = jobs
        .iter()
        .map(|j| j["metadata"]["name"].as_str().unwrap().to_owned())
        .collect();
    n.sort();
    n
}

/// A Job owned by `cj` as the controller would have created it, without the controller.
async fn create_owned_job(admin: &Admin, name: &str, cj: &Value) -> Value {
    let mut body = json!({"apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": name, "ownerReferences": [{
            "apiVersion": "batch/v1", "kind": "CronJob", "name": cj["metadata"]["name"],
            "uid": cj["metadata"]["uid"], "controller": true, "blockOwnerDeletion": true}]}});
    body["spec"] = job_template()["spec"].clone();
    must(
        admin,
        Method::POST,
        &format!("/apis/batch/v1/namespaces/{NS}/jobs"),
        Some(body),
        JSON,
    )
    .await
}

async fn finish_job(admin: &Admin, name: &str, condition: &str, started: &str, completed: &str) {
    let precondition = if condition == "Complete" {
        "SuccessCriteriaMet"
    } else {
        "FailureTarget"
    };
    let cond = |t: &str| json!({"type": t, "status": "True", "lastTransitionTime": started});
    let mut status = json!({"startTime": started,
        "conditions": [cond(precondition), cond(condition)]});
    if condition == "Complete" {
        status["completionTime"] = json!(completed);
    }
    must(
        admin,
        Method::PATCH,
        &format!("/apis/batch/v1/namespaces/{NS}/jobs/{name}/status"),
        Some(json!({"status": status})),
        MERGE,
    )
    .await;
}

fn active_uids(cj: &Value) -> Vec<String> {
    cj["status"]["active"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| r["uid"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_due_schedule_time_starts_one_job_named_from_it_and_recorded_in_status() {
    let api = Apiserver::start("cj-start").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let cj = create_cron_job(&admin, "tick", json!({})).await;
    patch_status(&admin, "tick", json!({"lastScheduleTime": minutes_ago(3)})).await;

    let js = eventually("no Job was started", || jobs(&admin), |j| j.len() == 1).await;
    let job = &js[0];
    let name = job["metadata"]["name"].as_str().unwrap();
    let minutes: i64 = name.strip_prefix("tick-").unwrap().parse().unwrap();
    let now_minutes = Timestamp::now().as_second() / 60;
    assert!(
        (now_minutes - 1..=now_minutes).contains(&minutes),
        "the name must be the latest schedule time in minutes since the epoch, not the missed ones: {name}"
    );
    let owner = &job["metadata"]["ownerReferences"][0];
    assert_eq!(owner["uid"], cj["metadata"]["uid"]);
    assert_eq!(owner["controller"], true);
    assert_eq!(owner["blockOwnerDeletion"], true);
    assert!(
        job["metadata"]["annotations"]["batch.kubernetes.io/cronjob-scheduled-timestamp"]
            .is_string()
    );

    let cj = eventually(
        "status never listed the Job",
        || get_cron_job(&admin, "tick"),
        |c| active_uids(c) == [job["metadata"]["uid"].as_str().unwrap()],
    )
    .await;
    assert!(
        cj["status"]["lastScheduleTime"]
            .as_str()
            .unwrap()
            .parse::<Timestamp>()
            .unwrap()
            .as_second()
            / 60
            == minutes,
        "lastScheduleTime must be the schedule time the Job was started for"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forbid_skips_the_run_while_a_job_is_still_active_but_allow_does_not() {
    let api = Apiserver::start("cj-forbid").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let forbid = create_cron_job(
        &admin,
        "forbid",
        json!({"concurrencyPolicy": "Forbid", "schedule": "@every 1h"}),
    )
    .await;
    let running = create_owned_job(&admin, "forbid-running", &forbid).await;
    patch_status(
        &admin,
        "forbid",
        json!({"lastScheduleTime": minutes_ago(90), "active": [{
            "kind": "Job", "namespace": NS, "name": "forbid-running", "uid": running["metadata"]["uid"]}]}),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        job_names(&jobs(&admin).await),
        ["forbid-running"],
        "Forbid started a second Job while the first was still running"
    );

    let allow = create_cron_job(
        &admin,
        "allow",
        json!({"concurrencyPolicy": "Allow", "schedule": "@every 1h"}),
    )
    .await;
    let busy = create_owned_job(&admin, "allow-running", &allow).await;
    patch_status(
        &admin,
        "allow",
        json!({"lastScheduleTime": minutes_ago(90), "active": [{
            "kind": "Job", "namespace": NS, "name": "allow-running", "uid": busy["metadata"]["uid"]}]}),
    )
    .await;
    eventually(
        "Allow must start the due run next to the running Job",
        || jobs(&admin),
        |j| {
            j.iter().any(|j| {
                j["metadata"]["name"]
                    .as_str()
                    .unwrap()
                    .starts_with("allow-")
                    && j["metadata"]["name"] != "allow-running"
            })
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replace_deletes_the_running_job_and_starts_the_due_one() {
    let api = Apiserver::start("cj-replace").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let cj = create_cron_job(&admin, "swap", json!({"concurrencyPolicy": "Replace"})).await;
    let running = create_owned_job(&admin, "swap-running", &cj).await;
    patch_status(
        &admin,
        "swap",
        json!({"lastScheduleTime": minutes_ago(3), "active": [{
            "kind": "Job", "namespace": NS, "name": "swap-running", "uid": running["metadata"]["uid"]}]}),
    )
    .await;
    let js = eventually(
        "the running Job was not replaced",
        || jobs(&admin),
        |j| j.len() == 1 && j[0]["metadata"]["name"] != "swap-running",
    )
    .await;
    let new_uid = js[0]["metadata"]["uid"].as_str().unwrap().to_owned();
    eventually(
        "status still lists the deleted Job",
        || get_cron_job(&admin, "swap"),
        |c| active_uids(c) == [new_uid.as_str()],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_suspended_cron_job_starts_nothing_until_resumed() {
    let api = Apiserver::start("cj-suspend").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_cron_job(&admin, "paused", json!({"suspend": true})).await;
    patch_status(
        &admin,
        "paused",
        json!({"lastScheduleTime": minutes_ago(3)}),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        jobs(&admin).await.is_empty(),
        "a suspended CronJob started a Job"
    );

    must(
        &admin,
        Method::PATCH,
        &cj_path("paused"),
        Some(json!({"spec": {"suspend": false}})),
        MERGE,
    )
    .await;
    eventually(
        "resume did not start the due run",
        || jobs(&admin),
        |j| j.len() == 1,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn history_limits_keep_the_newest_finished_jobs_and_failed_are_counted_apart() {
    let api = Apiserver::start("cj-history").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let cj = create_cron_job(
        &admin,
        "hist",
        json!({"suspend": true, "successfulJobsHistoryLimit": 1, "failedJobsHistoryLimit": 1}),
    )
    .await;
    for (name, cond, start) in [
        ("hist-ok1", "Complete", "2026-01-01T00:01:00Z"),
        ("hist-ok2", "Complete", "2026-01-01T00:02:00Z"),
        ("hist-ok3", "Complete", "2026-01-01T00:03:00Z"),
        ("hist-bad1", "Failed", "2026-01-01T00:01:30Z"),
        ("hist-bad2", "Failed", "2026-01-01T00:02:30Z"),
    ] {
        create_owned_job(&admin, name, &cj).await;
        finish_job(&admin, name, cond, start, start).await;
    }
    let left = eventually(
        "old finished Jobs were not pruned",
        || jobs(&admin),
        |j| j.len() == 2,
    )
    .await;
    assert_eq!(
        job_names(&left),
        ["hist-bad2", "hist-ok3"],
        "the newest of each outcome must survive"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_job_leaves_active_and_sets_last_successful_time() {
    let api = Apiserver::start("cj-finish").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let cj = create_cron_job(&admin, "fin", json!({"suspend": true})).await;
    let j = create_owned_job(&admin, "fin-1", &cj).await;
    patch_status(
        &admin,
        "fin",
        json!({"active": [{"kind": "Job", "namespace": NS, "name": "fin-1", "uid": j["metadata"]["uid"]}]}),
    )
    .await;
    finish_job(
        &admin,
        "fin-1",
        "Complete",
        "2026-01-01T00:01:00Z",
        "2026-01-01T00:02:00Z",
    )
    .await;
    let cj = eventually(
        "status still lists the finished Job",
        || get_cron_job(&admin, "fin"),
        |c| active_uids(c).is_empty() && c["status"]["lastSuccessfulTime"].is_string(),
    )
    .await;
    assert_eq!(cj["status"]["lastSuccessfulTime"], "2026-01-01T00:02:00Z");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spec_time_zone_decides_the_schedule_and_is_recorded_on_the_job() {
    let api = Apiserver::start("cj-tz").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_cron_job(
        &admin,
        "ny",
        json!({"schedule": "* * * * *", "timeZone": "America/New_York"}),
    )
    .await;
    patch_status(&admin, "ny", json!({"lastScheduleTime": minutes_ago(3)})).await;
    let js = eventually("no Job was started", || jobs(&admin), |j| j.len() == 1).await;
    let stamp = js[0]["metadata"]["annotations"]["batch.kubernetes.io/cronjob-scheduled-timestamp"]
        .as_str()
        .unwrap();
    assert!(
        stamp.ends_with("-04:00") || stamp.ends_with("-05:00"),
        "the scheduled-timestamp annotation must be in the CronJob's zone, got {stamp}"
    );
}

async fn events_for(admin: &Admin, cj_uid: &str) -> Vec<(String, String, String)> {
    let v = must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/events"),
        None,
        JSON,
    )
    .await;
    v["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["involvedObject"]["uid"] == cj_uid)
        .map(|e| {
            (
                e["type"].as_str().unwrap().to_owned(),
                e["reason"].as_str().unwrap().to_owned(),
                e["message"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_active_job_deleted_behind_the_controller_is_reported_as_a_missing_job_event() {
    let api = Apiserver::start("cj-missing").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let cj = create_cron_job(&admin, "ghosty", json!({"suspend": true})).await;
    let uid = cj["metadata"]["uid"].as_str().unwrap().to_owned();
    patch_status(
        &admin,
        "ghosty",
        json!({"active": [{"kind": "Job", "namespace": NS, "name": "ghosty-gone",
            "uid": "00000000-0000-0000-0000-000000000001"}]}),
    )
    .await;
    let evs = eventually(
        "no MissingJob Event: kubectl describe would not say why the active list shrank",
        || events_for(&admin, &uid),
        |e| !e.is_empty(),
    )
    .await;
    assert_eq!(
        evs,
        [(
            "Normal".to_owned(),
            "MissingJob".to_owned(),
            "Active job went missing: ghosty-gone".to_owned()
        )]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn starting_a_job_leaves_a_successful_create_event_naming_it() {
    let api = Apiserver::start("cj-create-event").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let cj = create_cron_job(&admin, "evt", json!({})).await;
    let uid = cj["metadata"]["uid"].as_str().unwrap().to_owned();
    patch_status(&admin, "evt", json!({"lastScheduleTime": minutes_ago(3)})).await;
    let js = eventually("no Job was started", || jobs(&admin), |j| j.len() == 1).await;
    let name = js[0]["metadata"]["name"].as_str().unwrap();
    eventually(
        "no SuccessfulCreate Event for the started Job",
        || events_for(&admin, &uid),
        |e| {
            e.contains(&(
                "Normal".into(),
                "SuccessfulCreate".into(),
                format!("Created job {name}"),
            ))
        },
    )
    .await;
}
