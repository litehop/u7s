//! One module per ported controller. To add one: write `<name>.rs` exposing
//! `NAME` and `run(Ctx)`, then add it to `NAMES` and the match in `run`.

use crate::registry::Registry;
use politeia::HyperApiClient;
use std::sync::Arc;

pub mod cronjob;
pub mod daemonset;
pub mod deployment;
pub mod endpoint;
pub mod endpointslice;
pub mod endpointslice_mirroring;
pub mod job;
pub mod node_ipam;
pub mod pod_gc;
pub mod replicaset;
pub mod replicationcontroller;
pub mod root_ca_cert_publisher;
pub mod serviceaccount;
pub mod statefulset;
pub mod ttl_after_finished;

#[derive(Clone)]
pub struct Ctx {
    pub client: Arc<HyperApiClient>,
    /// Caches shared by all controllers; a controller never starts its own informer.
    pub informers: Arc<Registry>,
    pub root_ca_file: String,
    pub terminated_pod_gc_threshold: i32,
    pub node_ipam: Arc<node_ipam::Flags>,
}

/// Upstream KCM controller names, so `--controllers` is the same vocabulary as Go's.
pub const NAMES: &[&str] = &[
    cronjob::NAME,
    daemonset::NAME,
    deployment::NAME,
    endpoint::NAME,
    endpointslice::NAME,
    endpointslice_mirroring::NAME,
    job::NAME,
    node_ipam::NAME,
    pod_gc::NAME,
    replicaset::NAME,
    replicationcontroller::NAME,
    root_ca_cert_publisher::NAME,
    serviceaccount::NAME,
    statefulset::NAME,
    ttl_after_finished::NAME,
];

/// Runs the named controller until it fails; a healthy controller never returns.
pub async fn run(name: &str, ctx: Ctx) -> Result<(), String> {
    match name {
        cronjob::NAME => cronjob::run(ctx).await,
        daemonset::NAME => daemonset::run(ctx).await,
        deployment::NAME => deployment::run(ctx).await,
        endpoint::NAME => endpoint::run(ctx).await,
        endpointslice::NAME => endpointslice::run(ctx).await,
        endpointslice_mirroring::NAME => endpointslice_mirroring::run(ctx).await,
        job::NAME => job::run(ctx).await,
        node_ipam::NAME => node_ipam::run(ctx).await,
        pod_gc::NAME => pod_gc::run(ctx).await,
        replicaset::NAME => replicaset::run(ctx).await,
        replicationcontroller::NAME => replicationcontroller::run(ctx).await,
        root_ca_cert_publisher::NAME => root_ca_cert_publisher::run(ctx).await,
        serviceaccount::NAME => serviceaccount::run(ctx).await,
        statefulset::NAME => statefulset::run(ctx).await,
        ttl_after_finished::NAME => ttl_after_finished::run(ctx).await,
        _ => Err(format!("unknown controller {name:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rig removes exactly the names in this file from Go's `--controllers` and hands
    /// them to u7s-kcm; any drift runs a controller twice or in neither process.
    #[test]
    fn rig_ported_list_is_exactly_what_this_binary_runs() {
        let file = include_str!("../../../../scripts/conformance/kcm-ported-controllers.txt");
        let mut ported: Vec<_> = file.lines().filter(|l| !l.is_empty()).collect();
        let mut known = NAMES.to_vec();
        ported.sort_unstable();
        known.sort_unstable();
        assert_eq!(ported, known);
    }
}
