//! Which pods a node's NoExecute taints evict, and when: matching tolerations, the earliest
//! deadline they allow, and the table of pending evictions.

use crate::narrow::{Taint, Toleration};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
};

pub const NO_EXECUTE: &str = "NoExecute";

/// Whether `t` tolerates `taint`: an empty effect or key matches any, and the operator `Exists`
/// ignores the value. An operator this controller does not know tolerates nothing, so a pod is
/// never kept on a node by a rule that was not understood.
pub fn tolerates(t: &Toleration, taint: &Taint) -> bool {
    let set = |s: &Option<std::sync::Arc<str>>| s.as_ref().is_some_and(|s| !s.is_empty());
    if set(&t.effect) && t.effect.as_deref() != taint.effect.as_deref() {
        return false;
    }
    if set(&t.key) && t.key.as_deref() != Some(taint.key.as_str()) {
        return false;
    }
    match t.operator.as_deref() {
        None | Some("") | Some("Equal") => {
            t.value.as_deref().unwrap_or("") == taint.value.as_deref().unwrap_or("")
        }
        Some("Exists") => true,
        Some(_) => false,
    }
}

/// For each taint the first toleration that tolerates it; `None` if any taint is not tolerated.
pub fn matching_tolerations<'a>(
    taints: &[Taint],
    tolerations: &'a [Toleration],
) -> Option<Vec<&'a Toleration>> {
    taints
        .iter()
        .map(|taint| tolerations.iter().find(|t| tolerates(t, taint)))
        .collect()
}

/// How long the pod may stay.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Stay {
    Forever,
    /// Milliseconds; 0 means evict at once.
    For(i64),
}

/// The shortest `tolerationSeconds` among the tolerations that matched; a toleration without
/// seconds does not bound the stay, and one with seconds of 0 or less ends it.
pub fn min_toleration_time(used: &[&Toleration]) -> Stay {
    if used.is_empty() {
        return Stay::For(0);
    }
    let mut min = None::<i64>;
    for t in used {
        match t.toleration_seconds {
            Some(s) if s <= 0 => return Stay::For(0),
            Some(s) => min = Some(min.map_or(s, |m| m.min(s))),
            None => {}
        }
    }
    min.map_or(Stay::Forever, |s| Stay::For(s.saturating_mul(1000)))
}

pub fn no_execute_taints(taints: &[Taint]) -> Vec<Taint> {
    taints
        .iter()
        .filter(|t| t.effect.as_deref() == Some(NO_EXECUTE))
        .cloned()
        .collect()
}

/// A pending eviction as the queue holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub uid: Box<str>,
    pub created_at: i64,
    pub fire_at: i64,
}

/// What to do about one pod on a node with NoExecute taints.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Nothing is pending and nothing should be.
    Cancel,
    /// A taint is not tolerated: evict now, replacing anything pending.
    EvictNow,
    /// Leave the pending eviction as it is.
    Keep,
    /// Cancel any pending eviction, then schedule one.
    Schedule { created_at: i64, fire_at: i64 },
}

/// Upstream's `processPodOnNode`. `pending` is what the queue holds for this pod, already
/// discounted when it belongs to another pod of the same name.
///
/// A pending eviction is kept whenever it was created before `now`, even if the tolerations now
/// allow longer: upstream compares `created + stay` with `now + stay`, which only a same-instant
/// creation fails. Tolerations of a live pod can only grow, so this is rare.
pub fn plan(
    taints: &[Taint],
    tolerations: &[Toleration],
    pending: Option<&Pending>,
    now: i64,
) -> Plan {
    if taints.is_empty() {
        return Plan::Cancel;
    }
    let Some(used) = matching_tolerations(taints, tolerations) else {
        return Plan::EvictNow;
    };
    let Stay::For(stay) = min_toleration_time(&used) else {
        return Plan::Cancel;
    };
    let fire_at = now + stay;
    match pending {
        Some(p) if p.created_at + stay < fire_at => Plan::Keep,
        Some(p) => Plan::Schedule {
            created_at: p.created_at,
            fire_at,
        },
        None => Plan::Schedule {
            created_at: now,
            fire_at,
        },
    }
}

/// An eviction whose time has come.
#[derive(Debug, PartialEq, Eq)]
pub struct Due {
    pub key: String,
    pub uid: Box<str>,
}

enum Slot {
    Timer { pending: Pending, gen: u64 },
    InFlight,
}

/// Pending evictions by `namespace/name`, one per pod, with a deadline heap. A key whose
/// eviction is running still occupies its slot, so a second one is not queued behind it.
#[derive(Default)]
pub struct Evictions {
    slots: HashMap<String, Slot>,
    heap: BinaryHeap<Reverse<(i64, u64, String)>>,
    next_gen: u64,
}

impl Evictions {
    /// The pending eviction of `key`, unless it is already running.
    pub fn pending(&self, key: &str) -> Option<&Pending> {
        match self.slots.get(key)? {
            Slot::Timer { pending, .. } => Some(pending),
            Slot::InFlight => None,
        }
    }

    /// Queues an eviction; one already queued or running for `key` wins. Returns it as due when
    /// `fire_at` has passed.
    pub fn add(
        &mut self,
        key: &str,
        uid: &str,
        created_at: i64,
        fire_at: i64,
        now: i64,
    ) -> Option<Due> {
        if self.slots.contains_key(key) {
            return None;
        }
        if fire_at <= now {
            self.slots.insert(key.to_owned(), Slot::InFlight);
            return Some(Due {
                key: key.to_owned(),
                uid: uid.into(),
            });
        }
        let gen = self.next_gen;
        self.next_gen += 1;
        self.heap.push(Reverse((fire_at, gen, key.to_owned())));
        self.slots.insert(
            key.to_owned(),
            Slot::Timer {
                pending: Pending {
                    uid: uid.into(),
                    created_at,
                    fire_at,
                },
                gen,
            },
        );
        None
    }

    /// Forgets the pending eviction of `key` and returns it. One that is already running cannot
    /// be called back; only its slot is freed.
    pub fn cancel(&mut self, key: &str) -> Option<Pending> {
        match self.slots.remove(key)? {
            Slot::Timer { pending, .. } => Some(pending),
            Slot::InFlight => None,
        }
    }

    /// The running eviction of `key` ended.
    pub fn finish(&mut self, key: &str) {
        if matches!(self.slots.get(key), Some(Slot::InFlight)) {
            self.slots.remove(key);
        }
    }

    /// When the earliest live timer fires.
    pub fn next_fire(&mut self) -> Option<i64> {
        while let Some(Reverse((at, gen, key))) = self.heap.peek() {
            if matches!(self.slots.get(key), Some(Slot::Timer { gen: g, .. }) if g == gen) {
                return Some(*at);
            }
            self.heap.pop();
        }
        None
    }

    /// Takes every eviction due at `now`.
    pub fn pop_due(&mut self, now: i64) -> Vec<Due> {
        let mut due = Vec::new();
        while let Some(at) = self.next_fire() {
            if at > now {
                break;
            }
            let Reverse((_, _, key)) = self.heap.pop().expect("peeked");
            if let Some(Slot::Timer { pending, .. }) =
                self.slots.insert(key.clone(), Slot::InFlight)
            {
                due.push(Due {
                    key,
                    uid: pending.uid,
                });
            }
        }
        due
    }

}

pub const REASON: &str = "DeletionByTaintManager";
pub const MESSAGE: &str = "Taint manager: deleting due to NoExecute taint";

/// The `pods/status` patch that records why the pod is going away, or `None` when the live pod
/// already says so. The patch names the pod's uid, so a pod recreated under the same name is not
/// stamped.
pub fn disruption_patch(live: &serde_json::Value, now: &str) -> Option<serde_json::Value> {
    use serde_json::json;
    let generation = live["metadata"]["generation"].as_i64().filter(|g| *g > 0);
    let existing = live["status"]["conditions"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["type"] == "DisruptionTarget"));
    let was_true = existing.is_some_and(|c| c["status"] == "True");
    let same = existing.is_some_and(|c| {
        c["status"] == "True"
            && c["reason"] == REASON
            && c["message"] == MESSAGE
            && c["observedGeneration"].as_i64() == generation
    });
    if same {
        return None;
    }
    let mut cond = json!({
        "type": "DisruptionTarget", "status": "True", "reason": REASON, "message": MESSAGE,
    });
    if let Some(g) = generation {
        cond["observedGeneration"] = json!(g);
    }
    if !was_true {
        cond["lastTransitionTime"] = json!(now);
    }
    Some(json!({
        "metadata": {"uid": live["metadata"]["uid"]},
        "status": {"conditions": [cond]},
    }))
}
