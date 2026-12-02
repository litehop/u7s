//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. Jobs with
//! `ttlSecondsAfterFinished` must disappear after they finish, and only then;
//! otherwise finished Jobs and their pods pile up and are never garbage collected.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use u7s_kcm::controllers::ttl_after_finished::NAME;

const WITHIN: Duration = Duration::from_secs(30);

struct Kcm(Child);

impl Kcm {
    fn start(api: &Apiserver) -> Kcm {
        let d = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
        let kubeconfig = std::fs::read_to_string(api.dir.join("kubeconfig"))
            .unwrap()
            .replace(":6443", &format!(":{}", api.port));
        std::fs::write(api.dir.join("kcm-kubeconfig"), kubeconfig).unwrap();
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args(["--controllers", NAME])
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

fn rfc3339(epoch: u64) -> String {
    let (days, rem) = ((epoch / 86400) as i64, epoch % 86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

const NS_PATH: &str = "/apis/batch/v1/namespaces/default/jobs";

async fn call(admin: &Admin, method: Method, path: &str, body: Value, ct: Option<&str>) -> Value {
    let body = Some(body.to_string());
    let (st, b) = match ct {
        Some(ct) => admin
            .0
            .request_with_content_type(method, path, body, ct)
            .await
            .unwrap(),
        None => admin.0.request(method, path, body).await.unwrap(),
    };
    assert!(st.is_success(), "{path}: {st} {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

async fn create_job(admin: &Admin, name: &str, ttl: Option<i64>) {
    let mut spec = json!({"template": {"spec": {
        "restartPolicy": "Never",
        "containers": [{"name": "c", "image": "busybox"}],
    }}});
    if let Some(ttl) = ttl {
        spec["ttlSecondsAfterFinished"] = json!(ttl);
    }
    let job =
        json!({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": name}, "spec": spec});
    call(admin, Method::POST, NS_PATH, job, None).await;
}

async fn finish_job(admin: &Admin, name: &str, kind: &str, at: u64) {
    let precondition = if kind == "Complete" {
        "SuccessCriteriaMet"
    } else {
        "FailureTarget"
    };
    let cond = |t: &str| json!({"type": t, "status": "True", "lastTransitionTime": rfc3339(at)});
    let mut status = json!({"status": {
        "startTime": rfc3339(at),
        "conditions": [cond(precondition), cond(kind)],
    }});
    if kind == "Complete" {
        status["status"]["completionTime"] = json!(rfc3339(at));
    }
    call(
        admin,
        Method::PATCH,
        &format!("{NS_PATH}/{name}/status"),
        status,
        Some("application/merge-patch+json"),
    )
    .await;
}

/// A foreground delete leaves the Job with a deletionTimestamp until the garbage collector (not
/// running here) removes it, so "deleted" means absent or marked for deletion.
async fn exists(admin: &Admin, name: &str) -> bool {
    let (st, b) = admin
        .0
        .request(Method::GET, &format!("{NS_PATH}/{name}"), None)
        .await
        .unwrap();
    st.is_success()
        && serde_json::from_str::<Value>(&b).unwrap()["metadata"]["deletionTimestamp"].is_null()
}

async fn job_version(admin: &Admin, name: &str) -> Option<String> {
    let (st, b) = admin
        .0
        .request(Method::GET, &format!("{NS_PATH}/{name}"), None)
        .await
        .unwrap();
    if !st.is_success() {
        return None;
    }
    let job: Value = serde_json::from_str(&b).unwrap();
    job["metadata"]["deletionTimestamp"]
        .is_null()
        .then(|| job["metadata"]["resourceVersion"].to_string())
}

/// Waits for the TTL controller to delete `name`; fails when the Job stops changing for `limit`.
async fn gone_within(admin: &Admin, name: &str, limit: Duration) -> bool {
    let mut stall = Stall::new(limit);
    loop {
        let Some(rv) = job_version(admin, name).await else {
            return true;
        };
        if !stall.alive(rv) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_job_with_ttl_zero_is_deleted_so_finished_jobs_do_not_pile_up() {
    let api = Apiserver::start("ttl-zero").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_job(&admin, "done", Some(0)).await;
    finish_job(&admin, "done", "Complete", now_secs()).await;
    assert!(
        gone_within(&admin, "done", WITHIN).await,
        "a Complete Job with TTL 0 was never deleted; its pods would never be garbage collected"
    );
    let (_, b) = admin
        .0
        .request(Method::GET, &format!("{NS_PATH}/done"), None)
        .await
        .unwrap();
    let job: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(
        job["metadata"]["finalizers"],
        json!(["foregroundDeletion"]),
        "background delete would drop the Job while its pods still run"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_job_is_deleted_too_because_failed_counts_as_finished() {
    let api = Apiserver::start("ttl-failed").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_job(&admin, "broken", Some(0)).await;
    finish_job(&admin, "broken", "Failed", now_secs()).await;
    assert!(
        gone_within(&admin, "broken", WITHIN).await,
        "a Failed Job with a TTL was never deleted"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_survives_its_ttl_then_is_deleted_when_it_expires() {
    let api = Apiserver::start("ttl-wait").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_job(&admin, "later", Some(6)).await;
    let finished = Instant::now();
    finish_job(&admin, "later", "Complete", now_secs()).await;

    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        exists(&admin, "later").await,
        "Job deleted before its 6s TTL elapsed; users lose results they asked to keep"
    );
    assert!(
        gone_within(&admin, "later", WITHIN).await,
        "Job was not deleted after its TTL; the controller must requeue at expiry"
    );
    assert!(
        finished.elapsed() >= Duration::from_secs(5),
        "deleted {:?} after finishing, before the 6s TTL (1s timestamp granularity)",
        finished.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unfinished_job_and_job_without_ttl_are_kept() {
    let api = Apiserver::start("ttl-keep").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_job(&admin, "running", Some(0)).await;
    create_job(&admin, "no-ttl", None).await;
    finish_job(&admin, "no-ttl", "Complete", now_secs() - 100_000).await;
    create_job(&admin, "sentinel", Some(0)).await;
    finish_job(&admin, "sentinel", "Complete", now_secs()).await;
    assert!(
        gone_within(&admin, "sentinel", WITHIN).await,
        "controller never ran, so the keep assertions below prove nothing"
    );
    assert!(
        exists(&admin, "running").await,
        "an unfinished Job must never be deleted"
    );
    assert!(
        exists(&admin, "no-ttl").await,
        "a Job without ttlSecondsAfterFinished must be kept forever"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ttl_raised_before_expiry_is_re_evaluated_so_the_job_survives() {
    let api = Apiserver::start("ttl-raised").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_job(&admin, "extended", Some(4)).await;
    finish_job(&admin, "extended", "Complete", now_secs()).await;
    call(
        &admin,
        Method::PATCH,
        &format!("{NS_PATH}/extended"),
        json!({"spec": {"ttlSecondsAfterFinished": 3600}}),
        Some("application/merge-patch+json"),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(
        exists(&admin, "extended").await,
        "the Job was deleted on the TTL it had when it was queued, not the TTL it has now"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_edited_to_ttl_zero_after_finishing_is_deleted_without_waiting() {
    let api = Apiserver::start("ttl-lowered").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create_job(&admin, "shortened", Some(3600)).await;
    finish_job(&admin, "shortened", "Complete", now_secs()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    call(
        &admin,
        Method::PATCH,
        &format!("{NS_PATH}/shortened"),
        json!({"spec": {"ttlSecondsAfterFinished": 0}}),
        Some("application/merge-patch+json"),
    )
    .await;
    assert!(
        gone_within(&admin, "shortened", WITHIN).await,
        "lowering the TTL must be picked up, not left waiting on the old expiry"
    );
}
