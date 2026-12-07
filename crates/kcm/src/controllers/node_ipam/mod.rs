//! Node IPAM: gives every Node a `spec.podCIDRs` block (one per cluster CIDR family) so the
//! CNI can route its pods. Nothing else in the control plane sets it: the apiserver refuses a
//! kubelet's own podCIDR.
//!
//! Ports upstream's range allocator (release-1.37) only; the cloud allocator and the legacy
//! multi-CIDR allocator are not supported. Existing Nodes' CIDRs are occupied before the first
//! allocation, and a deleted Node's blocks are released.

mod cidrset;

use super::Ctx;
use crate::{
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer},
    narrow::Node,
    workqueue,
};
use cidrset::{Cidr, CidrSet};
use hyper::{Method, StatusCode};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub const NAME: &str = "node-ipam-controller";
/// Upstream `cidrUpdateWorkers`.
const WORKERS: usize = 30;
/// Upstream `cidrUpdateRetries`.
const PATCH_RETRIES: usize = 3;
const COMPONENT: &str = "cidrAllocator";

/// The kube-controller-manager flags that configure this controller, as given.
#[derive(Clone, Debug, Default)]
pub struct Flags {
    pub allocate_node_cidrs: bool,
    pub cluster_cidr: String,
    pub service_cluster_ip_range: String,
    pub node_cidr_mask_size: Option<u8>,
    pub node_cidr_mask_size_ipv4: Option<u8>,
    pub node_cidr_mask_size_ipv6: Option<u8>,
}

/// Validated settings: `mask_sizes[i]` is the node prefix length for `clusters[i]`.
#[derive(Debug)]
struct Params {
    clusters: Vec<Cidr>,
    mask_sizes: Vec<u8>,
    services: Vec<Cidr>,
}

fn cidr_list(flag: &str, list: &str) -> Result<Vec<Cidr>, String> {
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let cidrs = list
        .split(',')
        .map(|c| Cidr::parse(c).map_err(|e| format!("{flag}: {e}")))
        .collect::<Result<Vec<_>, _>>()?;
    if cidrs.len() > 2 {
        return Err(format!(
            "{flag}: at most two CIDRs are allowed, got {list:?}"
        ));
    }
    if cidrs.len() == 2 && cidrs[0].is_v6() == cidrs[1].is_v6() {
        return Err(format!(
            "{flag}: two CIDRs must be one IPv4 and one IPv6, got {list:?}"
        ));
    }
    Ok(cidrs)
}

impl Flags {
    fn params(&self) -> Result<Params, String> {
        let clusters = cidr_list("--cluster-cidr", &self.cluster_cidr)?;
        if clusters.is_empty() {
            return Err("--cluster-cidr is required when --allocate-node-cidrs is set".into());
        }
        let services = cidr_list("--service-cluster-ip-range", &self.service_cluster_ip_range)?;
        if clusters.len() == 2 && (self.node_cidr_mask_size.is_some()) {
            return Err(
                "--node-cidr-mask-size is not allowed with a dual-stack --cluster-cidr; use --node-cidr-mask-size-ipv4 and --node-cidr-mask-size-ipv6".into(),
            );
        }
        let (v4, v6) = (
            self.node_cidr_mask_size_ipv4.unwrap_or(24),
            self.node_cidr_mask_size_ipv6.unwrap_or(64),
        );
        let mask_sizes: Vec<u8> = clusters
            .iter()
            .map(|c| match self.node_cidr_mask_size {
                Some(m) => m,
                None if c.is_v6() => v6,
                None => v4,
            })
            .collect();
        for (c, m) in clusters.iter().zip(&mask_sizes) {
            if c.prefix() > *m {
                return Err(format!(
                    "--cluster-cidr {c}: mask size must be less than or equal to the node CIDR mask size {m}"
                ));
            }
        }
        Ok(Params {
            clusters,
            mask_sizes,
            services,
        })
    }
}

/// One bitmap per cluster CIDR, in `--cluster-cidr` order; a Node's `podCIDRs[i]` lives in set `i`.
struct RangeAllocator {
    sets: Vec<CidrSet>,
    /// Blocks reserved for a Node whose podCIDR patch has not been confirmed or refused.
    pending: HashMap<String, Vec<Cidr>>,
}

impl RangeAllocator {
    fn new(p: &Params) -> Result<Self, String> {
        let sets = p
            .clusters
            .iter()
            .zip(&p.mask_sizes)
            .map(|(c, m)| CidrSet::new(*c, *m).map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut ra = RangeAllocator {
            sets,
            pending: HashMap::new(),
        };
        for svc in &p.services {
            ra.filter_out_service_range(&p.clusters, svc);
        }
        Ok(ra)
    }

    /// Keeps the allocator away from pod CIDRs that overlap the Service range.
    fn filter_out_service_range(&mut self, clusters: &[Cidr], svc: &Cidr) {
        for (set, cluster) in self.sets.iter_mut().zip(clusters) {
            if cluster.overlaps(svc) {
                if let Err(e) = set.occupy(svc) {
                    tracing::error!("filtering out service CIDR {svc} from {cluster}: {e}");
                }
            }
        }
    }

    fn parse_node_cidrs(&self, cidrs: &[Box<str>]) -> Result<Vec<Cidr>, String> {
        if cidrs.len() > self.sets.len() {
            return Err(format!(
                "node has {} podCIDRs but only {} cluster CIDRs are configured",
                cidrs.len(),
                self.sets.len()
            ));
        }
        cidrs.iter().map(|c| Cidr::parse(c)).collect()
    }

    /// Marks a Node's existing podCIDRs as used.
    fn occupy_node(&mut self, cidrs: &[Box<str>]) -> Result<(), String> {
        let parsed = self.parse_node_cidrs(cidrs)?;
        for (set, c) in self.sets.iter_mut().zip(parsed) {
            set.occupy(&c).map_err(|e| format!("occupy {c}: {e}"))?;
        }
        Ok(())
    }

    /// Marks the podCIDRs of every Node as used; run before the first allocation so a restart
    /// never hands out a block a live Node holds.
    fn occupy_all<'a>(&mut self, nodes: impl Iterator<Item = &'a Node>) -> Result<(), String> {
        nodes.into_iter().try_for_each(|n| {
            self.occupy_node(node_cidrs_of(n))
                .map_err(|e| format!("occupying node {} CIDRs: {e}", n.metadata.name))
        })
    }

    /// Returns a Node's podCIDRs to the pool.
    fn release_node(&mut self, cidrs: &[Box<str>]) -> Result<(), String> {
        let parsed = self.parse_node_cidrs(cidrs)?;
        for (set, c) in self.sets.iter_mut().zip(parsed) {
            set.release(&c).map_err(|e| format!("release {c}: {e}"))?;
        }
        Ok(())
    }

    fn release_all(&mut self, cidrs: &[Cidr]) {
        for (set, c) in self.sets.iter_mut().zip(cidrs) {
            if let Err(e) = set.release(c) {
                tracing::error!("releasing {c}: {e}");
            }
        }
    }

    /// One new block per family. If any family is full nothing stays allocated, so a full IPv6
    /// range cannot slowly drain IPv4.
    fn allocate(&mut self) -> Result<Vec<Cidr>, String> {
        let mut got = Vec::with_capacity(self.sets.len());
        for (i, set) in self.sets.iter_mut().enumerate() {
            match set.allocate_next() {
                Ok(c) => got.push(c),
                Err(e) => {
                    self.release_all(&got);
                    return Err(format!(
                        "failed to allocate cidr from cluster cidr at idx:{i}: {e}"
                    ));
                }
            }
        }
        Ok(got)
    }

    /// The blocks held for `name`: its unconfirmed reservation if there is one, else a new one.
    fn reserve(&mut self, name: &str) -> Result<Vec<Cidr>, String> {
        if let Some(p) = self.pending.get(name) {
            return Ok(p.clone());
        }
        let got = self.allocate()?;
        self.pending.insert(name.to_owned(), got.clone());
        Ok(got)
    }

    /// The Node holds its reserved blocks now; they stay occupied.
    fn settle(&mut self, name: &str) {
        self.pending.remove(name);
    }

    /// Returns the Node's unconfirmed reservation, if any, to the pool.
    fn abandon(&mut self, name: &str) {
        if let Some(p) = self.pending.remove(name) {
            self.release_all(&p);
        }
    }

    /// The Node has podCIDRs: occupy them and drop a reservation that differs.
    fn adopt(&mut self, name: &str, cidrs: &[Box<str>]) -> Result<(), String> {
        let parsed = self.parse_node_cidrs(cidrs)?;
        if self.pending.get(name).is_some_and(|p| *p == parsed) {
            self.settle(name);
        } else {
            self.abandon(name);
        }
        self.occupy_node(cidrs)
    }
}

/// Whether the apiserver definitely did not apply a patch it answered, so the blocks reserved for
/// it can be reused. Any other outcome (timeout, 5xx, lost connection) may have applied it, and
/// reusing the blocks could give two nodes the same podCIDR.
fn definitely_rejected(st: StatusCode) -> bool {
    st.is_client_error() && st != StatusCode::REQUEST_TIMEOUT && st != StatusCode::TOO_MANY_REQUESTS
}

/// What to do with blocks just reserved for a Node, given the CIDRs its cached copy now has.
#[derive(Debug, PartialEq)]
enum Reconcile {
    Patch,
    /// The cache already holds exactly the reserved CIDRs: an earlier patch landed.
    AlreadySet,
    /// Someone else gave the Node different CIDRs: return the reserved ones.
    Release,
}

fn reconcile(current: &[Box<str>], reserved: &[Cidr]) -> Reconcile {
    if current.is_empty() {
        Reconcile::Patch
    } else if current.len() == reserved.len()
        && current
            .iter()
            .zip(reserved)
            .all(|(a, b)| **a == *b.to_string())
    {
        Reconcile::AlreadySet
    } else {
        Reconcile::Release
    }
}

fn node_cidrs_of(n: &Node) -> &[Box<str>] {
    n.spec.as_ref().map_or(&[], |s| &s.pod_cidrs)
}

fn patch_body(cidrs: &[Cidr]) -> String {
    let list: Vec<String> = cidrs.iter().map(Cidr::to_string).collect();
    json!({"spec": {"podCIDR": list[0], "podCIDRs": list}}).to_string()
}

/// A Node event as client-go posts it: in `default`, with no namespace on the involved object.
fn status_change(recorder: &Recorder, node: &Node, status: &str) {
    recorder.emit(
        &Subject {
            api_version: "v1",
            kind: "Node",
            namespace: "",
            name: &node.metadata.name,
            uid: node.metadata.uid.as_deref().unwrap_or(""),
        },
        Kind::Normal,
        status,
        format!("Node {} status is now: {status}", node.metadata.name),
    );
}

/// Subscribes to Node changes. Must run before `occupy`: a Node deleted after the snapshot then
/// still reaches the release handler; the other order leaves a Node deleted in the gap holding
/// its blocks until restart.
fn subscribe(
    nodes: &Informer<Node>,
    allocator: &Arc<Mutex<RangeAllocator>>,
    queue: &workqueue::Queue,
) {
    let (q, released) = (queue.clone(), allocator.clone());
    nodes.subscribe(move |ev| match ev {
        Event::Applied { new, .. } => q.add(new.metadata.name.clone()),
        Event::Deleted(n) => {
            let mut a = released.lock().unwrap();
            if let Err(e) = a.release_node(node_cidrs_of(n)) {
                tracing::error!("releasing CIDRs of deleted node {}: {e}", n.metadata.name);
            }
            a.abandon(&n.metadata.name);
        }
    });
}

/// Occupies the CIDRs of the Nodes already cached.
fn occupy(nodes: &Informer<Node>, allocator: &Arc<Mutex<RangeAllocator>>) -> Result<(), String> {
    nodes.with(|store| allocator.lock().unwrap().occupy_all(store.iter()))
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    if !ctx.node_ipam.allocate_node_cidrs {
        tracing::info!("{NAME}: --allocate-node-cidrs is not set, idle");
        std::future::pending::<()>().await;
    }
    let allocator = RangeAllocator::new(&ctx.node_ipam.params()?)?;
    let nodes = ctx.informers.informer::<Node>(Config::new("/api/v1/nodes"));
    nodes.wait_synced().await?;
    let allocator = Arc::new(Mutex::new(allocator));
    let q = workqueue::queue();
    subscribe(&nodes, &allocator, &q);
    occupy(&nodes, &allocator)?;

    let recorder = Recorder::new(ctx.client.clone(), COMPONENT);
    let (client, nodes, allocator, recorder) = (&ctx.client, &nodes, &allocator, &recorder);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |name| async move {
        let patch = |body: String| {
            let path = format!("/api/v1/nodes/{name}");
            async move {
                client
                    .request_with_content_type(
                        Method::PATCH,
                        &path,
                        Some(body),
                        crate::api::STRATEGIC_PATCH,
                    )
                    .await
            }
        };
        sync(nodes, allocator, &name, patch, |n, reason| {
            status_change(recorder, n, reason)
        })
        .await
    })
    .await
}

/// Gives the Node a block per family. Blocks reserved for a Node stay reserved across retries
/// until the patch is known to have landed or been refused, so a flapping apiserver neither
/// drains the pool nor hands the Node two blocks.
async fn sync<E, B, Fut>(
    nodes: &Informer<Node>,
    allocator: &Mutex<RangeAllocator>,
    name: &str,
    patch: impl Fn(String) -> Fut,
    notify: impl Fn(&Node, &str),
) -> Result<(), String>
where
    E: std::fmt::Display,
    B: std::fmt::Display,
    Fut: std::future::Future<Output = Result<(StatusCode, B), E>>,
{
    let Some(node) = nodes.get("", name) else {
        return Ok(());
    };
    if node.metadata.deletion_timestamp.is_some() {
        return Ok(());
    }
    let existing = node_cidrs_of(&node);
    if !existing.is_empty() {
        return allocator.lock().unwrap().adopt(name, existing);
    }

    let reserved = allocator.lock().unwrap().reserve(name);
    let reserved = match reserved {
        Ok(r) => r,
        Err(e) => {
            notify(&node, "CIDRNotAvailable");
            return Err(e);
        }
    };
    let Some(latest) = nodes.get("", name) else {
        allocator.lock().unwrap().abandon(name);
        return Ok(());
    };
    let current = node_cidrs_of(&latest);
    match reconcile(current, &reserved) {
        Reconcile::AlreadySet => {
            allocator.lock().unwrap().settle(name);
            return Ok(());
        }
        Reconcile::Release => {
            tracing::error!("node {name} already has CIDRs {current:?}; releasing the new ones");
            allocator.lock().unwrap().abandon(name);
            return Ok(());
        }
        Reconcile::Patch => {}
    }

    let mut last = String::new();
    let mut rejected = true;
    for _ in 0..PATCH_RETRIES {
        match patch(patch_body(&reserved)).await {
            Ok((st, _)) if st.is_success() => {
                tracing::info!(
                    "set node {name} podCIDRs {:?}",
                    reserved.iter().map(Cidr::to_string).collect::<Vec<_>>()
                );
                allocator.lock().unwrap().settle(name);
                return Ok(());
            }
            Ok((st, body)) => {
                rejected = definitely_rejected(st);
                last = format!("HTTP {st}: {body}");
            }
            Err(e) => {
                rejected = false;
                last = format!("{e:#}");
            }
        }
    }
    notify(&latest, "CIDRAssignmentFailed");
    if rejected {
        allocator.lock().unwrap().abandon(name);
    }
    Err(format!("patching podCIDRs of node {name}: {last}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(cluster: &str) -> Flags {
        Flags {
            allocate_node_cidrs: true,
            cluster_cidr: cluster.into(),
            ..Flags::default()
        }
    }

    fn allocator(f: &Flags) -> RangeAllocator {
        RangeAllocator::new(&f.params().unwrap()).unwrap()
    }

    fn strs(c: &[Cidr]) -> Vec<String> {
        c.iter().map(Cidr::to_string).collect()
    }

    fn node_cidrs(c: &[&str]) -> Vec<Box<str>> {
        c.iter().map(|s| (*s).into()).collect()
    }

    const DUAL: &str = "10.244.0.0/16,fd00:244::/56";

    #[test]
    fn single_stack_node_gets_one_block() {
        let mut a = allocator(&flags("10.244.0.0/16"));
        assert_eq!(strs(&a.allocate().unwrap()), ["10.244.0.0/24"]);
        assert_eq!(strs(&a.allocate().unwrap()), ["10.244.1.0/24"]);
    }

    #[test]
    fn dual_stack_node_gets_a_v4_and_a_v6_block_in_cluster_cidr_order() {
        let mut a = allocator(&flags(DUAL));
        assert_eq!(
            strs(&a.allocate().unwrap()),
            ["10.244.0.0/24", "fd00:244::/64"]
        );
        assert_eq!(
            strs(&a.allocate().unwrap()),
            ["10.244.1.0/24", "fd00:244:0:1::/64"]
        );
    }

    #[test]
    fn ipv6_first_dual_stack_keeps_podcidr_order_matching_the_flag() {
        let mut a = allocator(&flags("fd00:244::/56,10.244.0.0/16"));
        assert_eq!(
            strs(&a.allocate().unwrap()),
            ["fd00:244::/64", "10.244.0.0/24"]
        );
    }

    #[test]
    fn exhausted_range_fails_the_allocation_so_the_node_stays_unassigned_not_double_booked() {
        let mut f = flags("10.0.0.0/24");
        f.node_cidr_mask_size = Some(26);
        let mut a = allocator(&f);
        for _ in 0..4 {
            a.allocate().unwrap();
        }
        let e = a.allocate().unwrap_err();
        assert!(e.contains("no remaining CIDRs"), "{e}");
    }

    #[test]
    fn full_ipv6_range_does_not_leak_ipv4_blocks_from_the_failed_pair() {
        let mut f = flags("10.244.0.0/16,fd00:244::/62");
        f.node_cidr_mask_size_ipv6 = Some(64);
        let mut a = allocator(&f);
        for _ in 0..4 {
            a.allocate().unwrap();
        }
        a.allocate().unwrap_err();
        a.allocate().unwrap_err();
        assert_eq!(
            a.sets[0].allocated(),
            4,
            "failed pairs must give back the v4 block they took"
        );
    }

    fn node(name: &str, cidrs: &[&str]) -> Node {
        serde_json::from_value(json!({
            "metadata": {"name": name},
            "spec": {"podCIDR": cidrs.first(), "podCIDRs": cidrs},
        }))
        .unwrap()
    }

    #[test]
    fn startup_occupies_every_existing_nodes_cidrs_so_a_restart_cannot_double_allocate() {
        let existing = [
            node("a", &["10.244.0.0/24", "fd00:244::/64"]),
            node("b", &["10.244.1.0/24", "fd00:244:0:1::/64"]),
            node("fresh", &[]),
        ];
        let mut a = allocator(&flags(DUAL));
        a.occupy_all(existing.iter()).unwrap();
        assert_eq!(
            strs(&a.allocate().unwrap()),
            ["10.244.2.0/24", "fd00:244:0:2::/64"]
        );
    }

    #[test]
    fn startup_fails_loudly_on_a_node_cidr_outside_the_cluster_range() {
        let mut a = allocator(&flags("10.244.0.0/16"));
        let e = a
            .occupy_all([node("moved", &["192.168.0.0/24"])].iter())
            .unwrap_err();
        assert!(e.contains("moved"), "{e}");
    }

    #[test]
    fn restart_with_occupied_cidrs_never_reallocates_them_to_a_new_node() {
        let mut a = allocator(&flags(DUAL));
        a.occupy_node(&node_cidrs(&["10.244.0.0/24", "fd00:244::/64"]))
            .unwrap();
        a.occupy_node(&node_cidrs(&["10.244.2.0/24", "fd00:244:0:2::/64"]))
            .unwrap();
        assert_eq!(
            strs(&a.allocate().unwrap()),
            ["10.244.1.0/24", "fd00:244:0:1::/64"]
        );
        assert_eq!(
            strs(&a.allocate().unwrap()),
            ["10.244.3.0/24", "fd00:244:0:3::/64"]
        );
    }

    #[test]
    fn deleted_nodes_blocks_return_to_the_pool_so_node_churn_does_not_exhaust_the_range() {
        let mut f = flags("10.0.0.0/24");
        f.node_cidr_mask_size = Some(26);
        let mut a = allocator(&f);
        let nodes: Vec<_> = (0..4).map(|_| a.allocate().unwrap()).collect();
        a.allocate().unwrap_err();
        a.release_node(&node_cidrs(&[&nodes[1][0].to_string()]))
            .unwrap();
        assert_eq!(a.allocate().unwrap(), nodes[1]);
    }

    #[test]
    fn service_cidr_overlap_is_never_handed_to_nodes_so_pod_and_service_ips_cannot_collide() {
        let mut f = flags("10.0.0.0/16");
        f.service_cluster_ip_range = "10.0.0.0/22".into();
        let mut a = allocator(&f);
        assert_eq!(strs(&a.allocate().unwrap()), ["10.0.4.0/24"]);
    }

    #[test]
    fn disjoint_service_cidr_does_not_consume_node_blocks() {
        let mut f = flags("10.244.0.0/16");
        f.service_cluster_ip_range = "10.96.0.0/12".into();
        let mut a = allocator(&f);
        assert_eq!(strs(&a.allocate().unwrap()), ["10.244.0.0/24"]);
    }

    #[test]
    fn node_with_more_cidrs_than_configured_families_is_a_loud_error_after_dual_to_single_stack() {
        let mut a = allocator(&flags("10.244.0.0/16"));
        let e = a
            .occupy_node(&node_cidrs(&["10.244.0.0/24", "fd00:244::/64"]))
            .unwrap_err();
        assert!(e.contains("2 podCIDRs"), "{e}");
    }

    #[test]
    fn garbage_podcidr_on_a_node_is_an_error_not_skipped() {
        let mut a = allocator(&flags("10.244.0.0/16"));
        assert!(a.occupy_node(&node_cidrs(&["nonsense"])).is_err());
    }

    #[test]
    fn rig_flag_sets_parse_to_the_masks_install_sh_uses() {
        let mut f = flags("10.244.0.0/16");
        f.node_cidr_mask_size = Some(24);
        f.service_cluster_ip_range = "10.96.0.0/12".into();
        assert_eq!(f.params().unwrap().mask_sizes, [24]);

        let mut f = flags(DUAL);
        f.node_cidr_mask_size_ipv4 = Some(24);
        f.node_cidr_mask_size_ipv6 = Some(64);
        f.service_cluster_ip_range = "10.96.0.0/12,fd00:96::/108".into();
        let p = f.params().unwrap();
        assert_eq!(p.mask_sizes, [24, 64]);
        assert_eq!(p.services.len(), 2);
    }

    #[test]
    fn mask_sizes_default_per_family_and_follow_cluster_cidr_order() {
        assert_eq!(flags("10.0.0.0/8").params().unwrap().mask_sizes, [24]);
        assert_eq!(flags("fd00::/56").params().unwrap().mask_sizes, [64]);
        assert_eq!(
            flags("fd00::/56,10.0.0.0/16").params().unwrap().mask_sizes,
            [64, 24]
        );
    }

    #[test]
    fn invalid_flag_combinations_are_rejected_at_start_instead_of_misallocating() {
        assert!(Flags::default().params().is_err(), "no --cluster-cidr");
        let mut f = flags(DUAL);
        f.node_cidr_mask_size = Some(24);
        assert!(f.params().is_err(), "single mask with dual-stack");
        assert!(flags("10.0.0.0/16,10.1.0.0/16").params().is_err());
        assert!(flags("10.0.0.0/16,fd00::/64,fd01::/64").params().is_err());
        let mut f = flags("10.0.0.0/24");
        f.node_cidr_mask_size = Some(16);
        assert!(f.params().is_err(), "node mask shorter than cluster mask");
    }

    #[test]
    fn patch_failure_frees_the_blocks_only_when_the_apiserver_definitely_refused_it() {
        assert!(definitely_rejected(StatusCode::FORBIDDEN));
        assert!(definitely_rejected(StatusCode::NOT_FOUND));
        for st in [
            StatusCode::GATEWAY_TIMEOUT,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert!(
                !definitely_rejected(st),
                "{st} may have applied the patch; freeing its CIDRs could double-book them"
            );
        }
    }

    #[test]
    fn cache_that_already_holds_the_reserved_cidrs_is_not_patched_again() {
        let reserved = [Cidr::parse("10.0.0.0/24").unwrap()];
        assert_eq!(reconcile(&[], &reserved), Reconcile::Patch);
        assert_eq!(
            reconcile(&node_cidrs(&["10.0.0.0/24"]), &reserved),
            Reconcile::AlreadySet
        );
        assert_eq!(
            reconcile(&node_cidrs(&["10.0.9.0/24"]), &reserved),
            Reconcile::Release,
            "a node assigned elsewhere must not keep a second reservation"
        );
    }

    fn two_block_pool() -> Mutex<RangeAllocator> {
        let mut f = flags("10.0.0.0/24");
        f.node_cidr_mask_size = Some(25);
        Mutex::new(allocator(&f))
    }

    async fn sync_with(
        nodes: &Informer<Node>,
        a: &Mutex<RangeAllocator>,
        name: &str,
        status: StatusCode,
    ) -> (Result<(), String>, Vec<String>) {
        let events = Mutex::new(Vec::new());
        let r = sync(
            nodes,
            a,
            name,
            |_| async move { Ok::<_, String>((status, "")) },
            |_, reason| events.lock().unwrap().push(reason.to_owned()),
        )
        .await;
        (r, events.into_inner().unwrap())
    }

    #[tokio::test]
    async fn persistent_apiserver_5xx_keeps_one_reservation_so_the_pool_is_not_drained_and_new_nodes_still_get_a_podcidr(
    ) {
        let nodes = Informer::<Node>::detached();
        nodes.apply(node("a", &[]));
        let a = two_block_pool();
        for _ in 0..10 {
            let (r, _) = sync_with(&nodes, &a, "a", StatusCode::INTERNAL_SERVER_ERROR).await;
            assert!(r.is_err());
        }
        assert_eq!(
            a.lock().unwrap().sets[0].allocated(),
            1,
            "each retry reserved a fresh block"
        );
        assert!(a.lock().unwrap().reserve("b").is_ok());
    }

    #[tokio::test]
    async fn retry_after_5xx_patches_the_same_block_so_a_landed_first_patch_is_not_contradicted() {
        let nodes = Informer::<Node>::detached();
        nodes.apply(node("a", &[]));
        let a = two_block_pool();
        let first = a.lock().unwrap().reserve("a").unwrap();
        sync_with(&nodes, &a, "a", StatusCode::GATEWAY_TIMEOUT).await.0.unwrap_err();
        assert_eq!(a.lock().unwrap().reserve("a").unwrap(), first);
        nodes.apply(node("a", &[&first[0].to_string()]));
        let (r, _) = sync_with(&nodes, &a, "a", StatusCode::OK).await;
        r.unwrap();
        assert!(a.lock().unwrap().pending.is_empty());
        assert_eq!(a.lock().unwrap().sets[0].allocated(), 1);
    }

    #[tokio::test]
    async fn definite_rejection_frees_the_reservation_so_a_forbidden_node_does_not_hold_a_block() {
        let nodes = Informer::<Node>::detached();
        nodes.apply(node("a", &[]));
        let a = two_block_pool();
        sync_with(&nodes, &a, "a", StatusCode::FORBIDDEN).await.0.unwrap_err();
        assert_eq!(a.lock().unwrap().sets[0].allocated(), 0);
    }

    #[tokio::test]
    async fn node_deleted_while_patch_outcome_is_unknown_returns_its_reservation() {
        let nodes = Informer::<Node>::detached();
        let n = node("a", &[]);
        nodes.apply(n.clone());
        let a = Arc::new(two_block_pool());
        let q = workqueue::queue();
        subscribe(&nodes, &a, &q);
        occupy(&nodes, &a).unwrap();
        sync_with(&nodes, &a, "a", StatusCode::INTERNAL_SERVER_ERROR).await.0.unwrap_err();
        nodes.remove(n);
        assert_eq!(
            a.lock().unwrap().sets[0].allocated(),
            0,
            "pending block of a vanished node leaked"
        );
    }

    #[tokio::test]
    async fn full_pool_reports_cidr_not_available_each_attempt_for_the_recorder_to_dedupe() {
        let nodes = Informer::<Node>::detached();
        let a = two_block_pool();
        a.lock().unwrap().reserve("x").unwrap();
        a.lock().unwrap().reserve("y").unwrap();
        nodes.apply(node("z", &[]));
        let (r, ev) = sync_with(&nodes, &a, "z", StatusCode::OK).await;
        r.unwrap_err();
        assert_eq!(ev, ["CIDRNotAvailable"]);
    }

    #[tokio::test]
    async fn node_deleted_between_occupy_and_subscribe_does_not_leak_its_blocks_until_restart() {
        let nodes = Informer::<Node>::detached();
        let n = node("a", &["10.0.0.0/25"]);
        nodes.apply(n.clone());
        let a = Arc::new(two_block_pool());
        let q = workqueue::queue();
        subscribe(&nodes, &a, &q);
        nodes.remove(n);
        occupy(&nodes, &a).unwrap();
        assert_eq!(
            a.lock().unwrap().sets[0].allocated(),
            0,
            "deleted node's block stays occupied: pool shrinks permanently"
        );
    }

    #[test]
    fn patch_sets_podcidr_and_podcidrs_together_as_kubelet_and_cni_expect() {
        let b: serde_json::Value = serde_json::from_str(&patch_body(&[
            Cidr::parse("10.0.0.0/24").unwrap(),
            Cidr::parse("fd00::/64").unwrap(),
        ]))
        .unwrap();
        assert_eq!(b["spec"]["podCIDR"], "10.0.0.0/24");
        assert_eq!(b["spec"]["podCIDRs"], json!(["10.0.0.0/24", "fd00::/64"]));
    }
}
