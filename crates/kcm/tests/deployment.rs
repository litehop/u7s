//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. There is no kubelet, so
//! pods stay Pending until a test marks them Ready itself.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};
use u7s_kcm::controllers::{deployment, replicaset, serviceaccount};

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
        let names = [deployment::NAME, replicaset::NAME, serviceaccount::NAME].join(",");
        Kcm(Command::new(env!("CARGO_BIN_EXE_u7s-kcm"))
            .args(["--kubeconfig", &d("kcm-kubeconfig")])
            .args(["--root-ca-file", &d("ca-bundle.pem")])
            .args(["--controllers", &names])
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

fn deployment_body(name: &str, replicas: i32, image: &str, spec: Value) -> Value {
    let mut body = json!({"apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": name},
        "spec": {"replicas": replicas, "selector": {"matchLabels": {"app": name}},
            "template": {"metadata": {"labels": {"app": name}},
                "spec": {"containers": [{"name": "c", "image": image}]}}}});
    for (k, v) in spec.as_object().unwrap() {
        body["spec"][k] = v.clone();
    }
    body
}

async fn create(admin: &Admin, body: Value) {
    must(
        admin,
        Method::POST,
        &format!("/apis/apps/v1/namespaces/{NS}/deployments"),
        Some(body),
        JSON,
    )
    .await;
}

async fn get_deployment(admin: &Admin, name: &str) -> Value {
    must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/deployments/{name}"),
        None,
        JSON,
    )
    .await
}

async fn set_image(admin: &Admin, name: &str, image: &str) {
    must(
        admin,
        Method::PATCH,
        &format!("/apis/apps/v1/namespaces/{NS}/deployments/{name}"),
        Some(json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": image}]}}}})),
        "application/strategic-merge-patch+json",
    )
    .await;
}

async fn patch_deployment(admin: &Admin, name: &str, patch: Value) {
    must(
        admin,
        Method::PATCH,
        &format!("/apis/apps/v1/namespaces/{NS}/deployments/{name}"),
        Some(patch),
        MERGE,
    )
    .await;
}

/// The ReplicaSets of `app`, oldest revision first.
async fn replica_sets(admin: &Admin, app: &str) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/replicasets?labelSelector=app%3D{app}"),
        None,
        JSON,
    )
    .await;
    let mut items = v["items"].as_array().cloned().unwrap_or_default();
    items.sort_by_key(revision);
    items
}

fn revision(rs: &Value) -> i64 {
    rs["metadata"]["annotations"]["deployment.kubernetes.io/revision"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn spec_replicas(rs: &Value) -> i64 {
    rs["spec"]["replicas"].as_i64().unwrap_or(0)
}

fn image(rs: &Value) -> &str {
    rs["spec"]["template"]["spec"]["containers"][0]["image"]
        .as_str()
        .unwrap_or("")
}

/// Marks every live pod Running and Ready, as a kubelet would.
async fn ready_all_pods(admin: &Admin) {
    let v = must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/pods"),
        None,
        JSON,
    )
    .await;
    for p in v["items"].as_array().cloned().unwrap_or_default() {
        if !p["metadata"]["deletionTimestamp"].is_null() || p["status"]["phase"] == "Running" {
            continue;
        }
        let name = p["metadata"]["name"].as_str().unwrap();
        must(
            admin,
            Method::PATCH,
            &format!("/api/v1/namespaces/{NS}/pods/{name}/status"),
            Some(json!({"status": {"phase": "Running", "conditions": [
                {"type": "Ready", "status": "True", "lastTransitionTime": "2026-01-01T00:00:00Z"}]}})),
            MERGE,
        )
        .await;
    }
}

/// Plays the kubelet until the Deployment reports `want` available replicas, returning the most
/// pods any step of the rollout had at once.
async fn run_to_available(admin: &Admin, name: &str, app: &str, want: i64) -> i64 {
    let mut stall = Stall::new(WITHIN);
    let mut peak = 0;
    loop {
        ready_all_pods(admin).await;
        let rss = replica_sets(admin, app).await;
        peak = peak.max(rss.iter().map(spec_replicas).sum());
        let d = get_deployment(admin, name).await;
        let s = &d["status"];
        let wanted_image = d["spec"]["template"]["spec"]["containers"][0]["image"]
            .as_str()
            .unwrap_or("");
        let active: Vec<_> = rss.iter().filter(|r| spec_replicas(r) > 0).collect();
        let settled = active.len() == 1
            && image(active[0]) == wanted_image
            && s["observedGeneration"] == d["metadata"]["generation"];
        if s["availableReplicas"] == want
            && s["updatedReplicas"] == want
            && s["replicas"] == want
            && settled
        {
            return peak;
        }
        let marker = format!(
            "{}|{}",
            d["metadata"]["resourceVersion"],
            rss.iter()
                .map(|r| r["metadata"]["resourceVersion"].to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        stall.check(marker, "rollout never finished", &d);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deployment_gets_a_hash_named_replica_set_with_revision_one() {
    let api = Apiserver::start("dep-create").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create(&admin, deployment_body("web", 3, "pause:1", json!({}))).await;

    let rss = eventually(
        "no ReplicaSet was created for the Deployment",
        || replica_sets(&admin, "web"),
        |r| r.len() == 1 && spec_replicas(&r[0]) == 3,
    )
    .await;
    let rs = &rss[0];
    let hash = rs["metadata"]["labels"]["pod-template-hash"]
        .as_str()
        .unwrap();
    assert_eq!(
        rs["metadata"]["name"],
        format!("web-{hash}"),
        "the ReplicaSet name must be derived from the template hash"
    );
    assert_eq!(
        rs["spec"]["selector"]["matchLabels"]["pod-template-hash"],
        hash
    );
    assert_eq!(revision(rs), 1);
    assert_eq!(
        rs["metadata"]["annotations"]["deployment.kubernetes.io/desired-replicas"],
        "3"
    );
    assert_eq!(
        rs["metadata"]["ownerReferences"][0]["blockOwnerDeletion"], true,
        "foreground deletion of the Deployment would not wait for its ReplicaSets"
    );

    let d = eventually(
        "status never reported the new ReplicaSet",
        || get_deployment(&admin, "web"),
        |d| {
            d["status"]["replicas"] == 3
                && d["status"]["observedGeneration"] == 1
                && d["metadata"]["annotations"]["deployment.kubernetes.io/revision"] == "1"
        },
    )
    .await;
    assert_eq!(d["status"]["updatedReplicas"], 3);
    let conds = d["status"]["conditions"].as_array().unwrap();
    assert!(
        conds
            .iter()
            .any(|c| c["type"] == "Progressing" && c["status"] == "True"),
        "a progressDeadlineSeconds Deployment must carry Progressing: {conds:?}"
    );
    assert!(conds.iter().any(|c| c["type"] == "Available"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_change_rolls_out_within_max_surge_and_keeps_the_old_set_for_rollback() {
    let api = Apiserver::start("dep-rolling").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    let rolling = json!({"strategy": {"type": "RollingUpdate",
        "rollingUpdate": {"maxSurge": 1, "maxUnavailable": 1}}});
    create(&admin, deployment_body("web", 4, "pause:1", rolling)).await;
    run_to_available(&admin, "web", "web", 4).await;

    set_image(&admin, "web", "pause:2").await;
    let peak = run_to_available(&admin, "web", "web", 4).await;
    assert!(
        peak <= 5,
        "maxSurge=1 allows 4+1 pods at once, a rollout reached {peak}"
    );

    let rss = replica_sets(&admin, "web").await;
    assert_eq!(rss.len(), 2, "the old ReplicaSet is kept as history");
    assert_eq!((image(&rss[0]), spec_replicas(&rss[0])), ("pause:1", 0));
    assert_eq!((image(&rss[1]), spec_replicas(&rss[1])), ("pause:2", 4));
    assert_eq!(revision(&rss[1]), 2);
    let d = get_deployment(&admin, "web").await;
    assert_eq!(
        d["metadata"]["annotations"]["deployment.kubernetes.io/revision"], "2",
        "kubectl rollout history reads the Deployment's revision"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_replica_sets_beyond_the_history_limit_are_deleted() {
    let api = Apiserver::start("dep-history").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create(
        &admin,
        deployment_body("web", 1, "pause:1", json!({"revisionHistoryLimit": 1})),
    )
    .await;
    run_to_available(&admin, "web", "web", 1).await;
    for v in 2..=4 {
        set_image(&admin, "web", &format!("pause:{v}")).await;
        run_to_available(&admin, "web", "web", 1).await;
    }
    let rss = eventually(
        "old ReplicaSets were never cleaned up",
        || replica_sets(&admin, "web"),
        |r| r.len() == 2,
    )
    .await;
    assert_eq!(
        (image(&rss[0]), image(&rss[1])),
        ("pause:3", "pause:4"),
        "the newest old revision is the one kept for rollback"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_to_a_revision_restores_its_template_as_a_new_revision() {
    let api = Apiserver::start("dep-rollback").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create(&admin, deployment_body("web", 2, "pause:1", json!({}))).await;
    run_to_available(&admin, "web", "web", 2).await;
    set_image(&admin, "web", "pause:2").await;
    run_to_available(&admin, "web", "web", 2).await;

    patch_deployment(
        &admin,
        "web",
        json!({"metadata": {"annotations": {"deprecated.deployment.rollback.to": "1"}}}),
    )
    .await;
    let d = eventually(
        "the Deployment template never went back",
        || get_deployment(&admin, "web"),
        |d| {
            d["spec"]["template"]["spec"]["containers"][0]["image"] == "pause:1"
                && d["metadata"]["annotations"]["deprecated.deployment.rollback.to"].is_null()
        },
    )
    .await;
    assert!(
        d["spec"]["template"]["metadata"]["labels"]["pod-template-hash"].is_null(),
        "the Deployment's own template never carries the hash label"
    );
    run_to_available(&admin, "web", "web", 2).await;
    let rss = replica_sets(&admin, "web").await;
    let newest = rss.last().unwrap();
    assert_eq!(
        (image(newest), revision(newest), rss.len()),
        ("pause:1", 3, 2),
        "the old ReplicaSet is reused and numbered as the newest revision"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_deployment_does_not_roll_out_until_resumed() {
    let api = Apiserver::start("dep-pause").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create(&admin, deployment_body("web", 2, "pause:1", json!({}))).await;
    run_to_available(&admin, "web", "web", 2).await;

    patch_deployment(&admin, "web", json!({"spec": {"paused": true}})).await;
    eventually(
        "no DeploymentPaused condition",
        || get_deployment(&admin, "web"),
        |d| {
            d["status"]["conditions"]
                .as_array()
                .is_some_and(|c| c.iter().any(|c| c["reason"] == "DeploymentPaused"))
        },
    )
    .await;
    set_image(&admin, "web", "pause:2").await;
    eventually(
        "status never observed the paused change",
        || get_deployment(&admin, "web"),
        |d| d["status"]["observedGeneration"] == d["metadata"]["generation"],
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        replica_sets(&admin, "web").await.len(),
        1,
        "a paused Deployment must not start a rollout"
    );

    patch_deployment(&admin, "web", json!({"spec": {"paused": false}})).await;
    run_to_available(&admin, "web", "web", 2).await;
    let rss = replica_sets(&admin, "web").await;
    assert_eq!(image(rss.last().unwrap()), "pause:2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recreate_never_runs_old_and_new_pods_together() {
    let api = Apiserver::start("dep-recreate").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create(
        &admin,
        deployment_body(
            "web",
            3,
            "pause:1",
            json!({"strategy": {"type": "Recreate"}}),
        ),
    )
    .await;
    run_to_available(&admin, "web", "web", 3).await;
    set_image(&admin, "web", "pause:2").await;
    let peak = run_to_available(&admin, "web", "web", 3).await;
    assert_eq!(
        peak, 3,
        "Recreate must drop the old ReplicaSet before scaling the new one up"
    );
    let rss = replica_sets(&admin, "web").await;
    assert_eq!((spec_replicas(&rss[0]), spec_replicas(&rss[1])), (0, 3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scaling_a_deployment_scales_its_replica_set_and_stamps_the_desired_size() {
    let api = Apiserver::start("dep-scale").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api);
    create(&admin, deployment_body("web", 2, "pause:1", json!({}))).await;
    run_to_available(&admin, "web", "web", 2).await;
    patch_deployment(&admin, "web", json!({"spec": {"replicas": 5}})).await;
    let rss = eventually(
        "the ReplicaSet never scaled",
        || replica_sets(&admin, "web"),
        |r| r.len() == 1 && spec_replicas(&r[0]) == 5,
    )
    .await;
    assert_eq!(
        rss[0]["metadata"]["annotations"]["deployment.kubernetes.io/desired-replicas"], "5",
        "the annotation is how a later scale is told apart from a rollout"
    );
}
