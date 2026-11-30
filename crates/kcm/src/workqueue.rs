//! Deduplicating key queue: a key added while it is already waiting is
//! collapsed into one sync, and a key added while it is being synced is
//! queued again, so the sync always sees the latest state.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::AbortHandle};

/// Retry delay policy: the larger of a per-item exponential delay and an overall token bucket
/// that spreads a burst of distinct failing keys.
#[derive(Clone, Copy, Debug)]
pub struct Retry {
    pub base: Duration,
    pub max: Duration,
    /// Bucket refill rate (retries per second) and capacity.
    pub qps: f64,
    pub burst: f64,
}

/// Upstream `workqueue.DefaultControllerRateLimiter`: item exponential 5 ms to 1000 s, and a
/// 10 qps / 100 burst bucket.
pub const RETRY: Retry = Retry {
    base: Duration::from_millis(5),
    max: Duration::from_secs(1000),
    qps: 10.0,
    burst: 100.0,
};

/// Consecutive failures per key; a success forgets the key, so one flaky namespace never
/// slows the others and a recovered one starts over from `base`.
pub struct Backoffs {
    policy: Retry,
    failures: HashMap<String, u32>,
    tokens: f64,
    refilled: Instant,
}

impl Backoffs {
    pub fn new(policy: Retry) -> Self {
        Backoffs {
            policy,
            failures: HashMap::new(),
            tokens: policy.burst,
            refilled: Instant::now(),
        }
    }

    /// Records a failure and returns how long to wait before the next attempt.
    pub fn failed(&mut self, key: &str) -> Duration {
        self.failed_at(key, Instant::now())
    }

    fn failed_at(&mut self, key: &str, now: Instant) -> Duration {
        let n = self.failures.entry(key.to_owned()).or_insert(0);
        let item = self
            .policy
            .base
            .checked_mul(1u32 << (*n).min(30))
            .map_or(self.policy.max, |d| d.min(self.policy.max));
        *n += 1;

        let elapsed = now.saturating_duration_since(self.refilled).as_secs_f64();
        self.refilled = now;
        self.tokens = (self.tokens + elapsed * self.policy.qps).min(self.policy.burst) - 1.0;
        let bucket = if self.tokens < 0.0 {
            Duration::from_secs_f64(-self.tokens / self.policy.qps)
        } else {
            Duration::ZERO
        };
        item.max(bucket)
    }

    pub fn succeeded(&mut self, key: &str) {
        self.failures.remove(key);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.failures.len()
    }
}

#[derive(Clone)]
pub struct Queue {
    tx: mpsc::UnboundedSender<String>,
    waiting: Arc<Mutex<HashSet<String>>>,
    timers: Arc<Mutex<HashMap<String, (Instant, AbortHandle)>>>,
}

pub struct Receiver {
    rx: mpsc::UnboundedReceiver<String>,
}

pub fn queue() -> (Queue, Receiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Queue {
            tx,
            waiting: Arc::default(),
            timers: Arc::default(),
        },
        Receiver { rx },
    )
}

impl Queue {
    pub fn add(&self, key: impl Into<String>) {
        let key = key.into();
        if self.waiting.lock().unwrap().insert(key.clone()) {
            let _ = self.tx.send(key);
        }
    }

    /// At most one timer per key: a later request is dropped, an earlier one replaces the pending
    /// timer, so repeated updates of one object do not stack sleepers.
    pub fn add_after(&self, key: String, delay: Duration) {
        let ready = Instant::now() + delay;
        let mut timers = self.timers.lock().unwrap();
        if timers.get(&key).is_some_and(|(r, _)| *r <= ready) {
            return;
        }
        let q = self.clone();
        let k = key.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            q.timers.lock().unwrap().remove(&k);
            q.add(k);
        });
        if let Some((_, old)) = timers.insert(key, (ready, task.abort_handle())) {
            old.abort();
        }
    }

    #[cfg(test)]
    fn pending_timers(&self) -> usize {
        self.timers.lock().unwrap().len()
    }
}

/// Syncs keys one at a time; a failed key is retried with a per-key exponential delay.
pub async fn run<F, Fut>(q: Queue, mut rx: Receiver, retry: Retry, sync: F)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let mut backoffs = Backoffs::new(retry);
    while let Some(key) = rx.rx.recv().await {
        q.waiting.lock().unwrap().remove(&key);
        match sync(key.clone()).await {
            Ok(()) => backoffs.succeeded(&key),
            Err(e) => {
                let delay = backoffs.failed(&key);
                tracing::warn!("sync {key} failed, retrying in {delay:?}: {e}");
                q.add_after(key, delay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicUsize, Ordering::SeqCst},
        time::Instant,
    };

    fn exponential(base: Duration, max: Duration) -> Retry {
        Retry {
            base,
            max,
            qps: 1e9,
            burst: 1e9,
        }
    }

    fn fixed(d: Duration) -> Retry {
        exponential(d, d)
    }

    #[test]
    fn retry_delay_doubles_per_failure_and_caps() {
        let mut b = Backoffs::new(exponential(Duration::from_secs(1), Duration::from_secs(10)));
        let got: Vec<_> = (0..6).map(|_| b.failed("k").as_secs()).collect();
        assert_eq!(
            got,
            [1, 2, 4, 8, 10, 10],
            "a permanently failing item must back off instead of hammering the apiserver every 2s"
        );
        for _ in 0..100 {
            b.failed("k");
        }
        assert_eq!(
            b.failed("k"),
            Duration::from_secs(10),
            "no overflow past the cap"
        );
    }

    #[test]
    fn retry_backoff_is_per_item_and_resets_on_success() {
        let mut b = Backoffs::new(RETRY);
        assert_eq!(
            b.failed("a"),
            Duration::from_millis(5),
            "first retry must be quick, as upstream"
        );
        b.succeeded("a");
        b.failed("a");
        b.failed("a");
        assert_eq!(
            b.failed("b"),
            RETRY.base,
            "one failing namespace must not slow down the others"
        );
        assert_eq!(b.failed("a"), RETRY.base * 4);
        b.succeeded("a");
        assert_eq!(
            b.failed("a"),
            RETRY.base,
            "a recovered item that fails again later starts from the base delay"
        );
    }

    #[tokio::test]
    async fn run_loop_backs_off_failures_and_forgets_them_on_success() {
        let (q, rx) = queue();
        q.add("ns");
        let log = Arc::new(Mutex::new(vec![]));
        let (l, q2) = (log.clone(), q.clone());
        let task = tokio::spawn(run(
            q,
            rx,
            exponential(Duration::from_millis(100), Duration::from_millis(400)),
            move |_| {
                let (l, q2) = (l.clone(), q2.clone());
                async move {
                    let mut l = l.lock().unwrap();
                    l.push(Instant::now());
                    match l.len() {
                        1..=3 => Err("down".into()),
                        4 => {
                            q2.add("ns");
                            Ok(())
                        }
                        5 => Err("down again".into()),
                        _ => Ok(()),
                    }
                }
            },
        ));
        tokio::time::sleep(Duration::from_millis(1000)).await;
        task.abort();
        let t = log.lock().unwrap().clone();
        let gap = |i: usize| t[i + 1].duration_since(t[i]);
        assert!(t.len() >= 6, "expected 6 attempts, got {}", t.len());
        assert!(gap(0) >= Duration::from_millis(100));
        assert!(
            gap(1) >= Duration::from_millis(200),
            "second failure must wait longer than the first"
        );
        assert!(
            gap(4) < Duration::from_millis(300),
            "a key that succeeded must restart from the base delay, got {:?}",
            gap(4)
        );
    }

    #[tokio::test]
    async fn keys_added_while_waiting_collapse_into_one_sync() {
        let (q, rx) = queue();
        for _ in 0..5 {
            q.add("ns-a");
        }
        q.add("ns-b");
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let task = tokio::spawn(run(q, rx, fixed(Duration::from_secs(2)), move |k| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push(k);
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["ns-a", "ns-b"],
            "a burst of events for one namespace must not cause a sync (and an API write) per event"
        );
    }

    #[tokio::test]
    async fn key_added_during_its_own_sync_is_synced_again() {
        let (q, rx) = queue();
        q.add("ns");
        let runs = Arc::new(AtomicUsize::new(0));
        let (r, q2) = (runs.clone(), q.clone());
        let task = tokio::spawn(run(q, rx, fixed(Duration::ZERO), move |_| {
            let (r, q2) = (r.clone(), q2.clone());
            async move {
                if r.fetch_add(1, SeqCst) == 0 {
                    q2.add("ns");
                }
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        assert_eq!(
            runs.load(SeqCst),
            2,
            "an event that lands mid-sync describes state the running sync may have missed"
        );
    }

    #[tokio::test]
    async fn failed_key_is_retried() {
        let (q, rx) = queue();
        q.add("ns");
        let runs = Arc::new(AtomicUsize::new(0));
        let r = runs.clone();
        let task = tokio::spawn(run(q, rx, fixed(Duration::from_millis(50)), move |_| {
            let r = r.clone();
            async move {
                if r.fetch_add(1, SeqCst) == 0 {
                    Err("apiserver down".into())
                } else {
                    Ok(())
                }
            }
        }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        task.abort();
        assert_eq!(
            runs.load(SeqCst),
            2,
            "a transient API error must not leave a namespace without its CA ConfigMap"
        );
    }

    #[tokio::test]
    async fn repeated_add_after_keeps_one_timer_per_key_at_the_earliest_time() {
        let (q, mut rx) = queue();
        for _ in 0..50 {
            q.add_after("job".into(), Duration::from_secs(3600));
        }
        q.add_after("other".into(), Duration::from_secs(3600));
        assert_eq!(
            q.pending_timers(),
            2,
            "every post-finish Job update must not stack another sleeper task"
        );
        q.add_after("job".into(), Duration::from_millis(50));
        assert_eq!(
            q.pending_timers(),
            2,
            "an earlier deadline replaces the timer"
        );
        q.add_after("job".into(), Duration::from_secs(3600));
        assert_eq!(
            q.pending_timers(),
            2,
            "a later deadline must not push it back"
        );
        let got = tokio::time::timeout(Duration::from_secs(2), rx.rx.recv())
            .await
            .expect("the earliest deadline must still fire");
        assert_eq!(got.as_deref(), Some("job"));
        assert_eq!(q.pending_timers(), 1, "a fired timer is forgotten");
    }

    #[test]
    fn default_policy_matches_upstream_item_curve() {
        let mut b = Backoffs::new(RETRY);
        let t = Instant::now();
        let got: Vec<_> = (0..4).map(|_| b.failed_at("k", t)).collect();
        assert_eq!(
            got,
            [5, 10, 20, 40].map(Duration::from_millis),
            "first retries must be millisecond-scale so a transient error does not stall a sync"
        );
        let capped = (0..40).map(|_| b.failed_at("k", t)).last().unwrap();
        assert_eq!(capped, RETRY.max, "item delay must stop at 1000 s");
    }

    #[test]
    fn bucket_spreads_a_burst_of_distinct_failing_keys() {
        let mut b = Backoffs::new(RETRY);
        let t = Instant::now();
        let delays: Vec<_> = (0..150).map(|i| b.failed_at(&format!("k{i}"), t)).collect();
        assert!(
            delays[..100].iter().all(|d| *d == RETRY.base),
            "the first 100 retries fit in the burst and only pay the item delay"
        );
        assert_eq!(
            delays[100],
            Duration::from_millis(100),
            "the 101st retry waits for one token at 10 qps"
        );
        assert_eq!(
            delays[149],
            Duration::from_secs(5),
            "150 simultaneous failures must be spread over 5 s instead of hammering the apiserver"
        );
        assert_eq!(
            b.failed_at("fresh", t + Duration::from_secs(100)),
            RETRY.base,
            "the bucket refills when failures stop"
        );
    }

    #[test]
    fn succeeded_keys_leave_no_backoff_entry() {
        let mut b = Backoffs::new(RETRY);
        for i in 0..50 {
            b.failed(&format!("k{i}"));
        }
        for i in 0..50 {
            b.succeeded(&format!("k{i}"));
        }
        assert_eq!(
            b.len(),
            0,
            "a long-lived controller must not leak one entry per key it ever failed on"
        );
    }
}
