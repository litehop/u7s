//! `desired slices = f(service, pods, nodes, existing slices)`, with no I/O.
//!
//! Ports upstream's `endpointslice.Reconciler` (release-1.37). Where upstream draws endpoints
//! from a map with `PopAny`, endpoints are drawn in key order here, so a plan is deterministic;
//! the placement is as arbitrary as upstream's.
//!
//! Not ported: the `endpoints.kubernetes.io/last-change-trigger-time` annotation (it feeds only
//! a latency metric) and TopologyAwareHints allocation (`topology-mode: Auto`), which needs zone
//! and CPU accounting; such a Service gets no hints, which is what upstream produces for a
//! cluster without zones.

use super::types::*;
use crate::{
    informer::{Event, Object},
    narrow::{Node, Pod},
    store::Store,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet},
    net::IpAddr,
    sync::Arc,
};

pub const CONTROLLER_NAME: &str = "endpointslice-controller.k8s.io";
const IPV4: &str = "IPv4";
const IPV6: &str = "IPv6";
const LABEL_ZONE: &str = "topology.kubernetes.io/zone";

/// The writes for one address type, applied in order create, update, delete and abandoned at
/// the first failure: deleting old slices after a failed create would drop endpoints.
#[derive(Debug, Default)]
pub struct Group {
    pub creates: Vec<Slice>,
    pub updates: Vec<Slice>,
    pub deletes: Vec<Slice>,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub groups: Vec<Group>,
    /// Problems that do not stop the plan but must make the sync retry.
    pub errors: Vec<String>,
}

pub(in crate::controllers) fn pod_ready(p: &Pod) -> bool {
    p.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .and_then(|c| c.iter().find(|c| c.type_ == "Ready"))
        .is_some_and(|c| c.status == "True")
}

pub(in crate::controllers) fn pod_ips(p: &Pod) -> &[String] {
    p.status.as_ref().map_or(&[], |s| &s.pod_ips)
}

fn pod_node(p: &Pod) -> &str {
    p.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .unwrap_or("")
}

fn pod_namespace(p: &Pod) -> &str {
    p.metadata.namespace.as_deref().unwrap_or("")
}

/// Terminating pods stay in: they are `ready=false, serving, terminating`, so consumers can
/// drain them. Only finished pods and pods without an IP are out.
fn should_be_in_endpoints(p: &Pod) -> bool {
    let phase = p.status.as_ref().and_then(|s| s.phase.as_deref());
    !matches!(phase, Some("Failed" | "Succeeded")) && !pod_ips(p).is_empty()
}

fn address_types(svc: &Service) -> BTreeSet<&'static str> {
    let mut types = BTreeSet::new();
    for f in &svc.spec.ip_families {
        match f.as_str() {
            "IPv4" => types.insert(IPV4),
            "IPv6" => types.insert(IPV6),
            _ => false,
        };
    }
    if !types.is_empty() {
        return types;
    }
    let ip = svc.cluster_ip();
    if !ip.is_empty() && ip != "None" {
        types.insert(if matches!(ip.parse(), Ok(IpAddr::V6(_))) {
            IPV6
        } else {
            IPV4
        });
        return types;
    }
    types.extend([IPV4, IPV6]);
    types
}

fn endpoint_addresses(p: &Pod, addr_type: &str) -> Vec<String> {
    pod_ips(p)
        .iter()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .filter(|ip| ip.is_ipv6() == (addr_type == IPV6))
        .map(|ip| ip.to_string())
        .collect()
}

fn pod_to_endpoint(p: &Pod, node: Option<&Node>, svc: &Service, addr_type: &str) -> Endpoint {
    let serving = pod_ready(p);
    let terminating = p.metadata.deletion_timestamp.is_some();
    let ready = svc.spec.publish_not_ready_addresses || (serving && !terminating);
    let spec = p.spec.as_ref();
    let hostname = spec
        .and_then(|s| s.hostname.as_deref())
        .filter(|h| !h.is_empty())
        .filter(|_| {
            spec.and_then(|s| s.subdomain.as_deref()) == Some(svc.metadata.name.as_str())
                && svc.namespace() == pod_namespace(p)
        });
    Endpoint {
        addresses: endpoint_addresses(p, addr_type),
        conditions: Some(Conditions {
            ready: Some(ready),
            serving: Some(serving),
            terminating: Some(terminating),
        }),
        hostname: hostname.map(str::to_owned),
        node_name: Some(pod_node(p))
            .filter(|n| !n.is_empty())
            .map(str::to_owned),
        zone: node
            .and_then(|n| n.metadata.labels.as_ref())
            .and_then(|l| l.get(LABEL_ZONE))
            .filter(|z| !z.is_empty())
            .cloned(),
        target_ref: Some(ObjectRef {
            kind: Some("Pod".into()),
            namespace: Some(pod_namespace(p).to_owned()),
            name: Some(p.metadata.name.clone()),
            uid: p.metadata.uid.clone(),
        }),
        hints: None,
    }
}

/// The container port a named `targetPort` resolves to on this pod, or the number itself.
pub(in crate::controllers) fn find_port(p: &Pod, sp: &ServicePort) -> Option<i32> {
    let protocol = sp.protocol.as_deref().unwrap_or("TCP");
    match sp
        .target_port
        .as_ref()
        .unwrap_or(&IntOrString::Int(sp.port))
    {
        IntOrString::Int(n) => Some(*n),
        IntOrString::Str(name) => p
            .spec
            .as_ref()?
            .named_ports
            .iter()
            .find(|np| np.name == *name && np.protocol == protocol)
            .map(|np| np.port),
    }
}

fn endpoint_ports(svc: &Service, p: &Pod) -> Vec<SlicePort> {
    if svc.spec.ports.is_empty() && svc.cluster_ip() == "None" {
        return Vec::new();
    }
    svc.spec
        .ports
        .iter()
        .filter_map(|sp| {
            Some(SlicePort {
                name: Some(sp.name.clone()),
                port: Some(find_port(p, sp)?),
                protocol: Some(sp.protocol.clone().unwrap_or_else(|| "TCP".into())),
                app_protocol: sp.app_protocol.clone(),
            })
        })
        .collect()
}

/// Port sets are compared irrespective of order.
fn port_key(ports: &[SlicePort]) -> Vec<SlicePort> {
    let mut k = ports.to_vec();
    k.sort();
    k
}

/// What identifies an endpoint within a service: its addresses, hostname and pod. Everything
/// else about it (conditions, node, zone) is updated in place.
type EndpointKey = (Vec<String>, String, String, String);

fn endpoint_key(e: &Endpoint) -> EndpointKey {
    let mut addrs = e.addresses.clone();
    addrs.sort();
    let r = e.target_ref.as_ref();
    (
        addrs,
        e.hostname.clone().unwrap_or_default(),
        r.and_then(|r| r.namespace.clone()).unwrap_or_default(),
        r.and_then(|r| r.name.clone()).unwrap_or_default(),
    )
}

/// Equality of the attributes the key does not cover; hints are reconciled separately.
fn endpoints_equal_beyond_key(a: &Endpoint, b: &Endpoint) -> bool {
    a.node_name == b.node_name
        && a.zone == b.zone
        && a.conditions.clone().unwrap_or_default() == b.conditions.clone().unwrap_or_default()
        && a.target_ref == b.target_ref
}

fn owned_by(s: &Slice, svc: &Service) -> bool {
    s.metadata.owner_references.iter().any(|o| {
        Some(o.uid.as_str()) == svc.metadata.uid.as_deref()
            && o.kind == "Service"
            && o.api_version == "v1"
    })
}

fn is_reserved_label(k: &str) -> bool {
    matches!(k, LABEL_SERVICE_NAME | LABEL_MANAGED_BY | LABEL_HEADLESS)
}

/// The slice's labels: the Service's, minus reserved keys, plus the reserved ones this
/// controller owns. The flag says whether the non-reserved labels differ from `current`.
fn slice_labels(
    current: &BTreeMap<String, String>,
    svc: &Service,
) -> (BTreeMap<String, String>, bool) {
    let user = |m: &BTreeMap<String, String>| {
        m.iter()
            .filter(|(k, _)| !is_reserved_label(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let mut labels = user(&svc.metadata.labels);
    let changed = user(current) != labels;
    if matches!(svc.cluster_ip(), "" | "None") {
        labels.insert(LABEL_HEADLESS.into(), String::new());
    }
    labels.insert(LABEL_SERVICE_NAME.into(), svc.metadata.name.clone());
    labels.insert(LABEL_MANAGED_BY.into(), CONTROLLER_NAME.into());
    (labels, changed)
}

fn new_slice(svc: &Service, ports: Vec<SlicePort>, addr_type: &str) -> Slice {
    Slice {
        metadata: SliceMeta {
            generate_name: format!("{}-", svc.metadata.name),
            namespace: Some(svc.namespace().to_owned()),
            labels: slice_labels(&BTreeMap::new(), svc).0,
            owner_references: vec![SliceOwner {
                api_version: "v1".into(),
                kind: "Service".into(),
                name: svc.metadata.name.clone(),
                uid: svc.metadata.uid.clone().unwrap_or_default(),
                controller: Some(true),
                block_owner_deletion: Some(true),
            }],
            ..Default::default()
        },
        address_type: addr_type.to_owned(),
        endpoints: Vec::new(),
        ports,
    }
}

/// The slice that ends up closest to full once `n` more endpoints join it, if any has room.
fn slice_to_fill<'a>(
    slices: impl Iterator<Item = (&'a str, usize)>,
    n: usize,
    max: usize,
) -> Option<&'a str> {
    let mut closest = max;
    let mut found = None;
    for (name, len) in slices {
        let Some(diff) = max.checked_sub(n + len) else {
            continue;
        };
        if diff < closest {
            closest = diff;
            found = Some(name);
            if diff == 0 {
                break;
            }
        }
    }
    found
}

/// A lone leftover slice that is already the empty placeholder must not be deleted and
/// recreated.
fn is_placeholder(s: &Slice, placeholder: &Slice) -> bool {
    s.metadata.namespace == placeholder.metadata.namespace
        && s.metadata.labels == placeholder.metadata.labels
        && s.address_type == placeholder.address_type
        && s.endpoints.is_empty()
        && s.ports.is_empty()
}

/// Brings `existing` (one port set's slices) to `desired`: drop endpoints no longer wanted,
/// update changed ones in place, then fill the slices already being rewritten, then an unchanged
/// slice with room, and only then create. Returns creates, updates and deletes.
fn reconcile_port_set(
    svc: &Service,
    existing: &[&Slice],
    mut desired: BTreeMap<EndpointKey, Endpoint>,
    ports: &[SlicePort],
    addr_type: &str,
    max: usize,
) -> (Vec<Slice>, Vec<Slice>, Vec<Slice>) {
    let mut by_name: BTreeMap<String, Cow<Slice>> = BTreeMap::new();
    let mut unchanged = BTreeSet::new();
    let mut to_update = BTreeSet::new();
    let mut to_delete = BTreeSet::new();

    for s in existing {
        let name = s.metadata.name.clone();
        let mut kept = Vec::with_capacity(s.endpoints.len());
        let mut changed = false;
        for e in &s.endpoints {
            if let Some(want) = desired.remove(&endpoint_key(e)) {
                changed |= !endpoints_equal_beyond_key(&want, e);
                kept.push(want);
            }
        }
        let (labels, labels_changed) = slice_labels(&s.metadata.labels, svc);
        by_name.insert(name.clone(), Cow::Borrowed(*s));
        if changed || kept.len() != s.endpoints.len() {
            if kept.is_empty() {
                to_delete.insert(name);
            } else {
                let mut c = (*s).clone();
                c.endpoints = kept;
                c.metadata.labels = labels;
                by_name.insert(name.clone(), Cow::Owned(c));
                to_update.insert(name);
            }
        } else if labels_changed {
            let mut c = (*s).clone();
            c.metadata.labels = labels;
            by_name.insert(name.clone(), Cow::Owned(c));
            to_update.insert(name);
        } else {
            unchanged.insert(name);
        }
    }

    if !desired.is_empty() && !to_update.is_empty() {
        let mut names: Vec<&String> = to_update.iter().collect();
        names.sort_by_key(|n| std::cmp::Reverse(by_name[*n].endpoints.len()));
        for n in names {
            let s = by_name.get_mut(n).expect("listed").to_mut();
            while s.endpoints.len() < max {
                let Some((_, e)) = desired.pop_first() else {
                    break;
                };
                s.endpoints.push(e);
            }
        }
    }

    let mut creates = Vec::new();
    while !desired.is_empty() {
        let fill = (desired.len() < max && !unchanged.is_empty())
            .then(|| {
                slice_to_fill(
                    unchanged
                        .iter()
                        .map(|n| (n.as_str(), by_name[n].endpoints.len())),
                    desired.len(),
                    max,
                )
                .map(str::to_owned)
            })
            .flatten();
        let mut slice = match &fill {
            Some(n) => by_name[n].as_ref().clone(),
            None => new_slice(svc, ports.to_vec(), addr_type),
        };
        while slice.endpoints.len() < max {
            let Some((_, e)) = desired.pop_first() else {
                break;
            };
            slice.endpoints.push(e);
        }
        match fill {
            Some(n) => {
                unchanged.remove(&n);
                to_update.insert(n.clone());
                by_name.insert(n, Cow::Owned(slice));
            }
            None => creates.push(slice),
        }
    }

    let mut take = |names: BTreeSet<String>| {
        names
            .into_iter()
            .map(|n| by_name.remove(&n).expect("listed").into_owned())
            .collect::<Vec<_>>()
    };
    let updates = take(to_update);
    (creates, updates, take(to_delete))
}

fn valid_traffic_distribution(svc: &Service) -> bool {
    matches!(
        svc.spec.traffic_distribution.as_deref(),
        Some("PreferClose" | "PreferSameZone" | "PreferSameNode")
    )
}

fn clear_hints(s: &mut Slice) -> bool {
    let mut had = false;
    for e in &mut s.endpoints {
        had |= e.hints.take().is_some();
    }
    had
}

fn endpoint_ready(e: &Endpoint) -> bool {
    e.conditions.as_ref().and_then(|c| c.ready) == Some(true)
}

/// The hints a ready endpoint should carry under PreferClose / PreferSameZone (zone) and
/// PreferSameNode (zone and node).
fn close_hints(e: &Endpoint, node_hints: bool) -> Option<Hints> {
    let for_zones: Vec<_> = e.zone.iter().map(|z| ForName { name: z.clone() }).collect();
    let for_nodes: Vec<_> = e
        .node_name
        .iter()
        .filter(|_| node_hints)
        .map(|n| ForName { name: n.clone() })
        .collect();
    (!for_zones.is_empty() || !for_nodes.is_empty()).then_some(Hints {
        for_zones,
        for_nodes,
    })
}

/// Sets the hints of `creates` and `updates`, and moves `unchanged` slices whose hints are wrong
/// into `updates`. Without a valid `trafficDistribution` that means clearing all hints.
fn reconcile_hints(
    svc: &Service,
    creates: &mut [Slice],
    updates: &mut Vec<Slice>,
    unchanged: &[&Slice],
) {
    let td = svc.spec.traffic_distribution.as_deref();
    let close = valid_traffic_distribution(svc) && !svc.metadata.topology_hints_requested;
    let node_hints = td == Some("PreferSameNode");
    let wanted = |e: &Endpoint| {
        if close && endpoint_ready(e) {
            close_hints(e, node_hints)
        } else {
            e.hints.clone().filter(|_| close)
        }
    };
    for s in unchanged {
        if s.endpoints.iter().any(|e| e.hints != wanted(e)) {
            updates.push((*s).clone());
        }
    }
    for s in creates.iter_mut().chain(updates.iter_mut()) {
        if close {
            for e in s.endpoints.iter_mut().filter(|e| endpoint_ready(e)) {
                e.hints = close_hints(e, node_hints);
            }
        } else {
            clear_hints(s);
        }
    }
}

/// Turns a create that would be paired with a delete into an update of the doomed slice, and
/// never creates for a Service that is being deleted (the garbage collector is removing them).
fn finalize(svc: &Service, mut g: Group) -> Group {
    let mut i = 0;
    while i < g.deletes.len() && !g.creates.is_empty() {
        let d = &g.deletes[i];
        if d.address_type == g.creates.last().expect("non-empty").address_type && owned_by(d, svc) {
            let mut s = g.creates.pop().expect("non-empty");
            s.metadata.name = g.deletes.remove(i).metadata.name;
            g.updates.push(s);
        } else {
            i += 1;
        }
    }
    if svc.metadata.deletion_timestamp.is_some() {
        g.creates.clear();
    }
    g
}

fn reconcile_address_type(
    svc: &Service,
    pods: &[&Pod],
    existing: &[&Slice],
    addr_type: &str,
    nodes: &Store<Node>,
    max: usize,
    errors: &mut Vec<String>,
) -> Group {
    let mut deletes: Vec<Slice> = Vec::new();
    let mut existing_by_ports: BTreeMap<Vec<SlicePort>, Vec<&Slice>> = BTreeMap::new();
    for s in existing {
        if owned_by(s, svc) {
            existing_by_ports
                .entry(port_key(&s.ports))
                .or_default()
                .push(s);
        } else {
            deletes.push((*s).clone());
        }
    }

    let mut desired: BTreeMap<Vec<SlicePort>, BTreeMap<EndpointKey, Endpoint>> = BTreeMap::new();
    for p in pods.iter().filter(|p| should_be_in_endpoints(p)) {
        let set = desired
            .entry(port_key(&endpoint_ports(svc, p)))
            .or_default();
        let node = nodes.get("", pod_node(p));
        if node.is_none() && !svc.spec.publish_not_ready_addresses {
            errors.push(format!(
                "skipping Pod {} for Service {}/{}: Node {} Not Found",
                p.metadata.name,
                svc.namespace(),
                svc.metadata.name,
                pod_node(p)
            ));
            continue;
        }
        let e = pod_to_endpoint(p, node, svc, addr_type);
        if !e.addresses.is_empty() {
            set.insert(endpoint_key(&e), e);
        }
    }

    let (mut creates, mut updates) = (Vec::new(), Vec::new());
    for (ports, eps) in desired {
        let current = existing_by_ports.remove(&ports).unwrap_or_default();
        let (c, u, d) = reconcile_port_set(svc, &current, eps, &ports, addr_type, max);
        creates.extend(c);
        updates.extend(u);
        deletes.extend(d);
    }
    deletes.extend(existing_by_ports.into_values().flatten().cloned());

    if existing.len() == deletes.len() && creates.is_empty() {
        let placeholder = new_slice(svc, Vec::new(), addr_type);
        if deletes.len() == 1 && is_placeholder(&deletes[0], &placeholder) {
            deletes.clear();
        } else {
            creates.push(placeholder);
        }
    }

    let changed: HashSet<&str> = updates
        .iter()
        .chain(&deletes)
        .map(|s| s.metadata.name.as_str())
        .collect();
    let unchanged: Vec<&Slice> = existing
        .iter()
        .filter(|s| !changed.contains(s.metadata.name.as_str()))
        .copied()
        .collect();
    reconcile_hints(svc, &mut creates, &mut updates, &unchanged);

    finalize(
        svc,
        Group {
            creates,
            updates,
            deletes,
        },
    )
}

/// `pods` are the namespace's pods matching the selector; `existing` the Service's live slices
/// managed by this controller.
pub fn plan(
    svc: &Service,
    pods: &[&Pod],
    existing: &[&Slice],
    nodes: &Store<Node>,
    max: usize,
) -> Plan {
    let types = address_types(svc);
    let mut plan = Plan::default();
    let mut stray = Vec::new();
    let mut by_type: BTreeMap<&str, Vec<&Slice>> = BTreeMap::new();
    for s in existing {
        if types.contains(s.address_type.as_str()) {
            by_type.entry(s.address_type.as_str()).or_default().push(s);
        } else {
            stray.push((*s).clone());
        }
    }
    for t in types {
        let slices = by_type.remove(t).unwrap_or_default();
        let g = reconcile_address_type(svc, pods, &slices, t, nodes, max, &mut plan.errors);
        plan.groups.push(g);
    }
    if !stray.is_empty() {
        plan.groups.push(Group {
            deletes: stray,
            ..Default::default()
        });
    }
    plan
}

pub fn selects(
    selector: &BTreeMap<String, String>,
    labels: Option<&BTreeMap<String, String>>,
) -> bool {
    selector
        .iter()
        .all(|(k, v)| labels.and_then(|l| l.get(k)) == Some(v))
}

/// A pod event, reduced to what finding the affected Services needs.
pub struct PodKey {
    pub pod: Arc<Pod>,
    /// Set when labels (or hostname/subdomain) changed: Services matched by these labels are
    /// affected too.
    pub old: Option<Arc<Pod>>,
    /// The pod changed in a way that alters its endpoint, so Services matching both label sets
    /// need a sync as well, not just the ones gained or lost.
    pub pod_changed: bool,
}

/// (changed in a way that alters its endpoint, labels or hostname/subdomain changed).
fn pod_endpoints_changed(old: &Pod, new: &Pod) -> (bool, bool) {
    let host = |p: &Pod| {
        p.spec
            .as_ref()
            .map(|s| (s.hostname.clone(), s.subdomain.clone()))
    };
    let labels_changed = old.metadata.labels != new.metadata.labels || host(old) != host(new);
    let changed = old.metadata.deletion_timestamp != new.metadata.deletion_timestamp
        || pod_ready(old) != pod_ready(new)
        || pod_ips(old) != pod_ips(new);
    (changed, labels_changed)
}

pub fn pod_key(ev: &Event<Pod>) -> Option<PodKey> {
    let (pod, old, pod_changed) = match ev {
        Event::Applied { old: None, new } => (new, None, false),
        Event::Deleted(p) => (p, None, false),
        Event::Applied {
            old: Some(old),
            new,
        } => match pod_endpoints_changed(old, new) {
            (false, false) => return None,
            (_, false) => (new, None, false),
            (changed, true) => (new, Some(old.clone()), changed),
        },
    };
    Some(PodKey {
        pod: pod.clone(),
        old,
        pod_changed,
    })
}

fn matching_services(services: &Store<Service>, pod: &Pod) -> BTreeSet<String> {
    services
        .in_namespace(pod_namespace(pod))
        .filter(|s| {
            s.spec
                .selector
                .as_ref()
                .is_some_and(|sel| selects(sel, pod.metadata.labels.as_ref()))
        })
        .map(|s| format!("{}/{}", s.namespace(), s.metadata.name))
        .collect()
}

/// Services whose endpoints a pod event may change, as `namespace/name`. When labels changed,
/// the Services matched by the old labels are included: the pod must leave them.
pub fn services_to_update(services: &Store<Service>, key: &PodKey) -> BTreeSet<String> {
    let now = matching_services(services, &key.pod);
    let Some(old) = &key.old else {
        return now;
    };
    let before = matching_services(services, old);
    if key.pod_changed {
        now.union(&before).cloned().collect()
    } else {
        now.symmetric_difference(&before).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn service(v: Value) -> Service {
        let mut base = json!({
            "metadata": {"name": "svc", "namespace": "d", "uid": "svc-uid"},
            "spec": {
                "selector": {"app": "a"}, "clusterIP": "10.0.0.1", "ipFamilies": ["IPv4"],
                "ports": [{"name": "http", "protocol": "TCP", "port": 80, "targetPort": 8080}],
            },
        });
        merge(&mut base, v);
        serde_json::from_value(base).unwrap()
    }

    fn merge(a: &mut Value, b: Value) {
        match (a, b) {
            (Value::Object(a), Value::Object(b)) => {
                for (k, v) in b {
                    merge(a.entry(k).or_insert(Value::Null), v);
                }
            }
            (a, b) => *a = b,
        }
    }

    fn pod(i: usize, extra: Value) -> Pod {
        let mut base = json!({
            "metadata": {"name": format!("p{i:03}"), "namespace": "d", "uid": format!("u{i:03}"),
                         "labels": {"app": "a"}},
            "spec": {"nodeName": "n1"},
            "status": {"phase": "Running", "podIPs": [{"ip": format!("10.1.{}.{}", i / 250, i % 250 + 1)}],
                       "conditions": [{"type": "Ready", "status": "True"}]},
        });
        merge(&mut base, extra);
        serde_json::from_value(base).unwrap()
    }

    fn nodes(zone: Option<&str>) -> Store<Node> {
        let labels = zone.map_or(json!({}), |z| json!({LABEL_ZONE: z}));
        [serde_json::from_value(json!({"metadata": {"name": "n1", "labels": labels}})).unwrap()]
            .into_iter()
            .collect()
    }

    fn run(svc: &Service, pods: &[Pod], existing: &[Slice], nodes: &Store<Node>) -> Plan {
        let pods: Vec<_> = pods.iter().collect();
        let existing: Vec<_> = existing.iter().collect();
        plan(svc, &pods, &existing, nodes, 100)
    }

    fn applied(plan: &Plan, existing: &[Slice]) -> Vec<Slice> {
        let mut out: Vec<Slice> = existing.to_vec();
        for (i, g) in plan.groups.iter().enumerate() {
            for d in &g.deletes {
                out.retain(|s| s.metadata.name != d.metadata.name);
            }
            for u in &g.updates {
                out.retain(|s| s.metadata.name != u.metadata.name);
                out.push(u.clone());
            }
            for (j, c) in g.creates.iter().enumerate() {
                let mut c = c.clone();
                c.metadata.name = format!("created-{i}-{j}");
                c.metadata.uid = Some(format!("slice-uid-{i}-{j}"));
                out.push(c);
            }
        }
        out
    }

    fn endpoint_names(slices: &[Slice]) -> BTreeSet<String> {
        slices
            .iter()
            .flat_map(|s| &s.endpoints)
            .map(|e| e.target_ref.as_ref().unwrap().name.clone().unwrap())
            .collect()
    }

    #[test]
    fn pods_become_endpoints_with_the_service_labels_owner_and_resolved_port() {
        let svc = service(json!({"metadata": {"labels": {"tier": "web"}}}));
        let p = run(&svc, &[pod(1, json!({}))], &[], &nodes(None));
        let s = &p.groups[0].creates[0];
        assert_eq!(s.address_type, "IPv4");
        assert_eq!(s.ports[0].port, Some(8080));
        assert_eq!(s.metadata.labels[LABEL_MANAGED_BY], CONTROLLER_NAME);
        assert_eq!(
            s.metadata.labels[LABEL_SERVICE_NAME], "svc",
            "kube-proxy and DNS find a Service's slices by this label"
        );
        assert_eq!(s.metadata.labels["tier"], "web");
        assert_eq!(s.metadata.owner_references[0].uid, "svc-uid");
        assert_eq!(s.endpoints[0].addresses, ["10.1.0.2"]);
        assert_eq!(s.endpoints[0].node_name.as_deref(), Some("n1"));
    }

    #[test]
    fn a_not_ready_pod_is_published_not_ready_so_traffic_stops_without_losing_the_endpoint() {
        let svc = service(json!({}));
        let nr = pod(
            1,
            json!({"status": {"conditions": [{"type": "Ready", "status": "False"}]}}),
        );
        let p = run(&svc, &[nr], &[], &nodes(None));
        let c = p.groups[0].creates[0].endpoints[0]
            .conditions
            .clone()
            .unwrap();
        assert_eq!(
            (c.ready, c.serving, c.terminating),
            (Some(false), Some(false), Some(false))
        );
    }

    #[test]
    fn a_terminating_ready_pod_is_serving_but_not_ready_so_it_can_drain() {
        let svc = service(json!({}));
        let t = pod(
            1,
            json!({"metadata": {"deletionTimestamp": "2026-01-01T00:00:00Z"}}),
        );
        let p = run(&svc, &[t], &[], &nodes(None));
        let c = p.groups[0].creates[0].endpoints[0]
            .conditions
            .clone()
            .unwrap();
        assert_eq!(
            (c.ready, c.serving, c.terminating),
            (Some(false), Some(true), Some(true)),
            "ready=true on a terminating pod would keep sending it new connections"
        );
    }

    #[test]
    fn publish_not_ready_addresses_forces_ready_even_when_terminating_and_without_a_node() {
        let svc = service(json!({"spec": {"publishNotReadyAddresses": true}}));
        let t = pod(
            1,
            json!({"metadata": {"deletionTimestamp": "x"}, "spec": {"nodeName": "gone"},
                   "status": {"conditions": [{"type": "Ready", "status": "False"}]}}),
        );
        let p = run(&svc, &[t], &[], &nodes(None));
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let c = p.groups[0].creates[0].endpoints[0]
            .conditions
            .clone()
            .unwrap();
        assert_eq!((c.ready, c.serving), (Some(true), Some(false)));
    }

    #[test]
    fn finished_and_ip_less_pods_are_not_endpoints() {
        let svc = service(json!({}));
        let pods = [
            pod(1, json!({"status": {"phase": "Succeeded"}})),
            pod(2, json!({"status": {"phase": "Failed"}})),
            pod(3, json!({"status": {"podIPs": null}})),
        ];
        let p = run(&svc, &pods, &[], &nodes(None));
        assert!(
            p.groups[0].creates[0].endpoints.is_empty(),
            "only the empty placeholder slice remains"
        );
    }

    #[test]
    fn a_pod_on_an_unknown_node_is_skipped_and_the_sync_reports_it_so_it_is_retried() {
        let svc = service(json!({}));
        let lost = pod(1, json!({"spec": {"nodeName": "gone"}}));
        let p = run(&svc, &[lost, pod(2, json!({}))], &[], &nodes(None));
        assert_eq!(p.errors.len(), 1);
        assert_eq!(p.groups[0].creates[0].endpoints.len(), 1);
    }

    #[test]
    fn a_service_without_pods_keeps_one_empty_placeholder_slice() {
        let svc = service(json!({}));
        let p = run(&svc, &[], &[], &nodes(None));
        let s = &p.groups[0].creates[0];
        assert!(s.endpoints.is_empty() && s.ports.is_empty());
        let existing = applied(&p, &[]);
        let again = run(&svc, &[], &existing, &nodes(None));
        let g = &again.groups[0];
        assert!(
            g.creates.is_empty() && g.updates.is_empty() && g.deletes.is_empty(),
            "an existing placeholder must be left alone, not deleted and recreated"
        );
    }

    #[test]
    fn more_than_100_endpoints_split_across_slices_of_at_most_100() {
        let svc = service(json!({}));
        let pods: Vec<_> = (0..250).map(|i| pod(i, json!({}))).collect();
        let p = run(&svc, &pods, &[], &nodes(None));
        let mut sizes: Vec<_> = p.groups[0]
            .creates
            .iter()
            .map(|s| s.endpoints.len())
            .collect();
        sizes.sort();
        assert_eq!(sizes, [50, 100, 100]);
        assert_eq!(endpoint_names(&p.groups[0].creates).len(), 250);
    }

    #[test]
    fn a_steady_state_plan_writes_nothing() {
        let svc = service(json!({}));
        let pods: Vec<_> = (0..130).map(|i| pod(i, json!({}))).collect();
        let first = run(&svc, &pods, &[], &nodes(None));
        let state = applied(&first, &[]);
        let second = run(&svc, &pods, &state, &nodes(None));
        let g = &second.groups[0];
        assert!(
            g.creates.is_empty() && g.updates.is_empty() && g.deletes.is_empty(),
            "an idle service must not rewrite its slices: {g:?}"
        );
    }

    #[test]
    fn removing_a_pod_updates_its_slice_in_place_and_creates_nothing() {
        let svc = service(json!({}));
        let mut pods: Vec<_> = (0..120).map(|i| pod(i, json!({}))).collect();
        let state = applied(&run(&svc, &pods, &[], &nodes(None)), &[]);
        pods.remove(7);
        let p = run(&svc, &pods, &state, &nodes(None));
        let g = &p.groups[0];
        assert_eq!(
            (g.creates.len(), g.updates.len(), g.deletes.len()),
            (0, 1, 0),
            "churn: one pod leaving is one slice update"
        );
        assert_eq!(endpoint_names(&applied(&p, &state)).len(), 119);
    }

    #[test]
    fn a_shrinking_service_deletes_the_emptied_slice_and_converts_creates_into_updates() {
        let svc = service(json!({}));
        let pods: Vec<_> = (0..200).map(|i| pod(i, json!({}))).collect();
        let state = applied(&run(&svc, &pods, &[], &nodes(None)), &[]);
        assert_eq!(state.len(), 2);
        let none = run(&svc, &[], &state, &nodes(None));
        let g = &none.groups[0];
        assert_eq!(
            (g.creates.len(), g.updates.len(), g.deletes.len()),
            (0, 1, 1),
            "the placeholder reuses a doomed slice: delete+create becomes one update"
        );
        let after = applied(&none, &state);
        assert_eq!(after.len(), 1);
        assert!(after[0].endpoints.is_empty());
    }

    #[test]
    fn pods_resolving_a_named_port_differently_get_separate_slices() {
        let svc = service(
            json!({"spec": {"ports": [{"name": "web", "protocol": "TCP", "port": 80, "targetPort": "http"}]}}),
        );
        let named = |i, port| {
            pod(
                i,
                json!({"spec": {"containers": [{"ports": [{"name": "http", "containerPort": port}]}]}}),
            )
        };
        let p = run(
            &svc,
            &[named(1, 8080), named(2, 9090), named(3, 8080)],
            &[],
            &nodes(None),
        );
        let mut got: Vec<_> = p.groups[0]
            .creates
            .iter()
            .map(|s| (s.ports[0].port.unwrap(), s.endpoints.len()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            [(8080, 2), (9090, 1)],
            "one slice per distinct port set, as a slice carries a single port list"
        );
    }

    #[test]
    fn a_pod_without_the_named_port_contributes_no_ports_and_a_sidecar_port_is_found() {
        let svc = service(
            json!({"spec": {"ports": [{"name": "web", "protocol": "TCP", "port": 80, "targetPort": "http"}]}}),
        );
        let sidecar = pod(
            1,
            json!({"spec": {"initContainers": [{"restartPolicy": "Always",
                    "ports": [{"name": "http", "containerPort": 7070}]},
                    {"ports": [{"name": "http", "containerPort": 1}]}]}}),
        );
        let p = run(&svc, &[sidecar], &[], &nodes(None));
        assert_eq!(
            p.groups[0].creates[0].ports[0].port,
            Some(7070),
            "only restartable init containers are sidecars"
        );
        let none = run(&svc, &[pod(2, json!({}))], &[], &nodes(None));
        assert!(none.groups[0].creates[0].ports.is_empty());
    }

    #[test]
    fn dual_stack_services_get_one_slice_set_per_family_with_that_familys_addresses() {
        let svc =
            service(json!({"spec": {"ipFamilies": ["IPv4", "IPv6"], "clusterIP": "10.0.0.1"}}));
        let dual = pod(
            1,
            json!({"status": {"podIPs": [{"ip": "10.1.0.2"}, {"ip": "fd00::2"}]}}),
        );
        let v4_only = pod(2, json!({}));
        let p = run(&svc, &[dual, v4_only], &[], &nodes(None));
        let by_type: BTreeMap<_, _> = p
            .groups
            .iter()
            .map(|g| {
                let s = &g.creates[0];
                (s.address_type.clone(), s.endpoints.clone())
            })
            .collect();
        assert_eq!(by_type["IPv4"].len(), 2);
        assert_eq!(by_type["IPv6"].len(), 1, "a v4-only pod has no v6 endpoint");
        assert_eq!(by_type["IPv6"][0].addresses, ["fd00::2"]);
    }

    #[test]
    fn a_slice_of_a_family_the_service_dropped_is_deleted() {
        let svc = service(json!({}));
        let mut old = new_slice(&svc, vec![], "IPv6");
        old.metadata.name = "svc-v6".into();
        let p = run(&svc, &[], &[old], &nodes(None));
        let doomed: Vec<_> = p
            .groups
            .iter()
            .flat_map(|g| &g.deletes)
            .map(|s| s.metadata.name.as_str())
            .collect();
        assert_eq!(doomed, ["svc-v6"]);
    }

    #[test]
    fn a_headless_service_without_families_serves_both_and_is_labelled_headless() {
        let svc =
            service(json!({"spec": {"clusterIP": "None", "ipFamilies": null, "ports": null}}));
        let p = run(&svc, &[pod(1, json!({}))], &[], &nodes(None));
        assert_eq!(p.groups.len(), 2);
        let s = &p.groups[0].creates[0];
        assert!(s.metadata.labels.contains_key(LABEL_HEADLESS));
        assert!(s.ports.is_empty(), "a headless service may have no ports");
        assert_eq!(s.endpoints.len(), 1);
    }

    #[test]
    fn service_label_changes_are_pushed_to_unchanged_slices() {
        let svc = service(json!({}));
        let state = applied(&run(&svc, &[pod(1, json!({}))], &[], &nodes(None)), &[]);
        let relabelled = service(json!({"metadata": {"labels": {"env": "prod"}}}));
        let p = run(&relabelled, &[pod(1, json!({}))], &state, &nodes(None));
        assert_eq!(p.groups[0].updates.len(), 1);
        assert_eq!(p.groups[0].updates[0].metadata.labels["env"], "prod");
    }

    #[test]
    fn slices_owned_by_a_previous_service_of_the_same_name_are_replaced_not_adopted() {
        let svc = service(json!({}));
        let mut stale = new_slice(&svc, vec![], "IPv4");
        stale.metadata.name = "old".into();
        stale.metadata.owner_references[0].uid = "previous-incarnation".into();
        let p = run(&svc, &[pod(1, json!({}))], &[stale], &nodes(None));
        let g = &p.groups[0];
        assert_eq!(
            (g.creates.len(), g.updates.len(), g.deletes.len()),
            (1, 0, 1),
            "a slice left by a previous Service of this name is being garbage collected: \
             rewriting it into the new Service would race the collector"
        );
        assert_eq!(g.deletes[0].metadata.name, "old");
        assert_eq!(g.creates[0].metadata.owner_references[0].uid, "svc-uid");
    }

    #[test]
    fn a_deleting_service_gets_no_new_slices() {
        let svc = service(json!({"metadata": {"deletionTimestamp": "x"}}));
        let p = run(&svc, &[pod(1, json!({}))], &[], &nodes(None));
        assert!(p.groups[0].creates.is_empty());
    }

    #[test]
    fn prefer_close_hints_ready_endpoints_with_their_zone_and_no_distribution_clears_them() {
        let svc = service(json!({"spec": {"trafficDistribution": "PreferClose"}}));
        let zones = nodes(Some("z1"));
        let first = run(&svc, &[pod(1, json!({}))], &[], &zones);
        let e = &first.groups[0].creates[0].endpoints[0];
        assert_eq!(e.zone.as_deref(), Some("z1"));
        assert_eq!(e.hints.as_ref().unwrap().for_zones[0].name, "z1");
        assert!(e.hints.as_ref().unwrap().for_nodes.is_empty());
        let state = applied(&first, &[]);

        let steady = run(&svc, &[pod(1, json!({}))], &state, &zones);
        assert!(steady.groups[0].updates.is_empty(), "hints already right");

        let plain = service(json!({}));
        let cleared = run(&plain, &[pod(1, json!({}))], &state, &zones);
        assert_eq!(cleared.groups[0].updates.len(), 1);
        assert!(
            cleared.groups[0].updates[0].endpoints[0].hints.is_none(),
            "stale hints would keep steering traffic after the feature is turned off"
        );
    }

    #[test]
    fn prefer_same_node_adds_node_hints() {
        let svc = service(json!({"spec": {"trafficDistribution": "PreferSameNode"}}));
        let p = run(&svc, &[pod(1, json!({}))], &[], &nodes(Some("z1")));
        let h = p.groups[0].creates[0].endpoints[0].hints.clone().unwrap();
        assert_eq!(h.for_nodes[0].name, "n1");
        assert_eq!(h.for_zones[0].name, "z1");
    }

    #[test]
    fn only_ready_endpoints_get_close_hints() {
        let svc = service(json!({"spec": {"trafficDistribution": "PreferClose"}}));
        let nr = pod(
            1,
            json!({"status": {"conditions": [{"type": "Ready", "status": "False"}]}}),
        );
        let p = run(&svc, &[nr], &[], &nodes(Some("z1")));
        assert!(p.groups[0].creates[0].endpoints[0].hints.is_none());
    }

    #[test]
    fn a_label_change_resyncs_the_services_the_old_labels_matched_so_the_pod_leaves_them() {
        let mk = |name: &str, app: &str| -> Service {
            service(json!({"metadata": {"name": name}, "spec": {"selector": {"app": app}}}))
        };
        let services: Store<Service> = [mk("a", "a"), mk("b", "b")].into_iter().collect();
        let old = Arc::new(pod(1, json!({"metadata": {"labels": {"app": "a"}}})));
        let new = Arc::new(pod(1, json!({"metadata": {"labels": {"app": "b"}}})));
        let key = pod_key(&Event::Applied {
            old: Some(old),
            new,
        })
        .expect("a label change is relevant");
        assert_eq!(
            services_to_update(&services, &key),
            BTreeSet::from(["d/a".to_owned(), "d/b".to_owned()]),
            "without the old labels, Service a keeps advertising a pod it no longer selects"
        );
    }

    #[test]
    fn a_readiness_change_syncs_only_the_matching_services_and_a_no_op_update_nothing() {
        let services: Store<Service> = [service(json!({}))].into_iter().collect();
        let old = Arc::new(pod(1, json!({})));
        let flipped = Arc::new(pod(
            1,
            json!({"status": {"conditions": [{"type": "Ready", "status": "False"}]}}),
        ));
        let key = pod_key(&Event::Applied {
            old: Some(old.clone()),
            new: flipped,
        })
        .unwrap();
        assert_eq!(
            services_to_update(&services, &key),
            BTreeSet::from(["d/svc".to_owned()])
        );
        assert!(
            pod_key(&Event::Applied {
                old: Some(old.clone()),
                new: old
            })
            .is_none(),
            "relist replays must not resync every service"
        );
    }

    #[test]
    fn pods_never_match_services_in_other_namespaces_or_without_a_selector() {
        let other_ns = service(json!({"metadata": {"name": "x", "namespace": "other"}}));
        let selectorless = service(json!({"metadata": {"name": "y"}, "spec": {"selector": null}}));
        let services: Store<Service> = [other_ns, selectorless].into_iter().collect();
        let key = pod_key(&Event::Applied {
            old: None,
            new: Arc::new(pod(1, json!({}))),
        })
        .unwrap();
        assert!(services_to_update(&services, &key).is_empty());
    }

    #[test]
    fn slices_round_trip_through_the_wire_format_without_losing_what_the_controller_owns() {
        let svc = service(json!({}));
        let p = run(&svc, &[pod(1, json!({}))], &[], &nodes(None));
        let body: Value = serde_json::from_str(&p.groups[0].creates[0].body()).unwrap();
        assert_eq!(body["apiVersion"], "discovery.k8s.io/v1");
        assert_eq!(body["metadata"]["generateName"], "svc-");
        assert_eq!(
            body["endpoints"][0]["conditions"],
            json!({"ready": true, "serving": true, "terminating": false}),
            "false conditions must be sent, not omitted"
        );
        assert_eq!(body["ports"][0]["name"], "http");
        let back: Slice = serde_json::from_value(body).unwrap();
        assert_eq!(back, p.groups[0].creates[0]);
    }

    /// Inputs and expected outputs lifted from upstream's release-1.37 tests. Upstream drains
    /// endpoints in map order, so these compare slice-length multisets, write counts and
    /// endpoint sets rather than which slice holds which endpoint.
    mod upstream {
        use super::*;

        fn unready(i: usize) -> Pod {
            pod(
                i,
                json!({"status": {"conditions": [{"type": "Ready", "status": "False"}]}}),
            )
        }

        fn slice_of(name: &str, svc: &Service, pods: &[&Pod]) -> Slice {
            let mut s = new_slice(svc, endpoint_ports(svc, pods[0]), IPV4);
            s.metadata.generate_name.clear();
            s.metadata.name = name.into();
            s.metadata.uid = Some(format!("{name}-uid"));
            s.endpoints = pods
                .iter()
                .map(|p| pod_to_endpoint(p, None, svc, IPV4))
                .collect();
            s
        }

        fn sorted_lengths(slices: &[Slice]) -> Vec<usize> {
            let mut l: Vec<_> = slices.iter().map(|s| s.endpoints.len()).collect();
            l.sort();
            l
        }

        fn counts(p: &Plan) -> (usize, usize, usize) {
            let g = &p.groups[0];
            (g.creates.len(), g.updates.len(), g.deletes.len())
        }

        fn all_pods_once(slices: &[Slice], n: usize) {
            let total: usize = slices.iter().map(|s| s.endpoints.len()).sum();
            assert_eq!(
                (total, endpoint_names(slices).len()),
                (n, n),
                "every pod must be an endpoint exactly once, or kube-proxy drops or double-routes it"
            );
        }

        /// TestReconcileEndpointSlicesSomePreexisting
        #[test]
        fn some_preexisting_slices_fill_one_and_create_one() {
            let svc = service(json!({}));
            let pods: Vec<_> = (0..250)
                .map(|i| {
                    if i % 3 != 0 {
                        pod(i, json!({}))
                    } else {
                        unready(i)
                    }
                })
                .collect();
            let pick = |from: usize| -> Vec<&Pod> {
                (from..pods.len() - 4)
                    .step_by(4)
                    .map(|i| &pods[i])
                    .collect()
            };
            let existing = [
                slice_of("svc-1", &svc, &pick(1)),
                slice_of("svc-2", &svc, &pick(3)),
            ];
            let p = run(&svc, &pods, &existing, &nodes(None));
            assert_eq!(
                counts(&p),
                (1, 1, 0),
                "one create and one update, nothing else"
            );
            let after = applied(&p, &existing);
            assert_eq!(sorted_lengths(&after), [61, 89, 100]);
            all_pods_once(&after, 250);
        }

        /// TestReconcileEndpointSlicesSomePreexistingWorseAllocation
        #[test]
        fn leftovers_become_a_new_slice_rather_than_rewriting_two_existing_ones() {
            let svc = service(json!({}));
            let pods: Vec<_> = (0..300)
                .map(|i| {
                    if i % 3 != 0 {
                        pod(i, json!({}))
                    } else {
                        unready(i)
                    }
                })
                .collect();
            let pick = |from: usize| -> Vec<&Pod> {
                (from..pods.len() - 4)
                    .step_by(4)
                    .map(|i| &pods[i])
                    .collect()
            };
            let existing = [
                slice_of("svc-1", &svc, &pick(1)),
                slice_of("svc-2", &svc, &pick(3)),
            ];
            let p = run(&svc, &pods, &existing, &nodes(None));
            assert_eq!(counts(&p), (2, 0, 0), "two creates minimise writes");
            let after = applied(&p, &existing);
            assert_eq!(sorted_lengths(&after), [52, 74, 74, 100]);
            all_pods_once(&after, 300);
        }

        /// TestReconcileEndpointSlicesRecycling
        #[test]
        fn a_port_change_repacks_ten_sparse_slices_into_three_full_ones() {
            let svc = service(json!({}));
            let pods: Vec<_> = (0..300)
                .map(|i| {
                    if i % 3 != 0 {
                        pod(i, json!({}))
                    } else {
                        unready(i)
                    }
                })
                .collect();
            let existing: Vec<_> = pods
                .chunks(30)
                .enumerate()
                .map(|(n, c)| slice_of(&format!("svc-{n}"), &svc, &c.iter().collect::<Vec<_>>()))
                .collect();
            let idle = run(&svc, &pods, &existing, &nodes(None));
            assert_eq!(
                counts(&idle),
                (0, 0, 0),
                "an accounted-for service is not repacked"
            );

            let moved = service(
                json!({"spec": {"ports": [{"name": "http", "protocol": "TCP", "port": 80, "targetPort": 81}]}}),
            );
            let p = run(&moved, &pods, &existing, &nodes(None));
            assert_eq!(counts(&p), (0, 3, 7), "three updates and seven deletes");
            let after = applied(&p, &existing);
            assert_eq!(sorted_lengths(&after), [100, 100, 100]);
            all_pods_once(&after, 300);
        }

        /// TestReconcileEndpointSlicesUpdatePacking
        #[test]
        fn new_endpoints_join_the_slice_that_ends_up_fullest_even_when_both_are_rewritten() {
            let svc = service(json!({}));
            let first: Vec<_> = (0..80).map(|i| pod(i, json!({}))).collect();
            let second: Vec<_> = (100..120).map(|i| pod(i, json!({}))).collect();
            let existing = [
                slice_of("svc-1", &svc, &first.iter().collect::<Vec<_>>()),
                slice_of("svc-2", &svc, &second.iter().collect::<Vec<_>>()),
            ];
            let mut pods: Vec<Pod> = (0..80)
                .chain(100..120)
                .enumerate()
                .map(|(idx, i)| {
                    if idx % 10 == 0 {
                        unready(i)
                    } else {
                        pod(i, json!({}))
                    }
                })
                .collect();
            pods.extend((200..215).map(|i| pod(i, json!({}))));
            let p = run(&svc, &pods, &existing, &nodes(None));
            assert_eq!(counts(&p), (0, 2, 0));
            let after = applied(&p, &existing);
            assert_eq!(sorted_lengths(&after), [20, 95]);
            all_pods_once(&after, 115);
        }

        /// TestReconcileEmpty
        #[test]
        fn a_service_without_pods_gets_one_empty_placeholder_slice() {
            let p = run(&service(json!({})), &[], &[], &nodes(None));
            let c = &p.groups[0].creates;
            assert_eq!(c.len(), 1);
            assert!(c[0].ports.is_empty() && c[0].endpoints.is_empty());
            assert_eq!(c[0].metadata.labels[LABEL_SERVICE_NAME], "svc");
            assert!(c[0].metadata.generate_name.starts_with("svc"));
        }

        /// TestReconcileHeadlessServiceNoPorts
        #[test]
        fn a_headless_service_without_ports_does_not_churn_when_the_api_returns_null_ports() {
            let svc = service(json!({"spec": {"clusterIP": "None", "ports": []}}));
            let pods = [pod(1, json!({}))];
            let first = run(&svc, &pods, &[], &nodes(None));
            let mut created = applied(&first, &[]);
            let mut wire: Value = serde_json::from_str(&created[0].body()).unwrap();
            wire["ports"] = Value::Null;
            created[0] = serde_json::from_value(wire).unwrap();
            let again = run(&svc, &pods, &created, &nodes(None));
            assert_eq!(
                counts(&again),
                (0, 0, 0),
                "rewriting a no-port slice on every sync would loop forever against the watch"
            );
        }

        /// TestReconcile1Pod: dual-stack, address normalisation, reserved Service labels.
        #[test]
        fn a_dual_stack_pod_lands_in_one_slice_per_family_with_normalised_addresses() {
            let svc = service(json!({"spec": {
                "clusterIP": "10.0.0.10", "ipFamilies": ["IPv4", "IPv6"]}}));
            let p = pod(
                1,
                json!({"status": {"podIPs": [{"ip": "1.2.3.4"},
                                             {"ip": "1234::5678:0000:0000:9abc:def0"}]}}),
            );
            let plan = run(&svc, &[p], &[], &nodes(None));
            let by_type = |t: &str| -> Vec<&Slice> {
                plan.groups
                    .iter()
                    .flat_map(|g| &g.creates)
                    .filter(|s| s.address_type == t)
                    .collect()
            };
            assert_eq!(by_type("IPv4")[0].endpoints[0].addresses, ["1.2.3.4"]);
            assert_eq!(
                by_type("IPv6")[0].endpoints[0].addresses,
                ["1234::5678:0:0:9abc:def0"],
                "consumers compare addresses as strings"
            );
            assert!(!by_type("IPv4")[0]
                .metadata
                .labels
                .contains_key(LABEL_HEADLESS));
        }

        /// TestReconcile1Pod "ipv4-bad-labels", "no-family-service".
        #[test]
        fn a_service_cannot_override_the_reserved_slice_labels() {
            let svc = service(json!({
                "metadata": {"labels": {LABEL_SERVICE_NAME: "bad", LABEL_MANAGED_BY: "actor",
                                        LABEL_HEADLESS: "invalid", "foo": "bar"}},
                "spec": {"clusterIP": "", "ipFamilies": []}}));
            let p = run(&svc, &[pod(1, json!({}))], &[], &nodes(None));
            let s = &p.groups[0].creates[0];
            assert_eq!(s.address_type, "IPv4");
            let want: BTreeMap<String, String> = [
                (LABEL_MANAGED_BY, CONTROLLER_NAME),
                (LABEL_SERVICE_NAME, "svc"),
                (LABEL_HEADLESS, ""),
                ("foo", "bar"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
            assert_eq!(s.metadata.labels, want);
        }

        /// TestSupportedServiceAddressType: services without ipFamilies follow the clusterIP.
        #[test]
        fn a_service_without_families_follows_its_cluster_ip_family() {
            let v6 = service(json!({"spec": {"clusterIP": "2000::1", "ipFamilies": []}}));
            let p = pod(
                1,
                json!({"status": {"podIPs": [{"ip": "1.2.3.4"}, {"ip": "2000::5"}]}}),
            );
            let plan = run(&v6, &[p], &[], &nodes(None));
            assert_eq!(plan.groups.len(), 1);
            assert_eq!(plan.groups[0].creates[0].address_type, "IPv6");
            assert_eq!(
                plan.groups[0].creates[0].endpoints[0].addresses,
                ["2000::5"]
            );
        }

        /// TestPodToEndpoint: the ready/serving/terminating matrix.
        #[test]
        fn conditions_distinguish_ready_serving_and_terminating() {
            let ts = json!({"metadata": {"deletionTimestamp": "2026-01-01T00:00:00Z"}});
            let cases = [
                ("ready", pod(1, json!({})), false, (true, true, false)),
                (
                    "ready, publishNotReady",
                    pod(1, json!({})),
                    true,
                    (true, true, false),
                ),
                ("unready", unready(1), false, (false, false, false)),
                (
                    "unready, publishNotReady",
                    unready(1),
                    true,
                    (true, false, false),
                ),
                (
                    "ready terminating",
                    pod(1, ts.clone()),
                    false,
                    (false, true, true),
                ),
                (
                    "unready terminating",
                    pod(1, {
                        let mut t = ts.clone();
                        merge(
                            &mut t,
                            json!({"status": {"conditions": [{"type": "Ready", "status": "False"}]}}),
                        );
                        t
                    }),
                    false,
                    (false, false, true),
                ),
            ];
            for (name, p, publish, (ready, serving, terminating)) in cases {
                let svc = service(json!({"spec": {"publishNotReadyAddresses": publish}}));
                let e = pod_to_endpoint(&p, None, &svc, IPV4);
                let c = e.conditions.unwrap();
                assert_eq!(
                    (c.ready, c.serving, c.terminating),
                    (Some(ready), Some(serving), Some(terminating)),
                    "{name}: a wrong condition either blackholes traffic or breaks draining"
                );
            }
        }

        /// controller_utils_test TestShouldPodBeInEndpoints. Upstream ignores restartPolicy:
        /// "Failed pod with Always RestartPolicy" is excluded too.
        #[test]
        fn finished_pods_and_pods_without_ips_are_excluded_whatever_their_restart_policy() {
            let phase = |p: &str| json!({"status": {"phase": p}});
            let no_ip = json!({"status": {"podIPs": []}});
            let cases = [
                ("failed", phase("Failed"), false),
                ("succeeded", phase("Succeeded"), false),
                ("no ips", no_ip, false),
                ("pending", phase("Pending"), true),
                ("unknown", phase("Unknown"), true),
                ("running", phase("Running"), true),
                (
                    "terminating (includeTerminating=true)",
                    json!({"metadata": {"deletionTimestamp": "2026-01-01T00:00:00Z"}}),
                    true,
                ),
            ];
            for (name, extra, want) in cases {
                assert_eq!(should_be_in_endpoints(&pod(1, extra)), want, "{name}");
            }
        }

        /// Test_hintsEnabled
        #[test]
        fn only_auto_requests_topology_hints_and_the_deprecated_key_wins() {
            let cases: [(&[(&str, &str)], bool); 9] = [
                (&[], false),
                (&[("topology-hints", "enabled")], false),
                (&[(ANNOTATION_TOPOLOGY_AWARE_HINTS, "aUto")], false),
                (&[(ANNOTATION_TOPOLOGY_AWARE_HINTS, "auto")], true),
                (&[(ANNOTATION_TOPOLOGY_MODE, "Auto")], true),
                (&[(ANNOTATION_TOPOLOGY_MODE, "disabled")], false),
                (&[(ANNOTATION_TOPOLOGY_MODE, "enabled")], false),
                (
                    &[
                        (ANNOTATION_TOPOLOGY_MODE, "disabled"),
                        (ANNOTATION_TOPOLOGY_AWARE_HINTS, "auto"),
                    ],
                    true,
                ),
                (
                    &[
                        (ANNOTATION_TOPOLOGY_MODE, "auto"),
                        (ANNOTATION_TOPOLOGY_AWARE_HINTS, "disabled"),
                    ],
                    false,
                ),
            ];
            for (ann, want) in cases {
                let a: BTreeMap<_, _> = ann.iter().copied().collect();
                let svc = service(json!({"metadata": {"annotations": a}}));
                assert_eq!(svc.metadata.topology_hints_requested, want, "{ann:?}");
            }
        }

        fn zoned_nodes() -> Store<Node> {
            (0..3)
                .map(|i| {
                    serde_json::from_value(json!({"metadata": {
                        "name": format!("node-{i}"),
                        "labels": {LABEL_ZONE: format!("zone-{}", (b'a' + i as u8) as char)}}}))
                    .unwrap()
                })
                .collect()
        }

        /// TestReconcile_TrafficDistribution: pods 0 on node-0; 1-3 on node-1; 4-5 on node-2.
        fn zone_hint_counts(svc: &Service, node_hints: bool) -> BTreeMap<String, usize> {
            let pods: Vec<_> = [0, 1, 1, 1, 2, 2]
                .iter()
                .enumerate()
                .map(|(i, n)| pod(i, json!({"spec": {"nodeName": format!("node-{n}")}})))
                .collect();
            let p = run(svc, &pods, &[], &zoned_nodes());
            let mut by_zone = BTreeMap::new();
            let mut by_node = BTreeMap::new();
            for e in p.groups[0].creates.iter().flat_map(|s| &s.endpoints) {
                let h = e.hints.clone().unwrap_or_default();
                let zone = h
                    .for_zones
                    .first()
                    .map(|z| z.name.clone())
                    .unwrap_or_default();
                assert_eq!(!h.for_nodes.is_empty(), node_hints && !zone.is_empty());
                *by_zone.entry(zone).or_default() += 1;
                *by_node
                    .entry(
                        h.for_nodes
                            .first()
                            .map(|n| n.name.clone())
                            .unwrap_or_default(),
                    )
                    .or_default() += 1usize;
            }
            if node_hints {
                let want: BTreeMap<String, usize> = [("node-0", 1), ("node-1", 3), ("node-2", 2)]
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect();
                assert_eq!(by_node, want);
            }
            by_zone
        }

        fn zones(v: &[(&str, usize)]) -> BTreeMap<String, usize> {
            v.iter().map(|(k, n)| ((*k).to_owned(), *n)).collect()
        }

        #[test]
        fn prefer_close_hints_every_endpoint_for_its_own_zone() {
            let svc = service(json!({"spec": {"trafficDistribution": "PreferClose"},
                "metadata": {"annotations": {ANNOTATION_TOPOLOGY_AWARE_HINTS: "Disabled"}}}));
            assert_eq!(
                zone_hint_counts(&svc, false),
                zones(&[("zone-a", 1), ("zone-b", 3), ("zone-c", 2)])
            );
        }

        #[test]
        fn prefer_same_node_hints_zone_and_node() {
            let svc = service(json!({"spec": {"trafficDistribution": "PreferSameNode"},
                "metadata": {"annotations": {ANNOTATION_TOPOLOGY_AWARE_HINTS: "Disabled"}}}));
            assert_eq!(
                zone_hint_counts(&svc, true),
                zones(&[("zone-a", 1), ("zone-b", 3), ("zone-c", 2)])
            );
        }

        #[test]
        fn no_distribution_and_no_annotation_means_no_hints() {
            assert_eq!(
                zone_hint_counts(&service(json!({})), false),
                zones(&[("", 6)])
            );
        }

        /// Upstream's "PreferClose, topologyAnnotation=Auto" case gives precedence to the
        /// annotation and allocates 2/2/2 hints with zone and CPU accounting. This port allocates
        /// none for Auto, which is what upstream does without zones.
        #[test]
        fn auto_annotation_beats_traffic_distribution_but_allocates_no_hints() {
            let svc = service(json!({"spec": {"trafficDistribution": "PreferClose"},
                "metadata": {"annotations": {ANNOTATION_TOPOLOGY_AWARE_HINTS: "Auto"}}}));
            assert_eq!(zone_hint_counts(&svc, false), zones(&[("", 6)]));
        }
    }
}
