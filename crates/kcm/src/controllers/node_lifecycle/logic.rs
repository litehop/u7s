//! Node health, zone state and the rate-limited taint queues: everything node-lifecycle decides
//! that needs no apiserver.

use crate::narrow::{Lease, Node, ObjCondition};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

pub const TAINT_NOT_READY: &str = "node.kubernetes.io/not-ready";
pub const TAINT_UNREACHABLE: &str = "node.kubernetes.io/unreachable";
pub const NO_EXECUTE: &str = "NoExecute";
pub const NO_SCHEDULE: &str = "NoSchedule";
const TAINT_UNSCHEDULABLE: &str = "node.kubernetes.io/unschedulable";
/// Nodes with this label are left out of zone disruption checks.
pub const EXCLUDE_DISRUPTION_LABEL: &str = "node.kubernetes.io/exclude-disruption";

/// Upstream's `EvictionRateLimiterBurst`.
const EVICTION_BURST: f64 = 1.0;

/// Which NoSchedule taint a node condition at a status asks for.
fn condition_taint(type_: &str, status: &str) -> Option<&'static str> {
    Some(match (type_, status) {
        ("Ready", "False") => TAINT_NOT_READY,
        ("Ready", "Unknown") => TAINT_UNREACHABLE,
        ("MemoryPressure", "True") => "node.kubernetes.io/memory-pressure",
        ("DiskPressure", "True") => "node.kubernetes.io/disk-pressure",
        ("NetworkUnavailable", "True") => "node.kubernetes.io/network-unavailable",
        ("PIDPressure", "True") => "node.kubernetes.io/pid-pressure",
        _ => return None,
    })
}

const CONDITION_TAINT_KEYS: [&str; 6] = [
    TAINT_NOT_READY,
    TAINT_UNREACHABLE,
    "node.kubernetes.io/memory-pressure",
    "node.kubernetes.io/disk-pressure",
    "node.kubernetes.io/network-unavailable",
    "node.kubernetes.io/pid-pressure",
];

/// The NoSchedule taints to add and to remove (by key) so that the node carries exactly the ones
/// its conditions and `unschedulable` ask for. Other NoSchedule taints are not ours to touch.
pub fn no_schedule_diff(node: &Node) -> (Vec<&'static str>, Vec<String>) {
    let mut want: Vec<&'static str> = Vec::new();
    for c in node
        .status
        .iter()
        .flat_map(|s| s.conditions.iter().flatten())
    {
        if let Some(k) = condition_taint(&c.type_, &c.status) {
            if !want.contains(&k) {
                want.push(k);
            }
        }
    }
    if node.spec.as_ref().is_some_and(|s| s.unschedulable) {
        want.push(TAINT_UNSCHEDULABLE);
    }
    let ours = |key: &str| key == TAINT_UNSCHEDULABLE || CONDITION_TAINT_KEYS.contains(&key);
    let have: Vec<&str> = node
        .spec
        .iter()
        .flat_map(|s| s.taints.iter().flatten())
        .filter(|t| t.effect.as_deref() == Some(NO_SCHEDULE) && ours(&t.key))
        .map(|t| t.key.as_str())
        .collect();
    let add = want
        .iter()
        .copied()
        .filter(|k| !have.contains(k))
        .collect();
    let del = have
        .iter()
        .filter(|k| !want.contains(k))
        .map(|k| (*k).to_owned())
        .collect();
    (add, del)
}

/// The secondary labels that must equal their GA counterpart: `(stable, beta)`.
const LABEL_PAIRS: [(&str, &str); 2] = [
    ("kubernetes.io/os", "beta.kubernetes.io/os"),
    ("kubernetes.io/arch", "beta.kubernetes.io/arch"),
];

/// Labels to set so each beta label mirrors its stable one. A node without the stable label is
/// left alone.
pub fn label_fixes(labels: &BTreeMap<String, String>) -> BTreeMap<&'static str, String> {
    LABEL_PAIRS
        .iter()
        .filter_map(|(stable, beta)| {
            let v = labels.get(*stable)?;
            (labels.get(*beta) != Some(v)).then(|| (*beta, v.clone()))
        })
        .collect()
}

/// `region:\0:zone`, from the deprecated failure-domain labels first.
pub fn zone_key(node: &Node) -> String {
    let Some(labels) = &node.metadata.labels else {
        return String::new();
    };
    let get = |beta: &str, ga: &str| {
        labels
            .get(beta)
            .or_else(|| labels.get(ga))
            .map(String::as_str)
            .unwrap_or("")
    };
    let zone = get(
        "failure-domain.beta.kubernetes.io/zone",
        "topology.kubernetes.io/zone",
    );
    let region = get(
        "failure-domain.beta.kubernetes.io/region",
        "topology.kubernetes.io/region",
    );
    if region.is_empty() && zone.is_empty() {
        return String::new();
    }
    format!("{region}:\0:{zone}")
}

pub fn excluded_from_disruption(node: &Node) -> bool {
    node.metadata
        .labels
        .as_ref()
        .is_some_and(|l| l.contains_key(EXCLUDE_DISRUPTION_LABEL))
}

pub fn ready_condition(node: &Node) -> Option<&ObjCondition> {
    node.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| &*c.type_ == "Ready")
}

/// What was last seen of a node's heartbeat, and when, by this process's clock; kubelet clocks
/// are never compared with ours.
#[derive(Clone, Debug, Default)]
pub struct Health {
    pub probe_ms: i64,
    pub transition_ms: i64,
    /// The Ready condition as last observed.
    pub saved: Option<ObjCondition>,
    pub lease: Option<SeenLease>,
}

#[derive(Clone, Debug)]
pub struct SeenLease {
    /// Microseconds since the epoch.
    pub renew_time: Option<i64>,
    pub resource_version: Option<Box<str>>,
}

impl From<&Lease> for SeenLease {
    fn from(l: &Lease) -> Self {
        SeenLease {
            renew_time: l.spec.as_ref().and_then(|s| s.renew_time),
            resource_version: l.metadata.resource_version.clone(),
        }
    }
}

pub struct Observation {
    pub health: Health,
    /// How long the node may stay silent.
    pub grace_ms: i64,
    /// The Ready condition the node had, a synthetic Unknown if it never posted one.
    pub observed_ready: ObjCondition,
}

/// Upstream's `tryUpdateNodeHealth` up to the timeout check: fold what the node and its lease
/// say now into what was seen before. A new heartbeat moves `probe_ms`; a lease renewal does too,
/// even when the node status has gone quiet.
pub fn observe(
    prev: Option<&Health>,
    node: &Node,
    lease: Option<&Lease>,
    now_ms: i64,
    grace_ms: i64,
    startup_grace_ms: i64,
) -> Observation {
    let current = ready_condition(node);
    let created = node.metadata.creation_timestamp;
    let (observed_ready, grace_ms) = match current {
        None => (
            ObjCondition {
                type_: "Ready".into(),
                status: "Unknown".into(),
                last_heartbeat_time: created,
                last_transition_time: created,
                ..Default::default()
            },
            startup_grace_ms,
        ),
        Some(c) => (c.clone(), grace_ms),
    };
    let created_ms = created.unwrap_or(0) * 1000;
    let mut health = match (prev, current) {
        (None, None) => Health {
            probe_ms: created_ms,
            transition_ms: created_ms,
            ..Default::default()
        },
        (Some(p), None) => Health {
            saved: None,
            ..p.clone()
        },
        (None, Some(c)) => Health {
            probe_ms: now_ms,
            transition_ms: now_ms,
            saved: Some(c.clone()),
            lease: None,
        },
        (Some(p), Some(c)) => match &p.saved {
            None => Health {
                probe_ms: now_ms,
                transition_ms: now_ms,
                saved: Some(c.clone()),
                lease: None,
            },
            Some(s) if s.last_heartbeat_time != c.last_heartbeat_time => Health {
                probe_ms: now_ms,
                transition_ms: if s.last_transition_time != c.last_transition_time {
                    now_ms
                } else {
                    p.transition_ms
                },
                saved: Some(c.clone()),
                lease: None,
            },
            Some(_) => p.clone(),
        },
    };
    if let Some(l) = lease {
        let seen = SeenLease::from(l);
        let newer = match prev.and_then(|p| p.lease.as_ref()) {
            None => true,
            Some(saved) => {
                matches!((saved.renew_time, seen.renew_time), (Some(a), Some(b)) if a < b)
            }
        };
        if newer {
            health.lease = Some(seen);
            health.probe_ms = now_ms;
        }
    }
    Observation {
        health,
        grace_ms,
        observed_ready,
    }
}

pub fn expired(h: &Health, grace_ms: i64, now_ms: i64) -> bool {
    now_ms > h.probe_ms + grace_ms
}

/// Whether going silent changes the Ready condition, so that a write is needed: a node whose
/// Ready is already Unknown is not rewritten however its other conditions look.
pub fn needs_unknown(observed: &ObjCondition, has_ready: bool) -> bool {
    !has_ready || &*observed.status != "Unknown"
}

/// Sets Ready and the pressure conditions to Unknown in a node's `status.conditions`, adding any
/// the kubelet never posted. `NetworkUnavailable` is left to the network plugin.
pub fn mark_unknown(conditions: &mut Vec<Value>, created: &str, now: &str) {
    for t in ["Ready", "MemoryPressure", "DiskPressure", "PIDPressure"] {
        match conditions.iter_mut().find(|c| c["type"] == t) {
            None => conditions.push(json!({
                "type": t, "status": "Unknown", "reason": "NodeStatusNeverUpdated",
                "message": "Kubelet never posted node status.",
                "lastHeartbeatTime": created, "lastTransitionTime": now,
            })),
            Some(c) if c["status"] != "Unknown" => {
                c["status"] = "Unknown".into();
                c["reason"] = "NodeStatusUnknown".into();
                c["message"] = "Kubelet stopped posting node status.".into();
                c["lastTransitionTime"] = now.into();
            }
            Some(_) => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZoneState {
    Initial,
    Normal,
    FullDisruption,
    PartialDisruption,
}

/// The number of not-Ready nodes and the zone's state: fully disrupted with no Ready node,
/// partially with more than two not Ready and at least `threshold` of them, else normal.
pub fn zone_state(ready: &[Option<&str>], threshold: f32) -> (usize, ZoneState) {
    let ok = ready.iter().filter(|s| **s == Some("True")).count();
    let bad = ready.len() - ok;
    let state = if ok == 0 && bad > 0 {
        ZoneState::FullDisruption
    } else if bad > 2 && bad as f32 / (bad + ok) as f32 >= threshold {
        ZoneState::PartialDisruption
    } else {
        ZoneState::Normal
    };
    (bad, state)
}

/// A token bucket with a burst of one, or one that never admits.
#[derive(Debug)]
struct Limiter {
    qps: f32,
    tokens: f64,
    at_ms: i64,
}

impl Limiter {
    fn new(qps: f32, now_ms: i64) -> Self {
        Limiter {
            qps,
            tokens: EVICTION_BURST,
            at_ms: now_ms,
        }
    }

    fn accept(&mut self, now_ms: i64) -> bool {
        if self.qps <= 0.0 {
            return false;
        }
        let elapsed = (now_ms - self.at_ms).max(0) as f64 / 1000.0;
        self.tokens = (self.tokens + elapsed * f64::from(self.qps)).min(EVICTION_BURST);
        self.at_ms = now_ms;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub name: String,
    pub process_at_ms: i64,
}

/// Upstream's `RateLimitedTimedQueue`: node names waiting to be tainted, released no faster than
/// the limiter allows. `members` keeps a name after it is taken off the queue, so a node that
/// was tainted is not queued again until `remove` forgets it.
#[derive(Debug)]
pub struct TaintQueue {
    members: HashSet<String>,
    queue: Vec<Queued>,
    limiter: Limiter,
}

impl TaintQueue {
    pub fn new(qps: f32, now_ms: i64) -> Self {
        TaintQueue {
            members: HashSet::new(),
            queue: Vec::new(),
            limiter: Limiter::new(qps, now_ms),
        }
    }

    /// Returns false if the name is already known.
    pub fn add(&mut self, name: &str, now_ms: i64) -> bool {
        if !self.members.insert(name.to_owned()) {
            return false;
        }
        self.queue.push(Queued {
            name: name.to_owned(),
            process_at_ms: now_ms,
        });
        true
    }

    /// Forgets the name; returns whether it was known.
    pub fn remove(&mut self, name: &str) -> bool {
        if !self.members.remove(name) {
            return false;
        }
        self.queue.retain(|q| q.name != name);
        true
    }

    /// Takes the name off the queue but keeps it known.
    pub fn done(&mut self, name: &str) {
        if self.members.contains(name) {
            self.queue.retain(|q| q.name != name);
        }
    }

    /// Defers the name by `wait_ms` without losing its place among the known.
    pub fn retry(&mut self, name: &str, until_ms: i64) {
        if let Some(q) = self.queue.iter_mut().find(|q| q.name == name) {
            q.process_at_ms = until_ms;
        }
    }

    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// The next name to act on, if the limiter admits one now and its time has come. A token is
    /// spent whether or not the head is due, as upstream's `Try` does.
    pub fn next_due(&mut self, now_ms: i64) -> Option<String> {
        let head = self
            .queue
            .iter()
            .enumerate()
            .min_by_key(|(i, q)| (q.process_at_ms, *i))
            .map(|(_, q)| q.clone())?;
        if !self.limiter.accept(now_ms) {
            return None;
        }
        (now_ms >= head.process_at_ms).then_some(head.name)
    }

    #[cfg(test)]
    pub fn qps(&self) -> f32 {
        self.limiter.qps
    }

    /// Changes the rate; a non-positive one stops the queue. If the old limiter had no token to
    /// give, the new one starts empty too, so swapping does not grant a free eviction.
    pub fn swap_limiter(&mut self, qps: f32, now_ms: i64) {
        if self.limiter.qps == qps {
            return;
        }
        let drained = !self.limiter.accept(now_ms);
        let mut new = Limiter::new(qps, now_ms);
        if qps > 0.0 && drained {
            new.accept(now_ms);
        }
        self.limiter = new;
    }
}

#[derive(Clone, Debug)]
pub struct Rates {
    pub eviction_qps: f32,
    pub secondary_eviction_qps: f32,
    pub large_cluster_threshold: i32,
    pub unhealthy_zone_threshold: f32,
}

/// What a disruption pass asks the caller to do besides what it did to the queues.
#[derive(Debug, PartialEq, Eq)]
pub enum Disruption {
    None,
    /// Every zone is fully disrupted: the control plane cannot tell dead nodes from a broken
    /// network, so every NoExecute taint must come off.
    EnteredFull,
    /// A node answers again: probe timestamps restart, so nodes get a fresh grace period.
    ExitedFull,
}

/// Zone states and the per-zone taint queues.
#[derive(Debug)]
pub struct Zones {
    rates: Rates,
    states: BTreeMap<String, ZoneState>,
    queues: HashMap<String, TaintQueue>,
}

impl Zones {
    pub fn new(rates: Rates) -> Self {
        Zones {
            rates,
            states: BTreeMap::new(),
            queues: HashMap::new(),
        }
    }

    pub fn has_zone(&self, zone: &str) -> bool {
        self.states.contains_key(zone)
    }

    #[cfg(test)]
    pub fn state(&self, zone: &str) -> Option<ZoneState> {
        self.states.get(zone).copied()
    }

    pub fn ensure_zone(&mut self, zone: &str, now_ms: i64) {
        if !self.states.contains_key(zone) {
            self.states.insert(zone.to_owned(), ZoneState::Initial);
            self.queues.insert(
                zone.to_owned(),
                TaintQueue::new(self.rates.eviction_qps, now_ms),
            );
        }
    }

    pub fn zone_names(&self) -> Vec<String> {
        self.queues.keys().cloned().collect()
    }

    pub fn queue(&mut self, zone: &str) -> Option<&mut TaintQueue> {
        self.queues.get_mut(zone)
    }

    /// Upstream's `markNodeForTainting`: `taint_present` is whether the node already carries the
    /// taint for the status it is in; if it does not, any earlier entry is forgotten first so
    /// the node is queued afresh.
    pub fn mark_for_tainting(&mut self, zone: &str, name: &str, taint_present: bool, now_ms: i64) -> bool {
        let Some(q) = self.queues.get_mut(zone) else {
            return false;
        };
        if !taint_present {
            q.remove(name);
        }
        q.add(name, now_ms)
    }

    pub fn remove(&mut self, zone: &str, name: &str) -> bool {
        self.queues.get_mut(zone).is_some_and(|q| q.remove(name))
    }

    fn set_limiter(&mut self, zone: &str, size: usize, state: ZoneState, now_ms: i64) {
        let qps = match state {
            ZoneState::Normal => self.rates.eviction_qps,
            ZoneState::PartialDisruption => {
                if size as i64 > i64::from(self.rates.large_cluster_threshold) {
                    self.rates.secondary_eviction_qps
                } else {
                    0.0
                }
            }
            ZoneState::FullDisruption => self.rates.eviction_qps,
            ZoneState::Initial => return,
        };
        if let Some(q) = self.queues.get_mut(zone) {
            q.swap_limiter(qps, now_ms);
        }
    }

    /// Upstream's `handleDisruption`. `ready` holds each zone's nodes' Ready status.
    pub fn handle_disruption(
        &mut self,
        ready: &BTreeMap<String, Vec<Option<&str>>>,
        now_ms: i64,
    ) -> Disruption {
        let mut new_states = BTreeMap::new();
        let mut all_are_full = true;
        for (zone, conds) in ready {
            let (_, state) = zone_state(conds, self.rates.unhealthy_zone_threshold);
            if state != ZoneState::FullDisruption {
                all_are_full = false;
            }
            new_states.insert(zone.clone(), state);
            self.states.entry(zone.clone()).or_insert(ZoneState::Initial);
        }
        self.states.retain(|zone, _| ready.contains_key(zone));
        let all_were_full = self
            .states
            .values()
            .all(|s| *s == ZoneState::FullDisruption);
        if all_are_full && all_were_full {
            return Disruption::None;
        }
        if all_are_full {
            for zone in self.states.keys().cloned().collect::<Vec<_>>() {
                if let Some(q) = self.queues.get_mut(&zone) {
                    q.swap_limiter(0.0, now_ms);
                }
                self.states.insert(zone, ZoneState::FullDisruption);
            }
            return Disruption::EnteredFull;
        }
        if all_were_full {
            for zone in self.states.keys().cloned().collect::<Vec<_>>() {
                let state = new_states[&zone];
                self.set_limiter(&zone, ready[&zone].len(), state, now_ms);
                self.states.insert(zone, state);
            }
            return Disruption::ExitedFull;
        }
        for zone in self.states.keys().cloned().collect::<Vec<_>>() {
            let state = new_states[&zone];
            if self.states[&zone] != state {
                self.set_limiter(&zone, ready[&zone].len(), state, now_ms);
                self.states.insert(zone, state);
            }
        }
        Disruption::None
    }
}

/// How the cache's lease for a node stands against the newest one read live.
pub fn lease_cache_caught_up(cached_rv: Option<&str>, live_rv: &str) -> bool {
    match (
        cached_rv.and_then(|r| r.parse::<u64>().ok()),
        live_rv.parse::<u64>().ok(),
    ) {
        (Some(c), Some(l)) => c >= l,
        _ => cached_rv == Some(live_rv),
    }
}

pub type ReadyView = Arc<std::sync::Mutex<HashMap<String, Option<Arc<str>>>>>;

/// Adds `add` and drops `remove` (each `(key, effect)`) in a node's `spec.taints`; returns whether
/// anything changed. A taint already present is left as it is, `timeAdded` included: refreshing
/// it on every pass would rewrite the node for nothing.
pub fn swap_taints(
    node: &mut Value,
    add: &[(&str, &str)],
    remove: &[(&str, &str)],
    now: &str,
) -> bool {
    let is = |t: &Value, (key, effect): &(&str, &str)| t["key"] == *key && t["effect"] == *effect;
    let mut taints = node["spec"]["taints"].as_array().cloned().unwrap_or_default();
    let before = taints.len();
    taints.retain(|t| !remove.iter().any(|r| is(t, r)));
    let mut changed = taints.len() != before;
    for a in add {
        if !taints.iter().any(|t| is(t, a)) {
            taints.push(json!({"key": a.0, "effect": a.1, "timeAdded": now}));
            changed = true;
        }
    }
    if changed {
        node["spec"]["taints"] = Value::Array(taints);
    }
    changed
}
