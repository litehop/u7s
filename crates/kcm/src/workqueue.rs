//! Deduplicating key queue: a key added while it is already waiting is
//! collapsed into one sync, and a key added while it is being synced is
//! queued again, so the sync always sees the latest state.

use crate::metrics;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    convert::Infallible,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        Arc, Mutex, OnceLock,
    },
    task::Poll,
    time::{Duration, Instant},
};
use tokio::{sync::Notify, task::AbortHandle};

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

#[derive(Default)]
struct State {
    ready: VecDeque<String>,
    /// Keys that need a sync: queued, or re-added while being processed.
    dirty: HashSet<String>,
    processing: HashSet<String>,
    /// When each waiting key was added and each running key was taken; kept only for a queue
    /// with metrics.
    added: HashMap<String, Instant>,
    started: HashMap<String, Instant>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    wake: Notify,
    timers: Mutex<HashMap<String, (Instant, AbortHandle)>>,
    metrics: OnceLock<metrics::Workqueue>,
}

/// client-go's `workqueue` semantics: a key is queued at most once, and a key being processed
/// is never handed to a second worker; a re-add meanwhile is replayed once by `done`.
#[derive(Clone, Default)]
pub struct Queue(Arc<Inner>);

pub fn queue() -> Queue {
    Queue::default()
}

impl Queue {
    /// Exports this queue's depth, adds, retries and wait and work durations as the workqueue
    /// `name`; a queue is instrumented at most once.
    pub fn instrument(&self, name: &str) {
        if self.0.metrics.set(metrics::Workqueue::new(name)).is_ok() {
            in_progress::track(name, Arc::downgrade(&self.0));
        }
    }

    /// Seconds each running key has been running, grouped by `instrument` name: (sum, longest).
    fn in_progress(&self) -> (f64, f64) {
        let s = self.0.state.lock().unwrap();
        s.started
            .values()
            .map(|t| t.elapsed().as_secs_f64())
            .fold((0.0, 0.0), |(sum, max), e| (sum + e, f64::max(max, e)))
    }

    pub fn add(&self, key: impl Into<String>) {
        let key = key.into();
        let mut s = self.0.state.lock().unwrap();
        if !s.dirty.insert(key.clone()) {
            return;
        }
        if let Some(m) = self.0.metrics.get() {
            m.adds.inc();
            s.added.insert(key.clone(), Instant::now());
        }
        if s.processing.contains(&key) {
            return;
        }
        s.ready.push_back(key);
        if let Some(m) = self.0.metrics.get() {
            m.depth.set(s.ready.len() as i64);
        }
        drop(s);
        self.0.wake.notify_one();
    }

    async fn get(&self) -> String {
        loop {
            let notified = self.0.wake.notified();
            {
                let mut s = self.0.state.lock().unwrap();
                if let Some(key) = s.ready.pop_front() {
                    s.dirty.remove(&key);
                    s.processing.insert(key.clone());
                    if let Some(m) = self.0.metrics.get() {
                        let now = Instant::now();
                        if let Some(at) = s.added.remove(&key) {
                            m.queue_duration
                                .observe(now.duration_since(at).as_secs_f64());
                        }
                        s.started.insert(key.clone(), now);
                        m.depth.set(s.ready.len() as i64);
                    }
                    if !s.ready.is_empty() {
                        self.0.wake.notify_one();
                    }
                    return key;
                }
            }
            notified.await;
        }
    }

    /// Marks `key` finished and reports whether that left the queue with nothing waiting or running.
    fn done(&self, key: &str) -> bool {
        let mut s = self.0.state.lock().unwrap();
        s.processing.remove(key);
        if let Some(m) = self.0.metrics.get() {
            if let Some(at) = s.started.remove(key) {
                m.work_duration.observe(at.elapsed().as_secs_f64());
            }
        }
        if s.dirty.contains(key) {
            s.ready.push_back(key.to_owned());
            if let Some(m) = self.0.metrics.get() {
                m.depth.set(s.ready.len() as i64);
            }
            drop(s);
            self.0.wake.notify_one();
            return false;
        }
        s.dirty.is_empty() && s.processing.is_empty()
    }

    /// At most one timer per key: a later request is dropped, an earlier one replaces the pending
    /// timer, so repeated updates of one object do not stack sleepers.
    pub fn add_after(&self, key: String, delay: Duration) {
        let ready = Instant::now() + delay;
        let mut timers = self.0.timers.lock().unwrap();
        if timers.get(&key).is_some_and(|(r, _)| *r <= ready) {
            return;
        }
        let q = self.clone();
        let k = key.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            q.fire(k, ready);
        });
        if let Some((_, old)) = timers.insert(key, (ready, task.abort_handle())) {
            old.abort();
        }
    }

    /// A timer that was replaced while waking must not untrack or pre-empt its replacement.
    fn fire(&self, key: String, ready: Instant) {
        let mut timers = self.0.timers.lock().unwrap();
        if timers.get(&key).is_some_and(|(r, _)| *r == ready) {
            timers.remove(&key);
            drop(timers);
            self.add(key);
        }
    }

    #[cfg(test)]
    fn pending_timers(&self) -> usize {
        self.0.timers.lock().unwrap().len()
    }
}

/// `workqueue_unfinished_work_seconds` and `workqueue_longest_running_processor_seconds`, computed
/// when scraped: a key that never finishes only shows up as time passing.
mod in_progress {
    use super::{Inner, Queue};
    use prometheus::{
        core::{Collector, Desc},
        proto::MetricFamily,
        GaugeVec, Opts,
    };
    use std::sync::{Mutex, OnceLock, Weak};

    static QUEUES: Mutex<Vec<(String, Weak<Inner>)>> = Mutex::new(Vec::new());
    static REGISTERED: OnceLock<()> = OnceLock::new();

    struct Gauges {
        unfinished: GaugeVec,
        longest: GaugeVec,
    }

    impl Collector for Gauges {
        fn desc(&self) -> Vec<&Desc> {
            let mut d = self.unfinished.desc();
            d.extend(self.longest.desc());
            d
        }

        fn collect(&self) -> Vec<MetricFamily> {
            let mut by_name: std::collections::BTreeMap<String, (f64, f64)> = Default::default();
            for (name, q) in QUEUES.lock().unwrap().iter() {
                if let Some(inner) = q.upgrade() {
                    let (sum, max) = Queue(inner).in_progress();
                    let e = by_name.entry(name.clone()).or_default();
                    *e = (e.0 + sum, f64::max(e.1, max));
                }
            }
            for (name, (sum, max)) in by_name {
                self.unfinished.with_label_values(&[&name]).set(sum);
                self.longest.with_label_values(&[&name]).set(max);
            }
            let mut families = self.unfinished.collect();
            families.extend(self.longest.collect());
            families
        }
    }

    pub fn track(name: &str, q: Weak<Inner>) {
        REGISTERED.get_or_init(|| {
            let gauge = |n: &str, help: &str| {
                GaugeVec::new(Opts::new(n, help), &["name"]).expect("valid metric definition")
            };
            let g = Gauges {
                unfinished: gauge(
                    "workqueue_unfinished_work_seconds",
                    "[BETA] How many seconds of work has done that is in progress and hasn't been observed by work_duration. Large values indicate stuck threads. One can deduce the number of stuck threads by observing the rate at which this increases.",
                ),
                longest: gauge(
                    "workqueue_longest_running_processor_seconds",
                    "[BETA] How many seconds has the longest running processor for workqueue been running.",
                ),
            };
            prometheus::default_registry()
                .register(Box::new(g))
                .expect("registered once");
        });
        QUEUES.lock().unwrap().push((name.to_owned(), q));
    }
}

const TRIM_DELAY: Duration = Duration::from_secs(10);
static TRIM_PENDING: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
thread_local!(static DRAIN_TRIMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// glibc keeps the arena a create burst grew (2000 pods: ~20 MiB) resident after every request has
/// finished. Once a queue drains, hand the free pages back; at most one pending trim per process,
/// delayed so a burst that is still arriving is over first.
fn trim_when_quiet() {
    #[cfg(test)]
    DRAIN_TRIMS.with(|c| c.set(c.get() + 1));
    trim_after(&TRIM_PENDING, TRIM_DELAY, malloc_trim);
}

fn trim_after(pending: &'static AtomicBool, delay: Duration, trim: fn()) {
    if pending.swap(true, SeqCst) {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        pending.store(false, SeqCst);
        trim();
    });
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn malloc_trim() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    unsafe { malloc_trim(0) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn malloc_trim() {}

/// Syncs keys with `workers` concurrent workers on the calling task, never the same key twice
/// at once; a failed key is retried with a per-key exponential delay. Never returns.
pub async fn run<F, Fut>(q: Queue, workers: usize, retry: Retry, sync: F) -> Infallible
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let backoffs = Mutex::new(Backoffs::new(retry));
    let worker = || async {
        loop {
            let key = q.get().await;
            match sync(key.clone()).await {
                Ok(()) => backoffs.lock().unwrap().succeeded(&key),
                Err(e) => {
                    let delay = backoffs.lock().unwrap().failed(&key);
                    tracing::warn!("sync {key} failed, retrying in {delay:?}: {e}");
                    if let Some(m) = q.0.metrics.get() {
                        m.retries.inc();
                    }
                    q.add_after(key.clone(), delay);
                }
            }
            if q.done(&key) {
                trim_when_quiet();
            }
        }
    };
    let mut all: Vec<_> = (0..workers.max(1)).map(|_| Box::pin(worker())).collect();
    std::future::poll_fn(|cx| -> Poll<Infallible> {
        for w in &mut all {
            let _ = w.as_mut().poll(cx);
        }
        Poll::Pending
    })
    .await
}

/// Logs that `name` started and runs the queue. The `Result` exists only so a controller's
/// `run` can return this directly; it is never `Ok`.
pub async fn serve<F, Fut>(
    name: &str,
    q: Queue,
    workers: usize,
    retry: Retry,
    sync: F,
) -> Result<(), String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    tracing::info!("{name} started");
    q.instrument(name);
    match run(q, workers, retry, sync).await {}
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
        let q = queue();
        q.add("ns");
        let log = Arc::new(Mutex::new(vec![]));
        let (l, q2) = (log.clone(), q.clone());
        let task = tokio::spawn(run(
            q,
            1,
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

    #[test]
    fn done_reports_drained_only_when_nothing_is_waiting_or_running() {
        let q = queue();
        q.add("a");
        q.add("b");
        let mut s = q.0.state.lock().unwrap();
        for k in ["a", "b"] {
            let key = s.ready.pop_front().unwrap();
            assert_eq!(key, k);
            s.dirty.remove(&key);
            s.processing.insert(key);
        }
        drop(s);
        assert!(
            !q.done("a"),
            "trimming while b still syncs would give back pages the burst is about to reuse"
        );
        q.add("b");
        assert!(!q.done("b"), "a re-added key is still pending work");
    }

    #[tokio::test]
    async fn run_loop_schedules_trim_once_queue_drains() {
        let q = queue();
        q.add("a");
        let task = tokio::spawn(run(
            q.clone(),
            1,
            fixed(Duration::from_millis(10)),
            |_| async { Ok(()) },
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        assert_eq!(
            DRAIN_TRIMS.with(|c| c.get()),
            1,
            "run() must trim when the queue drains, or memory grown by a create burst is never returned"
        );
    }

    static TEST_PENDING: AtomicBool = AtomicBool::new(false);
    static TRIMS: AtomicUsize = AtomicUsize::new(0);

    #[tokio::test(start_paused = true)]
    async fn many_drains_schedule_one_delayed_trim_that_rearms() {
        let delay = Duration::from_secs(10);
        for _ in 0..50 {
            trim_after(&TEST_PENDING, delay, || {
                TRIMS.fetch_add(1, SeqCst);
            });
        }
        tokio::time::sleep(delay - Duration::from_secs(1)).await;
        assert_eq!(
            TRIMS.load(SeqCst),
            0,
            "trim must wait out the delay, a burst may still be arriving"
        );
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            TRIMS.load(SeqCst),
            1,
            "50 drains must cost one malloc_trim, not 50"
        );
        trim_after(&TEST_PENDING, delay, || {
            TRIMS.fetch_add(1, SeqCst);
        });
        tokio::time::sleep(delay + Duration::from_secs(1)).await;
        assert_eq!(
            TRIMS.load(SeqCst),
            2,
            "a later burst must be trimmed too, not only the first"
        );
    }

    #[tokio::test]
    async fn keys_added_while_waiting_collapse_into_one_sync() {
        let q = queue();
        for _ in 0..5 {
            q.add("ns-a");
        }
        q.add("ns-b");
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let task = tokio::spawn(run(q, 1, fixed(Duration::from_secs(2)), move |k| {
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
        let q = queue();
        q.add("ns");
        let runs = Arc::new(AtomicUsize::new(0));
        let (r, q2) = (runs.clone(), q.clone());
        let task = tokio::spawn(run(q, 1, fixed(Duration::ZERO), move |_| {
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
        let q = queue();
        q.add("ns");
        let runs = Arc::new(AtomicUsize::new(0));
        let r = runs.clone();
        let task = tokio::spawn(run(q, 1, fixed(Duration::from_millis(50)), move |_| {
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
        let q = queue();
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
        let got = tokio::time::timeout(Duration::from_secs(2), q.get())
            .await
            .expect("the earliest deadline must still fire");
        assert_eq!(got, "job");
        assert_eq!(q.pending_timers(), 1, "a fired timer is forgotten");
    }

    #[tokio::test]
    async fn slow_sync_of_one_key_does_not_delay_other_keys() {
        let q = queue();
        q.add("slow");
        q.add("fast");
        let done = Arc::new(Mutex::new(vec![]));
        let d = done.clone();
        let task = tokio::spawn(run(q, 2, fixed(Duration::ZERO), move |k| {
            let d = d.clone();
            async move {
                if k == "slow" {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                }
                d.lock().unwrap().push(k);
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        assert_eq!(
            *done.lock().unwrap(),
            vec!["fast"],
            "one hung apiserver request must not stall every other Service"
        );
    }

    #[tokio::test]
    async fn a_key_is_never_synced_by_two_workers_and_a_mid_sync_add_runs_exactly_once_more() {
        let q = queue();
        q.add("svc");
        let (active, peak, runs) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let (a, p, r, q2) = (active.clone(), peak.clone(), runs.clone(), q.clone());
        let task = tokio::spawn(run(q, 5, fixed(Duration::ZERO), move |_| {
            let (a, p, r, q2) = (a.clone(), p.clone(), r.clone(), q2.clone());
            async move {
                p.fetch_max(a.fetch_add(1, SeqCst) + 1, SeqCst);
                if r.fetch_add(1, SeqCst) == 0 {
                    q2.add("svc");
                    q2.add("svc");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                a.fetch_sub(1, SeqCst);
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(400)).await;
        task.abort();
        assert_eq!(
            peak.load(SeqCst),
            1,
            "two workers on one Service would race creating the same slices"
        );
        assert_eq!(
            runs.load(SeqCst),
            2,
            "re-adds during a sync collapse into one more sync after it finishes"
        );
    }

    #[tokio::test]
    async fn distinct_keys_sync_concurrently_up_to_the_worker_count() {
        let q = queue();
        for i in 0..8 {
            q.add(format!("k{i}"));
        }
        let (active, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (a, p) = (active.clone(), peak.clone());
        let task = tokio::spawn(run(q, 3, fixed(Duration::ZERO), move |_| {
            let (a, p) = (a.clone(), p.clone());
            async move {
                p.fetch_max(a.fetch_add(1, SeqCst) + 1, SeqCst);
                tokio::time::sleep(Duration::from_millis(30)).await;
                a.fetch_sub(1, SeqCst);
                Ok(())
            }
        }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        task.abort();
        assert_eq!(
            peak.load(SeqCst),
            3,
            "the configured worker count is the concurrency bound"
        );
    }

    #[tokio::test]
    async fn superseded_timer_must_not_untrack_or_fire_for_its_replacement() {
        let q = queue();
        q.add_after("k".into(), Duration::from_secs(3600));
        let old_ready = q.0.timers.lock().unwrap()["k"].0;
        q.add_after("k".into(), Duration::from_secs(1800));
        q.fire("k".into(), old_ready);
        assert_eq!(
            q.pending_timers(),
            1,
            "a stale wake-up must leave the live timer tracked or a later add_after stacks a duplicate"
        );
        assert!(
            q.0.state.lock().unwrap().ready.is_empty(),
            "a stale wake-up must not enqueue the key ahead of its replacement's deadline"
        );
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
    #[test]
    fn an_instrumented_queue_reports_its_depth_and_deduplicated_adds() {
        let q = queue();
        q.instrument("wq-metrics-depth");
        let m = metrics::Workqueue::new("wq-metrics-depth");
        q.add("a");
        q.add("a");
        q.add("b");
        assert_eq!(
            m.adds.get(),
            2,
            "a key added twice while waiting is one add, as client-go counts it"
        );
        assert_eq!(
            m.depth.get(),
            2,
            "depth is what a stuck controller shows first"
        );
    }

    #[tokio::test]
    async fn taking_and_finishing_a_key_records_its_wait_and_work_and_a_mid_sync_add_is_queued_again(
    ) {
        let q = queue();
        q.instrument("wq-metrics-durations");
        let m = metrics::Workqueue::new("wq-metrics-durations");
        q.add("a");
        let key = q.get().await;
        assert_eq!(
            (m.depth.get(), m.queue_duration.get_sample_count()),
            (0, 1),
            "taking a key empties the depth and ends its wait"
        );
        q.add(key.clone());
        assert_eq!(m.depth.get(), 0, "a key being processed is not yet waiting");
        assert!(!q.done(&key));
        assert_eq!(
            (m.work_duration.get_sample_count(), m.depth.get()),
            (1, 1),
            "the sync that just ended is observed and the replay is waiting"
        );
    }

    #[tokio::test]
    async fn a_failed_sync_counts_a_retry() {
        let q = queue();
        q.instrument("wq-metrics-retries");
        let m = metrics::Workqueue::new("wq-metrics-retries");
        q.add("a");
        let task = tokio::spawn(run(q, 1, fixed(Duration::from_millis(10)), |_| async {
            Err("down".to_owned())
        }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        assert!(
            m.retries.get() >= 2,
            "retries_total is how an operator sees a controller hammering a failing key"
        );
    }
    fn gauge(family: &str, name: &str) -> Option<f64> {
        prometheus::gather()
            .iter()
            .find(|f| f.name() == family)?
            .get_metric()
            .iter()
            .find(|m| {
                m.get_label()
                    .iter()
                    .any(|l| l.name() == "name" && l.value() == name)
            })
            .map(|m| m.get_gauge().get_value())
    }

    #[tokio::test]
    async fn a_key_that_never_finishes_shows_as_growing_unfinished_and_longest_running_time() {
        let q = queue();
        q.instrument("wq-metrics-stuck");
        q.add("a");
        let key = q.get().await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        let unfinished = gauge("workqueue_unfinished_work_seconds", "wq-metrics-stuck").unwrap();
        let longest = gauge(
            "workqueue_longest_running_processor_seconds",
            "wq-metrics-stuck",
        )
        .unwrap();
        assert!(
            unfinished >= 0.05 && longest >= 0.05,
            "a wedged sync is only visible as these gauges rising: {unfinished} {longest}"
        );

        q.done(&key);
        assert_eq!(
            gauge("workqueue_unfinished_work_seconds", "wq-metrics-stuck"),
            Some(0.0),
            "a finished key must stop counting, or every alert on it never clears"
        );
    }
}
