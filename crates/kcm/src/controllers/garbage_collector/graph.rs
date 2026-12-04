//! The owner graph: which observed object lists which owner, kept apart from any I/O so every
//! decision it makes can be tested on its own.
//!
//! Matches upstream's `GraphBuilder` (release-1.37) except in three places, each to make the
//! graph safe against tenant-written ownerReferences:
//!
//! * No virtual nodes. An owner that was never observed is only a key in the dependents index;
//!   its dependents are queued for a live check instead.
//! * A dependent only counts for an owner when the reference names the owner's real identity
//!   (uid, kind, name) and respects scope: a namespaced owner has dependents in its own
//!   namespace only. A forged reference therefore neither blocks an owner's foreground deletion
//!   nor gets rewritten when an owner is orphaned.
//! * Size is bounded. An object with more references than `MAX_OWNER_REFS`, an oversized
//!   reference field, or one that would take the graph past `MAX_EDGES` is "unmanaged": it is
//!   never deleted or rewritten, and is left out of the dependents index. The state is sticky
//!   for the node's lifetime: its references were never all recorded, so an orphan or blocking
//!   decision about its owner may have missed it.

use crate::{informer::Object, narrow::intern};
use serde::{de::IgnoredAny, Deserialize, Deserializer};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub type Uid = Arc<str>;

pub const MAX_OWNER_REFS: usize = 64;
const MAX_FIELD_BYTES: usize = 512;
pub const MAX_EDGES: usize = 262_144;

pub const ORPHAN_FINALIZER: &str = "orphan";
pub const FOREGROUND_FINALIZER: &str = "foregroundDeletion";

#[derive(Debug, PartialEq, Eq, Hash)]
pub struct OwnerRef {
    pub api_version: Box<str>,
    pub kind: Box<str>,
    pub name: Box<str>,
    pub uid: Box<str>,
    pub block: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOwnerRef {
    api_version: String,
    kind: String,
    name: String,
    uid: String,
    block_owner_deletion: Option<bool>,
}

thread_local! {
    static REFS: RefCell<RefInterner> = RefCell::new(RefInterner::default());
}

#[derive(Default)]
struct RefInterner {
    set: HashSet<Arc<OwnerRef>>,
    prune_at: usize,
}

/// Siblings repeat the same reference: a ReplicaSet's pods share one allocation for it.
fn intern_ref(r: OwnerRef) -> Arc<OwnerRef> {
    REFS.with(|i| {
        let mut i = i.borrow_mut();
        if let Some(a) = i.set.get(&r) {
            return a.clone();
        }
        if i.set.len() >= i.prune_at.max(64) {
            i.set.retain(|a| Arc::strong_count(a) > 1);
            i.prune_at = i.set.len() * 2;
        }
        let a = Arc::new(r);
        i.set.insert(a.clone());
        a
    })
}

impl OwnerRef {
    fn group(&self) -> &str {
        group_of(&self.api_version)
    }
}

pub fn group_of(api_version: &str) -> &str {
    api_version.split_once('/').map_or("", |(g, _)| g)
}

/// What an informer caches per object: only what the owner graph reads.
#[derive(Debug)]
pub struct GcMeta {
    pub name: Box<str>,
    pub namespace: Option<Arc<str>>,
    pub uid: Uid,
    pub deleting: bool,
    pub orphan: bool,
    pub foreground: bool,
    pub owners: Box<[Arc<OwnerRef>]>,
    /// Too large to be tracked; see the module docs.
    pub unmanaged: bool,
}

#[derive(Debug, Deserialize)]
pub struct GcObject {
    pub metadata: GcMeta,
}

impl Object for GcObject {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

impl GcMeta {
    pub fn ns(&self) -> &str {
        self.namespace.as_deref().unwrap_or("")
    }

    /// Being deleted with the `foregroundDeletion` finalizer: waiting for its dependents.
    pub fn deleting_dependents(&self) -> bool {
        self.deleting && self.foreground
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMeta {
    name: String,
    namespace: Option<String>,
    #[serde(default)]
    uid: String,
    deletion_timestamp: Option<IgnoredAny>,
    finalizers: Option<Vec<String>>,
    owner_references: Option<Vec<RawOwnerRef>>,
}

impl<'de> Deserialize<'de> for GcMeta {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = RawMeta::deserialize(d)?;
        let finalizers = raw.finalizers.unwrap_or_default();
        let refs = raw.owner_references.unwrap_or_default();
        let oversized = refs.len() > MAX_OWNER_REFS
            || refs.iter().any(|r| {
                [&r.api_version, &r.kind, &r.name, &r.uid]
                    .iter()
                    .any(|f| f.len() > MAX_FIELD_BYTES)
            });
        let owners = if oversized {
            Box::default()
        } else {
            refs.into_iter()
                .map(|r| {
                    intern_ref(OwnerRef {
                        api_version: r.api_version.into(),
                        kind: r.kind.into(),
                        name: r.name.into(),
                        uid: r.uid.into(),
                        block: r.block_owner_deletion == Some(true),
                    })
                })
                .collect()
        };
        Ok(GcMeta {
            name: raw.name.into(),
            namespace: raw.namespace.filter(|n| !n.is_empty()).map(|n| intern(&n)),
            uid: raw.uid.into(),
            deleting: raw.deletion_timestamp.is_some(),
            orphan: finalizers.iter().any(|f| f == ORPHAN_FINALIZER),
            foreground: finalizers.iter().any(|f| f == FOREGROUND_FINALIZER),
            owners,
            unmanaged: oversized,
        })
    }
}

/// A monitored resource: how its objects are named in owner references.
pub use super::discovery::Resource as Kind;

struct Node {
    obj: Arc<GcObject>,
    kind: Arc<Kind>,
    /// Whether this node's references are in the dependents index.
    tracked: bool,
    /// Never deleted or rewritten, for as long as the node lives. Sticky: references the graph
    /// failed to record cannot be orphaned or block, so the object must not become collectable
    /// when it later fits.
    unmanaged: bool,
}

/// Identity of an owner a live lookup found absent, as upstream keys its `absentOwnerCache`:
/// the dependent's namespace is part of it for a namespaced owner.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AbsentKey {
    pub api_version: Box<str>,
    pub kind: Box<str>,
    pub name: Box<str>,
    pub uid: Box<str>,
    pub namespace: Box<str>,
}

#[derive(Debug, Default)]
pub struct Effects {
    /// Objects to run `attemptToDelete` on.
    pub delete: Vec<Uid>,
    /// Owners whose dependents must be orphaned.
    pub orphan: Vec<Uid>,
    pub absent: Vec<AbsentKey>,
    /// A dependent naming a namespaced owner that lives in another namespace.
    pub invalid_namespace: Vec<(Uid, Arc<OwnerRef>)>,
}

pub struct Graph {
    nodes: HashMap<Uid, Node>,
    /// Owner uid to the observed, tracked objects that list it. The owner need not be observed.
    dependents: HashMap<Uid, HashSet<Uid>>,
    edges: usize,
    max_edges: usize,
}

impl Default for Graph {
    fn default() -> Self {
        Graph::with_edge_limit(MAX_EDGES)
    }
}

/// Whether `r`, listed by `dep`, names the object `owner` of kind `kind`: same uid, kind, name
/// and API group (a reference may carry another version of the group), and in scope.
pub fn names_owner(kind: &Kind, owner: &GcMeta, dep: &GcMeta, r: &OwnerRef) -> bool {
    *r.uid == *owner.uid
        && *r.kind == *kind.kind
        && r.group() == kind.group()
        && *r.name == *owner.name
        && (owner.ns().is_empty() || owner.ns() == dep.ns())
}

impl Graph {
    pub fn with_edge_limit(max_edges: usize) -> Self {
        Graph {
            nodes: HashMap::new(),
            dependents: HashMap::new(),
            edges: 0,
            max_edges,
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn edges(&self) -> usize {
        self.edges
    }

    pub fn is_unmanaged(&self, uid: &str) -> bool {
        self.nodes.get(uid).is_some_and(|n| n.unmanaged)
    }

    pub fn get(&self, uid: &str) -> Option<(Arc<GcObject>, Arc<Kind>)> {
        self.nodes
            .get(uid)
            .map(|n| (n.obj.clone(), n.kind.clone()))
    }

    /// Whether every owner of `uid` is an observed object the reference names, and none of them
    /// is waiting for its dependents. Then nothing can be collected, and no live lookup is needed.
    pub fn owners_all_present(&self, uid: &str) -> bool {
        let Some(n) = self.nodes.get(uid) else {
            return false;
        };
        let dep = &n.obj.metadata;
        !dep.owners.is_empty()
            && dep.owners.iter().all(|r| {
                self.nodes.get(&*r.uid).is_some_and(|o| {
                    names_owner(&o.kind, &o.obj.metadata, dep, r)
                        && !o.obj.metadata.deleting_dependents()
                })
            })
    }

    /// Dependents of `owner` that name it, with their reference's `blockOwnerDeletion`.
    pub fn dependents_of(&self, owner: &str) -> Vec<(Uid, bool)> {
        let Some(o) = self.nodes.get(owner) else {
            return Vec::new();
        };
        let Some(set) = self.dependents.get(owner) else {
            return Vec::new();
        };
        set.iter()
            .filter_map(|d| {
                let dep = &self.nodes.get(d)?.obj.metadata;
                dep.owners
                    .iter()
                    .find(|r| names_owner(&o.kind, &o.obj.metadata, dep, r))
                    .map(|r| (d.clone(), r.block))
            })
            .collect()
    }

    /// Dependents that hold up deletion of `owner`: a reference naming it with
    /// `blockOwnerDeletion`.
    pub fn blocking_dependents(&self, owner: &str) -> Vec<Uid> {
        self.dependents_of(owner)
            .into_iter()
            .filter(|(_, block)| *block)
            .map(|(d, _)| d)
            .collect()
    }

    /// Applies an observed add or update. `old` is the object the informer replaced.
    pub fn upsert(
        &mut self,
        kind: &Arc<Kind>,
        old: Option<&GcObject>,
        new: Arc<GcObject>,
    ) -> Effects {
        let mut fx = Effects::default();
        let uid = new.metadata.uid.clone();
        // Nodes are keyed by uid: an object with none would share the "" node with every other
        // such object, merging them and letting one's owner references delete another. Skipping
        // also keeps a decode of a uid-less object from stalling the list.
        if uid.is_empty() {
            return fx;
        }
        let existing = self.nodes.remove(&uid);
        let was_tracked = existing.as_ref().is_some_and(|n| n.tracked);
        let previous = existing.as_ref().map(|n| n.obj.clone());
        let is_new = existing.is_none();

        let m = &new.metadata;
        let mut unmanaged = m.unmanaged || existing.as_ref().is_some_and(|n| n.unmanaged);
        if !unmanaged && !m.owners.is_empty() {
            let old: &[Arc<OwnerRef>] = match (&previous, was_tracked) {
                (Some(p), true) => &p.metadata.owners,
                _ => &[],
            };
            let new_edges = diff_refs(old, &m.owners).0.len();
            if self.edges + new_edges > self.max_edges {
                tracing::error!(
                    "owner graph holds {} references, the limit; {} {}/{} is left unmanaged",
                    self.edges,
                    kind.kind,
                    m.ns(),
                    m.name
                );
                unmanaged = true;
            }
        }
        let tracked = !unmanaged && !m.owners.is_empty();
        let node = Node {
            obj: new.clone(),
            kind: existing.map_or_else(|| kind.clone(), |n| n.kind),
            tracked,
            unmanaged,
        };
        let old_refs: &[Arc<OwnerRef>] = match (&previous, was_tracked) {
            (Some(p), true) => &p.metadata.owners,
            _ => &[],
        };
        let new_refs: &[Arc<OwnerRef>] = if tracked { &m.owners } else { &[] };
        self.nodes.insert(uid.clone(), node);

        let (added, removed, changed) = diff_refs(old_refs, new_refs);
        for r in &removed {
            self.untrack(&uid, r);
            if r.block {
                self.queue_owner(&r.uid, &mut fx.delete);
            }
        }
        for (was, now) in &changed {
            if was.block && !now.block {
                self.queue_owner(&now.uid, &mut fx.delete);
            }
        }
        for r in added.iter().chain(changed.iter().map(|(_, now)| now)) {
            if *r.uid == *uid {
                continue;
            }
            if self
                .dependents
                .entry(Arc::from(&*r.uid))
                .or_default()
                .insert(uid.clone())
            {
                self.edges += 1;
            }
            match self.nodes.get(&*r.uid) {
                None => fx.delete.push(uid.clone()),
                Some(o) => {
                    let (om, dm) = (&o.obj.metadata, &new.metadata);
                    if !names_owner(&o.kind, om, dm, r) {
                        if !om.ns().is_empty() && om.ns() != dm.ns() && *r.uid == *om.uid {
                            fx.invalid_namespace.push((uid.clone(), r.clone()));
                        }
                        fx.delete.push(uid.clone());
                    }
                }
            }
        }

        if is_new {
            self.recheck_dependents(&uid, &mut fx);
        }
        self.transitions(&uid, old, &new, &mut fx);
        fx
    }

    /// A newly observed owner may not be what its dependents' references say it is: those
    /// dependents are checked live, which finds them dangling.
    fn recheck_dependents(&self, owner: &Uid, fx: &mut Effects) {
        let (Some(o), Some(set)) = (self.nodes.get(owner), self.dependents.get(owner)) else {
            return;
        };
        for d in set {
            let Some(dn) = self.nodes.get(d) else {
                continue;
            };
            let dep = &dn.obj.metadata;
            let named = dep
                .owners
                .iter()
                .any(|r| names_owner(&o.kind, &o.obj.metadata, dep, r));
            if !named {
                let om = &o.obj.metadata;
                if !om.ns().is_empty() && om.ns() != dep.ns() {
                    if let Some(r) = dep.owners.iter().find(|r| *r.uid == **owner) {
                        fx.invalid_namespace.push((d.clone(), r.clone()));
                    }
                }
                fx.delete.push(d.clone());
            }
        }
    }

    fn transitions(&self, uid: &Uid, old: Option<&GcObject>, new: &GcObject, fx: &mut Effects) {
        let m = &new.metadata;
        let was = old.map(|o| &o.metadata);
        if m.deleting && m.orphan && !was.is_some_and(|o| o.deleting && o.orphan) {
            fx.orphan.push(uid.clone());
            return;
        }
        if m.deleting_dependents() && !was.is_some_and(|o| o.deleting_dependents()) {
            if let Some(set) = self.dependents.get(uid) {
                fx.delete.extend(set.iter().cloned());
            }
            fx.delete.push(uid.clone());
        }
    }

    fn queue_owner(&self, owner: &str, out: &mut Vec<Uid>) {
        if let Some((k, _)) = self.nodes.get_key_value(owner) {
            out.push(k.clone());
        }
    }

    fn untrack(&mut self, uid: &Uid, r: &OwnerRef) {
        if let Some(set) = self.dependents.get_mut(&*r.uid) {
            if set.remove(uid) {
                self.edges -= 1;
            }
            if set.is_empty() {
                self.dependents.remove(&*r.uid);
            }
        }
    }

    /// Applies an observed delete, or the discovery that a node's object is gone. The deleted
    /// object's dependents are queued for a live check, and an owner waiting on it is queued to
    /// see whether this was its last blocker.
    pub fn remove(&mut self, uid: &str) -> Effects {
        let mut fx = Effects::default();
        let Some(node) = self.nodes.remove(uid) else {
            return fx;
        };
        let uid = node.obj.metadata.uid.clone();
        if node.tracked {
            for r in node.obj.metadata.owners.iter() {
                self.untrack(&uid, r);
            }
        }
        if let Some(deps) = self.dependents.get(&uid) {
            fx.delete.extend(deps.iter().cloned());
            let m = &node.obj.metadata;
            fx.absent.push(AbsentKey {
                api_version: node.kind.api_version.as_str().into(),
                kind: node.kind.kind.as_str().into(),
                name: m.name.clone(),
                uid: (*m.uid).into(),
                namespace: m.ns().into(),
            });
        }
        for r in node.obj.metadata.owners.iter() {
            if let Some((k, o)) = self.nodes.get_key_value(&*r.uid) {
                if o.obj.metadata.deleting_dependents() {
                    fx.delete.push(k.clone());
                }
            }
        }
        fx
    }

    /// Drops every object of a resource that is no longer monitored, without telling anyone:
    /// the objects were not deleted.
    pub fn forget_kind(&mut self, kind: &Arc<Kind>) {
        let gone: Vec<Uid> = self
            .nodes
            .iter()
            .filter(|(_, n)| Arc::ptr_eq(&n.kind, kind))
            .map(|(u, _)| u.clone())
            .collect();
        for u in gone {
            self.remove(&u);
        }
    }
}

type Changed = Vec<(Arc<OwnerRef>, Arc<OwnerRef>)>;

fn diff_refs(
    old: &[Arc<OwnerRef>],
    new: &[Arc<OwnerRef>],
) -> (Vec<Arc<OwnerRef>>, Vec<Arc<OwnerRef>>, Changed) {
    let by_uid: HashMap<&str, &Arc<OwnerRef>> = old.iter().map(|r| (&*r.uid, r)).collect();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut seen = HashSet::new();
    for r in new {
        seen.insert(&*r.uid);
        match by_uid.get(&*r.uid) {
            None => added.push(r.clone()),
            Some(o) if ***o != **r => changed.push(((*o).clone(), r.clone())),
            Some(_) => {}
        }
    }
    let removed = old
        .iter()
        .filter(|r| !seen.contains(&*r.uid))
        .cloned()
        .collect();
    (added, removed, changed)
}
