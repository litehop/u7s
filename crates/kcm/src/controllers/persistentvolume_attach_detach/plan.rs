//! Per-node attach and detach decisions as a pure function of what pods need, what is attached
//! and which VolumeAttachments exist.

use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    time::{Duration, Instant},
};

/// Upstream's `maxWaitForUnmountDuration`: how long a volume the kubelet still reports in use
/// is kept attached after no pod needs it.
pub const MAX_WAIT_FOR_UNMOUNT: Duration = Duration::from_secs(6 * 60);

/// How long a VolumeAttachment nothing refers to must stay unreferenced before it is deleted.
/// Upstream never sweeps VolumeAttachments by name (it detaches from node status); this sweep
/// only reaps attachments whose attacher never reported them, so it must outwait informer and
/// desired-state lag. A heuristic equal to the controller's resync tick, not a measured bound
/// on that lag.
pub const STRAY_GRACE: Duration = Duration::from_secs(30);

/// The VolumeAttachment name kubelet looks up for a CSI volume; it must match exactly.
pub fn attach_id(handle: &str, driver: &str, node: &str) -> String {
    let digest = Sha256::digest(format!("{handle}{driver}{node}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("csi-{hex}")
}

/// Whether `name` has the shape `attach_id` produces; VolumeAttachments created by anyone else
/// are not ours to delete.
fn is_attach_id(name: &str) -> bool {
    name.strip_prefix("csi-")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub fn unique_name(driver: &str, handle: &str) -> String {
    format!("kubernetes.io/csi/{driver}^{handle}")
}

pub fn parse_unique(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix("kubernetes.io/csi/")?.split_once('^')
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub pv: String,
    pub driver: String,
    pub handle: String,
    /// More than one node must not attach it (no multi-node access mode).
    pub exclusive: bool,
    /// `(namespace, name, uid)` of the pods on this node that use it.
    pub pods: Vec<(String, String, String)>,
}

impl Wanted {
    pub fn unique(&self) -> String {
        unique_name(&self.driver, &self.handle)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Va {
    pub deleting: bool,
    pub attached: bool,
    pub pv: String,
}

/// Names of the VolumeAttachments of volumes the kubelet still reports in use on `node`. Derived
/// from the node status alone, so it holds when the PV is already gone.
pub fn in_use_attach_ids(in_use: &BTreeSet<String>, node: &str) -> BTreeSet<String> {
    in_use
        .iter()
        .filter_map(|n| parse_unique(n))
        .map(|(driver, handle)| attach_id(handle, driver, node))
        .collect()
}

pub struct Input<'a> {
    pub node: &'a str,
    /// The desired state has been built from every pod at least once.
    pub populated: bool,
    /// PVs that a pod on this node claims but whose attachability cannot be settled yet (not
    /// Bound, driver unknown); their attachments must not be swept.
    pub undetermined: &'a BTreeSet<String>,
    pub wanted: &'a [Wanted],
    /// `node.status.volumesAttached` names.
    pub attached: &'a [String],
    /// `node.status.volumesInUse` names.
    pub in_use: &'a BTreeSet<String>,
    /// VolumeAttachments of this node by name.
    pub vas: &'a HashMap<String, Va>,
    /// Whether a live VolumeAttachment of this PV exists on another node.
    pub attached_elsewhere: &'a dyn Fn(&str) -> bool,
    /// How long a volume has been unneeded.
    pub unneeded_for: &'a dyn Fn(&str) -> Duration,
}

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub create: Vec<Wanted>,
    /// Wanted but exclusive and attached elsewhere.
    pub blocked: Vec<Wanted>,
    pub delete: Vec<String>,
    /// Unreferenced attachments still inside `STRAY_GRACE`; their timers must keep running.
    pub stray_pending: Vec<String>,
    /// The new `node.status.volumesAttached` names.
    pub attached: BTreeSet<String>,
    /// Something is still converging; look again soon.
    pub settling: bool,
}

/// VolumeAttachments this controller created that the informer may not show yet. Upstream
/// records an attach in its actual state of the world on create and keeps it until detach, with
/// no age limit; an expiry would reopen the double-attach window under a slow informer. Entries
/// clear only when the informer shows the VolumeAttachment, the create definitively fails, or we
/// delete it.
#[derive(Default)]
pub struct Created(HashMap<String, Entry>);

struct Entry {
    pv: String,
    node: String,
    /// The create errored at transport level, so the apiserver may or may not have it.
    uncertain: bool,
}

impl Created {
    pub fn record(&mut self, id: &str, pv: &str, node: &str) {
        self.0.insert(
            id.to_owned(),
            Entry { pv: pv.to_owned(), node: node.to_owned(), uncertain: false },
        );
    }

    /// The create failed or the VolumeAttachment is being deleted.
    pub fn forget(&mut self, id: &str) {
        self.0.remove(id);
    }

    pub fn mark_uncertain(&mut self, id: &str) {
        if let Some(e) = self.0.get_mut(id) {
            e.uncertain = true;
        }
    }

    /// Entries whose create outcome is unknown and must be read from the apiserver.
    pub fn uncertain(&self) -> Vec<String> {
        self.0.iter().filter(|(_, e)| e.uncertain).map(|(id, _)| id.clone()).collect()
    }

    /// The apiserver confirmed the VolumeAttachment exists; the informer will show it.
    pub fn confirm(&mut self, id: &str) {
        if let Some(e) = self.0.get_mut(id) {
            e.uncertain = false;
        }
    }

    /// Whether a not-yet-observed create attaches `pv` to a node other than `node`. Entries the
    /// informer now shows (`observed`) are dropped.
    pub fn blocks(&mut self, pv: &str, node: &str, observed: &dyn Fn(&str) -> bool) -> bool {
        self.0.retain(|id, _| !observed(id));
        self.0.values().any(|e| e.pv == pv && e.node != node)
    }
}

/// How a VolumeAttachment create ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Post {
    /// Created, or already there.
    Done,
    /// The apiserver answered with a failure.
    Rejected,
    /// No answer; the apiserver may or may not have it.
    Transport,
}

/// Tracks a create before it is sent, then settles the entry by its outcome.
pub fn begin_create(created: &mut Created, id: &str, pv: &str, node: &str) {
    created.record(id, pv, node);
}

pub fn finish_create(created: &mut Created, id: &str, outcome: Post) {
    match outcome {
        Post::Done => {}
        Post::Rejected => created.forget(id),
        Post::Transport => created.mark_uncertain(id),
    }
}

/// Settles every uncertain entry from an apiserver read; `exists` returns whether the
/// VolumeAttachment is there, or the read error that leaves the entry uncertain.
pub async fn resolve_uncertain<F, Fut>(created: &std::sync::Mutex<Created>, exists: F) -> Result<(), String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<bool, String>>,
{
    let ids = created.lock().unwrap().uncertain();
    for id in ids {
        if exists(id.clone()).await? {
            created.lock().unwrap().confirm(&id);
        } else {
            created.lock().unwrap().forget(&id);
        }
    }
    Ok(())
}

/// Whether the exclusive volume `pv` is attached, or being attached by us, on a node other than
/// `node`. `cached` is the informer's VolumeAttachments as (node, deleting, volume).
pub fn attached_elsewhere<'a>(
    cached: impl IntoIterator<Item = (&'a str, bool, Option<&'a str>)>,
    created: &mut Created,
    pv: &str,
    node: &str,
    observed: &dyn Fn(&str) -> bool,
) -> bool {
    cached
        .into_iter()
        .any(|(n, deleting, p)| n != node && !deleting && p == Some(pv))
        || created.blocks(pv, node, observed)
}

pub fn plan(i: &Input) -> Plan {
    let mut p = Plan::default();
    let mut wanted_names = BTreeSet::new();
    for w in i.wanted {
        let unique = w.unique();
        wanted_names.insert(unique.clone());
        match i.vas.get(&attach_id(&w.handle, &w.driver, i.node)) {
            None if w.exclusive && (i.attached_elsewhere)(&w.pv) => {
                p.blocked.push(w.clone());
                p.settling = true;
            }
            None => {
                p.create.push(w.clone());
                p.settling = true;
            }
            Some(va) if va.deleting => p.settling = true,
            Some(va) if va.attached => {
                p.attached.insert(unique);
            }
            Some(_) => p.settling = true,
        }
    }
    let mut tracked = BTreeSet::new();
    for name in i.attached {
        if wanted_names.contains(name) {
            continue;
        }
        let Some((driver, handle)) = parse_unique(name) else {
            p.attached.insert(name.clone());
            continue;
        };
        let id = attach_id(handle, driver, i.node);
        tracked.insert(id.clone());
        let Some(va) = i.vas.get(&id) else {
            continue;
        };
        p.attached.insert(name.clone());
        p.settling = true;
        let waiting = i.in_use.contains(name) && (i.unneeded_for)(name) < MAX_WAIT_FOR_UNMOUNT;
        if !va.deleting && !waiting {
            p.delete.push(id);
        }
    }
    // An attachment whose attacher never reported it is absent from the node status, yet must
    // still go once nothing needs it.
    for w in i.wanted {
        tracked.insert(attach_id(&w.handle, &w.driver, i.node));
    }
    let mounted = in_use_attach_ids(i.in_use, i.node);
    let mut stray: Vec<_> = i
        .vas
        .iter()
        .filter(|(id, va)| {
            !va.deleting
                && is_attach_id(id)
                && !tracked.contains(*id)
                && !i.undetermined.contains(&va.pv)
                && !mounted.contains(*id)
        })
        .map(|(id, _)| id.clone())
        .collect();
    stray.sort();
    if i.populated {
        for id in stray {
            if (i.unneeded_for)(&id) >= STRAY_GRACE {
                p.delete.push(id);
            } else {
                p.stray_pending.push(id);
            }
        }
    }
    if !p.delete.is_empty() || !p.stray_pending.is_empty() {
        p.settling = true;
    }
    p
}

/// Records when each stray attachment of `node` was first seen unreferenced (`timers` is keyed
/// `node/name`). Entries of attachments no longer pending or being deleted are dropped, so an
/// attachment wanted again and then unwanted restarts its grace.
pub fn track_stray(timers: &mut HashMap<String, Instant>, node: &str, p: &Plan, now: Instant) {
    let prefix = format!("{node}/");
    timers.retain(|k, _| {
        k.strip_prefix(&prefix)
            .is_none_or(|id| p.stray_pending.iter().chain(&p.delete).any(|s| s == id))
    });
    for id in &p.stray_pending {
        timers.entry(format!("{prefix}{id}")).or_insert(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: [(&str, bool, Option<&str>); 0] = [];

    #[test]
    fn create_the_informer_has_not_shown_yet_blocks_the_volume_on_other_nodes() {
        let mut c = Created::default();
        c.record("va-a", "pv1", "node-a");
        let lagging = |_: &str| false;
        assert!(
            attached_elsewhere(NONE, &mut c, "pv1", "node-b", &lagging),
            "a second node would attach the exclusive volume too and two nodes would write one disk"
        );
        assert!(
            !attached_elsewhere(NONE, &mut c, "pv1", "node-a", &lagging),
            "the creating node is not blocked by itself"
        );
        assert!(
            !attached_elsewhere(NONE, &mut c, "pv2", "node-b", &lagging),
            "other volumes are unaffected"
        );
    }

    #[test]
    fn cached_attachment_on_another_node_blocks_unless_deleting() {
        let mut c = Created::default();
        let lagging = |_: &str| false;
        assert!(attached_elsewhere([("node-a", false, Some("pv1"))], &mut c, "pv1", "node-b", &lagging));
        assert!(
            !attached_elsewhere([("node-a", true, Some("pv1"))], &mut c, "pv1", "node-b", &lagging),
            "a deleting attachment is detaching, the volume must be free to move"
        );
    }

    #[test]
    fn entry_is_dropped_only_when_observed_failed_or_deleted_never_by_age() {
        let mut c = Created::default();
        let lagging = |_: &str| false;
        c.record("va-a", "pv1", "node-a");
        assert!(!c.blocks("pv1", "node-b", &|id| id == "va-a"), "the informer's own view takes over");
        c.record("va-a", "pv1", "node-a");
        c.forget("va-a");
        assert!(!c.blocks("pv1", "node-b", &lagging), "a failed create must not strand the volume");
        c.record("va-a", "pv1", "node-a");
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            c.blocks("pv1", "node-b", &lagging),
            "a slow informer must not let the volume attach a second time"
        );
    }

    #[test]
    fn transport_error_entry_is_resolved_by_reading_the_apiserver() {
        let mut c = Created::default();
        c.record("va-a", "pv1", "node-a");
        assert!(c.uncertain().is_empty());
        c.mark_uncertain("va-a");
        assert_eq!(c.uncertain(), vec!["va-a".to_owned()]);
        c.confirm("va-a");
        assert!(c.uncertain().is_empty(), "a confirmed attachment waits for the informer, not another read");
        assert!(c.blocks("pv1", "node-b", &|_| false), "confirmed entries keep blocking");
        c.mark_uncertain("va-a");
        c.forget("va-a");
        assert!(c.uncertain().is_empty());
        assert!(
            !c.blocks("pv1", "node-b", &|_| false),
            "a 404 forgets the entry so the volume is not stranded"
        );
    }

    fn blocks_b(c: &mut Created) -> bool {
        c.blocks("pv1", "node-b", &|_| false)
    }

    #[test]
    fn create_outcome_decides_whether_the_volume_stays_blocked_on_other_nodes() {
        let mut c = Created::default();
        begin_create(&mut c, "va-a", "pv1", "node-a");
        assert!(blocks_b(&mut c), "an in-flight create must already block a second node");
        finish_create(&mut c, "va-a", Post::Done);
        assert!(blocks_b(&mut c), "a successful create blocks until the informer shows it");
        finish_create(&mut c, "va-a", Post::Rejected);
        assert!(!blocks_b(&mut c), "a rejected create must not strand the volume");

        begin_create(&mut c, "va-a", "pv1", "node-a");
        finish_create(&mut c, "va-a", Post::Transport);
        assert_eq!(
            c.uncertain(),
            vec!["va-a".to_owned()],
            "a transport error leaves the create unknown; it must be read back, not assumed"
        );
        assert!(blocks_b(&mut c), "an unknown create may exist, so it keeps blocking");
    }

    #[tokio::test]
    async fn uncertain_entries_are_settled_from_the_apiserver_read() {
        let created = std::sync::Mutex::new(Created::default());
        {
            let mut c = created.lock().unwrap();
            for (id, pv) in [("va-there", "pv1"), ("va-gone", "pv2")] {
                begin_create(&mut c, id, pv, "node-a");
                finish_create(&mut c, id, Post::Transport);
            }
        }
        resolve_uncertain(&created, |id| async move { Ok(id == "va-there") }).await.unwrap();
        {
            let mut c = created.lock().unwrap();
            assert!(c.uncertain().is_empty(), "nothing stays uncertain after a successful read");
            assert!(c.blocks("pv1", "node-b", &|_| false), "an existing attachment keeps blocking");
            assert!(!c.blocks("pv2", "node-b", &|_| false), "a 404 means the create never landed; the volume is free");
        }

        finish_create(&mut created.lock().unwrap(), "va-there", Post::Transport);
        let r = resolve_uncertain(&created, |_| async { Err("down".to_owned()) }).await;
        assert!(r.is_err(), "a failed read is retried, not treated as absent");
        assert_eq!(created.lock().unwrap().uncertain().len(), 1);
    }

    fn w(handle: &str) -> Wanted {
        Wanted {
            pv: format!("pv-{handle}"),
            driver: "hostpath.csi.k8s.io".into(),
            handle: handle.into(),
            exclusive: true,
            pods: vec![("n".into(), "p".into(), "u".into())],
        }
    }

    struct Fixture {
        wanted: Vec<Wanted>,
        attached: Vec<String>,
        in_use: BTreeSet<String>,
        vas: HashMap<String, Va>,
        elsewhere: bool,
        unneeded: Duration,
        populated: bool,
        undetermined: BTreeSet<String>,
    }

    impl Fixture {
        fn new() -> Self {
            Fixture {
                wanted: vec![],
                attached: vec![],
                in_use: BTreeSet::new(),
                vas: HashMap::new(),
                elsewhere: false,
                unneeded: Duration::ZERO,
                populated: true,
                undetermined: BTreeSet::new(),
            }
        }

        fn plan(&self) -> Plan {
            let (e, u) = (self.elsewhere, self.unneeded);
            plan(&Input {
                node: "node1",
                populated: self.populated,
                undetermined: &self.undetermined,
                wanted: &self.wanted,
                attached: &self.attached,
                in_use: &self.in_use,
                vas: &self.vas,
                attached_elsewhere: &move |_| e,
                unneeded_for: &move |_| u,
            })
        }
    }

    fn va_id(h: &str) -> String {
        attach_id(h, "hostpath.csi.k8s.io", "node1")
    }

    fn va(deleting: bool, attached: bool) -> Va {
        Va {
            deleting,
            attached,
            pv: String::new(),
        }
    }

    #[test]
    fn attachment_name_matches_kubelets_lookup_so_it_can_find_the_attachment() {
        let id = attach_id("vol-1", "hostpath.csi.k8s.io", "node1");
        assert!(id.starts_with("csi-") && id.len() == 4 + 64, "{id}");
        assert_eq!(
            attach_id("", "", ""),
            "csi-e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "sha256 of the empty string pins the algorithm and the csi- prefix"
        );
    }

    #[test]
    fn unique_name_round_trips() {
        let n = unique_name("d.example", "h-1");
        assert_eq!(n, "kubernetes.io/csi/d.example^h-1");
        assert_eq!(parse_unique(&n), Some(("d.example", "h-1")));
        assert_eq!(parse_unique("kubernetes.io/other/x"), None);
    }

    #[test]
    fn needed_volume_without_attachment_is_attached() {
        let mut f = Fixture::new();
        f.wanted = vec![w("a")];
        let p = f.plan();
        assert_eq!(p.create.len(), 1);
        assert!(
            p.attached.is_empty(),
            "not advertised before the driver attached it"
        );
    }

    #[test]
    fn volume_is_advertised_only_once_the_driver_reports_attached() {
        let mut f = Fixture::new();
        f.wanted = vec![w("a")];
        f.vas.insert(va_id("a"), va(false, false));
        assert!(f.plan().attached.is_empty() && f.plan().settling);
        f.vas.insert(va_id("a"), va(false, true));
        let p = f.plan();
        assert!(p.attached.contains(&w("a").unique()) && p.create.is_empty() && !p.settling);
    }

    #[test]
    fn exclusive_volume_attached_to_another_node_is_blocked_not_double_attached() {
        let mut f = Fixture::new();
        f.wanted = vec![w("a")];
        f.elsewhere = true;
        let p = f.plan();
        assert!(
            p.create.is_empty() && p.blocked.len() == 1,
            "a RWO volume on two nodes corrupts data"
        );
    }

    #[test]
    fn unneeded_volume_still_in_use_waits_then_detaches_after_the_unmount_window() {
        let mut f = Fixture::new();
        let name = w("a").unique();
        f.attached = vec![name.clone()];
        f.vas.insert(va_id("a"), va(false, true));
        f.in_use.insert(name.clone());
        f.unneeded = Duration::from_secs(10);
        let p = f.plan();
        assert!(
            p.delete.is_empty() && p.attached.contains(&name),
            "kubelet may still have it mounted"
        );
        f.unneeded = MAX_WAIT_FOR_UNMOUNT;
        assert_eq!(f.plan().delete, vec![va_id("a")]);
    }

    #[test]
    fn unneeded_volume_the_kubelet_released_is_detached_at_once() {
        let mut f = Fixture::new();
        f.attached = vec![w("a").unique()];
        f.vas.insert(va_id("a"), va(false, true));
        assert_eq!(f.plan().delete, vec![va_id("a")]);
    }

    #[test]
    fn detached_volume_leaves_the_node_status_and_foreign_entries_are_kept() {
        let mut f = Fixture::new();
        f.attached = vec![w("a").unique(), "kubernetes.io/aws-ebs/vol-1".into()];
        let p = f.plan();
        assert!(
            !p.attached.contains(&w("a").unique()),
            "attachment gone means detached"
        );
        assert!(
            p.attached.contains("kubernetes.io/aws-ebs/vol-1"),
            "not ours to touch"
        );
        assert!(p.delete.is_empty());
    }

    #[test]
    fn never_attached_attachment_is_deleted_once_no_pod_needs_it() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        f.unneeded = STRAY_GRACE;
        let p = f.plan();
        assert_eq!(
            p.delete,
            vec![va_id("a")],
            "an attacher that never set status.attached leaves the node status empty; the attachment would otherwise outlive its pod forever"
        );
        assert!(p.settling);
    }

    #[test]
    fn stray_attachment_is_deleted_only_after_the_grace_period() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        f.unneeded = STRAY_GRACE - Duration::from_secs(1);
        let p = f.plan();
        assert!(
            p.delete.is_empty() && p.stray_pending == vec![va_id("a")] && p.settling,
            "deleting on first sight detaches a volume whose pod the desired state has not caught up with"
        );
    }

    #[test]
    fn attachment_wanted_again_within_grace_is_kept() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        f.unneeded = STRAY_GRACE;
        assert_eq!(f.plan().delete, vec![va_id("a")]);
        f.wanted = vec![w("a")];
        let p = f.plan();
        assert!(
            p.delete.is_empty() && p.stray_pending.is_empty(),
            "a pod that appears in the desired state must keep its attachment"
        );
    }

    #[test]
    fn stray_attachment_in_use_by_the_kubelet_is_never_swept() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        f.unneeded = STRAY_GRACE * 10;
        f.in_use.insert(w("a").unique());
        let p = f.plan();
        assert!(
            p.delete.is_empty() && p.stray_pending.is_empty(),
            "the kubelet still has the volume mounted; detaching it disrupts the data path"
        );
        f.in_use.clear();
        assert_eq!(f.plan().delete, vec![va_id("a")]);
    }

    #[test]
    fn stray_attachment_of_a_deleted_pv_is_swept_while_an_unrelated_volume_is_in_use() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        f.vas.insert(va_id("b"), va(false, false));
        f.unneeded = STRAY_GRACE;
        f.in_use.insert(w("b").unique());
        assert_eq!(
            f.plan().delete,
            vec![va_id("a")],
            "a node that always has some volume mounted must not pin the attachment of a deleted PV forever"
        );
    }

    #[test]
    fn in_use_attach_ids_ignore_entries_that_are_not_csi_volumes() {
        let in_use: BTreeSet<String> = [
            "kubernetes.io/csi/d^h",
            "kubernetes.io/csi/no-separator",
            "kubernetes.io/nfs/srv^path",
            "d^h",
            "",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            in_use_attach_ids(&in_use, "node1"),
            BTreeSet::from([attach_id("h", "d", "node1")]),
            "only well-formed CSI names map to attachments; anything else must not protect or panic"
        );
    }

    #[test]
    fn in_use_handle_containing_the_separator_splits_at_the_first_one() {
        let in_use = BTreeSet::from([unique_name("d", "a^b")]);
        assert_eq!(
            in_use_attach_ids(&in_use, "node1"),
            BTreeSet::from([attach_id("a^b", "d", "node1")]),
            "driver names cannot contain '^' but handles can; a wrong split names a different attachment and unprotects the mounted one"
        );
    }

    #[test]
    fn wanted_again_then_unwanted_restarts_the_stray_grace() {
        let t0 = Instant::now();
        let mut timers = HashMap::new();
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        let mut step = |f: &mut Fixture, at: Duration| {
            let snapshot = timers.clone();
            let now = t0 + at;
            let p = {
                let (e, populated) = (f.elsewhere, f.populated);
                plan(&Input {
                    node: "node1",
                    populated,
                    undetermined: &f.undetermined,
                    wanted: &f.wanted,
                    attached: &f.attached,
                    in_use: &f.in_use,
                    vas: &f.vas,
                    attached_elsewhere: &move |_| e,
                    unneeded_for: &|id| {
                        snapshot
                            .get(&format!("node1/{id}"))
                            .map_or(Duration::ZERO, |t| now.saturating_duration_since(*t))
                    },
                })
            };
            track_stray(&mut timers, "node1", &p, now);
            p
        };
        let s = Duration::from_secs;
        assert!(step(&mut f, s(0)).delete.is_empty());
        f.wanted = vec![w("a")];
        step(&mut f, s(20));
        f.wanted.clear();
        assert!(step(&mut f, s(25)).delete.is_empty());
        let p = step(&mut f, s(30 + 5));
        assert!(
            p.delete.is_empty() && p.stray_pending == vec![va_id("a")],
            "grace measured from the first unwanted sighting deletes a VA that was wanted in between"
        );
        assert_eq!(step(&mut f, s(25 + 30)).delete, vec![va_id("a")]);
    }

    #[test]
    fn attachment_survives_until_the_desired_state_is_first_populated() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), va(false, false));
        f.unneeded = STRAY_GRACE;
        f.populated = false;
        let p = f.plan();
        assert!(
            p.delete.is_empty() && p.stray_pending.is_empty(),
            "right after a restart the desired state is empty; sweeping then detaches every running pod's volume"
        );
    }

    #[test]
    fn attachment_of_a_volume_a_pod_claims_but_is_not_bound_yet_survives() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("a"), Va { pv: "pv-a".into(), ..va(false, false) });
        f.unneeded = STRAY_GRACE;
        f.undetermined.insert("pv-a".into());
        assert!(
            f.plan().delete.is_empty(),
            "a volume whose PV is not Bound in the informer yet may still be in use by a running pod"
        );
        f.undetermined.clear();
        assert_eq!(f.plan().delete, vec![va_id("a")], "once nothing claims the PV it is stray");
    }

    #[test]
    fn attachment_not_named_by_this_controller_is_never_deleted() {
        let mut f = Fixture::new();
        f.vas.insert("va-e2e-xyz".into(), va(false, false));
        assert!(
            f.plan().delete.is_empty(),
            "hand-made attachments (conformance tests, other attachers) must survive the controller"
        );
    }

    #[test]
    fn attachment_still_needed_or_already_deleting_is_not_deleted_as_stray() {
        let mut f = Fixture::new();
        f.wanted = vec![w("a")];
        f.vas.insert(va_id("a"), va(false, false));
        f.vas.insert(va_id("gone"), va(true, false));
        assert!(
            f.plan().delete.is_empty(),
            "a pod still waiting for its attacher must keep the attachment"
        );
    }

    #[test]
    fn attachment_kept_for_unmount_wait_is_not_deleted_as_stray() {
        let mut f = Fixture::new();
        let name = w("a").unique();
        f.attached = vec![name.clone()];
        f.in_use.insert(name);
        f.vas.insert(va_id("a"), va(false, true));
        f.unneeded = Duration::from_secs(10);
        assert!(
            f.plan().delete.is_empty(),
            "detaching while kubelet still has the volume mounted loses data"
        );
    }
}
