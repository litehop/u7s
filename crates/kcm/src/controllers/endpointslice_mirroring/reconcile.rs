//! `slice writes = f(endpoints, existing mirrored slices)`, with no I/O.
//!
//! Ports upstream's `endpointslicemirroring` reconciler (release-1.37): one slice per address
//! type and port set, holding at most `max` endpoints, mirroring the Endpoints' labels and
//! annotations. Upstream draws endpoints from a map; here they keep the order of the repacked
//! subset (addresses by IP, then target UID), so a plan is deterministic.
//!
//! Not ported: the Warning events for invalid or truncated addresses (logged instead), and the
//! `apiVersion`, `resourceVersion` and `fieldPath` of an address's `targetRef`.

use super::types::{Address, Endpoints, Port, Subset};
use crate::controllers::endpointslice::types::{
    Conditions, Endpoint, ObjectRef, Slice, SliceMeta, SliceOwner, SlicePort, LABEL_MANAGED_BY,
    LABEL_SERVICE_NAME,
};
use std::{
    collections::{BTreeMap, HashMap},
    mem,
    net::IpAddr,
};

pub const CONTROLLER_NAME: &str = "endpointslicemirroring-controller.k8s.io";
const IPV4: &str = "IPv4";
const IPV6: &str = "IPv6";
const MAX_NAME_LEN: usize = 253;

#[derive(Debug, Default)]
pub struct Plan<'a> {
    pub creates: Vec<Slice>,
    pub updates: Vec<Slice>,
    pub deletes: Vec<&'a Slice>,
    /// Slices already matching the Endpoints, which the tracker must know about.
    pub unchanged: Vec<&'a Slice>,
    pub invalid_addresses: usize,
    pub over_limit_addresses: usize,
}

type AddrKey = (String, Option<String>);

struct Repacked {
    ready: Vec<Address>,
    not_ready: Vec<Address>,
    ports: Vec<Port>,
}

/// Upstream's `RepackSubsets`: subsets that offer the same addresses are merged and their ports
/// joined, a not-ready address stays not-ready for every port, and ports numbered 0 or less are
/// dropped. Subsets without ports survive with none. Upstream orders subsets by an opaque hash;
/// this orders them by their address sets.
fn repack(subsets: &[Subset]) -> Vec<Repacked> {
    let mut all: BTreeMap<AddrKey, &Address> = BTreeMap::new();
    let mut by_port: BTreeMap<Port, BTreeMap<AddrKey, bool>> = BTreeMap::new();
    let no_port = [Port {
        port: -1,
        ..Port::default()
    }];
    for s in subsets {
        let ports = if s.ports.is_empty() {
            &no_port[..]
        } else {
            &s.ports[..]
        };
        for port in ports {
            let addrs = s
                .addresses
                .iter()
                .map(|a| (a, true))
                .chain(s.not_ready_addresses.iter().map(|a| (a, false)));
            for (a, ready) in addrs {
                let key = (
                    a.ip.clone(),
                    a.target_ref.as_ref().and_then(|t| t.uid.clone()),
                );
                all.entry(key.clone()).or_insert(a);
                let seen = by_port
                    .entry(port.clone())
                    .or_default()
                    .entry(key)
                    .or_insert(ready);
                *seen = *seen && ready;
            }
        }
    }
    let mut grouped: BTreeMap<Vec<(AddrKey, bool)>, Vec<Port>> = BTreeMap::new();
    for (port, addrs) in by_port {
        let ports = grouped.entry(addrs.into_iter().collect()).or_default();
        if port.port > 0 {
            ports.push(port);
        }
    }
    grouped
        .into_iter()
        .map(|(addrs, mut ports)| {
            ports.sort();
            let (mut ready, mut not_ready) = (vec![], vec![]);
            for (key, is_ready) in addrs {
                let a = all[&key].clone();
                let list = if is_ready { &mut ready } else { &mut not_ready };
                list.push(a);
            }
            Repacked {
                ready,
                not_ready,
                ports,
            }
        })
        .collect()
}

fn slice_ports(ports: &[Port]) -> Vec<SlicePort> {
    ports
        .iter()
        .map(|p| SlicePort {
            name: Some(p.name.clone()),
            port: Some(p.port),
            protocol: Some(
                p.protocol
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "TCP".into()),
            ),
            app_protocol: p.app_protocol.clone(),
        })
        .collect()
}

/// The endpoint for `a` and its address type, or `None` if the IP does not parse. The address is
/// restringified in case it was written in an irregular form.
fn to_endpoint(a: &Address, ready: bool) -> Option<(Endpoint, &'static str)> {
    let (ip, ty) = match a.ip.parse::<IpAddr>().ok()? {
        IpAddr::V4(v) => (IpAddr::V4(v), IPV4),
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => (IpAddr::V4(v4), IPV4),
            None => (IpAddr::V6(v), IPV6),
        },
    };
    let t = a.target_ref.as_ref();
    Some((
        Endpoint {
            addresses: vec![ip.to_string()],
            conditions: Some(Conditions {
                ready: Some(ready),
                ..Conditions::default()
            }),
            hostname: Some(a.hostname.clone()).filter(|h| !h.is_empty()),
            node_name: a.node_name.clone(),
            target_ref: t.map(|t| ObjectRef {
                kind: t.kind.clone(),
                namespace: t.namespace.clone(),
                name: t.name.clone(),
                uid: t.uid.clone(),
            }),
            ..Endpoint::default()
        },
        ty,
    ))
}

/// Upstream's endpoint identity: addresses, hostname and target. Other attributes can change in
/// place.
type Identity = (Vec<String>, String, String, String);

fn identity(e: &Endpoint) -> Identity {
    let mut addrs = e.addresses.clone();
    addrs.sort();
    let t = e.target_ref.as_ref();
    (
        addrs,
        e.hostname.clone().unwrap_or_default(),
        t.and_then(|t| t.namespace.clone()).unwrap_or_default(),
        t.and_then(|t| t.name.clone()).unwrap_or_default(),
    )
}

/// Endpoints keyed by identity; a later insert of the same identity replaces the earlier.
#[derive(Default)]
struct EndpointSet {
    list: Vec<Endpoint>,
    index: HashMap<Identity, usize>,
}

impl EndpointSet {
    fn insert(&mut self, e: Endpoint) {
        match self.index.get(&identity(&e)) {
            Some(&i) => self.list[i] = e,
            None => {
                self.index.insert(identity(&e), self.list.len());
                self.list.push(e);
            }
        }
    }

    fn get(&self, e: &Endpoint) -> Option<&Endpoint> {
        self.index.get(&identity(e)).map(|&i| &self.list[i])
    }
}

fn equal_beyond_identity(a: &Endpoint, b: &Endpoint) -> bool {
    a.node_name == b.node_name
        && a.zone == b.zone
        && a.conditions.clone().unwrap_or_default() == b.conditions.clone().unwrap_or_default()
        && a.target_ref == b.target_ref
}

/// Slices share a key when they have the same address type and the same ports in any order.
type Key = (String, Vec<SlicePort>);

fn key_of(address_type: &str, ports: &[SlicePort]) -> Key {
    let mut ports = ports.to_vec();
    ports.sort();
    (address_type.to_owned(), ports)
}

fn name_prefix(service: &str) -> String {
    let p = format!("{service}-");
    if p.len() > MAX_NAME_LEN {
        service.to_owned()
    } else {
        p
    }
}

fn new_slice(ep: &Endpoints, ports: Vec<SlicePort>, address_type: &str, name: &str) -> Slice {
    let m = &ep.metadata;
    let mut labels = m.labels.clone();
    labels.insert(LABEL_SERVICE_NAME.into(), m.name.clone());
    labels.insert(LABEL_MANAGED_BY.into(), CONTROLLER_NAME.into());
    Slice {
        metadata: SliceMeta {
            name: name.to_owned(),
            generate_name: if name.is_empty() {
                name_prefix(&m.name)
            } else {
                String::new()
            },
            namespace: m.namespace.clone(),
            labels,
            annotations: m.annotations.mirrored.clone(),
            owner_references: vec![SliceOwner {
                api_version: "v1".into(),
                kind: "Endpoints".into(),
                name: m.name.clone(),
                uid: m.uid.clone(),
                controller: Some(true),
                block_owner_deletion: Some(true),
            }],
            ..SliceMeta::default()
        },
        address_type: address_type.to_owned(),
        endpoints: vec![],
        ports,
    }
}

/// What the first existing slice needs: how many of the desired endpoints it lacks, holds in a
/// different form, or holds without their being desired.
fn changes(existing: &Slice, desired: &EndpointSet) -> usize {
    let mut changed = 0;
    let mut matches = 0;
    for e in &existing.endpoints {
        match desired.get(e) {
            None => changed += 1,
            Some(d) => {
                matches += 1;
                changed += usize::from(!equal_beyond_identity(d, e));
            }
        }
    }
    changed + desired.list.len().saturating_sub(matches)
}

fn mirrors_labels_and_annotations(ep: &Endpoints, s: &Slice) -> bool {
    let mut labels = s.metadata.labels.clone();
    labels.remove(LABEL_MANAGED_BY);
    labels.remove(LABEL_SERVICE_NAME);
    ep.metadata.labels == labels && ep.metadata.annotations.mirrored == s.metadata.annotations
}

/// The Endpoints was recreated: its slices are owned by the old object.
fn owned_by_older_endpoints(ep: &Endpoints, s: &Slice) -> bool {
    s.metadata
        .owner_references
        .iter()
        .any(|o| o.kind == "Endpoints" && o.name == ep.metadata.name && o.uid != ep.metadata.uid)
}

/// `existing` are the service's mirrored slices in a stable order; the first of each key is kept.
pub fn plan<'a>(ep: &Endpoints, existing: &[&'a Slice], max: usize) -> Plan<'a> {
    let mut plan = Plan::default();
    let mut ports_by_key: BTreeMap<Key, Vec<SlicePort>> = BTreeMap::new();
    let mut desired: BTreeMap<Key, EndpointSet> = BTreeMap::new();

    for subset in repack(&ep.subsets) {
        let ports = slice_ports(&subset.ports);
        for ty in [IPV4, IPV6] {
            let key = key_of(ty, &ports);
            desired.entry(key.clone()).or_default();
            ports_by_key.insert(key, ports.clone());
        }
        let total = subset.ready.len() + subset.not_ready.len();
        let (mut added, mut processed) = (0, 0);
        let addrs = subset
            .ready
            .iter()
            .map(|a| (a, true))
            .chain(subset.not_ready.iter().map(|a| (a, false)));
        for (a, ready) in addrs {
            if added >= max {
                break;
            }
            processed += 1;
            match to_endpoint(a, ready) {
                Some((e, ty)) => {
                    desired
                        .get_mut(&key_of(ty, &ports))
                        .expect("both address types initialised")
                        .insert(e);
                    added += 1;
                }
                None => plan.invalid_addresses += 1,
            }
        }
        plan.over_limit_addresses += total - processed;
    }

    let mut by_key: BTreeMap<Key, Vec<&'a Slice>> = BTreeMap::new();
    for s in existing {
        by_key
            .entry(key_of(&s.address_type, &s.ports))
            .or_default()
            .push(s);
    }

    for (key, mut set) in desired {
        let current = by_key.remove(&key).unwrap_or_default();
        if set.list.is_empty() {
            plan.deletes.extend(current);
            continue;
        }
        if let Some((first, rest)) = current.split_first() {
            plan.deletes.extend(rest);
            if changes(first, &set) == 0
                && mirrors_labels_and_annotations(ep, first)
                && !owned_by_older_endpoints(ep, first)
            {
                plan.unchanged.push(first);
                continue;
            }
        }
        let name = current.first().map_or("", |s| s.metadata.name.as_str());
        let mut slice = new_slice(
            ep,
            ports_by_key.remove(&key).unwrap_or_default(),
            &key.0,
            name,
        );
        slice.endpoints = set.list.drain(..max.min(set.list.len())).collect();
        match current.first() {
            Some(first) => {
                slice.metadata.resource_version = first.metadata.resource_version.clone();
                plan.updates.push(slice);
            }
            None => plan.creates.push(slice),
        }
    }
    plan.deletes.extend(by_key.into_values().flatten());
    recycle(&mut plan);
    plan
}

/// A create next to a delete of the same address type becomes an update of the slice that would
/// have been deleted, saving a write and a name.
fn recycle(plan: &mut Plan) {
    let mut creates = mem::take(&mut plan.creates);
    for ty in [IPV4, IPV6] {
        while let (Some(c), Some(d)) = (
            creates.iter().position(|s| s.address_type == ty),
            plan.deletes.iter().position(|s| s.address_type == ty),
        ) {
            let mut slice = creates.remove(c);
            let old = plan.deletes.remove(d);
            slice.metadata.generate_name.clear();
            slice.metadata.name = old.metadata.name.clone();
            slice.metadata.resource_version = old.metadata.resource_version.clone();
            plan.updates.push(slice);
        }
    }
    plan.creates = creates;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn endpoints(v: Value) -> Endpoints {
        let mut base = json!({
            "metadata": {"name": "svc", "namespace": "d", "uid": "ep-uid"},
        });
        base.as_object_mut()
            .unwrap()
            .extend(v.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn addrs(n: usize) -> Value {
        (0..n)
            .map(|i| json!({"ip": format!("10.0.{}.{}", i / 256, i % 256)}))
            .collect()
    }

    fn one_port() -> Value {
        json!([{"name": "http", "port": 80, "protocol": "TCP"}])
    }

    /// What the apiserver would store for a planned create.
    fn stored(mut s: Slice, name: &str) -> Slice {
        s.metadata.name = name.into();
        s.metadata.generate_name.clear();
        s.metadata.resource_version = Some("7".into());
        s
    }

    fn mirrored_once(ep: &Endpoints) -> Slice {
        let p = plan(ep, &[], 1000);
        assert_eq!(p.creates.len(), 1);
        stored(p.creates.into_iter().next().unwrap(), "svc-abcde")
    }

    #[test]
    fn a_custom_endpoints_becomes_a_labelled_owned_slice_with_readiness_preserved() {
        let ep = endpoints(json!({"subsets": [{
            "addresses": [{"ip": "10.0.0.1", "nodeName": "n1", "hostname": "h",
                           "targetRef": {"kind": "Pod", "namespace": "d", "name": "p", "uid": "pu"}}],
            "notReadyAddresses": [{"ip": "10.0.0.2"}],
            "ports": one_port(),
        }]}));
        let p = plan(&ep, &[], 1000);
        let s = &p.creates[0];
        assert_eq!(s.address_type, "IPv4");
        assert_eq!(s.metadata.generate_name, "svc-");
        assert_eq!(s.metadata.labels[LABEL_SERVICE_NAME], "svc");
        assert_eq!(
            s.metadata.labels[LABEL_MANAGED_BY], CONTROLLER_NAME,
            "without the managed-by label the endpointslice controller would adopt or delete it"
        );
        let o = &s.metadata.owner_references[0];
        assert_eq!((o.kind.as_str(), o.uid.as_str()), ("Endpoints", "ep-uid"));
        assert_eq!(
            (o.controller, o.block_owner_deletion),
            (Some(true), Some(true))
        );
        assert_eq!(s.ports[0].port, Some(80));
        let ready: Vec<_> = s
            .endpoints
            .iter()
            .map(|e| {
                (
                    e.addresses[0].as_str(),
                    e.conditions.as_ref().unwrap().ready,
                )
            })
            .collect();
        assert_eq!(
            ready,
            [("10.0.0.1", Some(true)), ("10.0.0.2", Some(false))],
            "a not-ready address mirrored as ready would receive traffic"
        );
        assert_eq!(s.endpoints[0].node_name.as_deref(), Some("n1"));
        assert_eq!(s.endpoints[0].hostname.as_deref(), Some("h"));
        assert_eq!(
            s.endpoints[0].target_ref.as_ref().unwrap().uid.as_deref(),
            Some("pu")
        );
    }

    #[test]
    fn labels_and_annotations_propagate_but_not_the_ones_that_churn_or_bloat() {
        let ep = endpoints(json!({
            "metadata": {"name": "svc", "namespace": "d", "uid": "u",
                "labels": {"team": "a"},
                "annotations": {
                    "note": "x",
                    "endpoints.kubernetes.io/last-change-trigger-time": "t",
                    "kubectl.kubernetes.io/last-applied-configuration": "{...}",
                }},
            "subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}],
        }));
        let p = plan(&ep, &[], 1000);
        let s = &p.creates[0];
        assert_eq!(s.metadata.labels["team"], "a");
        assert_eq!(
            s.metadata.annotations.keys().collect::<Vec<_>>(),
            ["note"],
            "trigger-time rewrites every change and last-applied is large; neither is mirrored"
        );
    }

    #[test]
    fn a_subset_is_truncated_to_the_limit_ready_addresses_first() {
        let mut not_ready = addrs(1500);
        for (i, a) in not_ready.as_array_mut().unwrap().iter_mut().enumerate() {
            a["ip"] = json!(format!("11.0.{}.{}", i / 256, i % 256));
        }
        let ep = endpoints(json!({"subsets": [{
            "addresses": addrs(990), "notReadyAddresses": not_ready, "ports": one_port(),
        }]}));
        let p = plan(&ep, &[], 1000);
        let s = &p.creates[0];
        assert_eq!(
            s.endpoints.len(),
            1000,
            "a slice above the limit is rejected by the apiserver"
        );
        let ready = s
            .endpoints
            .iter()
            .filter(|e| e.conditions.as_ref().unwrap().ready == Some(true))
            .count();
        assert_eq!(
            ready, 990,
            "ready addresses must never be dropped for not-ready ones"
        );
        assert_eq!(p.over_limit_addresses, 1490);
    }

    #[test]
    fn the_production_per_subset_cutoff_is_1000_and_drops_the_overflow() {
        use crate::controllers::endpointslice_mirroring::MAX_ENDPOINTS_PER_SUBSET as MAX;
        assert_eq!(
            MAX, 1000,
            "upstream mirrors at most 1000 addresses per subset; a larger value makes the apiserver reject the slice"
        );
        let ep = endpoints(json!({"subsets": [{
            "addresses": addrs(MAX + 1), "ports": one_port(),
        }]}));
        let p = plan(&ep, &[], MAX);
        assert_eq!(
            p.creates[0].endpoints.len(),
            1000,
            "an Endpoints with 1001 addresses must still mirror, truncated, not fail"
        );
        assert_eq!(p.over_limit_addresses, 1);
    }

    #[test]
    fn invalid_ips_are_skipped_without_blocking_the_rest_and_ipv6_gets_its_own_slice() {
        let ep = endpoints(json!({"subsets": [{
            "addresses": [{"ip": "nope"}, {"ip": "10.0.0.1"}, {"ip": "fd00::1"}, {"ip": "::ffff:10.0.0.9"}],
            "ports": one_port(),
        }]}));
        let p = plan(&ep, &[], 1000);
        assert_eq!(p.invalid_addresses, 1);
        let by_type: BTreeMap<_, Vec<_>> = p
            .creates
            .iter()
            .map(|s| {
                (
                    s.address_type.as_str(),
                    s.endpoints
                        .iter()
                        .map(|e| e.addresses[0].as_str())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(by_type["IPv4"], ["10.0.0.1", "10.0.0.9"]);
        assert_eq!(by_type["IPv6"], ["fd00::1"]);
    }

    #[test]
    fn an_already_mirrored_endpoints_causes_no_writes_and_is_tracked() {
        let ep = endpoints(json!({
            "metadata": {"name": "svc", "namespace": "d", "uid": "ep-uid", "labels": {"a": "b"}},
            "subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}],
        }));
        let s = mirrored_once(&ep);
        let p = plan(&ep, &[&s], 1000);
        assert!(p.creates.is_empty() && p.updates.is_empty() && p.deletes.is_empty());
        assert_eq!(
            p.unchanged.len(),
            1,
            "an untracked slice would be re-planned against a stale cache"
        );
    }

    #[test]
    fn changed_addresses_labels_or_annotations_update_the_kept_slice_in_place() {
        let ep = endpoints(
            json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}]}),
        );
        let s = mirrored_once(&ep);

        let moved = endpoints(
            json!({"subsets": [{"addresses": [{"ip": "10.0.0.2"}], "ports": one_port()}]}),
        );
        let p = plan(&moved, &[&s], 1000);
        assert!(p.creates.is_empty() && p.deletes.is_empty());
        assert_eq!(
            p.updates[0].metadata.name, "svc-abcde",
            "slice names must stay stable"
        );
        assert_eq!(p.updates[0].metadata.resource_version.as_deref(), Some("7"));
        assert_eq!(p.updates[0].endpoints[0].addresses[0], "10.0.0.2");

        let annotated = endpoints(json!({
            "metadata": {"name": "svc", "namespace": "d", "uid": "ep-uid", "annotations": {"n": "1"}},
            "subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}],
        }));
        assert_eq!(
            plan(&annotated, &[&s], 1000).updates.len(),
            1,
            "an annotation change must reach the slice or consumers see stale metadata"
        );

        let flipped = endpoints(
            json!({"subsets": [{"notReadyAddresses": [{"ip": "10.0.0.1"}], "ports": one_port()}]}),
        );
        assert_eq!(
            plan(&flipped, &[&s], 1000).updates.len(),
            1,
            "readiness is not part of identity, so it must be updated in place"
        );
    }

    #[test]
    fn a_recreated_endpoints_rebuilds_slices_owned_by_the_old_object() {
        let ep = endpoints(
            json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}]}),
        );
        let s = mirrored_once(&ep);
        let mut newer = ep.clone();
        newer.metadata.uid = "new-uid".into();
        let p = plan(&newer, &[&s], 1000);
        assert_eq!(
            p.updates[0].metadata.owner_references[0].uid, "new-uid",
            "garbage collection would otherwise delete the slice with the old owner"
        );
    }

    #[test]
    fn duplicate_slices_and_removed_port_sets_are_deleted() {
        let ep = endpoints(
            json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}]}),
        );
        let a = mirrored_once(&ep);
        let b = stored(a.clone(), "svc-zzzzz");
        let p = plan(&ep, &[&a, &b], 1000);
        assert_eq!(p.deletes.len(), 1);
        assert_eq!(p.deletes[0].metadata.name, "svc-zzzzz");

        let empty = endpoints(json!({"subsets": []}));
        let p = plan(&empty, &[&a, &b], 1000);
        assert_eq!(
            p.deletes.len(),
            2,
            "emptied Endpoints must not leave stale endpoints routable"
        );
    }

    #[test]
    fn a_port_change_reuses_the_old_slice_instead_of_create_plus_delete() {
        let ep = endpoints(
            json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": one_port()}]}),
        );
        let s = mirrored_once(&ep);
        let other = endpoints(json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}],
            "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]}]}));
        let p = plan(&other, &[&s], 1000);
        assert!(p.creates.is_empty() && p.deletes.is_empty());
        assert_eq!(p.updates[0].metadata.name, "svc-abcde");
        assert_eq!(p.updates[0].ports[0].port, Some(8080));
        assert!(p.updates[0].metadata.generate_name.is_empty());
    }

    #[test]
    fn subsets_with_the_same_addresses_merge_and_not_ready_wins() {
        let ep = endpoints(json!({"subsets": [
            {"addresses": [{"ip": "10.0.0.1"}], "ports": [{"name": "a", "port": 1, "protocol": "TCP"}]},
            {"addresses": [{"ip": "10.0.0.1"}], "ports": [{"name": "b", "port": 2, "protocol": "TCP"}]},
            {"notReadyAddresses": [{"ip": "10.0.0.1"}], "ports": [{"name": "b", "port": 2, "protocol": "TCP"}]},
        ]}));
        let p = plan(&ep, &[], 1000);
        let mut shapes: Vec<_> = p
            .creates
            .iter()
            .map(|s| {
                (
                    s.ports.len(),
                    s.endpoints[0].conditions.as_ref().unwrap().ready,
                )
            })
            .collect();
        shapes.sort();
        assert_eq!(
            shapes,
            [(1, Some(false)), (1, Some(true))],
            "port b is not ready for 10.0.0.1, so a and b cannot share a slice"
        );
    }

    #[test]
    fn a_port_less_subset_still_mirrors_its_addresses() {
        let ep = endpoints(json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}]}]}));
        let p = plan(&ep, &[], 1000);
        assert_eq!(p.creates.len(), 1);
        assert!(p.creates[0].ports.is_empty());
    }
}
