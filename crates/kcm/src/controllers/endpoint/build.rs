//! `desired Endpoints = f(service, pods)`, with no I/O.
//!
//! Ports `syncService`, `addEndpointSubset`, `truncateEndpoints` and `RepackSubsets` from
//! upstream's `endpoint` controller (release-1.37). Upstream orders subsets and ports by an
//! FNV hash of Go's `spew` dump of each; here they are ordered by value, which is as arbitrary
//! and deterministic.

use super::types::{from_cached, Address, ObjectRef, Port, Subset};
use crate::controllers::endpointslice_mirroring::types::Endpoints;
use crate::{
    controllers::endpointslice::{
        reconcile::{find_port, pod_ips, pod_ready},
        types::Service,
    },
    narrow::{Phase, Pod},
};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, net::IpAddr};

/// Most addresses an Endpoints object holds before the controller truncates it.
pub const MAX_CAPACITY: usize = 1000;
pub const OVER_CAPACITY: &str = "endpoints.kubernetes.io/over-capacity";
pub const LAST_CHANGE_TRIGGER_TIME: &str = "endpoints.kubernetes.io/last-change-trigger-time";
pub const LABEL_MANAGED_BY: &str = "endpoints.kubernetes.io/managed-by";
pub const CONTROLLER_NAME: &str = "endpoint-controller";
pub const LABEL_HEADLESS: &str = "service.kubernetes.io/headless";

/// ExternalName and selector-less Services get no Endpoints from here: the latter are written by
/// hand, by the mirroring controller, or (`kubernetes`) by the apiserver.
pub fn wants_endpoints(svc: &Service) -> bool {
    svc.spec.type_.as_deref() != Some("ExternalName") && svc.spec.selector.is_some()
}

/// Finished pods and pods without an IP never serve. A terminating pod is dropped unless the
/// Service publishes not-ready addresses, in which case it stays (and counts as ready).
pub fn should_be_in_endpoints(p: &Pod, include_terminating: bool) -> bool {
    let phase = p.status.as_ref().map(|s| s.phase);
    if matches!(phase, Some(Phase::Failed | Phase::Succeeded)) || pod_ips(p).is_empty() {
        return false;
    }
    include_terminating || p.metadata.deletion_timestamp.is_none()
}

fn wants_ipv6(svc: &Service, pod: &Pod) -> bool {
    if let Some(f) = svc.spec.ip_families.first() {
        return f == "IPv6";
    }
    let cip = svc.cluster_ip();
    let probe = if !cip.is_empty() && cip != "None" {
        Some(cip)
    } else {
        pod_ips(pod).first().map(String::as_str)
    };
    probe.is_some_and(|ip| ip.parse::<IpAddr>().is_ok_and(|a| a.is_ipv6()))
}

/// The pod's first IP of the Service's family, or `None` (a pod without one, as on a node that
/// is not dual-stack, is left out of the Service).
fn address_for(svc: &Service, pod: &Pod) -> Option<Address> {
    let v6 = wants_ipv6(svc, pod);
    let ip = pod_ips(pod)
        .iter()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
        .find(|ip| ip.is_ipv6() == v6)?;
    let spec = pod.spec.as_ref();
    let ns = pod.metadata.namespace.as_deref().unwrap_or("");
    let hostname = spec
        .and_then(|s| s.hostname.as_deref())
        .filter(|h| !h.is_empty())
        .filter(|_| {
            spec.and_then(|s| s.subdomain.as_deref()) == Some(svc.metadata.name.as_str())
                && svc.metadata.namespace.as_deref().unwrap_or("") == ns
        });
    Some(Address {
        ip: ip.to_string(),
        hostname: hostname.map(str::to_owned),
        node_name: Some(
            spec.and_then(|s| s.node_name.as_deref())
                .unwrap_or("")
                .to_owned(),
        ),
        target_ref: Some(ObjectRef {
            kind: "Pod".into(),
            namespace: ns.to_owned(),
            name: pod.metadata.name.to_string(),
            uid: pod.metadata.uid.as_deref().unwrap_or("").to_owned(),
        }),
    })
}

/// One subset per (pod, port), in the layout `repack` then canonicalises. A pod is ready when
/// its Ready condition is true or the Service publishes not-ready addresses.
pub fn subsets_for(svc: &Service, pods: &[&Pod]) -> Vec<Subset> {
    let publish = svc.spec.publish_not_ready_addresses;
    let headless_portless = svc.spec.ports.is_empty() && svc.cluster_ip() == "None";
    let mut subsets = Vec::new();
    for pod in pods {
        if !should_be_in_endpoints(pod, publish) {
            continue;
        }
        let Some(addr) = address_for(svc, pod) else {
            continue;
        };
        let ready = publish || pod_ready(pod);
        let mut add = |port: Option<Port>| {
            let (a, n) = if ready {
                (vec![addr.clone()], vec![])
            } else {
                (vec![], vec![addr.clone()])
            };
            subsets.push(Subset {
                addresses: a,
                not_ready_addresses: n,
                ports: port.into_iter().collect(),
            });
        };
        if svc.spec.ports.is_empty() {
            if headless_portless {
                add(None);
            }
            continue;
        }
        for sp in &svc.spec.ports {
            let Some(port) = find_port(pod, sp) else {
                continue;
            };
            add(Some(Port {
                name: sp.name.clone(),
                port,
                protocol: sp.protocol.clone(),
                app_protocol: sp.app_protocol.clone(),
            }));
        }
    }
    repack(subsets)
}

type AddrKey = (String, Option<String>);

fn addr_key(a: &Address) -> AddrKey {
    (a.ip.clone(), a.target_ref.as_ref().map(|r| r.uid.clone()))
}

/// The canonical layout: every distinct address (by IP and pod UID) listed once per port, ports
/// offered by the same address set merged into one subset, a port where an address is not
/// ready taking it out of the ready list. A portless subset survives on its own.
pub fn repack(subsets: Vec<Subset>) -> Vec<Subset> {
    let mut all: BTreeMap<AddrKey, Address> = BTreeMap::new();
    let mut by_port: BTreeMap<Option<Port>, BTreeMap<AddrKey, bool>> = BTreeMap::new();
    for s in subsets {
        let ports: Vec<Option<Port>> = if s.ports.is_empty() {
            vec![None]
        } else {
            s.ports.into_iter().map(Some).collect()
        };
        for port in ports {
            let set = by_port.entry(port).or_default();
            let ready_then_not = s
                .addresses
                .iter()
                .map(|a| (a, true))
                .chain(s.not_ready_addresses.iter().map(|a| (a, false)));
            for (a, ready) in ready_then_not {
                let k = addr_key(a);
                all.entry(k.clone()).or_insert_with(|| a.clone());
                let e = set.entry(k).or_insert(ready);
                *e = *e && ready;
            }
        }
    }
    let mut merged: BTreeMap<Vec<(AddrKey, bool)>, Vec<Port>> = BTreeMap::new();
    for (port, set) in by_port {
        let ports = merged.entry(set.into_iter().collect()).or_default();
        ports.extend(port);
    }
    let mut out: Vec<Subset> = merged
        .into_iter()
        .map(|(addrs, mut ports)| {
            let (mut ready, mut not_ready) = (Vec::new(), Vec::new());
            for (k, r) in addrs {
                let a = all[&k].clone();
                if r {
                    ready.push(a);
                } else {
                    not_ready.push(a);
                }
            }
            ports.sort();
            Subset {
                addresses: ready,
                not_ready_addresses: not_ready,
                ports,
            }
        })
        .collect();
    out.sort();
    out
}

fn address_count(subsets: &[Subset]) -> usize {
    subsets
        .iter()
        .map(|s| s.addresses.len() + s.not_ready_addresses.len())
        .sum()
}

/// Cuts the object down to `MAX_CAPACITY` addresses, ready ones first, each subset keeping its
/// proportional share (rounded up, never past what is left). Returns whether it cut anything.
pub fn truncate(subsets: &mut [Subset]) -> bool {
    let ready: usize = subsets.iter().map(|s| s.addresses.len()).sum();
    let not_ready: usize = subsets.iter().map(|s| s.not_ready_addresses.len()).sum();
    if ready + not_ready <= MAX_CAPACITY {
        return false;
    }
    let truncate_ready = ready > MAX_CAPACITY;
    let (max, total) = if truncate_ready {
        (MAX_CAPACITY, ready)
    } else {
        (MAX_CAPACITY - ready, not_ready)
    };
    let mut can_be_added = max;
    for s in subsets.iter_mut() {
        let n = if truncate_ready {
            s.addresses.len()
        } else {
            s.not_ready_addresses.len()
        };
        let share = ((n as f64 / total as f64) * max as f64).ceil() as usize;
        let keep = share.min(can_be_added);
        if truncate_ready {
            s.addresses.truncate(keep);
            s.not_ready_addresses = Vec::new();
            can_be_added -= s.addresses.len();
        } else {
            s.not_ready_addresses.truncate(keep);
            can_be_added -= s.not_ready_addresses.len();
        }
    }
    true
}

fn headless(svc: &Service) -> bool {
    matches!(svc.cluster_ip(), "" | "None")
}

/// The Endpoints labels are the Service's, plus the controller's own two.
pub fn labels_for(svc: &Service) -> BTreeMap<String, String> {
    let mut l = svc.metadata.labels.clone();
    if headless(svc) {
        l.insert(LABEL_HEADLESS.into(), String::new());
    } else {
        l.remove(LABEL_HEADLESS);
    }
    l.insert(LABEL_MANAGED_BY.into(), CONTROLLER_NAME.into());
    l
}

fn labels_correct(ep: &BTreeMap<String, String>, svc: &BTreeMap<String, String>) -> bool {
    if ep.get(LABEL_MANAGED_BY).map(String::as_str) != Some(CONTROLLER_NAME) {
        return false;
    }
    let own = |k: &&String| *k != LABEL_HEADLESS && *k != LABEL_MANAGED_BY;
    ep.iter()
        .filter(|(k, _)| own(k))
        .all(|(k, v)| svc.get(k) == Some(v))
        && svc.len() == ep.keys().filter(own).count()
}

/// True when the cached Endpoints already is what the Service and pods call for. An object over
/// capacity is never up to date: it must carry the truncation annotation, so it is rewritten
/// on every sync.
pub fn up_to_date(current: &Endpoints, svc: &Service, desired: &[Subset]) -> bool {
    let cur = from_cached(&current.subsets);
    repack(cur.clone()) == desired
        && labels_correct(&current.metadata.labels, &svc.metadata.labels)
        && address_count(&cur) <= MAX_CAPACITY
        && !current
            .metadata
            .annotations
            .mirrored
            .contains_key(OVER_CAPACITY)
}

/// The object to write: `live` (an existing Endpoints, so other writers' fields survive) or a
/// fresh one, with subsets, labels and the controller's annotations replaced. The
/// last-change-trigger-time annotation is cleared, never set.
pub fn body(svc: &Service, live: Option<Value>, mut subsets: Vec<Subset>) -> Value {
    let mut obj = live.unwrap_or_else(|| {
        json!({"apiVersion": "v1", "kind": "Endpoints", "metadata": {"name": svc.metadata.name}})
    });
    let truncated = truncate(&mut subsets);
    let meta = obj["metadata"].as_object_mut().expect("object metadata");
    meta.insert("labels".into(), json!(labels_for(svc)));
    let mut ann: Map<String, Value> = meta
        .remove("annotations")
        .and_then(|a| a.as_object().cloned())
        .unwrap_or_default();
    ann.remove(LAST_CHANGE_TRIGGER_TIME);
    if truncated {
        ann.insert(OVER_CAPACITY.into(), json!("truncated"));
    } else {
        ann.remove(OVER_CAPACITY);
    }
    if !ann.is_empty() {
        meta.insert("annotations".into(), Value::Object(ann));
    }
    let o = obj.as_object_mut().expect("object");
    if subsets.is_empty() {
        o.remove("subsets");
    } else {
        o.insert("subsets".into(), json!(subsets));
    }
    obj
}
