//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. There is no scheduler or
//! kubelet, so a test plays the kubelet by writing pod status. Polling stops only at a generous
//! hang guard: a wait that ends early is the assertion, not a wall-clock budget.

mod common;

use common::*;
use hyper::Method;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::{serviceaccount, statefulset};

const CONTROLLERS: &[&str] = &[statefulset::NAME, serviceaccount::NAME];

const HANG_GUARD: Duration = Duration::from_secs(180);
const NS: &str = "default";
const JSON: &str = "application/json";
const MERGE: &str = "application/merge-patch+json";
const REVISION_LABEL: &str = "controller-revision-hash";

async fn must(admin: &Admin, m: Method, path: &str, body: Option<Value>, ct: &str) -> Value {
    let (st, b) = admin
        .0
        .request_with_content_type(m, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap_or_else(|e| panic!("{path}: {e:#}"));
    assert!((200..300).contains(&st.as_u16()), "{path}: HTTP {st}: {b}");
    serde_json::from_str(&b).unwrap_or(Value::Null)
}

/// Upstream `CreateStatefulPod` returns an AlreadyExists pod create as an error before it sets
/// the claim's owners, so a foreign pod squatting on an ordinal never gets its claim wired to a
/// pod the set does not manage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pod_name_collision_fails_the_sync_before_the_claim_owners_are_set() {
    let api = Apiserver::start("sts-collision").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    must(
        &admin,
        Method::POST,
        &format!("/api/v1/namespaces/{NS}/pods"),
        Some(
            json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "blk-0"},
            "spec": {"containers": [{"name": "c", "image": "pause:1"}]}}),
        ),
        JSON,
    )
    .await;
    let retention = json!({"whenScaled": "Delete", "whenDeleted": "Delete"});
    let spec = json!({"replicas": 1, "podManagementPolicy": "Parallel",
        "volumeClaimTemplates": data_claim(),
        "persistentVolumeClaimRetentionPolicy": retention});
    create_set(&admin, "blk", spec.clone()).await;
    eventually_hang_guard(
        "the claim is created before the pod",
        HANG_GUARD,
        || async {
            let (st, _) = admin
                .0
                .request(
                    Method::GET,
                    &format!("/api/v1/namespaces/{NS}/persistentvolumeclaims/data-blk-0"),
                    None,
                )
                .await
                .unwrap();
            st.as_u16()
        },
        |st| *st == 200,
    )
    .await;
    create_set(&admin, "ok", spec).await;
    eventually_hang_guard(
        "the controller must be live for the unblocked set",
        HANG_GUARD,
        || pod_names(&admin, "ok"),
        |p| p.len() == 1,
    )
    .await;
    eventually_hang_guard(
        "the unblocked set's claim never got its owner",
        HANG_GUARD,
        || claim(&admin, "data-ok-0"),
        |c| owner_kinds(c) == ["StatefulSet"],
    )
    .await;
    assert!(
        owner_kinds(&claim(&admin, "data-blk-0").await).is_empty(),
        "the AlreadyExists error must stop the sync before the claim owners are set"
    );
}

fn set_path(name: &str) -> String {
    format!("/apis/apps/v1/namespaces/{NS}/statefulsets/{name}")
}

async fn create_set(admin: &Admin, name: &str, spec: Value) -> Value {
    let mut body = json!({"apiVersion": "apps/v1", "kind": "StatefulSet",
        "metadata": {"name": name},
        "spec": {"serviceName": "svc", "replicas": 3,
            "selector": {"matchLabels": {"app": name}},
            "template": {"metadata": {"labels": {"app": name}},
                "spec": {"containers": [{"name": "c", "image": "pause:1"}]}}}});
    for (k, v) in spec.as_object().unwrap() {
        body["spec"][k] = v.clone();
    }
    must(
        admin,
        Method::POST,
        &format!("/apis/apps/v1/namespaces/{NS}/statefulsets"),
        Some(body),
        JSON,
    )
    .await
}

async fn get_set(admin: &Admin, name: &str) -> Value {
    must(admin, Method::GET, &set_path(name), None, JSON).await
}

async fn patch_set(admin: &Admin, name: &str, patch: Value) {
    must(admin, Method::PATCH, &set_path(name), Some(patch), MERGE).await;
}

async fn pods_of(admin: &Admin, name: &str) -> Vec<Value> {
    let v = must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/pods?labelSelector=app%3D{name}"),
        None,
        JSON,
    )
    .await;
    let mut items = v["items"].as_array().cloned().unwrap_or_default();
    items.sort_by_key(|p| p["metadata"]["name"].as_str().unwrap_or("").to_owned());
    items
}

fn names(pods: &[Value]) -> Vec<&str> {
    pods.iter()
        .map(|p| p["metadata"]["name"].as_str().unwrap())
        .collect()
}

async fn pod_names(admin: &Admin, name: &str) -> Vec<String> {
    let pods = pods_of(admin, name).await;
    names(&pods).into_iter().map(str::to_owned).collect()
}

async fn make_ready(admin: &Admin, pod: &str) {
    must(
        admin,
        Method::PATCH,
        &format!("/api/v1/namespaces/{NS}/pods/{pod}/status"),
        Some(json!({"status": {"phase": "Running", "conditions": [{
            "type": "Ready", "status": "True",
            "lastTransitionTime": Timestamp::now().to_string()}]}})),
        MERGE,
    )
    .await;
}

/// Plays the kubelet: makes every live pod of the set running and ready.
async fn ready_all(admin: &Admin, name: &str) {
    for p in pods_of(admin, name).await {
        let ready = p["status"]["conditions"].as_array().is_some_and(|c| {
            c.iter()
                .any(|c| c["type"] == "Ready" && c["status"] == "True")
        });
        if p["metadata"]["deletionTimestamp"].is_null() && !ready {
            make_ready(admin, p["metadata"]["name"].as_str().unwrap()).await;
        }
    }
}

async fn revisions(admin: &Admin) -> Vec<Value> {
    must(
        admin,
        Method::GET,
        &format!("/apis/apps/v1/namespaces/{NS}/controllerrevisions"),
        None,
        JSON,
    )
    .await["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordered_ready_creates_one_pod_at_a_time_and_scales_down_from_the_top() {
    let api = Apiserver::start("sts-ordered").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(&admin, "web", json!({"replicas": 3})).await;

    let first = eventually_hang_guard(
        "web-0 never appeared",
        HANG_GUARD,
        || pod_names(&admin, "web"),
        |p| !p.is_empty(),
    )
    .await;
    assert_eq!(first, ["web-0"]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        pod_names(&admin, "web").await,
        ["web-0"],
        "OrderedReady must not create web-1 while web-0 is not ready"
    );

    let pods = pods_of(&admin, "web").await;
    let set = get_set(&admin, "web").await;
    let p = &pods[0];
    assert_eq!(p["spec"]["hostname"], "web-0");
    assert_eq!(p["spec"]["subdomain"], "svc");
    assert_eq!(
        p["metadata"]["labels"]["statefulset.kubernetes.io/pod-name"],
        "web-0"
    );
    assert_eq!(p["metadata"]["labels"]["apps.kubernetes.io/pod-index"], "0");
    assert_eq!(
        p["metadata"]["ownerReferences"][0]["uid"],
        set["metadata"]["uid"]
    );

    eventually_hang_guard(
        "the set never became fully ready",
        HANG_GUARD,
        || async {
            ready_all(&admin, "web").await;
            get_set(&admin, "web").await
        },
        |s| {
            s["status"]["readyReplicas"] == 3
                && s["status"]["currentRevision"] == s["status"]["updateRevision"]
        },
    )
    .await;
    let set = get_set(&admin, "web").await;
    assert_eq!(set["status"]["replicas"], 3);
    assert_eq!(set["status"]["updatedReplicas"], 3);
    assert_eq!(set["status"]["availableReplicas"], 3);
    assert_eq!(
        set["status"]["observedGeneration"],
        set["metadata"]["generation"]
    );
    let rev = set["status"]["updateRevision"].as_str().unwrap();
    for p in pods_of(&admin, "web").await {
        assert_eq!(
            p["metadata"]["labels"][REVISION_LABEL], rev,
            "pods carry the name of the revision they were made from"
        );
    }
    let revs = revisions(&admin).await;
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0]["metadata"]["name"], rev);
    assert_eq!(
        revs[0]["data"]["spec"]["template"]["spec"]["containers"][0]["resources"],
        json!({}),
        "the revision byte-matches Go's marshalling of the template"
    );

    patch_set(&admin, "web", json!({"spec": {"replicas": 1}})).await;
    let left = eventually_hang_guard(
        "scale down never finished",
        HANG_GUARD,
        || pod_names(&admin, "web"),
        |p| p.len() == 1,
    )
    .await;
    assert_eq!(
        left,
        ["web-0"],
        "scale down removes the highest ordinals and keeps web-0"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_creates_every_pod_without_waiting_for_readiness() {
    let api = Apiserver::start("sts-parallel").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "par",
        json!({"replicas": 4, "podManagementPolicy": "Parallel"}),
    )
    .await;
    let all = eventually_hang_guard(
        "pods never appeared",
        HANG_GUARD,
        || pod_names(&admin, "par"),
        |p| p.len() == 4,
    )
    .await;
    assert_eq!(all, ["par-0", "par-1", "par-2", "par-3"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ordinals_start_shifts_the_names_and_the_pod_index() {
    let api = Apiserver::start("sts-ordinals").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "off",
        json!({"replicas": 2, "podManagementPolicy": "Parallel", "ordinals": {"start": 5}}),
    )
    .await;
    let pods = eventually_hang_guard(
        "pods never appeared",
        HANG_GUARD,
        || pods_of(&admin, "off"),
        |p| p.len() == 2,
    )
    .await;
    assert_eq!(names(&pods), ["off-5", "off-6"]);
    assert_eq!(
        pods[0]["metadata"]["labels"]["apps.kubernetes.io/pod-index"],
        "5"
    );
}

fn data_claim() -> Value {
    json!([{"metadata": {"name": "data"},
        "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}}])
}

async fn claim(admin: &Admin, name: &str) -> Value {
    must(
        admin,
        Method::GET,
        &format!("/api/v1/namespaces/{NS}/persistentvolumeclaims/{name}"),
        None,
        JSON,
    )
    .await
}

fn owner_kinds(c: &Value) -> Vec<String> {
    c["metadata"]["ownerReferences"]
        .as_array()
        .map(|r| {
            r.iter()
                .map(|r| r["kind"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// A claim cached after the sync that created its pod gets its owner only if a claim event
/// requeues the set: no pod event follows a settled set, and a set deleted before the owner is
/// set leaks a WhenDeleted=Delete claim.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_that_loses_its_owner_is_re_owned_without_any_pod_event() {
    let api = Apiserver::start("sts-claim-event").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "solo",
        json!({"replicas": 1, "podManagementPolicy": "Parallel",
            "volumeClaimTemplates": data_claim(),
            "persistentVolumeClaimRetentionPolicy": {"whenScaled": "Retain", "whenDeleted": "Delete"}}),
    )
    .await;
    eventually_hang_guard(
        "pod never appeared",
        HANG_GUARD,
        || pod_names(&admin, "solo"),
        |p| p.len() == 1,
    )
    .await;
    eventually_hang_guard(
        "the claim never got its owner",
        HANG_GUARD,
        || claim(&admin, "data-solo-0"),
        |c| owner_kinds(c) == ["StatefulSet"],
    )
    .await;
    must(
        &admin,
        Method::PATCH,
        &format!("/api/v1/namespaces/{NS}/persistentvolumeclaims/data-solo-0"),
        Some(json!({"metadata": {"ownerReferences": null}})),
        MERGE,
    )
    .await;
    eventually_hang_guard("a claim event must requeue the set so the owner is restored; otherwise deleting the set leaks the claim", HANG_GUARD,
        || claim(&admin, "data-solo-0"),
        |c| owner_kinds(c) == ["StatefulSet"],
    )
    .await;
}

const OWN_IDENTITY: &[&str] = &["--use-service-account-credentials"];

async fn solo_set_with_owned_claim(admin: &Admin) {
    create_set(
        admin,
        "solo",
        json!({"replicas": 1, "podManagementPolicy": "Parallel",
            "volumeClaimTemplates": data_claim(),
            "persistentVolumeClaimRetentionPolicy": {"whenScaled": "Retain", "whenDeleted": "Delete"}}),
    )
    .await;
    eventually_hang_guard(
        "pod never appeared",
        HANG_GUARD,
        || pod_names(admin, "solo"),
        |p| p.len() == 1,
    )
    .await;
    eventually_hang_guard(
        "the claim never got its owner",
        HANG_GUARD,
        || claim(admin, "data-solo-0"),
        |c| owner_kinds(c) == ["StatefulSet"],
    )
    .await;
}

/// The role grants update on persistentvolumeclaims, not patch; under the controller's own
/// identity any other verb is a 403 and the claim is never wired to its owner, leaking it when
/// the set is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn own_identity_sets_claim_owners_with_update() {
    let api = Apiserver::start("sts-claim-sa").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, CONTROLLERS, OWN_IDENTITY);
    solo_set_with_owned_claim(&admin).await;
}

/// A writer racing the controller makes its PUT answer 409; the sync must retry on fresh state,
/// restoring the owner without overwriting the writer's label.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claim_owner_update_conflicts_are_retried_without_losing_the_concurrent_write() {
    let api = Apiserver::start("sts-claim-conflict").await;
    let admin = api.admin();
    let _kcm = Kcm::start_with(&api, CONTROLLERS, OWN_IDENTITY);
    solo_set_with_owned_claim(&admin).await;
    let path = format!("/api/v1/namespaces/{NS}/persistentvolumeclaims/data-solo-0");
    must(
        &admin,
        Method::PATCH,
        &path,
        Some(json!({"metadata": {"ownerReferences": null}})),
        MERGE,
    )
    .await;
    for i in 0..40 {
        must(
            &admin,
            Method::PATCH,
            &path,
            Some(json!({"metadata": {"labels": {"gen": i.to_string()}}})),
            MERGE,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let c = eventually_hang_guard(
        "conflicting updates were not retried; the owner was never restored",
        HANG_GUARD,
        || claim(&admin, "data-solo-0"),
        |c| owner_kinds(c) == ["StatefulSet"],
    )
    .await;
    assert_eq!(
        c["metadata"]["labels"]["gen"], "39",
        "the controller's update overwrote a newer concurrent write"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claims_are_created_per_pod_and_owned_as_the_retention_policy_says() {
    let api = Apiserver::start("sts-pvc").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "db",
        json!({"replicas": 2, "podManagementPolicy": "Parallel",
            "volumeClaimTemplates": data_claim(),
            "persistentVolumeClaimRetentionPolicy": {"whenScaled": "Delete", "whenDeleted": "Delete"}}),
    )
    .await;
    eventually_hang_guard(
        "pods never appeared",
        HANG_GUARD,
        || pod_names(&admin, "db"),
        |p| p.len() == 2,
    )
    .await;
    let pods = pods_of(&admin, "db").await;
    assert_eq!(
        pods[1]["spec"]["volumes"][0]["persistentVolumeClaim"]["claimName"],
        "data-db-1"
    );
    let set = get_set(&admin, "db").await;
    for pod in ["data-db-0", "data-db-1"] {
        let c = eventually_hang_guard(
            "the claim never got its owner",
            HANG_GUARD,
            || claim(&admin, pod),
            |c| owner_kinds(c) == ["StatefulSet"],
        )
        .await;
        assert_eq!(
            c["metadata"]["labels"]["app"], "db",
            "claims carry the selector labels"
        );
        assert_eq!(
            c["metadata"]["ownerReferences"][0]["uid"],
            set["metadata"]["uid"]
        );
    }

    patch_set(&admin, "db", json!({"spec": {"replicas": 1}})).await;
    eventually_hang_guard(
        "scale down never finished",
        HANG_GUARD,
        || pod_names(&admin, "db"),
        |p| p.len() == 1,
    )
    .await;
    let c = eventually_hang_guard(
        "a scaled-down pod's claim must pass to the pod so deleting the pod collects it",
        HANG_GUARD,
        || claim(&admin, "data-db-1"),
        |c| owner_kinds(c) == ["Pod"],
    )
    .await;
    assert_eq!(c["metadata"]["ownerReferences"][0]["name"], "db-1");
    assert_eq!(
        owner_kinds(&claim(&admin, "data-db-0").await),
        ["StatefulSet"],
        "a live pod's claim stays with the set"
    );

    patch_set(
        &admin,
        "db",
        json!({"spec": {"persistentVolumeClaimRetentionPolicy": {"whenScaled": "Retain", "whenDeleted": "Retain"}}}),
    )
    .await;
    eventually_hang_guard(
        "switching to Retain must remove every owner so nothing is garbage collected",
        HANG_GUARD,
        || claim(&admin, "data-db-0"),
        |c| owner_kinds(c).is_empty(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rolling_update_replaces_pods_from_the_top_and_leaves_those_below_the_partition() {
    let api = Apiserver::start("sts-rolling").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "roll",
        json!({"replicas": 3, "podManagementPolicy": "Parallel",
            "updateStrategy": {"type": "RollingUpdate", "rollingUpdate": {"partition": 2}}}),
    )
    .await;
    eventually_hang_guard(
        "initial rollout",
        HANG_GUARD,
        || async {
            ready_all(&admin, "roll").await;
            get_set(&admin, "roll").await
        },
        |s| s["status"]["readyReplicas"] == 3,
    )
    .await;
    let old = get_set(&admin, "roll").await["status"]["updateRevision"].clone();

    patch_set(
        &admin,
        "roll",
        json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": "pause:2"}]}}}}),
    )
    .await;
    let set = eventually_hang_guard(
        "the update never finished below the partition's limit",
        HANG_GUARD,
        || async {
            ready_all(&admin, "roll").await;
            get_set(&admin, "roll").await
        },
        |s| s["status"]["updatedReplicas"] == 1 && s["status"]["readyReplicas"] == 3,
    )
    .await;
    assert_ne!(set["status"]["updateRevision"], old);
    assert_eq!(
        set["status"]["currentRevision"], old,
        "the update is incomplete under a partition, so current stays on the old revision"
    );
    let pods = pods_of(&admin, "roll").await;
    let image = |i: usize| {
        pods[i]["spec"]["containers"][0]["image"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        (image(0), image(1), image(2)),
        ("pause:1".into(), "pause:1".into(), "pause:2".into())
    );

    patch_set(
        &admin,
        "roll",
        json!({"spec": {"updateStrategy": {"rollingUpdate": {"partition": 0}}}}),
    )
    .await;
    let done = eventually_hang_guard(
        "lowering the partition never rolled the rest",
        HANG_GUARD,
        || async {
            ready_all(&admin, "roll").await;
            get_set(&admin, "roll").await
        },
        |s| {
            s["status"]["updatedReplicas"] == 3
                && s["status"]["readyReplicas"] == 3
                && s["status"]["currentRevision"] == s["status"]["updateRevision"]
        },
    )
    .await;
    assert_eq!(done["status"]["currentReplicas"], 3);
    assert_eq!(
        revisions(&admin).await.len(),
        2,
        "both templates stay recorded for rollback"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_delete_leaves_old_pods_until_they_are_deleted_and_then_recreates_them_updated() {
    let api = Apiserver::start("sts-ondelete").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "od",
        json!({"replicas": 2, "podManagementPolicy": "Parallel", "updateStrategy": {"type": "OnDelete"}}),
    )
    .await;
    eventually_hang_guard(
        "initial rollout",
        HANG_GUARD,
        || async {
            ready_all(&admin, "od").await;
            get_set(&admin, "od").await
        },
        |s| s["status"]["readyReplicas"] == 2,
    )
    .await;
    patch_set(
        &admin,
        "od",
        json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": "pause:2"}]}}}}),
    )
    .await;
    let set = eventually_hang_guard(
        "the new revision never recorded",
        HANG_GUARD,
        || get_set(&admin, "od"),
        |s| s["status"]["updateRevision"] != s["status"]["currentRevision"],
    )
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let pods = pods_of(&admin, "od").await;
    assert!(
        pods.iter()
            .all(|p| p["spec"]["containers"][0]["image"] == "pause:1"
                && p["metadata"]["deletionTimestamp"].is_null()),
        "OnDelete must not touch running pods"
    );
    assert_eq!(set["status"]["updatedReplicas"], 0);

    must(
        &admin,
        Method::DELETE,
        &format!("/api/v1/namespaces/{NS}/pods/od-1"),
        None,
        JSON,
    )
    .await;
    let pods = eventually_hang_guard(
        "od-1 never came back updated",
        HANG_GUARD,
        || pods_of(&admin, "od"),
        |p| {
            p.iter().any(|p| {
                p["metadata"]["name"] == "od-1" && p["spec"]["containers"][0]["image"] == "pause:2"
            })
        },
    )
    .await;
    assert_eq!(pods[0]["spec"]["containers"][0]["image"], "pause:1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revision_history_limit_trims_old_revisions_but_never_one_a_pod_uses() {
    let api = Apiserver::start("sts-history").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "hist",
        json!({"replicas": 1, "revisionHistoryLimit": 1, "updateStrategy": {"type": "OnDelete"}}),
    )
    .await;
    eventually_hang_guard(
        "initial rollout",
        HANG_GUARD,
        || async {
            ready_all(&admin, "hist").await;
            get_set(&admin, "hist").await
        },
        |s| s["status"]["readyReplicas"] == 1,
    )
    .await;
    for image in ["pause:2", "pause:3", "pause:4"] {
        let seen = get_set(&admin, "hist").await["status"]["updateRevision"].clone();
        patch_set(
            &admin,
            "hist",
            json!({"spec": {"template": {"spec": {"containers": [{"name": "c", "image": image}]}}}}),
        )
        .await;
        eventually_hang_guard(
            "a new revision per template",
            HANG_GUARD,
            || get_set(&admin, "hist"),
            |s| s["status"]["updateRevision"] != seen,
        )
        .await;
    }
    let revs = eventually_hang_guard(
        "history never trimmed",
        HANG_GUARD,
        || revisions(&admin),
        |r| r.len() == 3,
    )
    .await;
    let set = get_set(&admin, "hist").await;
    let live: Vec<_> = revs.iter().map(|r| r["metadata"]["name"].clone()).collect();
    assert!(
        live.contains(&set["status"]["currentRevision"])
            && live.contains(&set["status"]["updateRevision"]),
        "the current and update revisions are never trimmed: {live:?}"
    );
}

/// Sum of `apiserver_request_total` over the lines holding every fragment.
async fn requests(admin: &Admin, fragments: &[&str]) -> i64 {
    let (st, body) = admin
        .0
        .request(Method::GET, "/metrics", None)
        .await
        .unwrap();
    assert!(st.is_success(), "{st}");
    body.lines()
        .filter(|l| l.starts_with("apiserver_request_total{"))
        .filter(|l| fragments.iter().all(|f| l.contains(f)))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum::<f64>() as i64
}

/// A Parallel burst larger than the apiserver's per-controller write seats used to be answered
/// with 429s: every rejection aborted the slow start and the next sync replayed the burst, so a
/// 2000-pod set cost 4x the requests of upstream. Status is written with one request, not a
/// read followed by a write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parallel_burst_costs_one_create_per_pod_and_no_rejected_or_read_back_requests() {
    const N: usize = 100;
    let api = Apiserver::start("sts-burst").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, CONTROLLERS);
    create_set(
        &admin,
        "burst",
        json!({"replicas": N, "podManagementPolicy": "Parallel"}),
    )
    .await;
    eventually_hang_guard(
        "status never counted every pod",
        HANG_GUARD,
        || async { get_set(&admin, "burst").await["status"]["replicas"].as_i64() },
        |r| *r == Some(N as i64),
    )
    .await;
    let rejected = requests(&admin, &["code=\"429\""]).await;
    assert_eq!(
        rejected, 0,
        "a rejected create aborts the burst and replays it"
    );
    let creates = requests(
        &admin,
        &["statefulset-controller", "verb=\"create\"", "code=\"201\""],
    )
    .await;
    assert_eq!(
        creates,
        N as i64 + 1,
        "one create per pod plus the set's one ControllerRevision"
    );
    let reads = requests(
        &admin,
        &[
            "resource=\"statefulsets\"",
            "verb=\"get\"",
            "statefulset-controller",
        ],
    )
    .await;
    assert_eq!(reads, 0, "a status write must not first read the set back");
}
