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
//! Cost per remembered key is about 200 bytes (uid 36 + reason + message ~100 as the `String`, 24
//! of `String` header, 16 of `Instant`, ~16 of hash-table slack), so the cap is ~200 KiB. A queued
//! Event is a ~1 KiB body plus path, so the queue is ~256 KiB at most.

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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;

const REPEAT_WINDOW: Duration = Duration::from_secs(600);
const REMEMBERED_MAX: usize = 1024;
const QUEUE_MAX: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Warning,
}

/// What an Event is about.
pub struct Subject<'a> {
    pub api_version: &'a str,
    pub kind: &'a str,
    pub namespace: &'a str,
    pub name: &'a str,
    pub uid: &'a str,
}

pub struct Recorder {
    queue: PostQueue,
    component: &'static str,
    repeats: RepeatFilter,
}

#[derive(Default)]
struct RepeatFilter(Mutex<HashMap<String, Instant>>);

impl RepeatFilter {
    fn first_in_window(&self, key: String, now: Instant) -> bool {
        let mut recent = self.0.lock().unwrap();
        match recent.get(&key) {
            Some(at) if now.duration_since(*at) < REPEAT_WINDOW => return false,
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
        true
    }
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

    fn enqueue(&self, p: Post) {
        if self.tx.try_send(p).is_err() {
            let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::warn!("event queue full: {n} Events dropped so far");
            }
        }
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
        let dedup = format!("{}/{reason}/{message}", subject.uid);
        if !self.repeats.first_in_window(dedup, Instant::now()) {
            return;
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let body = event_body(
            subject,
            self.component,
            kind,
            reason,
            &message,
            Timestamp::now().as_second(),
            nanos,
        );
        self.queue.enqueue(Post {
            path: format!("/api/v1/namespaces/{}/events", subject.namespace),
            body: body.to_string(),
        });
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
            "namespace": subject.namespace,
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
    fn identical_event_inside_the_window_is_dropped_so_a_hot_sync_does_not_flood_the_namespace() {
        let f = RepeatFilter::default();
        let t0 = Instant::now();
        assert!(f.first_in_window("u1/MissSchedule/m".into(), t0));
        assert!(!f.first_in_window("u1/MissSchedule/m".into(), t0 + Duration::from_secs(5)));
        assert!(f.first_in_window("u1/MissSchedule/other".into(), t0));
        assert!(f.first_in_window("u1/MissSchedule/m".into(), t0 + REPEAT_WINDOW));
    }

    #[test]
    fn distinct_live_keys_never_grow_the_filter_past_its_cap_so_an_event_storm_cannot_eat_the_memory_budget(
    ) {
        let f = RepeatFilter::default();
        let t0 = Instant::now();
        for i in 0..REMEMBERED_MAX * 5 {
            let at = t0 + Duration::from_millis(i as u64);
            assert!(f.first_in_window(format!("u/R/{i}"), at));
            assert!(f.0.lock().unwrap().len() <= REMEMBERED_MAX);
        }
        let last = t0 + Duration::from_millis((REMEMBERED_MAX * 5) as u64);
        let newest = format!("u/R/{}", REMEMBERED_MAX * 5 - 1);
        assert!(
            !f.first_in_window(newest, last),
            "eviction must drop the oldest, not the newest, or hot repeats would flood again"
        );
        assert!(
            f.first_in_window("u/R/0".into(), last),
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
}
