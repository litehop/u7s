//! The registry against a real u7s-apiserver: sharing is observed where it
//! matters, in how many LIST and WATCH requests the apiserver serves.

mod common;

use common::*;
use hyper::Method;
use serde::Deserialize;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};
use u7s_kcm::{
    informer::{Config, Event, Object},
    narrow::Meta,
    registry::Registry,
};

/// Requests the apiserver has served for configmaps with this verb.
async fn configmap_requests(admin: &Admin, verb: &str) -> i64 {
    let (st, body) = admin
        .0
        .request(Method::GET, "/metrics", None)
        .await
        .unwrap();
    assert!(st.is_success(), "{st}");
    body.lines()
        .filter(|l| {
            l.starts_with("apiserver_request_total{")
                && l.contains(&format!("verb=\"{verb}\""))
                && l.contains("resource=\"configmaps\"")
        })
        .filter_map(|l| l.rsplit(' ').next()?.parse::<f64>().ok())
        .sum::<f64>() as i64
}

async fn eventually(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..300 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controllers_on_one_resource_share_one_list_and_one_watch() {
    let api = Apiserver::start("share").await;
    let admin = api.admin();
    admin.create_cm("seed", 10).await;
    let reg = Registry::new(api.client_via(api.port));

    let (a, b) = (
        reg.informer::<Cm>(Config::new(CM_PATH)),
        reg.informer::<Cm>(Config::new(CM_PATH)),
    );
    let (seen_a, seen_b) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    for (inf, seen) in [(&a, &seen_a), (&b, &seen_b)] {
        let seen = seen.clone();
        inf.subscribe(move |ev| {
            if matches!(ev, Event::Applied { .. }) {
                seen.fetch_add(1, SeqCst);
            }
        });
    }
    a.wait_synced().await.unwrap();
    b.wait_synced().await.unwrap();
    admin.create_cm("late", 10).await;

    eventually("both controllers to see both objects", || {
        seen_a.load(SeqCst) >= 2 && seen_b.load(SeqCst) >= 2
    })
    .await;
    assert_eq!(reg.len(), 1);
    for _ in 0..50 {
        if configmap_requests(&admin, "watch").await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        configmap_requests(&admin, "watch").await,
        1,
        "each controller opening its own watch multiplies apiserver load and resident memory per resource"
    );
    assert_eq!(
        configmap_requests(&admin, "list").await,
        1,
        "each controller listing its own copy multiplies startup load and memory"
    );
}

#[derive(Deserialize)]
struct OtherShape {
    metadata: Meta,
}

impl Object for OtherShape {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_projection_of_a_cached_resource_is_refused() {
    let api = Apiserver::start("shape").await;
    let reg = Registry::new(api.client_via(api.port));
    let _first = reg.informer::<Cm>(Config::new(CM_PATH));
    let second = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        reg.informer::<OtherShape>(Config::new(CM_PATH))
    }));
    assert!(
        second.is_err(),
        "two shapes of one resource would silently run two watches and defeat the sharing"
    );
    assert_eq!(reg.len(), 1);
}

/// A metadata-only consumer deserializes `PartialObjectMetadata`, a different shape from the
/// full object. If the registry keyed both by path alone, whichever came second would panic
/// or be handed the other's cache, so the controller manager would crash at start-up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_and_metadata_only_consumers_of_one_resource_get_distinct_informers() {
    let api = Apiserver::start("meta-key").await;
    api.admin().create_cm("seed", 10).await;
    let reg = Registry::new(api.client_via(api.port));
    let full = reg.informer::<Cm>(Config::new(CM_PATH));
    let meta = reg.informer::<OtherShape>(Config {
        metadata_only: true,
        ..Config::new(CM_PATH)
    });
    assert_eq!(reg.len(), 2, "one informer per representation");
    full.wait_synced().await.unwrap();
    meta.wait_synced().await.unwrap();
    assert_eq!(
        meta.len(),
        full.len(),
        "the metadata informer lists the same objects on its own"
    );
}

/// A handler panicking while the first list is applied kills the informer before it syncs;
/// `wait_synced` must report that, or every controller would start on an empty cache and act
/// on a cluster it believes has no objects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn informer_dying_before_sync_fails_wait_synced_instead_of_starting_on_empty_cache() {
    let api = Apiserver::start("die-presync").await;
    api.admin().create_cm("boom", 10).await;
    let reg = Registry::new(api.client_via(api.port));
    let inf = reg.informer::<Cm>(Config::new(CM_PATH));
    inf.subscribe(|_| panic!("handler bug"));

    let res = tokio::time::timeout(Duration::from_secs(30), inf.wait_synced())
        .await
        .expect("wait_synced hung on a dead informer");
    assert!(
        res.is_err(),
        "wait_synced reported success for a dead informer"
    );
}

/// A handler panicking after sync freezes the cache while controllers keep running; the
/// registry must surface it so main exits and systemd restarts the process, rather than
/// the operator running on stale state indefinitely.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn informer_dying_after_sync_is_reported_so_the_process_can_exit() {
    let api = Apiserver::start("die-postsync").await;
    let admin = api.admin();
    let reg = Registry::new(api.client_via(api.port));
    let inf = reg.informer::<Cm>(Config::new(CM_PATH));
    inf.subscribe(|ev| {
        if ev.object().name() == "boom" {
            panic!("handler bug");
        }
    });
    inf.wait_synced().await.unwrap();
    admin.create_cm("boom", 10).await;

    let why = tokio::time::timeout(Duration::from_secs(30), reg.wait_informer_death())
        .await
        .expect("registry never reported the dead informer");
    assert!(why.contains("panicked"), "{why}");
}
