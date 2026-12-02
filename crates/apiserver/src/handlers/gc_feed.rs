//! u7s-only garbage-collector metadata feed: one chunked NDJSON stream carrying the identity,
//! ownerReferences and deletion state of every stored object, so a controller manager can build
//! its owner graph from a single connection instead of one metadata informer per resource type.
//!
//! The stream is list-then-watch. For every served resource type it first pages through the
//! store (`ADDED` frames), then attaches that type's store watch at the first page's revision, so
//! no write between the list and the watch is lost. `SYNCED` marks the end of the initial list for
//! the types known at connect time. Types that appear later (CRDs) are listed and attached the
//! same way, on the next resync tick, and emit `ADDED` frames after `SYNCED`.
//!
//! Frames: `{"type":"ADDED|MODIFIED|DELETED","group","resource","object":<PartialObjectMetadata>}`,
//! `{"type":"SYNCED","resourceVersion":"N"}`, and `{"type":"ERROR","object":<Status>}` followed by
//! end of stream. Because each type is listed at its own revision, a consumer must treat frames
//! as idempotent upserts and tolerate a `DELETED` for a uid it never saw.
//!
//! No object is copied into the feed's own storage: frames are projected from the bodies the
//! store already shares with its watch rings, and dropped as soon as they are written.

use std::collections::{BTreeMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::State,
    http::{header, StatusCode},
    response::Response,
};
use bytes::Bytes;
use futures_util::{stream::SelectAll, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use u7s_store::{ListOptions, Store, WatchEvent};

use crate::{
    state::{AppState, CachedDiscoveryGroup},
    types::ApiResourceList,
};

pub const PATH: &str = "/u7s/gc-feed";

const LIST_PAGE: u64 = 500;
const RESYNC_INTERVAL: Duration = Duration::from_secs(1);
const MAX_STREAM: Duration = Duration::from_secs(30 * 60);
/// The only finalizers the garbage collector acts on; others are dropped from the feed.
const GC_FINALIZERS: [&str; 2] = ["orphan", "foregroundDeletion"];

struct ResType {
    group: String,
    resource: String,
}

type TypeStream = Pin<Box<dyn Stream<Item = (Arc<ResType>, WatchEvent)> + Send>>;

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Stored {
    api_version: String,
    kind: String,
    metadata: StoredMeta,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct StoredMeta {
    name: String,
    namespace: String,
    uid: String,
    deletion_timestamp: Option<String>,
    finalizers: Vec<String>,
    owner_references: Vec<OwnerRef>,
}

#[derive(Deserialize, Serialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct OwnerRef {
    api_version: String,
    kind: String,
    name: String,
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    controller: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    block_owner_deletion: Option<bool>,
}

#[derive(Serialize)]
struct Frame<'a> {
    r#type: &'a str,
    group: &'a str,
    resource: &'a str,
    object: Object<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Object<'a> {
    api_version: &'a str,
    kind: &'a str,
    metadata: Meta<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Meta<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    namespace: &'a str,
    uid: &'a str,
    resource_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    deletion_timestamp: Option<&'a str>,
    #[serde(skip_serializing_if = "<[OwnerRef]>::is_empty")]
    owner_references: &'a [OwnerRef],
    #[serde(skip_serializing_if = "Vec::is_empty")]
    finalizers: Vec<&'a str>,
}

fn line<T: Serialize>(value: &T) -> Bytes {
    let mut buf = Vec::with_capacity(256);
    let _ = serde_json::to_writer(&mut buf, value);
    buf.push(b'\n');
    Bytes::from(buf)
}

/// Projects a stored object body onto its GC-relevant metadata. `None` for a body without a uid:
/// such an object cannot be a graph node.
fn project(event: &str, ty: &ResType, body: &[u8], revision: u64) -> Option<Bytes> {
    let stored: Stored = serde_json::from_slice(body).ok()?;
    let meta = &stored.metadata;
    if meta.uid.is_empty() {
        return None;
    }
    Some(line(&Frame {
        r#type: event,
        group: &ty.group,
        resource: &ty.resource,
        object: Object {
            api_version: &stored.api_version,
            kind: &stored.kind,
            metadata: Meta {
                name: &meta.name,
                namespace: &meta.namespace,
                uid: &meta.uid,
                resource_version: revision.to_string(),
                deletion_timestamp: meta.deletion_timestamp.as_deref(),
                owner_references: &meta.owner_references,
                finalizers: meta
                    .finalizers
                    .iter()
                    .map(String::as_str)
                    .filter(|f| GC_FINALIZERS.contains(f))
                    .collect(),
            },
        },
    }))
}

fn error_line(code: u16, reason: &str, message: &str) -> Bytes {
    line(&serde_json::json!({
        "type": "ERROR",
        "object": {
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "code": code, "reason": reason, "message": message,
        }
    }))
}

/// Resource types the feed covers: everything that can be listed, watched and deleted, as upstream's
/// garbage collector selects them, minus Events (ignored upstream as well). Keyed by store prefix,
/// which is also the type's watch shard.
fn served_types(groups: &[CachedDiscoveryGroup]) -> BTreeMap<String, Arc<ResType>> {
    let mut out = BTreeMap::new();
    let mut add = |group: &str, resource: &str, verbs: &[&str]| {
        let deletable = ["list", "watch", "delete"]
            .iter()
            .all(|need| verbs.contains(need));
        if resource == "events" || resource.contains('/') || !deletable {
            return;
        }
        let prefix = if super::discovery::STATIC_GROUPS
            .iter()
            .any(|(name, _)| *name == group)
            || group.is_empty()
        {
            crate::keys::group_list_prefix(group, resource, None)
        } else {
            super::cr::cr_list_prefix(group, resource, None)
        };
        out.entry(prefix).or_insert_with(|| {
            Arc::new(ResType {
                group: group.to_string(),
                resource: resource.to_string(),
            })
        });
    };
    for r in ApiResourceList::v1().resources {
        add("", r.name, r.verbs);
    }
    for g in groups {
        for v in &g.versions {
            for r in &v.resources {
                let verbs: Vec<&str> = r.verbs.iter().map(String::as_str).collect();
                add(&g.name, &r.resource, &verbs);
            }
        }
    }
    out
}

pub async fn gc_feed<S: Store>(State(state): State<AppState<S>>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::TRANSFER_ENCODING, "chunked")
        .body(Body::from_stream(feed_stream(state)))
        .expect("response builder never fails with these headers")
}

fn feed_stream<S: Store>(
    state: AppState<S>,
) -> impl Stream<Item = Result<Bytes, axum::BoxError>> + Send {
    async_stream::stream! {
        let store = Arc::clone(&state.store);
        let mut streams: SelectAll<TypeStream> = SelectAll::new();
        let mut active: HashSet<String> = HashSet::new();
        let mut seen_groups: Option<Arc<Vec<CachedDiscoveryGroup>>> = None;
        let mut synced = false;
        let mut tick = tokio::time::interval(RESYNC_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let max_duration = tokio::time::sleep(MAX_STREAM);
        tokio::pin!(max_duration);

        loop {
            let groups = super::discovery::cached_core_and_crd_groups(&state).await;
            if seen_groups.as_ref().is_none_or(|g| !Arc::ptr_eq(g, &groups)) {
                let wanted = served_types(&groups);
                active.retain(|prefix| wanted.contains_key(prefix));
                for (prefix, ty) in wanted {
                    if active.contains(&prefix) {
                        continue;
                    }
                    let mut continue_key: Option<String> = None;
                    let mut watch_from: Option<u64> = None;
                    loop {
                        let page = store
                            .list(
                                prefix.clone(),
                                ListOptions {
                                    limit: Some(LIST_PAGE),
                                    continue_key: continue_key.take(),
                                    ..Default::default()
                                },
                            )
                            .await;
                        let page = match page {
                            Ok(page) => page,
                            Err(e) => {
                                yield Ok(error_line(500, "InternalError", &e.to_string()));
                                return;
                            }
                        };
                        watch_from.get_or_insert(page.revision);
                        for obj in &page.items {
                            if let Some(frame) = project("ADDED", &ty, &obj.value, obj.revision) {
                                yield Ok(frame);
                            }
                        }
                        match page.continue_key {
                            Some(key) => continue_key = Some(key),
                            None => break,
                        }
                    }
                    match store.watch(&prefix, watch_from.unwrap_or(0)).await {
                        Ok(events) => {
                            let ty = Arc::clone(&ty);
                            streams.push(Box::pin(events.map(move |ev| (Arc::clone(&ty), ev))));
                        }
                        Err(e) => {
                            yield Ok(error_line(500, "InternalError", &e.to_string()));
                            return;
                        }
                    }
                    active.insert(prefix);
                }
                seen_groups = Some(groups);
            }
            if !synced {
                synced = true;
                yield Ok(line(&serde_json::json!({
                    "type": "SYNCED",
                    "resourceVersion": store.current_revision().to_string(),
                })));
            }

            loop {
                tokio::select! {
                    Some((ty, event)) = streams.next() => match event {
                        WatchEvent::Added(obj) => {
                            if let Some(frame) = project("ADDED", &ty, &obj.value, obj.revision) {
                                yield Ok(frame);
                            }
                        }
                        WatchEvent::Modified(obj) => {
                            if let Some(frame) = project("MODIFIED", &ty, &obj.value, obj.revision) {
                                yield Ok(frame);
                            }
                        }
                        // A tombstone aged out of the deletion log has no body; the store follows
                        // it with Compacted, which ends this stream.
                        WatchEvent::Deleted { revision, body: Some(body), .. } => {
                            if let Some(frame) = project("DELETED", &ty, &body, revision) {
                                yield Ok(frame);
                            }
                        }
                        WatchEvent::Deleted { body: None, .. } | WatchEvent::Bookmark { .. } => {}
                        WatchEvent::Compacted { horizon, .. } => {
                            yield Ok(error_line(
                                410,
                                "Expired",
                                &format!("too old resource version: feed fell behind retained history (horizon {horizon}); relist"),
                            ));
                            return;
                        }
                    },
                    _ = tick.tick() => break,
                    _ = &mut max_duration => return,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::test_support::{install_crd, make_state};
    use crate::keys;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tokio::time::timeout;

    struct Feed {
        body: axum::body::BodyDataStream,
    }

    impl Feed {
        async fn open(state: &crate::state::AppState) -> Feed {
            let resp = gc_feed(State(state.clone())).await;
            Feed {
                body: resp.into_body().into_data_stream(),
            }
        }

        async fn next(&mut self) -> Option<Value> {
            let chunk = timeout(Duration::from_secs(10), self.body.next())
                .await
                .expect("feed went silent for 10s")?
                .expect("body error");
            let text = std::str::from_utf8(&chunk).unwrap();
            assert_eq!(text.matches('\n').count(), 1, "one frame per line: {text}");
            Some(serde_json::from_str(text).unwrap())
        }

        async fn until_synced(&mut self) -> Vec<Value> {
            let mut frames = Vec::new();
            loop {
                let f = self.next().await.expect("feed ended before SYNCED");
                if f["type"] == "SYNCED" {
                    return frames;
                }
                frames.push(f);
            }
        }

        async fn next_matching(&mut self, uid: &str) -> Value {
            loop {
                let f = self.next().await.expect("feed ended while waiting");
                if f["object"]["metadata"]["uid"] == uid {
                    return f;
                }
            }
        }
    }

    async fn put(state: &crate::state::AppState, key: &str, body: Value) {
        use u7s_store::Store as _;
        state
            .store
            .put(key, Bytes::from(body.to_string()), None)
            .await
            .unwrap();
    }

    fn configmap(name: &str, uid: &str, extra: Value) -> Value {
        let mut obj = json!({
            "apiVersion": "v1", "kind": "ConfigMap",
            "metadata": { "name": name, "namespace": "default", "uid": uid },
            "data": { "password": "hunter2" }
        });
        for (k, v) in extra.as_object().unwrap() {
            obj["metadata"][k] = v.clone();
        }
        obj
    }

    fn owner(uid: &str) -> Value {
        json!([{
            "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "rs", "uid": uid,
            "controller": true, "blockOwnerDeletion": true
        }])
    }

    fn by_uid<'a>(frames: &'a [Value], uid: &str) -> &'a Value {
        frames
            .iter()
            .find(|f| f["object"]["metadata"]["uid"] == uid)
            .unwrap_or_else(|| panic!("no frame for uid {uid}"))
    }

    // The collector decides what to delete from these fields alone; a list that dropped the
    // owner edge's controller/blockOwnerDeletion flags or the deletion state would make it
    // delete too early (ignoring a blocking owner) or never (not seeing foreground deletion).
    #[tokio::test]
    async fn list_carries_owner_references_and_deletion_state_and_nothing_else() {
        let state = make_state();
        put(
            &state,
            &keys::object_key("configmaps", "default", "child"),
            configmap(
                "child",
                "uid-child",
                json!({
                    "ownerReferences": owner("uid-owner"),
                    "deletionTimestamp": "2026-12-02T10:00:00Z",
                    "finalizers": ["foregroundDeletion", "orphan", "example.com/keep"]
                }),
            ),
        )
        .await;
        put(
            &state,
            &keys::cluster_object_key("namespaces", "extra"),
            json!({"apiVersion": "v1", "kind": "Namespace",
                   "metadata": {"name": "extra", "uid": "uid-ns"}}),
        )
        .await;
        put(
            &state,
            &keys::object_key("events", "default", "ev"),
            json!({"apiVersion": "v1", "kind": "Event",
                   "metadata": {"name": "ev", "namespace": "default", "uid": "uid-event"}}),
        )
        .await;

        let mut feed = Feed::open(&state).await;
        let frames = feed.until_synced().await;

        let child = by_uid(&frames, "uid-child");
        assert_eq!(child["type"], "ADDED");
        assert_eq!(child["resource"], "configmaps");
        assert_eq!(child["group"], "");
        let obj = &child["object"];
        assert_eq!(obj["apiVersion"], "v1");
        assert_eq!(obj["kind"], "ConfigMap");
        let meta = &obj["metadata"];
        assert_eq!(meta["namespace"], "default");
        assert_eq!(meta["name"], "child");
        assert_eq!(meta["deletionTimestamp"], "2026-12-02T10:00:00Z");
        assert_eq!(
            meta["finalizers"],
            json!(["foregroundDeletion", "orphan"]),
            "only the finalizers the collector acts on are exposed"
        );
        assert_eq!(meta["ownerReferences"][0]["uid"], "uid-owner");
        assert_eq!(meta["ownerReferences"][0]["controller"], true);
        assert_eq!(meta["ownerReferences"][0]["blockOwnerDeletion"], true);
        assert!(
            !child.to_string().contains("hunter2"),
            "the feed spans every kind including Secrets: object content must never leave"
        );

        let ns = by_uid(&frames, "uid-ns");
        assert!(ns["object"]["metadata"].get("namespace").is_none());
        assert!(
            !frames
                .iter()
                .any(|f| f["object"]["metadata"]["uid"] == "uid-event"),
            "Events are excluded as in upstream's collector"
        );
    }

    // A controller-manager restart rebuilds its graph from this stream, so changes that happen
    // afterwards must reach it: a missed ownerRef change leaves a stale edge (wrongly deleting
    // or retaining a dependent), a missed deletionTimestamp stalls foreground deletion.
    #[tokio::test]
    async fn watch_delivers_owner_change_deletion_timestamp_and_delete() {
        let state = make_state();
        let key = keys::object_key("configmaps", "default", "dep");
        put(
            &state,
            &key,
            configmap("dep", "uid-dep", json!({"ownerReferences": owner("uid-a")})),
        )
        .await;

        let mut feed = Feed::open(&state).await;
        feed.until_synced().await;

        put(
            &state,
            &key,
            configmap("dep", "uid-dep", json!({"ownerReferences": owner("uid-b")})),
        )
        .await;
        let f = feed.next_matching("uid-dep").await;
        assert_eq!(f["type"], "MODIFIED");
        assert_eq!(
            f["object"]["metadata"]["ownerReferences"][0]["uid"],
            "uid-b"
        );

        put(
            &state,
            &key,
            configmap(
                "dep",
                "uid-dep",
                json!({"ownerReferences": owner("uid-b"), "deletionTimestamp": "2026-12-02T11:00:00Z",
                       "finalizers": ["foregroundDeletion"]}),
            ),
        )
        .await;
        let f = feed.next_matching("uid-dep").await;
        assert_eq!(f["type"], "MODIFIED");
        assert_eq!(
            f["object"]["metadata"]["deletionTimestamp"],
            "2026-12-02T11:00:00Z"
        );
        assert_eq!(
            f["object"]["metadata"]["finalizers"],
            json!(["foregroundDeletion"])
        );

        {
            use u7s_store::Store as _;
            state.store.delete(&key, None).await.unwrap();
        }
        let f = feed.next_matching("uid-dep").await;
        assert_eq!(f["type"], "DELETED", "the graph must learn the uid is gone");
    }

    // Custom resources are owners and dependents like any other object; a collector blind to
    // them would leak every CR whose owner is deleted.
    #[tokio::test]
    async fn crd_objects_appear_whether_installed_before_or_after_connect() {
        let state = make_state();
        install_crd(
            &state,
            "early.example.com",
            "v1",
            "widgets",
            "Widget",
            "Namespaced",
            &[],
        )
        .await;
        put(
            &state,
            &format!(
                "{}w1",
                crate::handlers::cr::cr_list_prefix(
                    "early.example.com",
                    "widgets",
                    Some("default")
                )
            ),
            json!({"apiVersion": "early.example.com/v1", "kind": "Widget",
                   "metadata": {"name": "w1", "namespace": "default", "uid": "uid-w1",
                                "ownerReferences": owner("uid-o")}}),
        )
        .await;

        let mut feed = Feed::open(&state).await;
        let frames = feed.until_synced().await;
        let w1 = by_uid(&frames, "uid-w1");
        assert_eq!(w1["group"], "early.example.com");
        assert_eq!(w1["resource"], "widgets");
        assert_eq!(w1["object"]["kind"], "Widget");

        install_crd(
            &state,
            "late.example.com",
            "v1",
            "gadgets",
            "Gadget",
            "Namespaced",
            &[],
        )
        .await;
        let key = format!(
            "{}g1",
            crate::handlers::cr::cr_list_prefix("late.example.com", "gadgets", Some("default"))
        );
        put(
            &state,
            &key,
            json!({"apiVersion": "late.example.com/v1", "kind": "Gadget",
                   "metadata": {"name": "g1", "namespace": "default", "uid": "uid-g1"}}),
        )
        .await;
        let f = feed.next_matching("uid-g1").await;
        assert_eq!(f["type"], "ADDED");
        assert_eq!(f["resource"], "gadgets");

        put(
            &state,
            &key,
            json!({"apiVersion": "late.example.com/v1", "kind": "Gadget",
                   "metadata": {"name": "g1", "namespace": "default", "uid": "uid-g1",
                                "deletionTimestamp": "2026-12-02T12:00:00Z"}}),
        )
        .await;
        let f = feed.next_matching("uid-g1").await;
        assert_eq!(
            f["object"]["metadata"]["deletionTimestamp"], "2026-12-02T12:00:00Z",
            "a type that joined mid-stream must keep streaming changes, not just its initial list"
        );
    }

    // A consumer that stops reading must not make the apiserver buffer without bound: history
    // is the store's bounded ring, and falling off it is a 410 the consumer answers by relisting.
    #[tokio::test]
    async fn slow_consumer_gets_410_then_relist_sees_everything() {
        use u7s_store::Store as _;
        let state = make_state();
        let mut feed = Feed::open(&state).await;
        feed.until_synced().await;

        const WRITES: usize = 1200;
        for i in 0..WRITES {
            let key = keys::object_key("configmaps", "default", &format!("cm-{i}"));
            let body = configmap(&format!("cm-{i}"), &format!("uid-cm-{i}"), json!({}));
            state
                .store
                .put(&key, Bytes::from(body.to_string()), None)
                .await
                .unwrap();
        }

        let mut last = None;
        while let Some(f) = feed.next().await {
            last = Some(f);
        }
        let last = last.expect("feed must say why it ended");
        assert_eq!(last["type"], "ERROR");
        assert_eq!(last["object"]["code"], 410);
        assert_eq!(last["object"]["reason"], "Expired");

        let mut relist = Feed::open(&state).await;
        let frames = relist.until_synced().await;
        let listed = frames
            .iter()
            .filter(|f| {
                f["resource"] == "configmaps"
                    && f["object"]["metadata"]["uid"]
                        .as_str()
                        .is_some_and(|u| u.starts_with("uid-cm-"))
            })
            .count();
        assert_eq!(
            listed, WRITES,
            "relist must deliver the complete current state"
        );
    }

    #[tokio::test]
    async fn pages_through_types_larger_than_one_page() {
        let state = make_state();
        let n = LIST_PAGE as usize * 2 + 3;
        for i in 0..n {
            put(
                &state,
                &keys::object_key("configmaps", "default", &format!("cm-{i}")),
                configmap(&format!("cm-{i}"), &format!("uid-cm-{i}"), json!({})),
            )
            .await;
        }
        let mut feed = Feed::open(&state).await;
        let frames = feed.until_synced().await;
        let uids: Vec<&str> = frames
            .iter()
            .filter_map(|f| f["object"]["metadata"]["uid"].as_str())
            .filter(|u| u.starts_with("uid-cm-"))
            .collect();
        let distinct: HashSet<&str> = uids.iter().copied().collect();
        assert_eq!(uids.len(), n, "no object may be delivered twice or skipped");
        assert_eq!(
            distinct.len(),
            n,
            "continue key must advance past each page"
        );
    }

    #[test]
    fn project_skips_bodies_without_uid() {
        let ty = ResType {
            group: String::new(),
            resource: "configmaps".into(),
        };
        assert!(project("ADDED", &ty, br#"{"metadata":{"name":"x"}}"#, 1).is_none());
    }

    // Measurement, not a gate: `cargo test -p u7s-apiserver gc_feed_write_to_frame_latency -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "measurement"]
    async fn gc_feed_write_to_frame_latency() {
        let state = make_state();
        let mut feed = Feed::open(&state).await;
        feed.until_synced().await;
        let mut micros = Vec::new();
        for i in 0..500 {
            let uid = format!("uid-lat-{i}");
            let body = configmap(&format!("lat-{i}"), &uid, json!({}));
            let started = std::time::Instant::now();
            put(
                &state,
                &keys::object_key("configmaps", "default", &format!("lat-{i}")),
                body,
            )
            .await;
            feed.next_matching(&uid).await;
            micros.push(started.elapsed().as_micros());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        micros.sort_unstable();
        eprintln!(
            "write->frame over {} writes: p50 {} us, p99 {} us, max {} us",
            micros.len(),
            micros[micros.len() / 2],
            micros[micros.len() * 99 / 100],
            micros[micros.len() - 1]
        );
    }

    // Measurement, not a gate: `cargo test -p u7s-apiserver gc_feed_projection_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement"]
    fn gc_feed_projection_cost() {
        let ty = ResType {
            group: String::new(),
            resource: "pods".into(),
        };
        let pod = json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default", "uid": "u",
                         "labels": {"a": "b"}, "ownerReferences": owner("o")},
            "spec": {"containers": [{"name": "c", "image": "busybox", "command": ["sleep", "1000"],
                     "env": (0..20).map(|i| json!({"name": format!("E{i}"), "value": "v"})).collect::<Vec<_>>()}]},
            "status": {"phase": "Running"}
        })
        .to_string();
        let start = std::time::Instant::now();
        let mut bytes = 0;
        for i in 0..1500u64 {
            bytes += project("ADDED", &ty, pod.as_bytes(), i).unwrap().len();
        }
        eprintln!(
            "projected 1500 objects ({} B in, {} B out) in {:?}",
            pod.len() * 1500,
            bytes,
            start.elapsed()
        );
    }
}
