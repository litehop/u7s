//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. There is no scheduler or
//! kubelet, so a test finishes pods itself by writing their status. Polling stops only at a
//! generous hang guard: a wait that ends early is the assertion, not a wall-clock budget.

mod common;

use common::*;
use hyper::Method;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use u7s_kcm::controllers::{cronjob, job, serviceaccount};

const HANG_GUARD: Duration = Duration::from_secs(180);
const NS: &str = "default";
const JSON: &str = "application/json";
const MERGE: &str = "application/merge-patch+json";
const TRACKING: &str = "batch.kubernetes.io/job-tracking";

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver, controllers: &[&str]) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args(["--controllers", &controllers.join(",")])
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
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let v = get().await;
        if ok(&v) {
            return v;
        }
        assert!(Instant::now() < deadline, "{what}: last state {v:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn job_path(name: &str) -> String {
    format!("/apis/batch/v1/namespaces/{NS}/jobs/{name}")
}

async fn create_job(admin: &Admin, name: &str, spec: Value) -> Value {
    let mut body = json!({"apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": name},
        "spec": {"template": {"spec": {
            "restartPolicy": "Never", "containers": [{"name": "c", "image": "pause:1"}]}}}});
    for (k, v) in spec.as_object().unwrap() {
        body["spec"][k] = v.clone();
    }
    must(
        admin,
        Method::POST,
        &format!("/apis/batch/v1/namespaces/{NS}/jobs"),
        Some(body),
        JSON,
    )
    .await
}

async fn get_job(admin: &Admin, name: &str) -> Value {
    must(admin, Method::GET, &job_path(name), None, JSON).await
}

async fn pods_of(admin: &Admin, name: &str) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!(
            "/api/v1/namespaces/{NS}/pods?labelSelector=batch.kubernetes.io%2Fjob-name%3D{name}"
        ),
        None,
        JSON,
    )
    .await;
    let mut items = v["items"].as_array().cloned().unwrap_or_default();
    items.sort_by_key(|p| p["metadata"]["name"].as_str().unwrap_or("").to_owned());
    items
}

fn pod_name(p: &Value) -> &str {
    p["metadata"]["name"].as_str().unwrap()
}

fn has_finalizer(p: &Value) -> bool {
    p["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|f| f.iter().any(|f| f == TRACKING))
}

fn live(pods: &[Value]) -> Vec<&Value> {
    pods.iter()
        .filter(|p| p["metadata"]["deletionTimestamp"].is_null())
        .collect()
}

fn has_condition(job: &Value, type_: &str) -> bool {
    job["status"]["conditions"].as_array().is_some_and(|c| {
        c.iter()
            .any(|c| c["type"] == type_ && c["status"] == "True")
    })
}

fn condition<'a>(job: &'a Value, type_: &str) -> &'a Value {
    job["status"]["conditions"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["type"] == type_))
        .unwrap_or(&Value::Null)
}

fn uncounted(job: &Value) -> usize {
    ["succeeded", "failed"]
        .iter()
        .map(|k| {
            job["status"]["uncountedTerminatedPods"][k]
                .as_array()
                .map_or(0, Vec::len)
        })
        .sum()
}

async fn set_phase(admin: &Admin, pod: &str, status: Value) {
    must(
        admin,
        Method::PATCH,
        &format!("/api/v1/namespaces/{NS}/pods/{pod}/status"),
        Some(json!({"status": status})),
        MERGE,
    )
    .await;
}

fn succeeded() -> Value {
    json!({"phase": "Succeeded"})
}

fn failed(exit_code: i32) -> Value {
    json!({"phase": "Failed", "containerStatuses": [{"name": "c", "state": {"terminated": {
        "exitCode": exit_code, "finishedAt": Timestamp::now().to_string()}}}]})
}

/// Plays the kubelet: moves every live pod that has not finished to `status`.
async fn finish_pods(admin: &Admin, name: &str, status: &Value) {
    for p in pods_of(admin, name).await {
        if p["metadata"]["deletionTimestamp"].is_null()
            && p["status"]["phase"] != "Succeeded"
            && p["status"]["phase"] != "Failed"
        {
            set_phase(admin, pod_name(&p), status.clone()).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_pod_is_counted_once_and_released_once_when_a_job_completes() {
    let api = Apiserver::start("job-complete").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, serviceaccount::NAME]);
    create_job(&admin, "pi", json!({"completions": 3, "parallelism": 2})).await;

    let done = eventually(
        "the Job never completed",
        || async {
            finish_pods(&admin, "pi", &succeeded()).await;
            get_job(&admin, "pi").await
        },
        |j| has_condition(j, "Complete"),
    )
    .await;
    assert_eq!(done["status"]["succeeded"], 3);
    assert_eq!(
        uncounted(&done),
        0,
        "a finished Job must have counted every pod it recorded"
    );
    assert!(done["status"]["completionTime"].is_string());
    assert!(
        has_condition(&done, "SuccessCriteriaMet"),
        "Complete is preceded by SuccessCriteriaMet"
    );
    let pods = pods_of(&admin, "pi").await;
    assert_eq!(
        pods.len(),
        3,
        "exactly `completions` pods: a double count would stop early, a missed one would start extras"
    );
    assert!(
        pods.iter().all(|p| !has_finalizer(p)),
        "a counted pod keeps no tracking finalizer: {pods:?}"
    );
    let owner = &pods[0]["metadata"]["ownerReferences"][0];
    assert_eq!(
        (
            owner["kind"].as_str(),
            owner["controller"].as_bool(),
            owner["blockOwnerDeletion"].as_bool()
        ),
        (Some("Job"), Some(true), Some(true))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_pod_beyond_backoff_limit_fails_the_job_and_stops_the_others() {
    let api = Apiserver::start("job-fail").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, serviceaccount::NAME]);
    create_job(
        &admin,
        "doomed",
        json!({"parallelism": 2, "completions": 2, "backoffLimit": 0}),
    )
    .await;
    let pods = eventually(
        "two pods should start",
        || pods_of(&admin, "doomed"),
        |p| p.len() == 2,
    )
    .await;
    set_phase(&admin, pod_name(&pods[0]), failed(1)).await;

    let done = eventually(
        "the Job never failed",
        || async {
            // Playing the kubelet: a pod deleted while Running ends up gone once finalizers go.
            get_job(&admin, "doomed").await
        },
        |j| has_condition(j, "Failed"),
    )
    .await;
    let c = condition(&done, "Failed");
    assert_eq!(c["reason"], "BackoffLimitExceeded");
    assert!(has_condition(&done, "FailureTarget"));
    assert_eq!(
        done["status"]["failed"], 2,
        "the failed pod and the running one the Job killed are each one failure"
    );
    assert_eq!(uncounted(&done), 0);
    assert_eq!(done["status"]["active"], 0);
    let pods = pods_of(&admin, "doomed").await;
    assert!(
        pods.iter().all(|p| !has_finalizer(p)),
        "every pod's finalizer is released before the Job is marked Failed: {pods:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_indexed_job_gives_each_pod_its_index_and_completes_by_index() {
    let api = Apiserver::start("job-indexed").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, serviceaccount::NAME]);
    create_job(
        &admin,
        "shards",
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3}),
    )
    .await;
    let pods = eventually(
        "three pods should start",
        || pods_of(&admin, "shards"),
        |p| p.len() == 3,
    )
    .await;
    let mut indexes: Vec<_> = pods
        .iter()
        .map(|p| {
            p["metadata"]["annotations"]["batch.kubernetes.io/job-completion-index"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    indexes.sort();
    assert_eq!(indexes, ["0", "1", "2"]);
    for p in &pods {
        let ix = p["metadata"]["labels"]["batch.kubernetes.io/job-completion-index"]
            .as_str()
            .unwrap();
        assert!(pod_name(p).starts_with(&format!("shards-{ix}-")));
        assert_eq!(p["spec"]["hostname"], format!("shards-{ix}"));
        assert_eq!(
            p["spec"]["containers"][0]["env"][0]["name"], "JOB_COMPLETION_INDEX",
            "a worker learns its shard from this variable"
        );
    }
    let done = eventually(
        "the Job never completed",
        || async {
            finish_pods(&admin, "shards", &succeeded()).await;
            get_job(&admin, "shards").await
        },
        |j| has_condition(j, "Complete"),
    )
    .await;
    assert_eq!(done["status"]["completedIndexes"], "0-2");
    assert_eq!(done["status"]["succeeded"], 3);
    assert_eq!(uncounted(&done), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_suspended_job_runs_no_pods_until_resumed() {
    let api = Apiserver::start("job-suspend").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, serviceaccount::NAME]);
    create_job(
        &admin,
        "paused",
        json!({"suspend": true, "parallelism": 2, "completions": 2}),
    )
    .await;
    let j = eventually(
        "the Job should record that it is suspended",
        || get_job(&admin, "paused"),
        |j| has_condition(j, "Suspended"),
    )
    .await;
    assert!(
        j["status"]["startTime"].is_null(),
        "a suspended Job has not started: its active deadline must not be running"
    );
    assert!(pods_of(&admin, "paused").await.is_empty());

    must(
        &admin,
        Method::PATCH,
        &job_path("paused"),
        Some(json!({"spec": {"suspend": false}})),
        MERGE,
    )
    .await;
    let j = eventually(
        "resuming should start the pods",
        || async {
            (
                get_job(&admin, "paused").await,
                pods_of(&admin, "paused").await.len(),
            )
        },
        |(j, n)| *n == 2 && j["status"]["startTime"].is_string(),
    )
    .await
    .0;
    assert_eq!(condition(&j, "Suspended")["status"], "False");
    assert_eq!(condition(&j, "Suspended")["reason"], "JobResumed");

    must(
        &admin,
        Method::PATCH,
        &job_path("paused"),
        Some(json!({"spec": {"suspend": true}})),
        MERGE,
    )
    .await;
    eventually(
        "suspending again should remove the pods without counting them failed",
        || async {
            (
                get_job(&admin, "paused").await,
                pods_of(&admin, "paused").await,
            )
        },
        |(j, pods)| {
            live(pods).is_empty()
                && pods.iter().all(|p| !has_finalizer(p))
                && j["status"]["failed"].as_i64().unwrap_or(0) == 0
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_that_stops_matching_is_released_without_its_finalizer_and_replaced() {
    let api = Apiserver::start("job-release").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, serviceaccount::NAME]);
    create_job(&admin, "keep", json!({"parallelism": 1, "completions": 1})).await;
    let first = eventually(
        "a pod should start",
        || pods_of(&admin, "keep"),
        |p| p.len() == 1,
    )
    .await
    .remove(0);
    let name = pod_name(&first).to_owned();
    assert!(has_finalizer(&first));

    must(
        &admin,
        Method::PATCH,
        &format!("/api/v1/namespaces/{NS}/pods/{name}"),
        Some(json!({"metadata": {"labels": {
            "batch.kubernetes.io/controller-uid": "someone-else",
            "controller-uid": "someone-else"}}})),
        MERGE,
    )
    .await;
    let released = eventually(
        "the pod should be released",
        || async {
            must(
                &admin,
                Method::GET,
                &format!("/api/v1/namespaces/{NS}/pods/{name}"),
                None,
                JSON,
            )
            .await
        },
        |p| {
            p["metadata"]["ownerReferences"]
                .as_array()
                .is_none_or(|o| o.is_empty())
        },
    )
    .await;
    assert!(
        !has_finalizer(&released),
        "a released pod is no longer the Job's to count; keeping the finalizer would block its deletion forever"
    );
    eventually(
        "a replacement should start",
        || pods_of(&admin, "keep"),
        |p| p.iter().any(|q| pod_name(q) != name && has_finalizer(q)),
    )
    .await;
    let j = get_job(&admin, "keep").await;
    assert_eq!(
        j["status"]["failed"].as_i64().unwrap_or(0),
        0,
        "releasing a pod is not a failure"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pods_of_a_deleted_job_lose_their_finalizer() {
    let api = Apiserver::start("job-orphan").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, serviceaccount::NAME]);
    create_job(&admin, "gone", json!({"parallelism": 2, "completions": 2})).await;
    eventually(
        "two pods should start",
        || pods_of(&admin, "gone"),
        |p| p.len() == 2,
    )
    .await;
    must(
        &admin,
        Method::DELETE,
        &format!("{}?propagationPolicy=Orphan", job_path("gone")),
        None,
        JSON,
    )
    .await;
    let pods = eventually(
        "the orphaned pods should be freed",
        || pods_of(&admin, "gone"),
        |p| p.len() == 2 && p.iter().all(|q| !has_finalizer(q)),
    )
    .await;
    assert!(
        pods.iter().all(|p| p["metadata"]["ownerReferences"]
            .as_array()
            .is_none_or(|o| o.is_empty())
            || p["metadata"]["ownerReferences"][0]["kind"] == "Job"),
        "{pods:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cronjob_runs_its_job_to_completion_through_the_job_controller() {
    let api = Apiserver::start("job-cron").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[job::NAME, cronjob::NAME, serviceaccount::NAME]);
    must(
        &admin,
        Method::POST,
        &format!("/apis/batch/v1/namespaces/{NS}/cronjobs"),
        Some(json!({"apiVersion": "batch/v1", "kind": "CronJob",
            "metadata": {"name": "tick"},
            "spec": {"schedule": "@every 1h", "jobTemplate": {"spec": {"template": {"spec": {
                "restartPolicy": "Never",
                "containers": [{"name": "c", "image": "pause:1"}]}}}}}})),
        JSON,
    )
    .await;
    let ninety_minutes_ago = Timestamp::from_second(Timestamp::now().as_second() - 90 * 60)
        .unwrap()
        .to_string();
    must(
        &admin,
        Method::PATCH,
        &format!("/apis/batch/v1/namespaces/{NS}/cronjobs/tick/status"),
        Some(json!({"status": {"lastScheduleTime": ninety_minutes_ago}})),
        MERGE,
    )
    .await;

    let cj = eventually(
        "the CronJob should see its Job complete",
        || async {
            let jobs = must(
                &admin,
                Method::GET,
                &format!("/apis/batch/v1/namespaces/{NS}/jobs"),
                None,
                JSON,
            )
            .await;
            for j in jobs["items"].as_array().cloned().unwrap_or_default() {
                let name = j["metadata"]["name"].as_str().unwrap().to_owned();
                finish_pods(&admin, &name, &succeeded()).await;
            }
            must(
                &admin,
                Method::GET,
                &format!("/apis/batch/v1/namespaces/{NS}/cronjobs/tick"),
                None,
                JSON,
            )
            .await
        },
        |cj| cj["status"]["lastSuccessfulTime"].is_string(),
    )
    .await;
    assert!(
        cj["status"]["active"]
            .as_array()
            .is_none_or(|a| a.is_empty()),
        "a finished Job leaves the CronJob's active list: {cj}"
    );
}
