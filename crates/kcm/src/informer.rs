//! List+watch informer over the politeia hyper client.
//!
//! Lifecycle: paged LIST -> WATCH from the list's resourceVersion. A dropped
//! watch resumes from the last resourceVersion seen (events, bookmarks); only
//! 4xx (410 expired RV, or any non-429 rejection) or an in-stream 410 ERROR
//! (compaction, lagging consumer) forces a relist at once, and so do
//! `MAX_STUCK_WATCHES` consecutive outage-class failures (transport error, 429,
//! 5xx) without progress; client-go relists on a 5xx watch request at once, u7s is
//! deliberately more patient to avoid a relist storm after an apiserver restart. Every failure is retried
//! with exponential backoff plus jitter.
//! A relist briefly holds the old and new stores at once.
//!
//! Subscribers are plain callbacks run inline on the informer's task, so fan-out
//! costs no thread and no per-subscriber buffer. The contract is that a handler
//! never blocks (queue a key and return): a slow handler stalls this informer's
//! watch, and a consumer stalled past the server's retained history recovers via
//! the 410 relist. There is no unbounded queue between informer and handler.

use crate::client::ApiClient;
use crate::store::Store;
use hyper::Method;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::{watch, Notify};

/// A cached resource. Cluster-scoped objects return namespace "".
pub trait Object: DeserializeOwned + Send + Sync + 'static {
    fn namespace(&self) -> &str;
    fn name(&self) -> &str;
}

/// A change to the cache; the subscriber reads current state from the store.
#[derive(Debug)]
pub enum Event<T> {
    /// `old` is the cached object this replaced, `None` for a new object.
    Applied { old: Option<Arc<T>>, new: Arc<T> },
    /// The object's last known state.
    Deleted(Arc<T>),
}

impl<T> Event<T> {
    /// The new object of an update, or the deleted one.
    pub fn object(&self) -> &T {
        match self {
            Event::Applied { new, .. } => new,
            Event::Deleted(o) => o,
        }
    }
}

type Handler<T> = Box<dyn Fn(&Event<T>) + Send + Sync>;

/// Lock order is `subs` then `store`; the watch path takes them one at a time.
struct Shared<T> {
    store: Mutex<Store<T>>,
    subs: Mutex<Vec<Handler<T>>>,
    last_rv: Mutex<String>,
}

impl<T: Object> Shared<T> {
    fn new() -> Self {
        Shared {
            store: Mutex::new(Store::new()),
            subs: Mutex::default(),
            last_rv: Mutex::default(),
        }
    }

    fn dispatch(&self, ev: &Event<T>) {
        for h in self.subs.lock().unwrap().iter() {
            h(ev);
        }
    }

    fn upsert(&self, obj: T) {
        let new = Arc::new(obj);
        let old = self.store.lock().unwrap().insert(new.clone());
        self.dispatch(&Event::Applied { old, new });
    }

    fn delete(&self, obj: T) {
        let obj = Arc::new(obj);
        self.store
            .lock()
            .unwrap()
            .remove(obj.namespace(), obj.name());
        self.dispatch(&Event::Deleted(obj));
    }

    /// Swaps in a freshly listed store and tells subscribers what changed.
    fn replace(&self, new: Store<T>) {
        let subs = self.subs.lock().unwrap();
        let mut events = Vec::new();
        {
            let mut store = self.store.lock().unwrap();
            let old = std::mem::replace(&mut *store, new);
            for o in old.iter_arc() {
                if !store.contains(o.namespace(), o.name()) {
                    events.push(Event::Deleted(o.clone()));
                }
            }
            for n in store.iter_arc() {
                events.push(Event::Applied {
                    old: old.get_arc(n.namespace(), n.name()).cloned(),
                    new: n.clone(),
                });
            }
        }
        for ev in &events {
            subs.iter().for_each(|h| h(ev));
        }
    }

    /// Replays the cache as `Applied` events, then delivers live ones. An event landing
    /// between the replay and the registration may be delivered twice, never missed.
    /// Handlers run with the store unlocked, so they may read the cache.
    fn subscribe(&self, h: Handler<T>) {
        let mut subs = self.subs.lock().unwrap();
        let snapshot: Vec<_> = self.store.lock().unwrap().iter_arc().cloned().collect();
        for new in snapshot {
            h(&Event::Applied { old: None, new });
        }
        subs.push(h);
    }
}

#[derive(Default, Debug)]
pub struct Stats {
    pub lists: AtomicU64,
    pub watches: AtomicU64,
    pub gone: AtomicU64,
    pub errors: AtomicU64,
    pub bookmarks: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct Backoff {
    initial: Duration,
    max: Duration,
    cur: Duration,
}

impl Backoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        Backoff {
            initial,
            max,
            cur: initial,
        }
    }

    pub fn reset(&mut self) {
        self.cur = self.initial;
    }

    /// Next sleep: the current base plus up to 100% jitter, then double the base up to `max`.
    pub fn next_delay(&mut self) -> Duration {
        self.next_with(random_unit())
    }

    pub fn next_with(&mut self, unit: f64) -> Duration {
        let base = self.cur;
        self.cur = (self.cur * 2).min(self.max);
        base + base.mul_f64(unit.clamp(0.0, 1.0))
    }
}

fn random_unit() -> f64 {
    let n = RandomState::new().build_hasher().finish();
    (n >> 11) as f64 / (1u64 << 53) as f64
}

#[derive(Clone, Debug)]
pub struct Config {
    pub path: String,
    pub field_selector: Option<String>,
    pub page_limit: u32,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// LIST and WATCH as `PartialObjectMetadata`: the apiserver sends only `metadata`, so the
    /// informer's `T` must deserialize from that shape.
    pub metadata_only: bool,
}

impl Config {
    /// What the registry shares an informer by: the watched resource and its representation.
    pub(crate) fn key(&self) -> String {
        let base = self.url_base();
        if self.metadata_only {
            format!("{base}#metadata")
        } else {
            base
        }
    }

    fn accept(&self, list: bool) -> &'static str {
        match (self.metadata_only, list) {
            (false, _) => politeia::ACCEPT_JSON,
            (true, true) => politeia::ACCEPT_METADATA_LIST,
            (true, false) => politeia::ACCEPT_METADATA,
        }
    }

    /// `path?` plus the field selector, ready for more query parameters. It names the
    /// watched resource, so the registry shares one informer per distinct value.
    pub(crate) fn url_base(&self) -> String {
        match &self.field_selector {
            Some(s) => format!("{}?fieldSelector={}&", self.path, enc(s)),
            None => format!("{}?", self.path),
        }
    }

    pub fn new(path: impl Into<String>) -> Self {
        Config {
            path: path.into(),
            field_selector: None,
            page_limit: 500,
            backoff_initial: Duration::from_millis(800),
            backoff_max: Duration::from_secs(30),
            metadata_only: false,
        }
    }
}

/// A client that can only be handed to [`Informer::spawn`]. The root identity has broader rights
/// than a per-controller one, so it is exposed in this form to keep it out of any write path.
///
/// ```compile_fail
/// fn write(_: &std::sync::Arc<u7s_kcm::client::ApiClient>) {}
/// fn misuse(w: u7s_kcm::informer::WatchClient) {
///     write(&w);
/// }
/// ```
#[derive(Clone)]
pub struct WatchClient(Arc<ApiClient>);

impl WatchClient {
    pub fn new(client: Arc<ApiClient>) -> Self {
        WatchClient(client)
    }
}

pub struct Informer<T> {
    shared: Arc<Shared<T>>,
    stats: Arc<Stats>,
    synced: watch::Receiver<bool>,
    task: tokio::task::AbortHandle,
    stopped: watch::Receiver<Option<String>>,
    path: String,
}

impl<T: Object> Informer<T> {
    pub fn spawn(client: WatchClient, cfg: Config) -> Self {
        let client = client.0;
        let shared = Arc::new(Shared::new());
        let stats = Arc::new(Stats::default());
        let (tx, synced) = watch::channel(false);
        let path = cfg.path.clone();
        let inner = tokio::spawn(run(client, cfg, shared.clone(), stats.clone(), tx));
        let task = inner.abort_handle();
        let (stop_tx, stopped) = watch::channel(None);
        let name = path.clone();
        tokio::spawn(async move {
            let why = match inner.await {
                Ok(()) => "returned".to_string(),
                Err(e) if e.is_cancelled() => return,
                Err(e) => format!("panicked: {e}"),
            };
            stop_tx.send_replace(Some(format!("informer {name} {why}")));
        });
        Informer {
            shared,
            stats,
            synced,
            task,
            stopped,
            path,
        }
    }

    pub fn is_synced(&self) -> bool {
        *self.synced.borrow()
    }

    /// Errs when the informer task died before its first sync completed.
    pub async fn wait_synced(&self) -> Result<(), String> {
        let mut rx = self.synced.clone();
        rx.wait_for(|s| *s)
            .await
            .map(|_| ())
            .map_err(|_| format!("informer {} died before initial sync", self.path))
    }

    /// Resolves with the reason once the informer task has ended or panicked; pends forever if
    /// the informer is dropped. An ended informer leaves its cache frozen, so callers must treat
    /// this as fatal.
    pub fn stopped(&self) -> impl std::future::Future<Output = String> + Send + 'static {
        let mut rx = self.stopped.clone();
        async move {
            let why = rx
                .wait_for(|s| s.is_some())
                .await
                .map(|s| s.clone().unwrap_or_default());
            match why {
                Ok(s) => s,
                Err(_) => std::future::pending().await,
            }
        }
    }

    /// Registers a handler for every change from now on, after replaying the cache as `Applied`
    /// events. The handler runs on the informer task and must not block; it may read this cache.
    pub fn subscribe(&self, handler: impl Fn(&Event<T>) + Send + Sync + 'static) {
        self.shared.subscribe(Box::new(handler));
    }

    /// Calls `f` on every cached object once per `period`, as client-go's resync does for a
    /// handler registered with a resync period. Runs until dropped. Unlike `subscribe`, the
    /// period belongs to the caller, so controllers sharing this cache resync independently.
    /// A zero period disables resync, as in client-go.
    pub async fn resync_every(&self, period: Duration, f: impl Fn(&T)) -> std::convert::Infallible {
        if period.is_zero() {
            std::future::pending::<()>().await;
        }
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            tick.tick().await;
            self.with(|s| s.iter().for_each(&f));
        }
    }

    /// The resourceVersion of the newest list, event or bookmark applied to the cache, empty
    /// before the first list: client-go's `LastStoreSyncResourceVersion`.
    pub fn last_sync_resource_version(&self) -> String {
        self.shared.last_rv.lock().unwrap().clone()
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    pub fn len(&self) -> usize {
        self.shared.store.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, ns: &str, name: &str) -> Option<Arc<T>> {
        self.shared.store.lock().unwrap().get_arc(ns, name).cloned()
    }

    pub fn with<R>(&self, f: impl FnOnce(&Store<T>) -> R) -> R {
        f(&self.shared.store.lock().unwrap())
    }

    /// An informer with no apiserver behind it, fed by `apply`/`remove`.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        let (_tx, synced) = watch::channel(true);
        Informer {
            shared: Arc::new(Shared::new()),
            stats: Arc::default(),
            synced,
            task: tokio::spawn(std::future::pending::<()>()).abort_handle(),
            stopped: watch::channel(None).1,
            path: String::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn apply(&self, obj: T) {
        self.shared.upsert(obj);
    }

    #[cfg(test)]
    pub(crate) fn remove(&self, obj: T) {
        self.shared.delete(obj);
    }
}

impl<T> Drop for Informer<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum End {
    Gone,
    Bad,
}

struct WatchState<'a, T> {
    rv: String,
    progressed: bool,
    end: Option<End>,
    shared: &'a Shared<T>,
    stats: &'a Stats,
}

impl<T: Object> WatchState<'_, T> {
    fn handle(&mut self, mut ev: Value) {
        if self.end.is_some() {
            return;
        }
        let rv = ev["object"]["metadata"]["resourceVersion"]
            .as_str()
            .map(str::to_owned);
        let typ = ev["type"].as_str().unwrap_or("").to_owned();
        match typ.as_str() {
            typ @ ("ADDED" | "MODIFIED" | "DELETED") => {
                let Ok(o) = serde_json::from_value::<T>(ev["object"].take()) else {
                    tracing::warn!("undecodable {typ} event; relisting");
                    self.end = Some(End::Gone);
                    return;
                };
                if typ == "DELETED" {
                    self.shared.delete(o);
                } else {
                    self.shared.upsert(o);
                }
                self.advance(rv);
            }
            "BOOKMARK" => {
                self.stats.bookmarks.fetch_add(1, Relaxed);
                self.advance(rv);
            }
            "ERROR" => {
                self.end = Some(error_event_end(ev["object"]["code"].as_u64()));
            }
            _ => {}
        }
    }

    fn advance(&mut self, rv: Option<String>) {
        if let Some(rv) = rv {
            self.shared.last_rv.lock().unwrap().clone_from(&rv);
            self.rv = rv;
        }
        self.progressed = true;
    }
}

pub(crate) fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

async fn list<T: Object>(client: &ApiClient, cfg: &Config) -> Result<(Store<T>, String), String> {
    let mut m = Store::new();
    let mut cont = String::new();
    loop {
        let url = if cont.is_empty() {
            format!("{}limit={}", cfg.url_base(), cfg.page_limit)
        } else {
            format!(
                "{}limit={}&continue={}",
                cfg.url_base(),
                cfg.page_limit,
                enc(&cont)
            )
        };
        let (st, body) = client
            .request_accept(Method::GET, &url, cfg.accept(true))
            .await
            .map_err(|e| format!("{e:#}"))?;
        if !st.is_success() {
            return Err(format!("list {}: HTTP {st}", cfg.path));
        }
        let (next, rv) = decode_page(&body, &mut m)?;
        drop(body);
        if next.is_empty() {
            return Ok((m, rv));
        }
        cont = next;
    }
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(default)]
    metadata: PageMeta,
    items: Option<Vec<T>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PageMeta {
    #[serde(rename = "continue")]
    continue_: Option<String>,
    resource_version: Option<String>,
}

/// Decodes one LIST page into `m`; returns (continue token, list resourceVersion).
/// The page is parsed once, straight into narrow objects: no intermediate `Value` tree.
pub fn decode_page<T: Object>(body: &str, m: &mut Store<T>) -> Result<(String, String), String> {
    let page: Page<T> = serde_json::from_str(body).map_err(|e| e.to_string())?;
    for o in page.items.into_iter().flatten() {
        m.insert(Arc::new(o));
    }
    Ok((
        page.metadata.continue_.unwrap_or_default(),
        page.metadata.resource_version.unwrap_or_default(),
    ))
}

async fn run<T: Object>(
    client: Arc<ApiClient>,
    cfg: Config,
    shared: Arc<Shared<T>>,
    stats: Arc<Stats>,
    synced: watch::Sender<bool>,
) {
    let mut backoff = Backoff::new(cfg.backoff_initial, cfg.backoff_max);
    let mut stuck = 0u32;
    let mut rv: Option<String> = None;
    loop {
        let from = match rv.take() {
            Some(r) => r,
            None => {
                stats.lists.fetch_add(1, Relaxed);
                match list::<T>(&client, &cfg).await {
                    Ok((new, r)) => {
                        shared.replace(new);
                        shared.last_rv.lock().unwrap().clone_from(&r);
                        synced.send_replace(true);
                        r
                    }
                    Err(e) => {
                        stats.errors.fetch_add(1, Relaxed);
                        tracing::warn!("list {} failed: {e}", cfg.path);
                        tokio::time::sleep(backoff.next_delay()).await;
                        continue;
                    }
                }
            }
        };

        stats.watches.fetch_add(1, Relaxed);
        let opened = std::time::Instant::now();
        let url = format!(
            "{}watch=true&allowWatchBookmarks=true&resourceVersion={}",
            cfg.url_base(),
            enc(&from)
        );
        let cancel = Notify::new();
        let mut st = WatchState {
            rv: from,
            progressed: false,
            end: None,
            shared: &shared,
            stats: &stats,
        };
        let res = {
            let watch = client.watch_stream_accept(&url, cfg.accept(false), |ev| {
                st.handle(ev);
                if st.end.is_some() {
                    cancel.notify_one();
                }
            });
            tokio::select! {
                r = watch => r,
                () = cancel.notified() => Ok(()),
            }
        };

        let failed = res.is_err() || st.end.is_some();
        let Step {
            relist: gone,
            delay,
        } = after_watch_end(
            &mut backoff,
            &mut stuck,
            &res,
            st.end,
            st.progressed,
            opened.elapsed(),
        );
        if gone {
            stats.gone.fetch_add(1, Relaxed);
            rv = None;
        } else {
            rv = Some(st.rv);
        }
        if failed {
            stats.errors.fetch_add(1, Relaxed);
            tracing::warn!("watch {} ended: {res:?}; end={:?}", cfg.path, st.end);
        }
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
    }
}

/// A watch that ended cleanly after at least this long was healthy (the server
/// timed it out); anything shorter without progress is treated as a flapping
/// endpoint and backed off.
const HEALTHY_WATCH: Duration = Duration::from_secs(1);

/// Updates `backoff` after a watch ends and returns the delay before reconnecting, if any.
/// A quiet resource's watch is closed by the server timeout with no event or bookmark;
/// that must reconnect immediately without growing the delay.
fn after_watch(
    backoff: &mut Backoff,
    failed: bool,
    progressed: bool,
    lived: Duration,
) -> Option<Duration> {
    let healthy_close = !failed && lived >= HEALTHY_WATCH;
    if progressed || healthy_close {
        backoff.reset();
    }
    (failed || !(progressed || healthy_close)).then(|| backoff.next_delay())
}

/// Consecutive outage-class watch failures (transport error, 429, 5xx) before the resume point
/// is abandoned. client-go retries a watch request without relisting only for connection-refused
/// and 429 and relists on 5xx; u7s is deliberately more patient for 5xx, so an apiserver restart
/// does not turn into a relist storm. Every other 4xx relists at once (see `needs_relist`).
/// Twenty failures at the default 0.8s..30s backoff span ~8 min, long
/// enough that an apiserver restart does not make every informer relist at once on recovery.
/// The backoff is not reset by the relist, so a failing server is never hit by a relist storm.
const MAX_STUCK_WATCHES: u32 = 20;

struct Step {
    relist: bool,
    delay: Option<Duration>,
}

/// What to do after a watch ends: relist (an expired or rejected RV, or `MAX_STUCK_WATCHES`
/// outage-class failures in a row without progress) and how long to sleep first.
fn after_watch_end<E: std::fmt::Display>(
    backoff: &mut Backoff,
    stuck: &mut u32,
    res: &Result<(), E>,
    end: Option<End>,
    progressed: bool,
    lived: Duration,
) -> Step {
    let failed = res.is_err() || end.is_some();
    let delay = after_watch(backoff, failed, progressed, lived);
    let mut relist = needs_relist(res, end);
    *stuck = if is_outage(res, end) && !progressed {
        *stuck + 1
    } else {
        0
    };
    if *stuck >= MAX_STUCK_WATCHES {
        tracing::warn!("{MAX_STUCK_WATCHES} watch failures in a row made no progress; relisting");
        relist = true;
    }
    if relist {
        *stuck = 0;
    }
    Step { relist, delay }
}

/// An expired RV (410) or a watch the server rejects with any other non-429 4xx forces a
/// relist at once, as in client-go; a clean close, idle timeout, transport error, 429 or 5xx
/// keeps the resume point.
fn needs_relist<E: std::fmt::Display>(res: &Result<(), E>, end: Option<End>) -> bool {
    match (res, end) {
        (_, Some(End::Gone)) => true,
        (Err(e), _) => matches!(http_status(e), Some(s) if (400..500).contains(&s) && s != 429),
        _ => false,
    }
}

/// A watch failure that says nothing about the resume point: the server is unreachable or
/// overloaded. A clean end and the client idle timeout (a quiet resource) are not failures.
fn is_outage<E: std::fmt::Display>(res: &Result<(), E>, end: Option<End>) -> bool {
    match (res, end) {
        (_, Some(End::Bad)) => true,
        (Err(e), _) => !format!("{e:#}").contains("idle timeout") && !needs_relist(res, end),
        _ => false,
    }
}

/// An in-stream ERROR event by its Status code. Matches upstream for 410, other non-429 4xx, 429
/// and a missing code (relist, except 429 which retries). Deliberately more patient for 5xx:
/// upstream relists 500 unless `MaxInternalErrorRetryDuration` (zero by default) allows a retry,
/// and 503 relists via `default:`; here they keep the resume point to avoid a relist storm after
/// an apiserver restart.
fn error_event_end(code: Option<u64>) -> End {
    match code {
        Some(c) if c == 429 || (500..600).contains(&c) => End::Bad,
        _ => End::Gone,
    }
}

fn http_status(e: &impl std::fmt::Display) -> Option<u16> {
    let s = format!("{e:#}");
    let rest = s.split("HTTP ").nth(1)?;
    rest.get(..3)?.parse().ok()
}

/// politeia reports a non-2xx watch response as `watch returned HTTP <status>`.
pub fn is_gone_error(e: &impl std::fmt::Display) -> bool {
    format!("{e:#}").contains("HTTP 410")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrow::NarrowPod;

    fn state<'a>(shared: &'a Shared<NarrowPod>, stats: &'a Stats) -> WatchState<'a, NarrowPod> {
        WatchState {
            rv: "10".into(),
            progressed: false,
            end: None,
            shared,
            stats,
        }
    }

    type Seen = Arc<Mutex<Vec<(Option<String>, String, bool)>>>;

    /// (old rv, object rv, is_delete) per event.
    fn record(shared: &Shared<NarrowPod>) -> Seen {
        let seen: Seen = Arc::default();
        let s = seen.clone();
        shared.subscribe(Box::new(move |e| {
            let rv = |p: &NarrowPod| p.metadata.resource_version.clone().unwrap();
            let old = match e {
                Event::Applied { old, .. } => old.as_deref().map(rv),
                Event::Deleted(_) => None,
            };
            s.lock()
                .unwrap()
                .push((old, rv(e.object()), matches!(e, Event::Deleted(_))));
        }));
        seen
    }

    fn pod(typ: &str, name: &str, rv: &str) -> Value {
        serde_json::json!({"type": typ, "object": {"metadata": {"name": name, "namespace": "d", "resourceVersion": rv}}})
    }

    fn pod_obj(name: &str, rv: &str) -> NarrowPod {
        serde_json::from_value(pod("ADDED", name, rv)["object"].take()).unwrap()
    }

    #[test]
    fn bookmark_advances_rv_without_touching_store() {
        let (shared, stats) = (Shared::new(), Stats::default());
        let seen = record(&shared);
        let mut s = state(&shared, &stats);
        s.handle(
            serde_json::json!({"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"99"}}}),
        );
        assert_eq!(
            s.rv, "99",
            "a quiet resource must still move the resume point forward"
        );
        assert!(s.progressed);
        assert!(shared.store.lock().unwrap().is_empty());
        assert!(
            seen.lock().unwrap().is_empty(),
            "bookmark must not notify controllers"
        );
        assert_eq!(stats.bookmarks.load(Relaxed), 1);
    }

    #[test]
    fn last_sync_rv_follows_events_and_bookmarks_so_a_quiet_cache_still_proves_freshness() {
        let (shared, stats) = (Shared::new(), Stats::default());
        assert_eq!(*shared.last_rv.lock().unwrap(), "");
        let mut s = state(&shared, &stats);
        s.handle(pod("ADDED", "a", "11"));
        assert_eq!(*shared.last_rv.lock().unwrap(), "11");
        s.handle(
            serde_json::json!({"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"99"}}}),
        );
        assert_eq!(
            *shared.last_rv.lock().unwrap(),
            "99",
            "a bookmark proves the cache has seen everything up to it, as client-go's reflector records"
        );
    }

    #[test]
    fn events_update_store_and_resume_point() {
        let (shared, stats) = (Shared::new(), Stats::default());
        let seen = record(&shared);
        let mut s = state(&shared, &stats);
        s.handle(pod("ADDED", "a", "11"));
        s.handle(pod("MODIFIED", "a", "12"));
        s.handle(pod("DELETED", "a", "13"));
        assert_eq!(
            s.rv, "13",
            "reconnect must resume after the last applied event"
        );
        assert!(shared.store.lock().unwrap().is_empty());
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "every applied event reaches subscribers"
        );
    }

    #[test]
    fn update_event_carries_the_replaced_object() {
        let (shared, stats) = (Shared::new(), Stats::default());
        let seen = record(&shared);
        let mut s = state(&shared, &stats);
        s.handle(pod("ADDED", "a", "11"));
        s.handle(pod("MODIFIED", "a", "12"));
        s.handle(pod("DELETED", "a", "13"));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (None, "11".to_owned(), false),
                (Some("11".to_owned()), "12".to_owned(), false),
                (None, "13".to_owned(), true),
            ],
            "a label change must be resolvable against the OLD labels, or the Services they matched never resync"
        );
    }

    #[test]
    fn relist_reports_changed_objects_with_their_old_state_and_removed_ones_as_deleted() {
        let shared = Shared::new();
        shared.replace(
            [pod_obj("keep", "1"), pod_obj("gone", "1")]
                .into_iter()
                .collect(),
        );
        let seen = record(&shared);
        seen.lock().unwrap().clear();
        shared.replace([pod_obj("keep", "2")].into_iter().collect());
        let mut got = seen.lock().unwrap().clone();
        got.sort();
        assert_eq!(
            got,
            vec![
                (None, "1".to_owned(), true),
                (Some("1".to_owned()), "2".to_owned(), false),
            ],
            "objects deleted during a watch gap must still reach subscribers"
        );
    }

    #[test]
    fn handlers_may_read_the_cache_during_relist_and_replay() {
        let shared = Arc::new(Shared::<NarrowPod>::new());
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn({
            let shared = shared.clone();
            move || {
                shared.replace([pod_obj("a", "1")].into_iter().collect());
                let s = shared.clone();
                shared.subscribe(Box::new(move |e| {
                    let o = e.object();
                    let _ = s.store.lock().unwrap().get(o.namespace(), o.name());
                }));
                shared.replace([pod_obj("a", "2")].into_iter().collect());
                tx.send(()).unwrap();
            }
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "a handler reading its own informer's cache must not deadlock the informer task"
        );
        t.join().unwrap();
    }

    #[test]
    fn late_subscriber_gets_the_cache_replayed() {
        let (shared, stats) = (Shared::new(), Stats::default());
        state(&shared, &stats).handle(pod("ADDED", "a", "11"));
        let seen = record(&shared);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(None, "11".to_owned(), false)],
            "a controller started after the informer synced must still see existing objects"
        );
    }

    #[tokio::test]
    async fn resync_redelivers_unchanged_objects_every_period_and_not_before() {
        let inf = Informer::<NarrowPod>::detached();
        inf.apply(pod_obj("a", "1"));
        let seen = Mutex::new(Vec::new());
        let period = Duration::from_millis(80);
        let _ = tokio::time::timeout(
            Duration::from_millis(100),
            inf.resync_every(period, |p| {
                seen.lock().unwrap().push(p.metadata.name.clone())
            }),
        )
        .await;
        assert_eq!(
            *seen.lock().unwrap(),
            ["a"],
            "a resync must re-deliver an object nothing changed, once per period, or a stuck \
             controller never gets another look at it"
        );
    }

    #[tokio::test]
    async fn zero_resync_period_disables_resync_instead_of_panicking() {
        let inf = Informer::<NarrowPod>::detached();
        inf.apply(pod_obj("a", "1"));
        let seen = Mutex::new(0);
        let r = tokio::time::timeout(
            Duration::from_millis(50),
            inf.resync_every(Duration::ZERO, |_| *seen.lock().unwrap() += 1),
        )
        .await;
        assert!(
            r.is_err(),
            "a zero period must park forever, as client-go's 0 disables resync"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            0,
            "a disabled resync must deliver nothing"
        );
    }

    #[test]
    fn error_410_forces_relist_and_ignores_trailing_events() {
        let (shared, stats) = (Shared::new(), Stats::default());
        let mut s = state(&shared, &stats);
        s.handle(serde_json::json!({"type":"ERROR","object":{"kind":"Status","code":410,"reason":"Expired"}}));
        assert_eq!(
            s.end,
            Some(End::Gone),
            "an expired RV can never be resumed; only a relist recovers"
        );
        s.handle(pod("ADDED", "late", "50"));
        assert!(shared.store.lock().unwrap().is_empty());
        assert_eq!(s.rv, "10");
    }

    #[test]
    fn non_410_error_keeps_resume_point() {
        let (shared, stats) = (Shared::new(), Stats::default());
        let mut s = state(&shared, &stats);
        s.handle(serde_json::json!({"type":"ERROR","object":{"kind":"Status","code":500}}));
        assert_eq!(
            s.end,
            Some(End::Bad),
            "a transient server error must not trigger an expensive relist"
        );
    }

    fn in_stream_error_failures_until_relist(status: serde_json::Value) -> u32 {
        let (shared, stats) = (Shared::new(), Stats::default());
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let mut stuck = 0;
        for n in 1..=(2 * MAX_STUCK_WATCHES) {
            let mut s = state(&shared, &stats);
            s.handle(serde_json::json!({"type":"ERROR","object":status}));
            let step = after_watch_end::<String>(
                &mut backoff,
                &mut stuck,
                &Ok(()),
                s.end,
                false,
                Duration::ZERO,
            );
            if step.relist {
                return n;
            }
        }
        panic!("never relisted");
    }

    #[test]
    fn in_stream_non_retriable_4xx_error_relists_on_the_first_failure() {
        for code in [400, 403, 404] {
            assert_eq!(
                in_stream_error_failures_until_relist(
                    serde_json::json!({"kind":"Status","code":code})
                ),
                1,
                "{code}: a rejected watch will never succeed on this RV; waiting out the bound leaves the cache stale for minutes"
            );
        }
    }

    #[test]
    fn in_stream_error_without_status_code_relists_on_the_first_failure() {
        assert_eq!(
            in_stream_error_failures_until_relist(serde_json::json!({"kind":"Status"})),
            1,
            "an undecodable ERROR carries no evidence the resume point is valid; upstream relists"
        );
    }

    #[test]
    fn in_stream_429_and_5xx_errors_are_not_over_corrected_into_relists() {
        for code in [429, 500, 503] {
            assert_eq!(
                in_stream_error_failures_until_relist(
                    serde_json::json!({"kind":"Status","code":code})
                ),
                MAX_STUCK_WATCHES,
                "{code}: an overloaded or restarting server must not make every informer relist at once"
            );
        }
    }

    #[test]
    fn list_page_decodes_items_continue_token_and_resource_version() {
        let mut m = Store::<NarrowPod>::new();
        let (next, rv) = decode_page(
            r#"{"metadata":{"continue":"tok","resourceVersion":"77"},"items":[
                {"metadata":{"name":"a","namespace":"x"},"spec":{"unknown":1}},
                {"metadata":{"name":"b","namespace":"y"}}]}"#,
            &mut m,
        )
        .unwrap();
        assert_eq!((next.as_str(), rv.as_str()), ("tok", "77"));
        assert_eq!(m.len(), 2);
        assert!(m.contains("x", "a") && m.contains("y", "b"));
        let (next, _) = decode_page(
            r#"{"metadata":{"resourceVersion":"1"},"items":null}"#,
            &mut m,
        )
        .unwrap();
        assert!(next.is_empty(), "an empty list ends paging");
    }

    #[test]
    fn backoff_doubles_caps_jitters_and_resets() {
        let mut b = Backoff::new(Duration::from_millis(100), Duration::from_millis(400));
        assert_eq!(b.next_with(0.0), Duration::from_millis(100));
        assert_eq!(b.next_with(0.0), Duration::from_millis(200));
        assert_eq!(b.next_with(0.0), Duration::from_millis(400));
        assert_eq!(
            b.next_with(0.0),
            Duration::from_millis(400),
            "cap bounds worst-case recovery delay"
        );
        assert_eq!(
            b.next_with(1.0),
            Duration::from_millis(800),
            "full jitter doubles the sleep"
        );
        b.reset();
        assert_eq!(b.next_with(0.5), Duration::from_millis(150));
        let j = Backoff::new(Duration::from_secs(1), Duration::from_secs(1)).next_delay();
        assert!(j >= Duration::from_secs(1) && j <= Duration::from_secs(2));
    }

    #[test]
    fn repeated_clean_timeouts_on_a_quiet_resource_never_grow_the_delay() {
        let mut b = Backoff::new(Duration::from_millis(100), Duration::from_secs(30));
        for _ in 0..10 {
            assert_eq!(
                after_watch(&mut b, false, false, Duration::from_secs(300)),
                None,
                "a server-timed-out watch must re-watch immediately, as client-go does"
            );
        }
        assert_eq!(
            b.next_with(0.0),
            Duration::from_millis(100),
            "clean closes must not have inflated the backoff for the next real failure"
        );
    }

    #[test]
    fn instantly_closed_clean_watches_still_back_off() {
        let mut b = Backoff::new(Duration::from_millis(100), Duration::from_secs(30));
        assert!(after_watch(&mut b, false, false, Duration::ZERO).is_some());
        let second = after_watch(&mut b, false, false, Duration::ZERO).unwrap();
        assert!(
            second >= Duration::from_millis(200),
            "a server that closes every watch at once must not be hammered in a tight loop"
        );
    }

    #[test]
    fn failure_after_progress_restarts_backoff_from_initial() {
        let mut b = Backoff::new(Duration::from_millis(100), Duration::from_secs(30));
        b.next_with(0.0);
        b.next_with(0.0);
        let d = after_watch(&mut b, true, true, Duration::from_secs(5)).unwrap();
        assert!(d <= Duration::from_millis(200), "got {d:?}");
    }

    #[test]
    fn idle_timeout_and_clean_close_resume_instead_of_relisting() {
        let idle: Result<(), String> = Err("watch stream idle timeout after 300s".into());
        assert!(
            !needs_relist(&idle, None),
            "a quiet watch killed by the client idle timeout must resume from its last RV, not relist every kind"
        );
        assert!(!needs_relist::<String>(&Ok(()), None));
        assert!(!needs_relist(&idle, Some(End::Bad)));
        assert!(needs_relist::<String>(&Ok(()), Some(End::Gone)));
        assert!(needs_relist(
            &Err("watch returned HTTP 410 Gone".to_string()),
            None
        ));
    }

    /// Scripted server: answers `status_line` to the stale RV "5" and serves RV "100".
    /// Drives `after_watch_end` exactly as `run` does and returns how many watches were
    /// opened on the stale RV before the informer relisted, and whether it then converged.
    fn drive_against_rejected_rv(status_line: &str, clean_closes_between: bool) -> (u32, bool) {
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let mut stuck = 0;
        let mut rv = Some("5".to_string());
        let mut stale_watches = 0;
        for _ in 0..50 {
            let Some(cur) = rv.clone() else {
                let res: Result<(), String> = Ok(());
                let step =
                    after_watch_end(&mut backoff, &mut stuck, &res, None, true, Duration::ZERO);
                assert!(!step.relist);
                return (stale_watches, true);
            };
            assert_eq!(cur, "5");
            stale_watches += 1;
            let res: Result<(), String> = Err(format!("watch returned HTTP {status_line}"));
            let step = after_watch_end(&mut backoff, &mut stuck, &res, None, false, Duration::ZERO);
            if clean_closes_between {
                let quiet: Result<(), String> = Ok(());
                after_watch_end(
                    &mut backoff,
                    &mut stuck,
                    &quiet,
                    None,
                    false,
                    Duration::from_secs(300),
                );
            }
            if step.relist {
                rv = None;
            }
        }
        (stale_watches, false)
    }

    #[test]
    fn rv_rejected_with_a_non_410_4xx_relists_on_the_first_failure() {
        let (stale, converged) = drive_against_rejected_rv("422 Unprocessable Entity", false);
        assert!(
            converged,
            "an informer stuck on an RV the server rejects with 422 must relist, or its cache goes stale forever"
        );
        assert_eq!(
            stale, 1,
            "client-go relists on any non-outage watch error at once"
        );
    }

    #[test]
    fn outage_class_failures_relist_only_at_the_bound() {
        for status in ["429 Too Many Requests", "503 Service Unavailable"] {
            let (stale, converged) = drive_against_rejected_rv(status, false);
            assert!(
                converged,
                "{status}: an outage that outlasts the bound must relist"
            );
            assert_eq!(
                stale, MAX_STUCK_WATCHES,
                "{status}: a restart shorter than the bound must keep its resume point, or every informer relists at once"
            );
        }
    }

    #[test]
    fn clean_watch_ends_never_advance_the_stuck_counter() {
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let mut stuck = 0;
        for _ in 0..(2 * MAX_STUCK_WATCHES) {
            let step = after_watch_end::<String>(
                &mut backoff,
                &mut stuck,
                &Ok(()),
                None,
                false,
                Duration::ZERO,
            );
            assert!(
                !step.relist,
                "a quiet resource whose watch the server closes must not relist"
            );
        }
        assert_eq!(stuck, 0);
    }

    #[test]
    fn a_transient_outage_shorter_than_the_bound_keeps_its_resume_point() {
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let mut stuck = 0;
        let down: Result<(), String> = Err("connect refused".into());
        for i in 1..MAX_STUCK_WATCHES {
            let step =
                after_watch_end(&mut backoff, &mut stuck, &down, None, false, Duration::ZERO);
            assert!(!step.relist, "failure {i} of an outage must not relist: a restart would relist every kind at once");
        }
        let up = after_watch_end::<String>(
            &mut backoff,
            &mut stuck,
            &Ok(()),
            None,
            true,
            Duration::from_secs(1),
        );
        assert!(!up.relist);
        for _ in 1..MAX_STUCK_WATCHES {
            let step =
                after_watch_end(&mut backoff, &mut stuck, &down, None, false, Duration::ZERO);
            assert!(!step.relist, "progress must reset the failure count");
        }
    }

    #[test]
    fn quiet_closes_never_count_toward_the_bound() {
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let mut stuck = 0;
        for _ in 0..50 {
            let step = after_watch_end::<String>(
                &mut backoff,
                &mut stuck,
                &Ok(()),
                None,
                false,
                Duration::from_secs(300),
            );
            assert!(
                !step.relist && step.delay.is_none(),
                "idle server timeouts must resume without relist or backoff"
            );
        }
    }

    #[test]
    fn a_healthy_quiet_close_between_failures_proves_the_rv_and_resets_the_count() {
        let (stale, converged) = drive_against_rejected_rv("503 Service Unavailable", true);
        assert!(
            !converged && stale == 50,
            "a healthy close between failures proves the RV is accepted, so the count restarts and no relist happens; got {stale}"
        );
    }

    #[test]
    fn http_410_text_is_recognised_as_gone() {
        assert!(is_gone_error(&"watch returned HTTP 410 Gone"));
        assert!(!is_gone_error(
            &"watch returned HTTP 500 Internal Server Error"
        ));
    }

    #[test]
    fn field_selector_is_encoded_into_list_and_watch_urls() {
        let mut c = Config::new("/api/v1/configmaps");
        assert_eq!(c.url_base(), "/api/v1/configmaps?");
        c.field_selector = Some("metadata.name=kube-root-ca.crt".into());
        assert_eq!(
            c.url_base(),
            "/api/v1/configmaps?fieldSelector=metadata.name%3Dkube-root-ca.crt&",
            "an unencoded '=' would split the selector and cache every ConfigMap"
        );
    }

    #[test]
    fn metadata_only_config_asks_for_metadata_and_never_shares_a_full_informer() {
        let full = Config::new("/api/v1/configmaps");
        let mut meta = full.clone();
        meta.metadata_only = true;
        assert_eq!(full.accept(true), politeia::ACCEPT_JSON);
        assert_eq!(meta.accept(true), politeia::ACCEPT_METADATA_LIST);
        assert_eq!(meta.accept(false), politeia::ACCEPT_METADATA);
        assert_ne!(
            full.key(),
            meta.key(),
            "sharing one informer between full and metadata-only consumers would hand one of them the wrong shape"
        );
        assert_eq!(
            meta.url_base(),
            full.url_base(),
            "the URL itself is unchanged"
        );
    }

    #[test]
    fn metadata_list_page_decodes_into_partial_object_metadata() {
        let body = r#"{"kind":"PartialObjectMetadataList","metadata":{"resourceVersion":"7"},
            "items":[{"kind":"PartialObjectMetadata","metadata":{"name":"a","namespace":"n","uid":"u"}}]}"#;
        let mut m = Store::<crate::narrow::PartialObjectMetadata>::new();
        let (_, rv) = decode_page(body, &mut m).unwrap();
        assert_eq!(rv, "7");
        assert!(
            m.get("n", "a").is_some(),
            "metadata-only items must land in the store"
        );
    }

    #[test]
    fn continue_token_is_percent_encoded() {
        assert_eq!(enc("a=b/c+d"), "a%3Db%2Fc%2Bd");
    }
}
