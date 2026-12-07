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

/// The VolumeAttachment name kubelet looks up for a CSI volume; it must match exactly.
pub fn attach_id(handle: &str, driver: &str, node: &str) -> String {
    let digest = Sha256::digest(format!("{handle}{driver}{node}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("csi-{hex}")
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
}

pub struct Input<'a> {
    pub node: &'a str,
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
    /// The new `node.status.volumesAttached` names.
    pub attached: BTreeSet<String>,
    /// Something is still converging; look again soon.
    pub settling: bool,
}

/// How long a create the informer never reports (deleted by someone else first) keeps blocking
/// its volume.
const CREATED_TTL: Duration = Duration::from_secs(60);

/// VolumeAttachments this controller created that the informer may not show yet. Upstream
/// records an attach in its actual state of the world on create; consulting only the informer
/// lets the next node's sync attach an exclusive volume a second time.
#[derive(Default)]
pub struct Created(HashMap<String, (String, String, Instant)>);

impl Created {
    pub fn record(&mut self, id: &str, pv: &str, node: &str, now: Instant) {
        self.0.insert(id.to_owned(), (pv.to_owned(), node.to_owned(), now));
    }

    /// The create failed or the VolumeAttachment is being deleted.
    pub fn forget(&mut self, id: &str) {
        self.0.remove(id);
    }

    /// Whether a not-yet-observed create attaches `pv` to a node other than `node`. Entries the
    /// informer now shows (`observed`) or past their TTL are dropped.
    pub fn blocks(&mut self, pv: &str, node: &str, now: Instant, observed: &dyn Fn(&str) -> bool) -> bool {
        self.0
            .retain(|id, (_, _, at)| now.duration_since(*at) < CREATED_TTL && !observed(id));
        self.0.values().any(|(p, n, _)| p == pv && n != node)
    }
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
    for name in i.attached {
        if wanted_names.contains(name) {
            continue;
        }
        let Some((driver, handle)) = parse_unique(name) else {
            p.attached.insert(name.clone());
            continue;
        };
        let id = attach_id(handle, driver, i.node);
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
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_the_informer_has_not_shown_yet_still_blocks_the_volume_on_other_nodes() {
        let t = Instant::now();
        let mut c = Created::default();
        c.record("va-a", "pv1", "node-a", t);
        let lagging = |_: &str| false;
        assert!(
            c.blocks("pv1", "node-b", t, &lagging),
            "a second node would attach the exclusive volume too and two nodes would write one disk"
        );
        assert!(!c.blocks("pv1", "node-a", t, &lagging), "the creating node is not blocked by itself");
        assert!(!c.blocks("pv2", "node-b", t, &lagging), "other volumes are unaffected");
    }

    #[test]
    fn entry_is_dropped_once_observed_failed_deleted_or_expired() {
        let t = Instant::now();
        let mut c = Created::default();
        let lagging = |_: &str| false;
        c.record("va-a", "pv1", "node-a", t);
        assert!(!c.blocks("pv1", "node-b", t, &|id| id == "va-a"), "the informer's own view takes over");
        c.record("va-a", "pv1", "node-a", t);
        c.forget("va-a");
        assert!(!c.blocks("pv1", "node-b", t, &lagging), "a failed create must not strand the volume");
        c.record("va-a", "pv1", "node-a", t);
        assert!(
            !c.blocks("pv1", "node-b", t + CREATED_TTL, &lagging),
            "a create the informer never shows must not block the volume forever"
        );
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
            }
        }

        fn plan(&self) -> Plan {
            let (e, u) = (self.elsewhere, self.unneeded);
            plan(&Input {
                node: "node1",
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
    fn attachments_nobody_recorded_are_never_deleted() {
        let mut f = Fixture::new();
        f.vas.insert(va_id("stranger"), va(false, true));
        assert!(
            f.plan().delete.is_empty(),
            "only volumes advertised on the node are ours to detach"
        );
    }
}
