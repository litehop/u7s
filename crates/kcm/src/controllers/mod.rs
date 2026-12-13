//! One module per ported controller. To add one: write `<name>.rs` exposing
//! `NAME` and `run(Ctx)`, then list it in the `controllers!` invocation below.

use crate::client::ApiClient;
use crate::{clients::ClientFactory, registry::Registry};
use std::sync::Arc;

#[derive(Clone)]
pub struct Ctx {
    /// The root client, or under `--use-service-account-credentials` the running controller's own.
    pub client: Arc<ApiClient>,
    /// Set by `--use-service-account-credentials`; without it every controller shares the root
    /// client.
    pub clients: Option<Arc<ClientFactory>>,
    /// Caches shared by all controllers; a controller never starts its own informer.
    pub informers: Arc<Registry>,
    pub root_ca_file: String,
    pub terminated_pod_gc_threshold: i32,
    pub node_ipam: Arc<node_ipam::Flags>,
    pub node_lifecycle: Arc<node_lifecycle::Flags>,
    pub cluster_signing: Arc<csr_signing::Flags>,
    pub resource_quota: Arc<resourcequota::Flags>,
    pub namespace: Arc<namespace::Flags>,
    pub hpa: Arc<hpa::Flags>,
}

macro_rules! controllers {
    ($($m:ident),* $(,)?) => {
        $(pub mod $m;)*

        /// Upstream KCM controller names, so `--controllers` is the same vocabulary as Go's.
        pub const NAMES: &[&str] = &[$($m::NAME),*];

        /// Runs the named controller until it fails; a healthy controller never returns.
        pub async fn run(name: &str, mut ctx: Ctx) -> Result<(), String> {
            if let Some(clients) = &ctx.clients {
                let sa = crate::clients::service_account(name)
                    .ok_or_else(|| format!("unknown controller {name:?}"))?;
                ctx.client = clients.client_for(sa).await?;
            }
            match name {
                $($m::NAME => $m::run(ctx).await,)*
                _ => Err(format!("unknown controller {name:?}")),
            }
        }
    };
}

controllers![
    bootstrap_signer,
    clustertrustbundle_publisher,
    cronjob,
    csr_cleaner,
    csr_approving,
    csr_signing,
    daemonset,
    deployment,
    disruption,
    endpoint,
    endpointslice,
    endpointslice_mirroring,
    ephemeral_volume,
    garbage_collector,
    hpa,
    job,
    namespace,
    node_ipam,
    node_lifecycle,
    persistentvolume_attach_detach,
    persistentvolume_binder,
    persistentvolume_protection,
    persistentvolumeclaim_protection,
    pod_gc,
    podcertificaterequest_cleaner,
    replicaset,
    replicationcontroller,
    resourceclaim,
    resourcequota,
    root_ca_cert_publisher,
    serviceaccount,
    statefulset,
    taint_eviction,
    token_cleaner,
    ttl_after_finished,
    validatingadmissionpolicy_status,
    volumeattributesclass_protection,
];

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
