//! Deletes objects whose owners are gone, and carries out foreground and orphan deletion.
//!
//! Matches upstream's `garbagecollector` (release-1.37): one metadata-only informer per
//! deletable resource found by discovery, an owner graph built from their events, and two
//! queues, `attemptToDelete` and `attemptToOrphan`. Resources are re-discovered every
//! `SYNC_PERIOD`; monitors are started and stopped to follow.
//!
//! Nothing is deleted on the graph's word alone. An object is deleted only when a live read of
//! each of its owners, by the name, kind and namespace the reference gives, finds it absent or
//! with another uid, and the delete carries the object's uid and resourceVersion as
//! preconditions. See `graph` for how tenant-written references are kept from steering that.
//! Events about invalid cross-namespace references are posted, as upstream does.

pub mod discovery;
pub mod graph;
mod logic;
#[cfg(test)]
mod tests;

use super::Ctx;
use crate::{
    api::{api_error, MERGE_PATCH},
    events::{Kind as EventKind, Recorder, Subject},
    informer::{Config, Event, Informer, WatchClient},
    workqueue::{self, Queue, RETRY},
};
use discovery::{Discovered, Resource};
use graph::{AbsentKey, Effects, Graph};
use hyper::{Method, StatusCode};
use logic::{Action, Classes, Live, LiveMeta};
use crate::client::ApiClient;
use politeia::{ACCEPT_METADATA};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

pub const NAME: &str = "garbage-collector-controller";
/// Upstream's default `--concurrent-gc-syncs`.
const WORKERS: usize = 20;
const SYNC_PERIOD: Duration = Duration::from_secs(30);
/// Upstream's `--gc-initial-sync-timeout` is not a flag of u7s-kcm; this is its default.
const INITIAL_SYNC_TIMEOUT: Duration = Duration::from_secs(60);
/// Smaller than the other informers' pages: the first list of every resource is in flight at
/// once, and each page is held in full while it decodes.
const PAGE_LIMIT: u32 = 200;
/// The running monitors discovery no longer wants. A monitor of an unavailable (stale) group
/// version keeps running: dropping it would forget the group's objects, and an owner then
/// released from foreground or orphan handling without them would have its dependents collected
/// when the group returns.
fn stopped_monitors<'a>(
    running: impl IntoIterator<Item = (&'a String, &'a Resource)>,
    want: &HashMap<String, Resource>,
    failed: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    running
        .into_iter()
        .filter(|(_, kind)| !failed.contains(&kind.api_version))
        .filter(|(p, kind)| want.get(*p) != Some(*kind))
        .map(|(p, _)| p.clone())
        .collect()
}

/// The wanted monitors still to start: none for a path already monitored, nor for a resource a
/// kept monitor (of a stale version) already covers at another version, which would list every
/// object twice into the graph.
fn new_monitors<'a>(
    running: impl IntoIterator<Item = (&'a String, &'a Resource)>,
    want: HashMap<String, Resource>,
) -> HashMap<String, Resource> {
    let running: Vec<_> = running.into_iter().collect();
    want.into_iter()
        .filter(|(p, w)| {
            !running.iter().any(|(rp, r)| {
                *rp == p || (r.group() == w.group() && r.resource == w.resource)
            })
        })
        .collect()
}

const START_BATCH: usize = 8;
const START_BATCH_WAIT: Duration = Duration::from_secs(30);
/// Upstream's `absentOwnerCache` size.
const ABSENT_CACHE: usize = 500;

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let gc = Arc::new(Gc {
        client: ctx.client.clone(),
        watch_client: ctx
            .clients
            .as_ref()
            .map_or_else(|| WatchClient::new(ctx.client.clone()), |f| f.root()),
        core: Arc::new(Core {
            graph: Mutex::default(),
            delete: workqueue::queue(),
            orphan: workqueue::queue(),
            absent: Mutex::default(),
            recorder: Recorder::new(ctx.client.clone(), NAME),
        }),
        mapper: Mutex::default(),
        monitors: Mutex::default(),
    });
    let first = loop {
        match discovery::fetch(&gc.client).await {
            Ok(d) if !d.deletable.is_empty() => break d,
            Ok(_) => tracing::warn!("discovery lists nothing to collect, retrying"),
            Err(e) => tracing::warn!("garbage collector discovery: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    gc.resync(first).await;
    gc.wait_synced().await;
    let (g1, g2, g3) = (gc.clone(), gc.clone(), gc.clone());
    tokio::select! {
        r = g1.sync_loop() => r,
        r = workqueue::serve(NAME, gc.core.delete.clone(), WORKERS, RETRY,
            move |uid| { let g = g2.clone(); async move { g.attempt_to_delete(&uid).await } }) => r,
        r = workqueue::serve("garbage-collector orphaning", gc.core.orphan.clone(), WORKERS, RETRY,
            move |uid| { let g = g3.clone(); async move { g.attempt_to_orphan(&uid).await } }) => r,
    }
}

/// What informer handlers touch. It never holds an informer, so a handler cannot keep its own
/// informer alive.
struct Core {
    graph: Mutex<Graph>,
    delete: Queue,
    orphan: Queue,
    absent: Mutex<AbsentCache>,
    recorder: Recorder,
}

impl Core {
    fn observe(&self, kind: &Arc<Resource>, ev: &Event<graph::GcObject>) {
        let fx = {
            let mut g = self.graph.lock().unwrap();
            match ev {
                Event::Applied { old, new } => g.upsert(kind, old.as_deref(), new.clone()),
                Event::Deleted(o) => g.remove(&o.metadata.uid),
            }
        };
        self.apply(fx);
    }

    fn apply(&self, fx: Effects) {
        for u in fx.delete {
            self.delete.add(&*u);
        }
        for u in fx.orphan {
            self.orphan.add(&*u);
        }
        {
            let mut a = self.absent.lock().unwrap();
            for k in fx.absent {
                a.add(k);
            }
        }
        for (dep, r) in fx.invalid_namespace {
            let Some((obj, kind)) = self.graph.lock().unwrap().get(&dep) else {
                continue;
            };
            let m = &obj.metadata;
            self.recorder.emit(
                &Subject {
                    api_version: &kind.api_version,
                    kind: &kind.kind,
                    namespace: m.ns(),
                    name: &m.name,
                    uid: &m.uid,
                },
                EventKind::Warning,
                "OwnerRefInvalidNamespace",
                format!(
                    "ownerRef [{}/{}, namespace: {}, name: {}, uid: {}] does not exist in namespace {:?}",
                    r.api_version,
                    r.kind,
                    m.ns(),
                    r.name,
                    r.uid,
                    m.ns()
                ),
            );
        }
    }
}

/// Owners a live lookup found absent: asked again only after the entry is evicted.
#[derive(Default)]
struct AbsentCache {
    set: HashSet<AbsentKey>,
    order: VecDeque<AbsentKey>,
}

impl AbsentCache {
    fn add(&mut self, k: AbsentKey) {
        if !self.set.insert(k.clone()) {
            return;
        }
        self.order.push_back(k);
        if self.order.len() > ABSENT_CACHE {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }

    fn has(&self, k: &AbsentKey) -> bool {
        self.set.contains(k)
    }
}

struct Monitor {
    informer: Informer<graph::GcObject>,
    kind: Arc<Resource>,
}

struct Gc {
    client: Arc<ApiClient>,
    /// Lists and watches of the monitors. Upstream builds them on the shared root client, so a
    /// per-controller identity's watch cap never sees them; reads of owners and writes stay on
    /// `client`.
    watch_client: WatchClient,
    core: Arc<Core>,
    /// `(apiVersion, kind)` to the resource that serves it.
    mapper: Mutex<HashMap<(String, String), Arc<Resource>>>,
    monitors: Mutex<HashMap<String, Monitor>>,
}

/// How a write ended: the object may have been deleted since it was read.
enum Sent {
    Done,
    Gone,
}

impl Gc {
    /// Starts monitors for resources that appeared and stops those that went away.
    ///
    /// New monitors start `START_BATCH` at a time: all of them listing at once is a spike of
    /// in-flight pages here and of requests the apiserver answers with 429.
    async fn resync(&self, mut d: Discovered) {
        if let Some(why) = d.failure() {
            tracing::info!("failed to discover some groups: {why}");
        }
        {
            let mut mapper = self.mapper.lock().unwrap();
            d.keep_failed(&mapper);
            *mapper = std::mem::take(&mut d.mapper);
        }
        let mut want: HashMap<String, Resource> =
            d.deletable.into_iter().map(|r| (r.path(), r)).collect();
        {
            let mut monitors = self.monitors.lock().unwrap();
            let gone = stopped_monitors(
                monitors.iter().map(|(p, m)| (p, &*m.kind)),
                &want,
                &d.failed,
            );
            for p in gone {
                if let Some(m) = monitors.remove(&p) {
                    drop(m.informer);
                    self.core.graph.lock().unwrap().forget_kind(&m.kind);
                    tracing::info!("stopped monitoring {p}");
                }
            }
            want = new_monitors(monitors.iter().map(|(p, m)| (p, &*m.kind)), want);
        }
        let mut starting: Vec<(String, Resource)> = want.into_iter().collect();
        while !starting.is_empty() {
            let batch: Vec<_> = starting.drain(..starting.len().min(START_BATCH)).collect();
            let paths: Vec<String> = batch.iter().map(|(p, _)| p.clone()).collect();
            for (path, res) in batch {
                self.start(path, res);
            }
            let synced = tokio::time::timeout(START_BATCH_WAIT, async {
                while !self.synced(&paths) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            if synced.is_err() {
                tracing::warn!("monitors did not sync within {START_BATCH_WAIT:?}: {paths:?}");
            }
        }
    }

    fn start(&self, path: String, res: Resource) {
        let kind = Arc::new(res);
        let informer = Informer::spawn(
            self.watch_client.clone(),
            Config {
                page_limit: PAGE_LIMIT,
                metadata_only: true,
                ..Config::new(path.clone())
            },
        );
        let (core, k) = (self.core.clone(), kind.clone());
        informer.subscribe(move |ev| core.observe(&k, ev));
        tracing::info!("monitoring {path}");
        self.monitors
            .lock()
            .unwrap()
            .insert(path, Monitor { informer, kind });
    }

    fn synced(&self, paths: &[String]) -> bool {
        let m = self.monitors.lock().unwrap();
        paths
            .iter()
            .all(|p| m.get(p).is_none_or(|m| m.informer.is_synced()))
    }

    fn all_synced(&self) -> bool {
        self.monitors
            .lock()
            .unwrap()
            .values()
            .all(|m| m.informer.is_synced())
    }

    /// Waits for the first list of every monitor, so the graph is complete before anything is
    /// orphaned; gives up waiting after `INITIAL_SYNC_TIMEOUT`, as upstream does.
    async fn wait_synced(&self) {
        let waited = tokio::time::timeout(INITIAL_SYNC_TIMEOUT, async {
            while !self.all_synced() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        match waited {
            Ok(()) => tracing::info!("garbage collector: all resource monitors have synced"),
            Err(_) => tracing::warn!(
                "garbage collector: not all resource monitors could be synced, proceeding anyway"
            ),
        }
    }

    /// Follows discovery; fails if a monitor's informer died, since its cache would go stale.
    async fn sync_loop(self: Arc<Self>) -> Result<(), String> {
        loop {
            tokio::time::sleep(SYNC_PERIOD).await;
            let stopped: Vec<_> = self
                .monitors
                .lock()
                .unwrap()
                .values()
                .map(|m| m.informer.stopped())
                .collect();
            for s in stopped {
                if let Ok(why) = tokio::time::timeout(Duration::ZERO, s).await {
                    return Err(why);
                }
            }
            match discovery::fetch(&self.client).await {
                Ok(d) if d.deletable.is_empty() => {
                    tracing::debug!("no resources reported by discovery, skipping sync")
                }
                Ok(d) => self.resync(d).await,
                Err(e) => tracing::warn!("garbage collector discovery: {e}"),
            }
        }
    }

    async fn get_live(&self, path: &str) -> Result<Option<Live>, String> {
        let (st, body) = self
            .client
            .request_accept(Method::GET, path, ACCEPT_METADATA)
            .await
            .map_err(|e| format!("GET {path}: {e:#}"))?;
        if st == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !st.is_success() {
            return Err(api_error(&format!("GET {path}"), st, &body));
        }
        serde_json::from_str(&body)
            .map(Some)
            .map_err(|e| format!("GET {path}: {e}"))
    }

    async fn write(
        &self,
        method: Method,
        path: &str,
        body: String,
        content_type: &str,
    ) -> Result<Sent, String> {
        let (st, resp) = self
            .client
            .request_with_content_type(method.clone(), path, Some(body), content_type)
            .await
            .map_err(|e| format!("{method} {path}: {e:#}"))?;
        match st {
            s if s.is_success() => Ok(Sent::Done),
            StatusCode::NOT_FOUND => Ok(Sent::Gone),
            s => Err(api_error(&format!("{method} {path}"), s, &resp)),
        }
    }

    fn forget_node(&self, uid: &str) {
        let fx = self.core.graph.lock().unwrap().remove(uid);
        self.core.apply(fx);
    }

    /// Upstream's `attemptToDeleteWorker`/`attemptToDeleteItem`.
    async fn attempt_to_delete(&self, uid: &str) -> Result<(), String> {
        let (obj, kind, quick) = {
            let g = self.core.graph.lock().unwrap();
            let Some((obj, kind)) = g.get(uid) else {
                return Ok(());
            };
            let m = &obj.metadata;
            let waiting = m.deleting_dependents();
            // An unmanaged object is never collected, but a foreground delete the user asked
            // for on it still has to finish: that path only releases its own finalizer.
            let quick = (g.is_unmanaged(uid) && !waiting)
                || (m.deleting && !waiting)
                || (!waiting && (m.owners.is_empty() || g.owners_all_present(uid)));
            (obj, kind, quick)
        };
        if quick {
            return Ok(());
        }
        let m = &obj.metadata;
        let path = kind.object_path(m.ns(), &m.name);
        let latest = match self.get_live(&path).await? {
            Some(l) if *l.metadata.uid == *m.uid => l.metadata,
            _ => {
                self.forget_node(uid);
                return Ok(());
            }
        };
        if m.deleting_dependents() {
            return self.process_deleting_dependents(uid, &path, &latest).await;
        }
        if latest.owners().is_empty() {
            return Ok(());
        }
        let Some(classes) = self.classify(m.ns(), &latest).await? else {
            return Ok(());
        };
        let (has_dependents, dependent_waiting) = {
            let g = self.core.graph.lock().unwrap();
            let deps = g.dependents_of(uid);
            let waiting = deps.iter().any(|(d, _)| {
                g.get(d)
                    .is_some_and(|(o, _)| o.metadata.deleting_dependents())
            });
            (!deps.is_empty(), waiting)
        };
        match logic::decide(&latest, &classes, has_dependents, dependent_waiting) {
            Action::Nothing => Ok(()),
            Action::RemoveRefs(uids) => {
                let uids: Vec<&str> = uids.iter().map(String::as_str).collect();
                let rest = logic::without_owners(&latest, &uids);
                self.patch(&path, logic::owners_patch(&latest, &rest))
                    .await
                    .map(drop)
            }
            Action::Delete { policy, unblock } => {
                if unblock {
                    let body = logic::owners_patch(&latest, &logic::unblocked(&latest));
                    if let Sent::Gone = self.patch(&path, body).await? {
                        self.forget_node(uid);
                        return Ok(());
                    }
                }
                let body = logic::delete_body(
                    policy,
                    &latest.uid,
                    match unblock {
                        true => None,
                        false => latest.resource_version.as_deref(),
                    },
                );
                if let Sent::Gone = self.write(Method::DELETE, &path, body, "application/json").await? {
                    self.forget_node(uid);
                }
                Ok(())
            }
        }
    }

    async fn patch(&self, path: &str, body: String) -> Result<Sent, String> {
        self.write(Method::PATCH, path, body, MERGE_PATCH).await
    }

    /// Looks each owner reference of `item` up live. `None` means the object cannot be judged,
    /// and a retry would not change that: a cluster-scoped object names a namespaced owner.
    async fn classify(&self, ns: &str, item: &LiveMeta) -> Result<Option<Classes>, String> {
        let mut c = Classes::default();
        for r in item.owners() {
            let key = |namespace: &str| AbsentKey {
                api_version: r.api_version.as_str().into(),
                kind: r.kind.as_str().into(),
                name: r.name.as_str().into(),
                uid: r.uid.as_str().into(),
                namespace: namespace.into(),
            };
            {
                let a = self.core.absent.lock().unwrap();
                if a.has(&key("")) || a.has(&key(ns)) {
                    c.dangling.push(r.uid.clone());
                    continue;
                }
            }
            if r.name.is_empty() || r.uid.is_empty() {
                c.dangling.push(r.uid.clone());
                continue;
            }
            let mapped = self
                .mapper
                .lock()
                .unwrap()
                .get(&(r.api_version.clone(), r.kind.clone()))
                .cloned()
                .ok_or_else(|| {
                    format!("unable to get REST mapping for {}/{}", r.api_version, r.kind)
                })?;
            if ns.is_empty() && mapped.namespaced {
                tracing::debug!(
                    "cluster-scoped object refers to namespaced owner {}/{} {}",
                    r.api_version,
                    r.kind,
                    r.name
                );
                return Ok(None);
            }
            let scope = if mapped.namespaced { ns } else { "" };
            let absent = || key(scope);
            match self.get_live(&mapped.object_path(scope, &r.name)).await? {
                None => {
                    self.core.absent.lock().unwrap().add(absent());
                    c.dangling.push(r.uid.clone());
                }
                Some(o) if o.metadata.uid != r.uid => {
                    self.core.absent.lock().unwrap().add(absent());
                    c.dangling.push(r.uid.clone());
                }
                Some(o) if o.metadata.deleting_dependents() => c.waiting.push(r.uid.clone()),
                Some(_) => c.solid.push(r.uid.clone()),
            }
        }
        Ok(Some(c))
    }

    /// An object deleted with `foregroundDeletion`: once nothing blocks on its dependents, the
    /// finalizer comes off and it goes; until then the dependents are pushed to be deleted.
    async fn process_deleting_dependents(
        &self,
        uid: &str,
        path: &str,
        latest: &LiveMeta,
    ) -> Result<(), String> {
        if !self.all_synced() {
            return Err("resource monitors are not synced yet".into());
        }
        let blocking = self.core.graph.lock().unwrap().blocking_dependents(uid);
        if blocking.is_empty() {
            return self.remove_finalizer(path, latest, graph::FOREGROUND_FINALIZER).await;
        }
        let g = self.core.graph.lock().unwrap();
        for dep in blocking {
            if g.get(&dep)
                .is_some_and(|(o, _)| !o.metadata.deleting_dependents())
            {
                self.core.delete.add(&*dep);
            }
        }
        Ok(())
    }

    async fn remove_finalizer(&self, path: &str, live: &LiveMeta, f: &str) -> Result<(), String> {
        match logic::finalizer_patch(live, f) {
            Some(body) => self.patch(path, body).await.map(drop),
            None => Ok(()),
        }
    }

    /// Upstream's `attemptToOrphanWorker`: strip the owner from each dependent, then release
    /// the owner from its `orphan` finalizer. The owner is released only after every dependent
    /// was rewritten, so an interrupted pass is retried and no dependent is collected.
    async fn attempt_to_orphan(&self, uid: &str) -> Result<(), String> {
        if !self.all_synced() {
            return Err("resource monitors are not synced yet".into());
        }
        let (owner, kind, deps) = {
            let g = self.core.graph.lock().unwrap();
            let Some((owner, kind)) = g.get(uid) else {
                return Ok(());
            };
            let deps: Vec<_> = g
                .dependents_of(uid)
                .into_iter()
                .filter_map(|(d, _)| g.get(&d))
                .collect();
            (owner, kind, deps)
        };
        let mut failed = Vec::new();
        for (dep, dkind) in deps {
            let m = &dep.metadata;
            let path = dkind.object_path(m.ns(), &m.name);
            if let Err(e) = self.orphan_one(&path, &m.uid, uid).await {
                failed.push(format!("orphaning {path} failed, {e}"));
            }
        }
        if !failed.is_empty() {
            return Err(format!(
                "failed to orphan dependents of owner {}: {}",
                uid,
                failed.join("; ")
            ));
        }
        let path = kind.object_path(owner.metadata.ns(), &owner.metadata.name);
        match self.get_live(&path).await? {
            Some(l) if *l.metadata.uid == *owner.metadata.uid => {
                self.remove_finalizer(&path, &l.metadata, graph::ORPHAN_FINALIZER)
                    .await
            }
            _ => Ok(()),
        }
    }

    async fn orphan_one(&self, path: &str, dep_uid: &str, owner_uid: &str) -> Result<(), String> {
        let Some(l) = self.get_live(path).await? else {
            return Ok(());
        };
        if l.metadata.uid != dep_uid || !l.metadata.owners().iter().any(|r| r.uid == owner_uid) {
            return Ok(());
        }
        let rest = logic::without_owners(&l.metadata, &[owner_uid]);
        self.patch(path, logic::owners_patch(&l.metadata, &rest))
            .await
            .map(drop)
    }
}
