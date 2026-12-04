//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. A PodDisruptionBudget's
//! status is what the eviction API reads, so a wrong or missing status either blocks every drain
//! or lets an eviction break the budget.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use u7s_kcm::controllers::disruption::NAME;

const WITHIN: Duration = Duration::from_secs(30);
const MERGE: &str = "application/merge-patch+json";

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

fn ago(secs: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    rfc3339(now - secs)
}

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

async fn get(admin: &Admin, path: &str) -> Value {
    call(admin, Method::GET, path, Value::Null, None).await
}

const PODS: &str = "/api/v1/namespaces/default/pods";
const PDBS: &str = "/apis/policy/v1/namespaces/default/poddisruptionbudgets";

async fn create_pod(admin: &Admin, name: &str, owner: Option<&Value>, ready: bool) {
    let mut meta = json!({"name": name, "labels": {"app": "web"}});
    if let Some(o) = owner {
        meta["ownerReferences"] = json!([o]);
    }
    call(
        admin,
        Method::POST,
        PODS,
        json!({"apiVersion": "v1", "kind": "Pod", "metadata": meta,
            "spec": {"containers": [{"name": "c", "image": "busybox"}]}}),
        None,
    )
    .await;
    set_ready(admin, name, ready).await;
}

async fn set_ready(admin: &Admin, name: &str, ready: bool) {
    call(
        admin,
        Method::PATCH,
        &format!("{PODS}/{name}/status"),
        json!({"status": {"phase": "Running", "conditions": [{
            "type": "Ready", "status": if ready {"True"} else {"False"},
            "lastTransitionTime": ago(10)}]}}),
        Some(MERGE),
    )
    .await;
}

async fn create_pdb(admin: &Admin, name: &str, spec: Value) {
    let mut spec = spec;
    spec["selector"] = json!({"matchLabels": {"app": "web"}});
    call(
        admin,
        Method::POST,
        PDBS,
        json!({"apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
            "metadata": {"name": name}, "spec": spec}),
        None,
    )
    .await;
}

async fn create_replica_set(admin: &Admin, name: &str, replicas: i64) -> Value {
    let rs = call(
        admin,
        Method::POST,
        "/apis/apps/v1/namespaces/default/replicasets",
        json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "metadata": {"name": name},
            "spec": {"replicas": replicas,
                "selector": {"matchLabels": {"app": "web"}},
                "template": {"metadata": {"labels": {"app": "web"}},
                    "spec": {"containers": [{"name": "c", "image": "busybox"}]}}}}),
        None,
    )
    .await;
    json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": name,
        "uid": rs["metadata"]["uid"], "controller": true, "blockOwnerDeletion": true})
}

/// Polls the PDB until `ok` accepts its status, returning it; panics with the last status.
async fn status_where(admin: &Admin, name: &str, ok: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let pdb = get(admin, &format!("{PDBS}/{name}")).await;
        if ok(&pdb["status"]) {
            return pdb["status"].clone();
        }
        assert!(
            start.elapsed() < WITHIN,
            "PDB {name} status never reached the expected state: {}",
            pdb["status"]
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn counts(s: &Value) -> [i64; 4] {
    [
        "currentHealthy",
        "desiredHealthy",
        "expectedPods",
        "disruptionsAllowed",
    ]
    .map(|k| s[k].as_i64().unwrap_or(-1))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn int_min_available_counts_ready_pods_and_follows_pod_changes() {
    let api = Apiserver::start("pdb-int").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    for (n, ready) in [("a", true), ("b", true), ("c", false)] {
        create_pod(&admin, n, None, ready).await;
    }
    create_pdb(&admin, "pdb", json!({"minAvailable": 1})).await;

    let s = status_where(&admin, "pdb", |s| s["observedGeneration"] == 1).await;
    assert_eq!(
        counts(&s),
        [2, 1, 3, 1],
        "eviction reads these: a wrong count blocks drains or breaks the budget"
    );
    let cond = &s["conditions"][0];
    assert_eq!(
        (&cond["type"], &cond["status"], &cond["reason"]),
        (
            &json!("DisruptionAllowed"),
            &json!("True"),
            &json!("SufficientPods")
        )
    );

    set_ready(&admin, "b", false).await;
    let s = status_where(&admin, "pdb", |s| s["currentHealthy"] == 1).await;
    assert_eq!(counts(&s), [1, 1, 3, 0]);
    assert_eq!(
        s["conditions"][0]["reason"], "InsufficientPods",
        "a pod turning unready must close the budget, or the next eviction breaks it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn percent_budget_uses_the_controller_scale_not_the_pods_that_exist() {
    let api = Apiserver::start("pdb-percent").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let owner = create_replica_set(&admin, "web", 10).await;
    for n in ["a", "b", "c"] {
        create_pod(&admin, n, Some(&owner), true).await;
    }
    create_pdb(&admin, "pdb", json!({"maxUnavailable": "25%"})).await;

    let s = status_where(&admin, "pdb", |s| s["observedGeneration"] == 1).await;
    assert_eq!(
        counts(&s),
        [3, 7, 10, 0],
        "25% of the ReplicaSet's 10 replicas rounds up to 3 unavailable; 3 of 10 pods exist so \
         nothing may be disrupted yet"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pod_without_a_findable_controller_fails_safe_with_sync_failed() {
    let api = Apiserver::start("pdb-failsafe").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let missing = json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "ghost",
        "uid": "00000000-0000-0000-0000-000000000000", "controller": true});
    create_pod(&admin, "orphan", Some(&missing), true).await;
    create_pdb(&admin, "pdb", json!({"minAvailable": "50%"})).await;

    let s = status_where(&admin, "pdb", |s| {
        s["conditions"][0]["reason"] == "SyncFailed"
    })
    .await;
    assert_eq!(
        s["disruptionsAllowed"], 0,
        "an unknown scale must never approve evictions"
    );
    assert!(
        s["conditions"][0]["message"]
            .as_str()
            .unwrap()
            .contains("found no controllers for pod"),
        "the failure must say why: {}",
        s["conditions"][0]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_disrupted_pod_entries_are_dropped_and_fresh_ones_kept() {
    let api = Apiserver::start("pdb-disrupted").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    for n in ["fresh", "stale"] {
        create_pod(&admin, n, None, true).await;
    }
    create_pdb(&admin, "pdb", json!({"minAvailable": 1})).await;
    status_where(&admin, "pdb", |s| s["observedGeneration"] == 1).await;
    call(
        &admin,
        Method::PATCH,
        &format!("{PDBS}/pdb/status"),
        json!({"status": {"disruptedPods": {"fresh": ago(5), "stale": ago(300)}}}),
        Some(MERGE),
    )
    .await;

    let s = status_where(&admin, "pdb", |s| {
        s["disruptedPods"].as_object().is_some_and(|m| m.len() == 1)
    })
    .await;
    assert!(
        s["disruptedPods"].get("fresh").is_some(),
        "a recent eviction is still pending and must keep counting against the budget: {s}"
    );
    assert_eq!(
        s["currentHealthy"], 1,
        "the pod whose eviction is pending is no longer healthy, so concurrent evictions see it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_disruption_target_condition_is_reset_to_false() {
    let api = Apiserver::start("pdb-stale").await;
    let admin = api.admin();
    create_pod(&admin, "survivor", None, true).await;
    call(
        &admin,
        Method::PATCH,
        &format!("{PODS}/survivor/status"),
        json!({"status": {"conditions": [{
            "type": "DisruptionTarget", "status": "True", "reason": "EvictionByEvictionAPI",
            "message": "evicted", "lastTransitionTime": ago(600)}]}}),
        Some(MERGE),
    )
    .await;
    // Started only now: a controller that already saw the pod without the condition would defer
    // the check by the full 2 minute stale timeout instead of examining the pod on first sight.
    let _kcm = Kcm::start(&api);

    let start = Instant::now();
    loop {
        let pod = get(&admin, &format!("{PODS}/survivor")).await;
        let cond = pod["status"]["conditions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["type"] == "DisruptionTarget")
            .unwrap()
            .clone();
        if cond["status"] == "False" {
            assert!(cond.get("reason").is_none() || cond["reason"].is_null());
            let ready = pod["status"]["conditions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["type"] == "Ready" && c["status"] == "True");
            assert!(
                ready,
                "clearing the condition must not drop the pod's other conditions"
            );
            return;
        }
        assert!(
            start.elapsed() < WITHIN,
            "a DisruptionTarget on a pod that was never deleted stays True forever: {cond}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
