//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. The collector deletes
//! data, so what matters is both that it removes what lost its owner and that it removes nothing
//! else, whatever a tenant writes into an ownerReference.

mod common;

use common::*;
use hyper::Method;
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::garbage_collector::NAME;

const WITHIN: Duration = Duration::from_secs(40);
const MERGE: &str = "application/merge-patch+json";

async fn collector_running(api: &Apiserver) -> Kcm {
    let kcm = Kcm::start_logged(api, &[NAME]);
    eventually_true("collector started", Duration::from_secs(60), async || {
        kcm.log().contains("garbage-collector-controller started")
    })
    .await;
    kcm
}

async fn send(
    admin: &Admin,
    method: Method,
    path: &str,
    body: Option<Value>,
    ct: &str,
) -> (u16, Value) {
    let (st, b) = admin
        .0
        .request_with_content_type(method, path, body.map(|b| b.to_string()), ct)
        .await
        .unwrap();
    (st.as_u16(), serde_json::from_str(&b).unwrap_or(Value::Null))
}

fn cms(ns: &str) -> String {
    format!("/api/v1/namespaces/{ns}/configmaps")
}

async fn create_cm(
    admin: &Admin,
    ns: &str,
    name: &str,
    owner: Option<Value>,
    finalizers: &[&str],
) -> String {
    let mut m = json!({"name": name, "finalizers": finalizers});
    if let Some(o) = owner {
        m["ownerReferences"] = json!([o]);
    }
    let (st, b) = send(
        admin,
        Method::POST,
        &cms(ns),
        Some(json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": m})),
        "application/json",
    )
    .await;
    assert_eq!(st, 201, "{b}");
    b["metadata"]["uid"].as_str().unwrap().to_owned()
}

fn owner_ref(name: &str, uid: &str, block: bool) -> Value {
    json!({"apiVersion": "v1", "kind": "ConfigMap", "name": name, "uid": uid,
        "blockOwnerDeletion": block})
}

async fn get(admin: &Admin, ns: &str, name: &str) -> Option<Value> {
    let (st, b) = send(
        admin,
        Method::GET,
        &format!("{}/{name}", cms(ns)),
        None,
        "application/json",
    )
    .await;
    (st == 200).then_some(b)
}

async fn delete(admin: &Admin, ns: &str, name: &str, policy: &str) {
    let (st, b) = send(
        admin,
        Method::DELETE,
        &format!("{}/{name}", cms(ns)),
        Some(json!({"propagationPolicy": policy})),
        "application/json",
    )
    .await;
    assert!(st < 300, "{b}");
}

async fn gone(admin: &Admin, ns: &str, name: &str) {
    eventually_true(&format!("{ns}/{name} deleted"), WITHIN, async || {
        get(admin, ns, name).await.is_none()
    })
    .await;
}

/// Long enough for several collector passes: used to show something did NOT happen.
async fn settle() {
    tokio::time::sleep(Duration::from_secs(6)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn background_delete_of_an_owner_removes_its_dependent() {
    let api = Apiserver::start("gc-background").await;
    let admin = api.admin();
    let _kcm = collector_running(&api).await;
    let uid = create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "default",
        "dep",
        Some(owner_ref("owner", &uid, false)),
        &[],
    )
    .await;
    settle().await;
    assert!(
        get(&admin, "default", "dep").await.is_some(),
        "a dependent of a live owner must be left alone"
    );
    delete(&admin, "default", "owner", "Background").await;
    gone(&admin, "default", "dep").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orphan_delete_keeps_the_dependent_and_strips_the_reference() {
    let api = Apiserver::start("gc-orphan").await;
    let admin = api.admin();
    let _kcm = collector_running(&api).await;
    let uid = create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "default",
        "dep",
        Some(owner_ref("owner", &uid, false)),
        &[],
    )
    .await;
    settle().await;
    delete(&admin, "default", "owner", "Orphan").await;
    gone(&admin, "default", "owner").await;
    settle().await;
    let dep = get(&admin, "default", "dep")
        .await
        .expect("an orphaned dependent must survive its owner");
    assert!(
        dep["metadata"]["ownerReferences"].as_array().is_none_or(|r| r.is_empty()),
        "the reference must be gone, or the dependent is collected as soon as the collector next looks: {dep}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn foreground_delete_waits_for_the_blocking_dependent() {
    let api = Apiserver::start("gc-foreground").await;
    let admin = api.admin();
    let _kcm = collector_running(&api).await;
    let uid = create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "default",
        "dep",
        Some(owner_ref("owner", &uid, true)),
        &["example.com/hold"],
    )
    .await;
    settle().await;
    delete(&admin, "default", "owner", "Foreground").await;
    settle().await;
    assert!(
        get(&admin, "default", "owner").await.is_some(),
        "the owner must stay while a blocking dependent is held by a finalizer"
    );
    send(
        &admin,
        Method::PATCH,
        &format!("{}/dep", cms("default")),
        Some(json!({"metadata": {"finalizers": null}})),
        MERGE,
    )
    .await;
    gone(&admin, "default", "dep").await;
    gone(&admin, "default", "owner").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reference_naming_the_right_uid_under_another_name_is_confirmed_absent_and_collected() {
    let api = Apiserver::start("gc-forged-name").await;
    let admin = api.admin();
    let _kcm = collector_running(&api).await;
    let uid = create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "default",
        "forged",
        Some(owner_ref("not-owner", &uid, true)),
        &[],
    )
    .await;
    gone(&admin, "default", "forged").await;
    assert!(
        get(&admin, "default", "owner").await.is_some(),
        "the real owner is untouched by a forged reference"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reference_with_the_right_name_but_another_uid_is_collected_by_the_uid_check() {
    let api = Apiserver::start("gc-recreated").await;
    let admin = api.admin();
    let _kcm = collector_running(&api).await;
    create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "default",
        "stale",
        Some(owner_ref(
            "owner",
            "00000000-0000-0000-0000-00000000dead",
            false,
        )),
        &[],
    )
    .await;
    gone(&admin, "default", "stale").await;
    assert!(get(&admin, "default", "owner").await.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_patch_naming_another_uid_is_rejected_so_a_recreated_object_is_never_rewritten() {
    let api = Apiserver::start("gc-patch-uid").await;
    let admin = api.admin();
    let uid = create_cm(
        &admin,
        "default",
        "victim",
        Some(owner_ref("o", "u", true)),
        &[],
    )
    .await;
    let path = format!("{}/victim", cms("default"));
    let (st, b) = send(
        &admin,
        Method::PATCH,
        &path,
        Some(json!({"metadata": {"uid": "00000000-0000-0000-0000-00000000dead", "ownerReferences": []}})),
        MERGE,
    )
    .await;
    assert!(matches!(st, 409 | 422), "{st} {b}");
    let live = get(&admin, "default", "victim").await.unwrap();
    assert_eq!(
        live["metadata"]["ownerReferences"].as_array().map(Vec::len),
        Some(1),
        "the collector's reference rewrite relies on the uid precondition; without it a patch \
         computed for a deleted object would strip a recreated one"
    );
    let (st, b) = send(
        &admin,
        Method::PATCH,
        &path,
        Some(json!({"metadata": {"uid": uid, "ownerReferences": []}})),
        MERGE,
    )
    .await;
    assert_eq!(st, 200, "{b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dependent_in_another_namespace_cannot_pin_the_owners_foreground_delete() {
    let api = Apiserver::start("gc-cross-namespace").await;
    let admin = api.admin();
    admin.create_namespace("attacker").await;
    let _kcm = collector_running(&api).await;
    let uid = create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "attacker",
        "pin",
        Some(owner_ref("owner", &uid, true)),
        &["example.com/hold"],
    )
    .await;
    settle().await;
    delete(&admin, "default", "owner", "Foreground").await;
    gone(&admin, "default", "owner").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmanaged_object_the_user_foreground_deletes_is_finalized_not_left_hanging() {
    let api = Apiserver::start("gc-unmanaged-foreground").await;
    let admin = api.admin();
    let _kcm = collector_running(&api).await;
    let refs: Vec<Value> = (0..65)
        .map(|i| owner_ref(&format!("absent{i}"), &format!("uid-absent-{i}"), false))
        .collect();
    let (st, b) = send(
        &admin,
        Method::POST,
        &cms("default"),
        Some(json!({"apiVersion": "v1", "kind": "ConfigMap",
            "metadata": {"name": "big", "ownerReferences": refs}})),
        "application/json",
    )
    .await;
    assert_eq!(st, 201, "{b}");
    settle().await;
    assert!(
        get(&admin, "default", "big").await.is_some(),
        "an object whose references were not all recorded must not be collected as dangling"
    );
    delete(&admin, "default", "big", "Foreground").await;
    gone(&admin, "default", "big").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn under_per_controller_credentials_monitors_watch_as_root_and_the_collector_still_collects()
{
    let api = Apiserver::start("gc-sa-credentials").await;
    let admin = api.admin();
    let kcm = Kcm::start_logged_with(&api, &[NAME], &["--use-service-account-credentials"]);
    eventually_true("collector started", Duration::from_secs(60), async || {
        kcm.log().contains("garbage-collector-controller started")
    })
    .await;
    let uid = create_cm(&admin, "default", "owner", None, &[]).await;
    create_cm(
        &admin,
        "default",
        "dep",
        Some(owner_ref("owner", &uid, false)),
        &[],
    )
    .await;
    delete(&admin, "default", "owner", "Background").await;
    gone(&admin, "default", "dep").await;
    let log = kcm.log();
    assert!(
        log.contains("monitoring /api/v1/configmaps"),
        "monitors were never started, so the 429 check below proves nothing"
    );
    assert!(
        !log.contains("monitors did not sync"),
        "monitors must sync under per-controller credentials; a throttled monitor never does"
    );
    let throttled: Vec<_> = kcm
        .log()
        .lines()
        .filter(|l| l.contains("HTTP 429"))
        .map(str::to_owned)
        .collect();
    assert!(
        throttled.is_empty(),
        "monitors watching under the collector's own identity exceed the per-identity watch cap and never sync: {throttled:#?}"
    );
}
