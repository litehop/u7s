//! The collector's decisions and the request bodies they produce, as pure functions of what a
//! live read returned.

use super::graph::{FOREGROUND_FINALIZER, ORPHAN_FINALIZER};
use crate::narrow::OwnerRef;
use serde::{de::IgnoredAny, Deserialize};
use serde_json::{json, Value};

/// An object as the apiserver serves it right now, metadata only.
#[derive(Debug, Deserialize)]
pub struct Live {
    pub metadata: LiveMeta,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveMeta {
    pub uid: String,
    pub resource_version: Option<String>,
    pub deletion_timestamp: Option<IgnoredAny>,
    pub finalizers: Option<Vec<String>>,
    pub owner_references: Option<Vec<OwnerRef>>,
}

impl LiveMeta {
    pub fn has_finalizer(&self, f: &str) -> bool {
        self.finalizers.iter().flatten().any(|x| x == f)
    }

    pub fn orphan(&self) -> bool {
        self.has_finalizer(ORPHAN_FINALIZER)
    }

    pub fn foreground(&self) -> bool {
        self.has_finalizer(FOREGROUND_FINALIZER)
    }

    pub fn deleting_dependents(&self) -> bool {
        self.deletion_timestamp.is_some() && self.foreground()
    }

    pub fn owners(&self) -> &[OwnerRef] {
        self.owner_references.as_deref().unwrap_or_default()
    }
}

/// Where an object's owner references stand after a live lookup of each owner.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Classes {
    /// The owner exists and is not waiting for its dependents.
    pub solid: Vec<String>,
    /// The owner does not exist.
    pub dangling: Vec<String>,
    /// The owner exists and is deleted with `foregroundDeletion`.
    pub waiting: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Drop these owners' references and keep the object: it has a living owner.
    RemoveRefs(Vec<String>),
    Delete {
        policy: &'static str,
        /// First make the references non-blocking: a dependent is itself waiting on its
        /// dependents, which would otherwise wait on each other forever.
        unblock: bool,
    },
}

/// Upstream's `attemptToDeleteItem` once the owners are classified.
///
/// `has_dependents` is whether anything references this object; `dependent_waiting` whether one
/// of them is itself deleted with `foregroundDeletion`.
pub fn decide(live: &LiveMeta, c: &Classes, has_dependents: bool, dependent_waiting: bool) -> Action {
    if !c.solid.is_empty() {
        if c.dangling.is_empty() && c.waiting.is_empty() {
            return Action::Nothing;
        }
        return Action::RemoveRefs(c.dangling.iter().chain(&c.waiting).cloned().collect());
    }
    if !c.waiting.is_empty() && has_dependents {
        return Action::Delete {
            policy: "Foreground",
            unblock: dependent_waiting,
        };
    }
    let policy = match (live.orphan(), live.foreground()) {
        (true, _) => "Orphan",
        (false, true) => "Foreground",
        _ => "Background",
    };
    Action::Delete {
        policy,
        unblock: false,
    }
}

pub fn delete_body(policy: &str, uid: &str, resource_version: Option<&str>) -> String {
    let mut pre = json!({"uid": uid});
    if let Some(rv) = resource_version {
        pre["resourceVersion"] = rv.into();
    }
    json!({"apiVersion": "v1", "kind": "DeleteOptions", "propagationPolicy": policy,
        "preconditions": pre})
    .to_string()
}

/// A merge patch that replaces `ownerReferences` with `refs`, applied only to this uid at this
/// resourceVersion, so a concurrent change fails the write instead of being overwritten.
pub fn owners_patch(live: &LiveMeta, refs: &[OwnerRef]) -> String {
    let refs = match refs.is_empty() {
        true => Value::Null,
        false => json!(refs),
    };
    json!({"metadata": {"uid": live.uid, "resourceVersion": live.resource_version,
        "ownerReferences": refs}})
    .to_string()
}

pub fn without_owners(live: &LiveMeta, uids: &[&str]) -> Vec<OwnerRef> {
    live.owners()
        .iter()
        .filter(|r| !uids.contains(&r.uid.as_str()))
        .cloned()
        .collect()
}

pub fn unblocked(live: &LiveMeta) -> Vec<OwnerRef> {
    live.owners()
        .iter()
        .cloned()
        .map(|mut r| {
            r.block_owner_deletion = Some(false);
            r
        })
        .collect()
}

/// A merge patch that drops `finalizer`; `None` if the object does not carry it.
pub fn finalizer_patch(live: &LiveMeta, finalizer: &str) -> Option<String> {
    if !live.has_finalizer(finalizer) {
        return None;
    }
    let rest: Vec<&String> = live
        .finalizers
        .iter()
        .flatten()
        .filter(|f| *f != finalizer)
        .collect();
    let rest = match rest.is_empty() {
        true => Value::Null,
        false => json!(rest),
    };
    Some(
        json!({"metadata": {"uid": live.uid, "resourceVersion": live.resource_version,
            "finalizers": rest}})
        .to_string(),
    )
}
