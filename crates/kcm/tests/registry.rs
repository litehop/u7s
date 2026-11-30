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
    a.wait_synced().await;
    b.wait_synced().await;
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
