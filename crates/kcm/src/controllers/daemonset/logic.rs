//! The decisions of the DaemonSet controller as pure functions of cached objects: which nodes
//! need a pod and which pods go, how a rolling update steps, what the status reports, and which
//! ControllerRevisions are current, old or expendable.

use super::{
    eligibility::{pin_to_node, Constraints},
    types::{
        canonical, ControllerRevision, DaemonSet, Rolling, Status, StrategyType, HASH_LABEL,
        TEMPLATE_GENERATION_LABEL,
    },
};
use crate::{
    controllers::{
        deployment::logic::scaled,
        replicaset::logic::{is_available, is_ready, is_terminal},
    },
    narrow::{Node, Phase, Pod},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

pub type NodePods = BTreeMap<String, Vec<Arc<Pod>>>;

/// Most pods one sync creates or deletes; the rest follow once the watch events arrive.
pub const BURST_REPLICAS: usize = 250;

// ---- pods -------------------------------------------------------------------------------------

/// The node a daemon pod is bound to, or pinned to by node affinity while unscheduled. `None`
/// for a pod with neither, which the controller does not account.
pub fn target_node(p: &Pod) -> Option<&str> {
    let s = p.spec.as_ref()?;
    s.node_name
        .as_deref()
        .filter(|n| !n.is_empty())
        .or(s.affinity_node.as_deref())
}

fn is_scheduled(p: &Pod) -> bool {
    p.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .is_some_and(|n| !n.is_empty())
}

fn phase(p: &Pod) -> Phase {
    p.status.as_ref().map(|s| s.phase).unwrap_or_default()
}

/// Whether the pod was created from the revision `hash` (or the template generation).
pub fn is_updated(p: &Pod, hash: &str, generation: Option<i64>) -> bool {
    let by_generation = generation.is_some_and(|g| {
        p.metadata.labels.get(TEMPLATE_GENERATION_LABEL) == Some(g.to_string().as_str())
    });
    let by_hash = !hash.is_empty() && p.metadata.labels.get(HASH_LABEL) == Some(hash);
    by_hash || by_generation
}

/// Scheduled pods first, then oldest, then by name.
pub fn sort_pods(pods: &mut [Arc<Pod>]) {
    pods.sort_by(|a, b| {
        is_scheduled(b)
            .cmp(&is_scheduled(a))
            .then(
                a.metadata
                    .creation_timestamp
                    .cmp(&b.metadata.creation_timestamp),
            )
            .then(a.metadata.name.cmp(&b.metadata.name))
    });
}

/// Claimed pods by the node they are on. A pod that finished and is already being deleted has
/// nothing left to decide, unless `include_deleted_terminal` (history cleanup still counts its
/// hash).
pub fn group_by_node(claimed: &[Arc<Pod>], include_deleted_terminal: bool) -> NodePods {
    let mut out = NodePods::new();
    for p in claimed {
        if !include_deleted_terminal && is_terminal(p) && p.metadata.deletion_timestamp.is_some() {
            continue;
        }
        if let Some(n) = target_node(p) {
            out.entry(n.to_owned()).or_default().push(p.clone());
        }
    }
    out
}

fn name(p: &Pod) -> String {
    p.metadata.name.to_string()
}

// ---- backoff for failed pods --------------------------------------------------------------------

/// Upstream `flowcontrol.Backoff` as the controller uses it: a node whose daemon pod keeps
/// failing (a kubelet that rejects it) is not replaced faster than the delay, which doubles
/// from `initial` to `max` and resets once the key has been quiet for twice `max`.
pub struct FailedBackoff {
    initial: Duration,
    max: Duration,
    items: HashMap<String, (Duration, Instant)>,
}

impl FailedBackoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        FailedBackoff {
            initial,
            max,
            items: HashMap::new(),
        }
    }

    fn expired(&self, last: Instant, now: Instant) -> bool {
        now.saturating_duration_since(last) > self.max * 2
    }

    pub fn in_backoff(&self, key: &str, now: Instant) -> bool {
        match self.items.get(key) {
            Some((delay, last)) => {
                !self.expired(*last, now) && now.saturating_duration_since(*last) < *delay
            }
            None => false,
        }
    }

    pub fn delay(&self, key: &str) -> Duration {
        self.items.get(key).map_or(Duration::ZERO, |(d, _)| *d)
    }

    pub fn next(&mut self, key: &str, now: Instant) {
        self.gc(now);
        let delay = match self.items.get(key) {
            Some((d, last)) if !self.expired(*last, now) => (*d * 2).min(self.max),
            _ => self.initial,
        };
        self.items.insert(key.to_owned(), (delay, now));
    }

    fn gc(&mut self, now: Instant) {
        let max = self.max;
        self.items
            .retain(|_, (_, last)| now.saturating_duration_since(*last) <= max * 2);
    }
}

// ---- which pods a node needs ----------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Clock {
    pub now_ns: i64,
    pub now: Instant,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Nodes that need a new pod.
    pub create: Vec<String>,
    /// Pods to delete, by name.
    pub delete: Vec<String>,
    /// Sync again no later than this (a failed pod waiting out its backoff).
    pub requeue: Option<Duration>,
}

impl Plan {
    fn requeue_in(&mut self, d: Duration) {
        self.requeue = Some(self.requeue.map_or(d, |r| r.min(d)));
    }

    fn absorb(&mut self, other: Plan) {
        self.create.extend(other.create);
        self.delete.extend(other.delete);
        if let Some(d) = other.requeue {
            self.requeue_in(d);
        }
    }
}

fn backoff_key(ds: &DaemonSet, node: &str) -> String {
    format!("{}/{}/{node}", ds.uid, ds.status.observed_generation)
}

/// Upstream `podsShouldBeOnNode`: whether `node` needs a pod, and which of its pods go.
fn pods_should_be_on_node(
    ds: &DaemonSet,
    hash: &str,
    node: &Node,
    c: &Constraints,
    pods: &[Arc<Pod>],
    clock: Clock,
    backoff: &mut FailedBackoff,
) -> Plan {
    let mut plan = Plan::default();
    let (should_run, should_continue) = c.node_should_run(node);
    let node = node.metadata.name.as_str();
    let allows_surge = surge_count(ds, 1).is_ok_and(|n| n > 0);
    let exists = !pods.is_empty();
    if should_run && !exists {
        plan.create.push(node.to_owned());
        return plan;
    }
    if !should_continue {
        if exists {
            plan.delete.extend(
                pods.iter()
                    .filter(|p| p.metadata.deletion_timestamp.is_none())
                    .map(|p| name(p)),
            );
        }
        return plan;
    }

    let mut running: Vec<Arc<Pod>> = Vec::new();
    for p in pods
        .iter()
        .filter(|p| p.metadata.deletion_timestamp.is_none())
    {
        match phase(p) {
            Phase::Failed => {
                let key = backoff_key(ds, node);
                if backoff.in_backoff(&key, clock.now) {
                    plan.requeue_in(backoff.delay(&key));
                    continue;
                }
                backoff.next(&key, clock.now);
                plan.delete.push(name(p));
            }
            Phase::Succeeded => plan.delete.push(name(p)),
            _ => running.push(p.clone()),
        }
    }

    if !allows_surge {
        if running.len() > 1 {
            sort_pods(&mut running);
            plan.delete.extend(running[1..].iter().map(|p| name(p)));
        }
        return plan;
    }
    if running.len() <= 1 {
        if running.is_empty() && should_run {
            plan.create.push(node.to_owned());
        }
        return plan;
    }

    // Surging allows two pods only while the oldest pod of the current revision is not ready and
    // the oldest of an older one is; everything else is excess.
    sort_pods(&mut running);
    let (mut newest, mut oldest): (Option<Arc<Pod>>, Option<Arc<Pod>>) = (None, None);
    for p in running {
        let slot = if p.metadata.labels.get(HASH_LABEL) == Some(hash) {
            &mut newest
        } else {
            &mut oldest
        };
        if slot.is_none() {
            *slot = Some(p);
        } else {
            plan.delete.push(name(&p));
        }
    }
    if let (Some(new), Some(old)) = (newest, oldest) {
        if !is_ready(&old) || is_available(&new, ds.min_ready_seconds, clock.now_ns) {
            plan.delete.push(name(&old));
        }
    }
    plan
}

/// Upstream `manage`: the creates and deletes that bring every node to what it should run,
/// including pods stranded on nodes that no longer exist.
pub fn manage(
    ds: &DaemonSet,
    hash: &str,
    nodes: &[Arc<Node>],
    c: &Constraints,
    node_pods: &NodePods,
    clock: Clock,
    backoff: &mut FailedBackoff,
) -> Plan {
    let mut plan = Plan::default();
    let mut sorted: Vec<&Arc<Node>> = nodes.iter().collect();
    sorted.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
    for node in &sorted {
        let pods = node_pods
            .get(&node.metadata.name)
            .map_or(&[][..], Vec::as_slice);
        plan.absorb(pods_should_be_on_node(
            ds, hash, node, c, pods, clock, backoff,
        ));
    }
    let live: HashSet<&str> = nodes.iter().map(|n| n.metadata.name.as_str()).collect();
    for (n, pods) in node_pods {
        if !live.contains(n.as_str()) {
            plan.delete
                .extend(pods.iter().filter(|p| !is_scheduled(p)).map(|p| name(p)));
        }
    }
    plan
}

// ---- rolling update ---------------------------------------------------------------------------

/// Upstream `util.SurgeCount`: how many extra pods may run out of `n`.
pub fn surge_count(ds: &DaemonSet, n: i32) -> Result<i32, String> {
    if ds.strategy.type_ != StrategyType::RollingUpdate {
        return Ok(0);
    }
    match ds
        .strategy
        .rolling
        .as_ref()
        .and_then(|r| r.max_surge.as_ref())
    {
        None => Ok(0),
        Some(v) => scaled(v, n, true),
    }
}

/// Upstream `util.UnavailableCount`. A rolling update with no `maxUnavailable` is an error, as
/// the apiserver defaults it.
pub fn unavailable_count(ds: &DaemonSet, n: i32) -> Result<i32, String> {
    if ds.strategy.type_ != StrategyType::RollingUpdate {
        return Ok(0);
    }
    match &ds.strategy.rolling {
        None => Ok(0),
        Some(Rolling {
            max_unavailable, ..
        }) => match max_unavailable {
            None => Err("nil value for IntOrString".into()),
            Some(v) => scaled(v, n, true),
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_surge: usize,
    pub max_unavailable: usize,
    pub desired: usize,
}

/// Upstream `updatedDesiredNodeCounts`: the allowed surge and unavailability for the nodes that
/// should run a pod. Adds an empty entry to `node_pods` for each such node without a pod.
pub fn limits(
    ds: &DaemonSet,
    nodes: &[Arc<Node>],
    c: &Constraints,
    node_pods: &mut NodePods,
) -> Result<Limits, String> {
    let mut desired = 0;
    for n in nodes {
        if c.node_should_run(n).0 {
            desired += 1;
            node_pods.entry(n.metadata.name.clone()).or_default();
        }
    }
    let unavailable = unavailable_count(ds, desired)
        .map_err(|e| format!("invalid value for MaxUnavailable: {e}"))?
        .max(0) as usize;
    let surge = surge_count(ds, desired)
        .map_err(|e| format!("invalid value for MaxSurge: {e}"))?
        .max(0) as usize;
    // An impossible configuration (neither surge nor unavailability) would never update.
    let unavailable = if desired > 0 && unavailable == 0 && surge == 0 {
        1
    } else {
        unavailable
    };
    Ok(Limits {
        max_surge: surge,
        max_unavailable: unavailable,
        desired: desired as usize,
    })
}

type UpdatedPair<'a> = (Option<&'a Arc<Pod>>, Option<&'a Arc<Pod>>);

/// The newest and oldest-revision live pod on a node; `None` if there is more than one of
/// either, which the manage step prunes first.
fn find_updated<'a>(
    pods: &'a [Arc<Pod>],
    hash: &str,
    generation: Option<i64>,
) -> Option<UpdatedPair<'a>> {
    let (mut new, mut old) = (None, None);
    for p in pods
        .iter()
        .filter(|p| p.metadata.deletion_timestamp.is_none())
    {
        let slot = if is_updated(p, hash, generation) {
            &mut new
        } else {
            &mut old
        };
        if slot.is_some() {
            return None;
        }
        *slot = Some(p);
    }
    Some((new, old))
}

/// Upstream `rollingUpdate`: which old pods to delete (and, when surging, which nodes get a new
/// pod beside the old one) without exceeding `maxUnavailable` or `maxSurge`. `should_run` says
/// whether a node still wants a pod; `None` is a node the cache no longer has.
pub fn rolling_update(
    ds: &DaemonSet,
    hash: &str,
    node_pods: &NodePods,
    lim: &Limits,
    now_ns: i64,
    should_run: impl Fn(&str) -> Option<bool>,
) -> Result<Plan, String> {
    let gen = ds.template_generation();
    let available = |p: &Pod| is_available(p, ds.min_ready_seconds, now_ns);
    let mut plan = Plan::default();

    if lim.max_surge == 0 {
        let mut num_unavailable = 0usize;
        let (mut replacements, mut candidates): (Vec<String>, Vec<String>) = (vec![], vec![]);
        for pods in node_pods.values() {
            let Some((new, old)) = find_updated(pods, hash, gen) else {
                num_unavailable += 1;
                continue;
            };
            match (new, old) {
                (None, None) | (Some(_), Some(_)) => num_unavailable += 1,
                (Some(new), None) => {
                    if !available(new) {
                        num_unavailable += 1;
                    }
                }
                (None, Some(old)) => {
                    if !available(old) {
                        replacements.push(name(old));
                        num_unavailable += 1;
                    } else if num_unavailable < lim.max_unavailable {
                        candidates.push(name(old));
                    }
                }
            }
        }
        let remaining = lim
            .max_unavailable
            .saturating_sub(num_unavailable)
            .min(candidates.len());
        plan.delete = replacements;
        plan.delete.extend(candidates.into_iter().take(remaining));
        return Ok(plan);
    }

    let mut old_to_delete: Vec<String> = Vec::new();
    let mut should_not_run: Vec<String> = Vec::new();
    let (mut candidates, mut allowed): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let (mut num_surge, mut num_available) = (0usize, 0usize);
    for (node, pods) in node_pods {
        let Some((new, old)) = find_updated(pods, hash, gen) else {
            num_surge += 1;
            continue;
        };
        if let Some(p) = old.or(new) {
            if available(p) {
                num_available += 1;
            }
        }
        let node_runs =
            || should_run(node).ok_or_else(|| format!("couldn't get node for nodeName {node:?}"));
        match (new, old) {
            (_, None) => {}
            (None, Some(old)) => {
                if !available(old) {
                    if !node_runs()? {
                        old_to_delete.push(name(old));
                        continue;
                    }
                    allowed.push(node.clone());
                } else {
                    if !node_runs()? {
                        should_not_run.push(name(old));
                        continue;
                    }
                    if num_surge >= lim.max_surge {
                        continue;
                    }
                    candidates.push(node.clone());
                }
            }
            (Some(new), Some(old)) => {
                if !available(new) {
                    num_surge += 1;
                    continue;
                }
                old_to_delete.push(name(old));
            }
        }
    }

    // With surge the owner expects full availability: a pod on a node that no longer qualifies
    // goes only once enough pods elsewhere are available to cover the desired count.
    let deletable = num_available.saturating_sub(lim.desired);
    old_to_delete.extend(should_not_run.into_iter().take(deletable));

    let remaining_surge = lim
        .max_surge
        .saturating_sub(num_surge)
        .min(candidates.len());
    plan.create = allowed;
    plan.create
        .extend(candidates.into_iter().take(remaining_surge));
    plan.delete = old_to_delete;
    Ok(plan)
}

// ---- status -----------------------------------------------------------------------------------

/// Upstream `updateDaemonSetStatus`'s counts, keeping the generation and collision count of
/// `ds.status`.
pub fn status_counts(
    ds: &DaemonSet,
    hash: &str,
    nodes: &[Arc<Node>],
    c: &Constraints,
    node_pods: &NodePods,
    now_ns: i64,
) -> Status {
    let gen = ds.template_generation();
    let mut s = Status {
        observed_generation: ds.status.observed_generation,
        collision_count: ds.status.collision_count,
        ..Status::default()
    };
    for node in nodes {
        let (should_run, _) = c.node_should_run(node);
        let mut pods = node_pods
            .get(&node.metadata.name)
            .cloned()
            .unwrap_or_default();
        let scheduled = !pods.is_empty();
        if !should_run {
            if scheduled {
                s.number_misscheduled += 1;
            }
            continue;
        }
        s.desired_number_scheduled += 1;
        if !scheduled {
            continue;
        }
        s.current_number_scheduled += 1;
        sort_pods(&mut pods);
        let pod = &pods[0];
        if is_ready(pod) {
            s.number_ready += 1;
            if is_available(pod, ds.min_ready_seconds, now_ns) {
                s.number_available += 1;
            }
        }
        if is_updated(pod, hash, gen) {
            s.updated_number_scheduled += 1;
        }
    }
    s.number_unavailable = s.desired_number_scheduled - s.number_available;
    s
}

/// Whether `new` needs writing: counts differ, or the generation just processed is not yet
/// recorded.
pub fn status_needs_write(ds: &DaemonSet, new: &Status, observe_generation: bool) -> bool {
    let counts = |s: &Status| {
        (
            s.current_number_scheduled,
            s.number_misscheduled,
            s.desired_number_scheduled,
            s.number_ready,
            s.updated_number_scheduled,
            s.number_available,
            s.number_unavailable,
        )
    };
    counts(&ds.status) != counts(new)
        || (observe_generation && ds.status.observed_generation < ds.generation)
}

/// The counts and generation to write; `collisionCount` is the live object's own.
pub fn status_json(s: &Status) -> Value {
    json!({
        "currentNumberScheduled": s.current_number_scheduled,
        "numberMisscheduled": s.number_misscheduled,
        "desiredNumberScheduled": s.desired_number_scheduled,
        "numberReady": s.number_ready,
        "observedGeneration": s.observed_generation,
        "updatedNumberScheduled": s.updated_number_scheduled,
        "numberAvailable": s.number_available,
        "numberUnavailable": s.number_unavailable,
    })
}

/// What a node event means for one DaemonSet: wake it when a node newly qualifies and has no
/// pod, no longer qualifies and has one, or when pods count as misscheduled and the node may
/// have recovered.
pub fn node_update_wakes(
    (should_run, should_continue): (bool, bool),
    pods_on_node: usize,
    misscheduled: i32,
) -> bool {
    let scheduled = pods_on_node > 0;
    (should_run && !scheduled) || (!should_continue && scheduled) || (scheduled && misscheduled > 0)
}

// ---- history ---------------------------------------------------------------------------------

/// Splits revisions into those whose template equals the DaemonSet's and the rest.
pub fn partition(
    claimed: Vec<Arc<ControllerRevision>>,
    template: &str,
) -> (Vec<Arc<ControllerRevision>>, Vec<Arc<ControllerRevision>>) {
    claimed
        .into_iter()
        .partition(|h| h.template.as_deref() == Some(template))
}

pub fn max_revision(revisions: &[Arc<ControllerRevision>]) -> i64 {
    revisions.iter().map(|h| h.revision).max().unwrap_or(0)
}

/// Among duplicates of the current revision, the one with the highest revision (the last on a
/// tie).
pub fn keep_current(cur: &[Arc<ControllerRevision>]) -> Option<&Arc<ControllerRevision>> {
    let mut keep: Option<&Arc<ControllerRevision>> = None;
    for h in cur {
        if keep.is_none_or(|k| h.revision >= k.revision) {
            keep = Some(h);
        }
    }
    keep
}

/// The oldest old revisions to delete to get down to `limit`, skipping any whose hash a pod
/// still carries.
pub fn cleanup_victims(
    old: &[Arc<ControllerRevision>],
    live_hashes: &HashSet<String>,
    limit: i32,
) -> Vec<String> {
    let mut kill = old.len() as i64 - i64::from(limit);
    let mut sorted: Vec<_> = old.iter().collect();
    sorted.sort_by_key(|h| h.revision);
    let mut victims = Vec::new();
    for h in sorted {
        if kill <= 0 {
            break;
        }
        if h.hash.as_deref().is_some_and(|x| live_hashes.contains(x)) {
            continue;
        }
        victims.push(h.name.clone());
        kill -= 1;
    }
    victims
}

pub fn live_hashes(node_pods: &NodePods) -> HashSet<String> {
    node_pods
        .values()
        .flatten()
        .filter_map(|p| p.metadata.labels.get(HASH_LABEL))
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn revision_name(ds: &str, hash: &str) -> String {
    crate::controllers::deployment::logic::replica_set_name(ds, hash)
}

fn owner_ref(ds: &DaemonSet) -> Value {
    json!({
        "apiVersion": "apps/v1", "kind": "DaemonSet", "name": ds.name, "uid": ds.uid,
        "controller": true, "blockOwnerDeletion": true,
    })
}

fn template_labels(template: &Value) -> serde_json::Map<String, Value> {
    template
        .pointer("/metadata/labels")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Go marshals a container's non-pointer `resources` struct even when empty, and
/// `daemon.Match` (which the e2e suite calls) compares the revision's bytes with Go's own
/// marshalling of the DaemonSet's template.
fn add_go_zero_structs(template: &mut Value) {
    for list in ["containers", "initContainers"] {
        let Some(containers) = template
            .pointer_mut(&format!("/spec/{list}"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for c in containers.iter_mut().filter_map(Value::as_object_mut) {
            c.entry("resources").or_insert_with(|| json!({}));
        }
    }
}

/// The ControllerRevision recording `template`: its labels carry the hash, its data is a
/// strategic merge patch that restores the template.
pub fn revision_body(
    ds: &DaemonSet,
    template: &Value,
    hash: &str,
    revision: i64,
) -> Result<Value, String> {
    let mut t = template.clone();
    t.as_object_mut()
        .ok_or("the pod template is not an object")?
        .insert("$patch".into(), json!("replace"));
    add_go_zero_structs(&mut t);
    let mut labels = template_labels(template);
    labels.insert(HASH_LABEL.into(), json!(hash));
    let mut metadata = json!({
        "name": revision_name(&ds.name, hash),
        "namespace": ds.namespace,
        "labels": labels,
        "ownerReferences": [owner_ref(ds)],
    });
    if !ds.annotations.is_empty() {
        metadata["annotations"] = json!(ds.annotations);
    }
    Ok(json!({
        "apiVersion": "apps/v1", "kind": "ControllerRevision",
        "metadata": metadata,
        "data": {"spec": {"template": t}},
        "revision": revision,
    }))
}

/// The Pod for `node`: the template with the daemon tolerations, the revision labels, a
/// required node affinity pinning it to the node, and a controller reference.
pub fn pod_body(
    ds: &DaemonSet,
    template: &Value,
    c: &Constraints,
    hash: &str,
    node: &str,
) -> Result<Value, String> {
    let mut spec = template
        .get("spec")
        .filter(|s| s.is_object())
        .cloned()
        .ok_or("the pod template has no spec")?;
    spec["tolerations"] = c.tolerations().iter().map(|t| t.to_json()).collect();
    pin_to_node(&mut spec, node);

    let mut labels = template_labels(template);
    if let Some(g) = ds.template_generation() {
        labels.insert(TEMPLATE_GENERATION_LABEL.into(), json!(g.to_string()));
    }
    if !hash.is_empty() {
        labels.insert(HASH_LABEL.into(), json!(hash));
    }
    // Names are at most 253 characters; the dash is dropped when it would not fit.
    let prefix = if ds.name.len() + 1 > 253 {
        ds.name.clone()
    } else {
        format!("{}-", ds.name)
    };
    let mut metadata = json!({
        "generateName": prefix,
        "labels": labels,
        "ownerReferences": [owner_ref(ds)],
    });
    for k in ["annotations", "finalizers"] {
        if let Some(v) = template.pointer(&format!("/metadata/{k}")) {
            metadata[k] = v.clone();
        }
    }
    Ok(json!({"apiVersion": "v1", "kind": "Pod", "metadata": metadata, "spec": spec}))
}

/// The canonical form of the DaemonSet's template, for comparison with its revisions.
pub fn canonical_template(template: &Value) -> Box<str> {
    canonical(template)
}

#[cfg(test)]
mod tests;
