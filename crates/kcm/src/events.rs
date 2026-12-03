//! Posts core/v1 Events about an object, like client-go's event recorder with the legacy `source`
//! field. Posting never blocks the caller and a failure only logs: an Event is advice for people
//! reading `kubectl describe`, never a reason to fail a sync. A repeat of the same Event inside
//! `REPEAT_WINDOW` is dropped, where client-go would bump the stored Event's `count`; this stops a
//! sync that runs often from filling the namespace with copies.
//!
//! Memory is bounded for Event storms. The repeat filter holds at most `REMEMBERED_MAX` keys and
//! evicts the oldest. One task posts from a queue of `QUEUE_MAX` Events; when it is full the new
//! Event is dropped and counted, as client-go's `EventBroadcaster` does: it builds its
//! `watch.Broadcaster` with `DropIfChannelFull` over a `maxQueuedEvents` (1000) channel
//! (`tools/record/event.go`, `apimachinery/pkg/watch/mux.go`).
//!
//! The message is cut to `MESSAGE_MAX` bytes before it is keyed or queued, with the same
//! `" ..."` suffix kube-scheduler's `truncateMessage` uses. client-go's recorder does not truncate;
//! upstream's apiserver rejects a `message` over `NoteLengthLimit` (1024, `pkg/apis/core/validation/
//! events.go`, release-1.37); truncating is for parity and to bound memory (u7s's apiserver does
//! not enforce the limit yet). The filter keys on the
//! uid, reason and a 64-bit hash of the message, never the message itself. A shed Event is not
//! recorded in the filter, so the next sync retries it.
//!
//! Worst case: a key is at most 36 (uid) + 128 (reason limit) + 17 (hash) bytes, +24 `String`
//! header, +16 `Instant`, +~16 table slack, about 240 B, times 512 keys is ~120 KiB (reasons are
//! short literals, so ~75 KiB in practice). A queued Event is the 1 KiB message, ~0.7 KiB of fixed
//! JSON and, at the name limits (253 B name three times, 63 B namespace three times, uid), ~1.2
//! KiB of names, plus the path: ~3 KiB, times 128 slots is ~384 KiB. Total ~500 KiB worst, ~190 KiB
//! typical. Before, with the message uncapped, neither bound held. (A message of control
//! characters JSON-escapes up to 6x; no call site produces one.)

use hyper::StatusCode;
use jiff::Timestamp;
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const REPEAT_WINDOW: Duration = Duration::from_secs(600);
const REMEMBERED_MAX: usize = 512;
const QUEUE_MAX: usize = 128;
const MESSAGE_MAX: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Warning,
}

/// What an Event is about. An empty `namespace` marks a cluster-scoped object: its Events are
/// stored in `default` with no namespace on `involvedObject`, as client-go does.
pub struct Subject<'a> {
    pub api_version: &'a str,
    pub kind: &'a str,
    pub namespace: &'a str,
    pub name: &'a str,
    pub uid: &'a str,
}

impl Subject<'_> {
    fn event_namespace(&self) -> &str {
        if self.namespace.is_empty() {
            "default"
        } else {
            self.namespace
        }
    }
}

pub struct Recorder {
    queue: PostQueue,
    component: &'static str,
    repeats: RepeatFilter,
}

#[derive(Default)]
struct RepeatFilter(Mutex<HashMap<String, Instant>>);

impl RepeatFilter {
    fn is_repeat(&self, key: &str, now: Instant) -> bool {
        matches!(self.0.lock().unwrap().get(key), Some(at) if now.duration_since(*at) < REPEAT_WINDOW)
    }

    fn record(&self, key: String, now: Instant) {
        let mut recent = self.0.lock().unwrap();
        match recent.get(&key) {
            Some(_) => {}
            None if recent.len() >= REMEMBERED_MAX => {
                recent.retain(|_, at| now.duration_since(*at) < REPEAT_WINDOW);
                if recent.len() >= REMEMBERED_MAX {
                    let oldest = recent
                        .iter()
                        .min_by_key(|(_, at)| **at)
                        .map(|(k, _)| k.clone());
                    if let Some(k) = oldest {
                        recent.remove(&k);
                    }
                }
            }
            None => {}
        }
        recent.insert(key, now);
    }
}

fn truncate_message(mut message: String) -> String {
    const SUFFIX: &str = " ...";
    if message.len() > MESSAGE_MAX {
        let mut end = MESSAGE_MAX - SUFFIX.len();
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(SUFFIX);
    }
    message
}

fn dedup_key(uid: &str, reason: &str, message: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    message.hash(&mut h);
    format!("{uid}/{reason}/{:016x}", h.finish())
}

struct Post {
    path: String,
    body: String,
}

struct PostQueue {
    tx: mpsc::Sender<Post>,
    dropped: AtomicU64,
}

impl PostQueue {
    /// Spawns the single task that runs `post` on each queued Event in turn.
    fn spawn<F, Fut>(capacity: usize, post: F) -> Self
    where
        F: Fn(Post) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let (tx, mut rx) = mpsc::channel(capacity);
        tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                post(p).await;
            }
        });
        PostQueue {
            tx,
            dropped: AtomicU64::new(0),
        }
    }

    /// Returns whether the Event was queued; false means it was shed.
    fn enqueue(&self, p: Post) -> bool {
        if self.tx.try_send(p).is_err() {
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!("event queue full: {n} Events dropped so far");
            }
            return false;
        }
        true
    }
}

async fn post_event(client: &HyperApiClient, p: Post) {
    match client
        .request(hyper::Method::POST, &p.path, Some(p.body))
        .await
    {
        Ok((st, _)) if st.is_success() || st == StatusCode::CONFLICT => {}
        Ok((st, b)) => tracing::warn!("POST {}: HTTP {st}: {b}", p.path),
        Err(e) => tracing::warn!("POST {}: {e:#}", p.path),
    }
}

impl Recorder {
    pub fn new(client: Arc<HyperApiClient>, component: &'static str) -> Self {
        Recorder {
            queue: PostQueue::spawn(QUEUE_MAX, move |p| {
                let client = client.clone();
                async move { post_event(&client, p).await }
            }),
            component,
            repeats: RepeatFilter::default(),
        }
    }

    /// Queues the Event for posting; never blocks.
    pub fn emit(&self, subject: &Subject, kind: Kind, reason: &str, message: String) {
        let message = truncate_message(message);
        let dedup = dedup_key(subject.uid, reason, &message);
        if self.repeats.is_repeat(&dedup, Instant::now()) {
            return;
        }
        let nanos = crate::time::since_epoch().as_nanos();
        let body = event_body(
            subject,
            self.component,
            kind,
            reason,
            &message,
            Timestamp::now().as_second(),
            nanos,
        );
        let queued = self.queue.enqueue(Post {
            path: format!("/api/v1/namespaces/{}/events", subject.event_namespace()),
            body: body.to_string(),
        });
        if queued {
            self.repeats.record(dedup, Instant::now());
        }
    }
}

/// The Event as client-go's recorder builds it: named `<object>.<unix nanos in hex>`.
pub fn event_body(
    subject: &Subject,
    component: &str,
    kind: Kind,
    reason: &str,
    message: &str,
    now_secs: i64,
    nanos: u128,
) -> Value {
    let when = Timestamp::from_second(now_secs)
        .map(|t| t.to_string())
        .unwrap_or_default();
    json!({
        "apiVersion": "v1", "kind": "Event",
        "metadata": {
            "name": format!("{}.{nanos:x}", subject.name),
            "namespace": subject.event_namespace(),
        },
        "involvedObject": {
            "apiVersion": subject.api_version, "kind": subject.kind,
            "namespace": subject.namespace, "name": subject.name, "uid": subject.uid,
        },
        "reason": reason,
        "message": message,
        "source": {"component": component},
        "firstTimestamp": when,
        "lastTimestamp": when,
        "count": 1,
        "type": match kind { Kind::Normal => "Normal", Kind::Warning => "Warning" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subject() -> Subject<'static> {
        Subject {
            api_version: "batch/v1",
            kind: "CronJob",
            namespace: "ns",
            name: "cj",
            uid: "u1",
        }
    }

    #[test]
    fn event_is_about_the_object_in_its_own_namespace_so_describe_lists_it() {
        let e = event_body(
            &subject(),
            "cronjob-controller",
            Kind::Normal,
            "MissingJob",
            "m",
            0,
            255,
        );
        assert_eq!(e["metadata"]["name"], "cj.ff");
        assert_eq!(e["metadata"]["namespace"], e["involvedObject"]["namespace"]);
        assert_eq!(e["involvedObject"]["uid"], "u1");
        assert_eq!(e["type"], "Normal");
        assert_eq!(e["source"]["component"], "cronjob-controller");
    }

    #[test]
    fn cluster_scoped_event_lands_in_default_with_no_involved_namespace_so_describe_node_lists_it()
    {
        let s = Subject {
            namespace: "",
            kind: "Node",
            ..subject()
        };
        let e = event_body(&s, "c", Kind::Normal, "r", "m", 0, 1);
        assert_eq!(e["metadata"]["namespace"], "default");
        assert_eq!(e["involvedObject"]["namespace"], "");
    }

    fn first_in_window(f: &RepeatFilter, key: &str, now: Instant) -> bool {
        if f.is_repeat(key, now) {
            return false;
        }
        f.record(key.to_string(), now);
        true
    }

    #[test]
    fn identical_event_inside_the_window_is_dropped_so_a_hot_sync_does_not_flood_the_namespace() {
        let f = RepeatFilter::default();
        let t0 = Instant::now();
        assert!(first_in_window(&f, "u1/MissSchedule/m", t0));
        assert!(!first_in_window(
            &f,
            "u1/MissSchedule/m",
            t0 + Duration::from_secs(5)
        ));
        assert!(first_in_window(&f, "u1/MissSchedule/other", t0));
        assert!(first_in_window(&f, "u1/MissSchedule/m", t0 + REPEAT_WINDOW));
    }

    #[test]
    fn distinct_live_keys_never_grow_the_filter_past_its_cap_so_an_event_storm_cannot_eat_the_memory_budget(
    ) {
        let f = RepeatFilter::default();
        let t0 = Instant::now();
        for i in 0..REMEMBERED_MAX * 5 {
            let at = t0 + Duration::from_millis(i as u64);
            assert!(first_in_window(&f, &format!("u/R/{i}"), at));
            assert!(f.0.lock().unwrap().len() <= REMEMBERED_MAX);
        }
        let last = t0 + Duration::from_millis((REMEMBERED_MAX * 5) as u64);
        let newest = format!("u/R/{}", REMEMBERED_MAX * 5 - 1);
        assert!(
            !first_in_window(&f, &newest, last),
            "eviction must drop the oldest, not the newest, or hot repeats would flood again"
        );
        assert!(
            first_in_window(&f, "u/R/0", last),
            "the oldest key was evicted so it is posted again"
        );
    }

    #[tokio::test]
    async fn a_burst_far_above_the_queue_bound_is_dropped_and_counted_not_buffered() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Semaphore;

        let gate = Arc::new(Semaphore::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let posted = Arc::new(AtomicUsize::new(0));
        let (g, i, m, p) = (
            gate.clone(),
            in_flight.clone(),
            max_in_flight.clone(),
            posted.clone(),
        );
        let q = PostQueue::spawn(8, move |_| {
            let (g, i, m, p) = (g.clone(), i.clone(), m.clone(), p.clone());
            async move {
                m.fetch_max(i.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                g.acquire().await.unwrap().forget();
                i.fetch_sub(1, Ordering::SeqCst);
                p.fetch_add(1, Ordering::SeqCst);
            }
        });
        let burst = 8 * 50;
        for n in 0..burst {
            q.enqueue(Post {
                path: n.to_string(),
                body: String::new(),
            });
            tokio::task::yield_now().await;
        }
        let dropped = q.dropped.load(Ordering::SeqCst);
        assert!(
            dropped >= (burst - 8 - 1) as u64,
            "a stalled apiserver must shed load instead of queueing it: dropped {dropped}"
        );
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            1,
            "one poster task, never one task per Event"
        );
        gate.add_permits(burst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while posted.load(Ordering::SeqCst) < burst - dropped as usize {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "queued Events were never posted");
        }
    }

    #[tokio::test]
    async fn events_within_the_bound_are_all_posted_in_order() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let q = PostQueue::spawn(8, move |p| {
            let s = s.clone();
            async move { s.lock().unwrap().push(p.path) }
        });
        for n in 0..5 {
            q.enqueue(Post {
                path: n.to_string(),
                body: String::new(),
            });
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while seen.lock().unwrap().len() < 5 {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "queued Events were never posted");
        }
        assert_eq!(*seen.lock().unwrap(), ["0", "1", "2", "3", "4"]);
        assert_eq!(q.dropped.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_cut_inside_a_multibyte_char_backs_up_to_the_boundary_so_the_body_stays_valid_utf8() {
        // 1020 is the cut point; the 3-byte char at 1019..1022 straddles it.
        let m = format!("{}€{}", "a".repeat(1019), "b".repeat(100));
        assert!(!m.is_char_boundary(MESSAGE_MAX - " ...".len()));
        let t = truncate_message(m);
        assert!(t.len() <= MESSAGE_MAX, "len {}", t.len());
        assert_eq!(t, format!("{} ...", "a".repeat(1019)));
    }

    fn recorder_with(queue: PostQueue) -> Recorder {
        Recorder {
            queue,
            component: "test",
            repeats: RepeatFilter::default(),
        }
    }

    #[tokio::test]
    async fn a_shed_event_is_posted_once_the_queue_drains_not_suppressed_for_the_window() {
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Semaphore;

        let gate = Arc::new(Semaphore::new(0));
        let posted = Arc::new(AtomicUsize::new(0));
        let (g, p) = (gate.clone(), posted.clone());
        let r = recorder_with(PostQueue::spawn(1, move |_| {
            let (g, p) = (g.clone(), p.clone());
            async move {
                g.acquire().await.unwrap().forget();
                p.fetch_add(1, Ordering::SeqCst);
            }
        }));
        let s = subject();
        r.emit(&s, Kind::Warning, "R", "one".into());
        tokio::task::yield_now().await;
        r.emit(&s, Kind::Warning, "R", "two".into());
        r.emit(&s, Kind::Warning, "R", "shed".into());
        assert_eq!(r.queue.dropped.load(Ordering::SeqCst), 1);

        gate.add_permits(10);
        let deadline = Instant::now() + Duration::from_secs(5);
        while posted.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "queued Events were never posted");
        }
        r.emit(&s, Kind::Warning, "R", "shed".into());
        while posted.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(
                Instant::now() < deadline,
                "a shed Event was remembered, so users never see it"
            );
        }
    }

    #[tokio::test]
    async fn an_oversized_message_is_stored_truncated_so_keys_and_queued_bodies_stay_bounded() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let r = recorder_with(PostQueue::spawn(4, move |p| {
            let s = s.clone();
            async move { s.lock().unwrap().push(p.body) }
        }));
        r.emit(&subject(), Kind::Warning, "R", "é".repeat(32 * 1024));
        let deadline = Instant::now() + Duration::from_secs(5);
        while seen.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(Instant::now() < deadline, "queued Events were never posted");
        }
        let body: Value = serde_json::from_str(&seen.lock().unwrap()[0]).unwrap();
        let m = body["message"].as_str().unwrap();
        assert!(
            m.len() <= MESSAGE_MAX,
            "apiserver rejects notes over 1024: {}",
            m.len()
        );
        assert!(m.ends_with(" ..."));
        let key = r.repeats.0.lock().unwrap().keys().next().unwrap().len();
        assert!(key < 100, "the key must not carry the message: {key}");
    }
}
