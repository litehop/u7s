//! u7s-kcm --kubeconfig <path> --root-ca-file <path> --controllers <name>[,<name>...]
//!         [--terminated-pod-gc-threshold <n>]
//!         [--allocate-node-cidrs[=<bool>] --cluster-cidr <cidr>[,<cidr>]
//!          --service-cluster-ip-range <cidr>[,<cidr>] --node-cidr-mask-size <n>
//!          --node-cidr-mask-size-ipv4 <n> --node-cidr-mask-size-ipv6 <n>]
//!         [--node-monitor-period <d> --node-monitor-grace-period <d>
//!          --node-startup-grace-period <d> --node-eviction-rate <f>
//!          --secondary-node-eviction-rate <f> --large-cluster-size-threshold <n>
//!          --unhealthy-zone-threshold <f>]
//!         [--cluster-signing-cert-file <path> --cluster-signing-key-file <path>
//!          --cluster-signing-duration <d>]
//!         [--resource-quota-sync-period <d> --namespace-sync-period <d>]
//!         [--horizontal-pod-autoscaler-sync-period <d>
//!          --horizontal-pod-autoscaler-downscale-stabilization <d>
//!          --horizontal-pod-autoscaler-tolerance <f>
//!          --horizontal-pod-autoscaler-cpu-initialization-period <d>
//!          --horizontal-pod-autoscaler-initial-readiness-delay <d>
//!          --concurrent-horizontal-pod-autoscaler-syncs <n>]
//!         [--use-service-account-credentials[=<bool>]]
//!         [--bind-address <ip> --secure-port <n> --tls-cert-file <path> --tls-private-key-file <path>
//!          --authentication-kubeconfig <path> --authorization-kubeconfig <path> --client-ca-file <path>
//!          --authentication-skip-lookup --authentication-tolerate-lookup-failure
//!          --authentication-token-webhook-cache-ttl <d> --requestheader-client-ca-file <path>
//!          --requestheader-username-headers <h>,.. --requestheader-group-headers <h>,..
//!          --requestheader-extra-headers-prefix <p>,.. --requestheader-allowed-names <cn>,..
//!          --authorization-webhook-cache-authorized-ttl <d> --authorization-webhook-cache-unauthorized-ttl <d>
//!          --authorization-always-allow-paths <path>,..]
//!
//! Runs the named controllers; any controller failing ends the process so the
//! supervisor restarts it. Names are upstream KCM controller names.

use std::sync::Arc;
use u7s_kcm::{
    client::ApiClient,
    clients::ClientFactory,
    controllers::{
        self, csr_signing, hpa, namespace, node_ipam, node_lifecycle, resourcequota, Ctx,
    },
    metrics,
    registry::Registry,
    serving,
};

struct Args {
    kubeconfig: String,
    root_ca_file: String,
    names: Vec<String>,
    terminated_pod_gc_threshold: i32,
    node_ipam: node_ipam::Flags,
    node_lifecycle: node_lifecycle::Flags,
    cluster_signing: csr_signing::Flags,
    resource_quota: resourcequota::Flags,
    namespace: namespace::Flags,
    hpa: hpa::Flags,
    use_service_account_credentials: bool,
    serving: serving::Options,
}

fn mask_size(k: &str, v: &str) -> Result<Option<u8>, String> {
    v.parse().map(Some).map_err(|e| format!("{k}: {e}"))
}

fn flags() -> Result<Args, String> {
    let (mut kubeconfig, mut root_ca, mut names) = (None, None, None);
    let mut threshold = controllers::pod_gc::DEFAULT_THRESHOLD;
    let mut ipam = node_ipam::Flags::default();
    let mut nlc = node_lifecycle::Flags::default();
    let mut signing = csr_signing::Flags::default();
    let mut resource_quota = resourcequota::Flags::default();
    let mut namespace = namespace::Flags::default();
    let mut hpa = hpa::Flags::default();
    let mut use_sa_credentials = false;
    let mut serving = serving::Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let (k, v) = match a.split_once('=') {
            Some((k, v)) => (k.to_owned(), v.to_owned()),
            None if a == "--allocate-node-cidrs"
                || a == "--use-service-account-credentials"
                || serving::Options::is_bool_flag(&a) =>
            {
                (a, "true".to_owned())
            }
            None => (a.clone(), args.next().ok_or(format!("{a} needs a value"))?),
        };
        match k.as_str() {
            "--allocate-node-cidrs" => {
                ipam.allocate_node_cidrs = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--cluster-cidr" => ipam.cluster_cidr = v,
            "--service-cluster-ip-range" => ipam.service_cluster_ip_range = v,
            "--node-cidr-mask-size" => ipam.node_cidr_mask_size = mask_size(&k, &v)?,
            "--node-cidr-mask-size-ipv4" => ipam.node_cidr_mask_size_ipv4 = mask_size(&k, &v)?,
            "--node-cidr-mask-size-ipv6" => ipam.node_cidr_mask_size_ipv6 = mask_size(&k, &v)?,
            "--node-monitor-period" => {
                nlc.node_monitor_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--node-monitor-grace-period" => {
                nlc.node_monitor_grace_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--node-startup-grace-period" => {
                nlc.node_startup_grace_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--node-eviction-rate" => {
                nlc.node_eviction_rate = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--secondary-node-eviction-rate" => {
                nlc.secondary_node_eviction_rate = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--large-cluster-size-threshold" => {
                nlc.large_cluster_size_threshold = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--unhealthy-zone-threshold" => {
                nlc.unhealthy_zone_threshold = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--cluster-signing-cert-file" => signing.cert_file = v,
            "--cluster-signing-key-file" => signing.key_file = v,
            "--cluster-signing-duration" => {
                signing.duration =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--resource-quota-sync-period" => {
                resource_quota.sync_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--namespace-sync-period" => {
                namespace.sync_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--horizontal-pod-autoscaler-sync-period" => {
                hpa.sync_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--horizontal-pod-autoscaler-downscale-stabilization" => {
                hpa.downscale_stabilization =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--horizontal-pod-autoscaler-tolerance" => {
                hpa.tolerance = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--horizontal-pod-autoscaler-cpu-initialization-period" => {
                hpa.cpu_initialization_period =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--horizontal-pod-autoscaler-initial-readiness-delay" => {
                hpa.initial_readiness_delay =
                    node_lifecycle::parse_duration(&v).map_err(|e| format!("{k}: {e}"))?;
            }
            "--concurrent-horizontal-pod-autoscaler-syncs" => {
                hpa.concurrent_syncs = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--use-service-account-credentials" => {
                use_sa_credentials = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            "--kubeconfig" => kubeconfig = Some(v),
            "--root-ca-file" => root_ca = Some(v),
            "--controllers" => {
                names = Some(v.split(',').map(str::to_owned).collect::<Vec<_>>());
            }
            "--terminated-pod-gc-threshold" => {
                threshold = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            _ if serving.set(&k, &v)? => {}
            _ => return Err(format!("unknown flag {k}")),
        }
    }
    serving.validate()?;
    let names = names.ok_or("--controllers is required")?;
    if let Some(bad) = names
        .iter()
        .find(|n| !controllers::NAMES.contains(&n.as_str()))
    {
        return Err(format!(
            "unknown controller {bad:?}; known: {}",
            controllers::NAMES.join(",")
        ));
    }
    Ok(Args {
        kubeconfig: kubeconfig.ok_or("--kubeconfig is required")?,
        root_ca_file: root_ca.ok_or("--root-ca-file is required")?,
        names,
        terminated_pod_gc_threshold: threshold,
        node_ipam: ipam,
        node_lifecycle: nlc,
        cluster_signing: signing,
        resource_quota,
        namespace,
        hpa,
        use_service_account_credentials: use_sa_credentials,
        serving,
    })
}

// Single-threaded: controllers are I/O-bound, and every extra worker thread gets its own glibc
// malloc arena (~2 MiB resident each, measured), which dominated the idle footprint. The blocking
// pool (hostname lookups at informer start) is capped at one thread for the same reason: four
// concurrent lookups left four arenas behind.
fn runtime() -> tokio::runtime::Builder {
    let mut b = tokio::runtime::Builder::new_current_thread();
    b.enable_all().max_blocking_threads(1);
    b
}

fn main() {
    let thp = u7s_version::thp::disable();
    runtime().build().expect("tokio runtime").block_on(run(thp));
}

async fn run(thp: Result<(), std::io::Error>) {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    if let Err(e) = thp {
        tracing::warn!("prctl(PR_SET_THP_DISABLE) failed, continuing with THP enabled: {e}");
    }
    let Args {
        kubeconfig,
        root_ca_file,
        names,
        terminated_pod_gc_threshold,
        node_ipam,
        node_lifecycle,
        cluster_signing,
        resource_quota,
        namespace,
        hpa,
        use_service_account_credentials: use_sa_credentials,
        serving,
    } = flags().unwrap_or_else(|e| {
        eprintln!("u7s-kcm: {e}");
        std::process::exit(2);
    });
    let client = Arc::new(ApiClient::from(
        politeia::kubeconfig_client(&kubeconfig).unwrap_or_else(|e| {
            eprintln!("u7s-kcm: kubeconfig {kubeconfig}: {e:#}");
            std::process::exit(1);
        }),
    ));
    let clients = use_sa_credentials.then(|| {
        let token_dir = std::env::var_os("RUNTIME_DIRECTORY")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Arc::new(
            ClientFactory::new(client.clone(), &kubeconfig, &token_dir).unwrap_or_else(|e| {
                eprintln!("u7s-kcm: service account clients: {e}");
                std::process::exit(1);
            }),
        )
    });
    let informers = Arc::new(Registry::new(client.clone()));
    let ctx = Ctx {
        informers: informers.clone(),
        client,
        clients: clients.clone(),
        root_ca_file,
        terminated_pod_gc_threshold,
        node_ipam: Arc::new(node_ipam),
        node_lifecycle: Arc::new(node_lifecycle),
        cluster_signing: Arc::new(cluster_signing),
        resource_quota: Arc::new(resource_quota),
        namespace: Arc::new(namespace),
        hpa: Arc::new(hpa),
    };
    metrics::register_build_info();
    metrics::register_running_controllers(&names);
    if let Err(e) = serving::start(serving, names.clone()).await {
        tracing::error!("secure serving: {e}");
        std::process::exit(1);
    }
    let mut set = tokio::task::JoinSet::new();
    for name in names {
        let ctx = ctx.clone();
        set.spawn(async move { (name.clone(), controllers::run(&name, ctx).await) });
    }
    tokio::select! {
        Some(done) = set.join_next() => match done {
            Ok((name, Err(e))) => tracing::error!("controller {name} stopped: {e}"),
            Ok((name, Ok(()))) => tracing::error!("controller {name} returned"),
            Err(e) => tracing::error!("controller task failed: {e}"),
        },
        why = informers.wait_informer_death() => tracing::error!("{why}"),
    }
    if let Some(c) = &clients {
        c.cleanup();
    }
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    #[test]
    fn blocking_pool_is_capped_at_one_thread_to_keep_idle_memory_flat() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::Arc;
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let rt = super::runtime().build().unwrap();
        rt.block_on(async {
            let jobs: Vec<_> = (0..4)
                .map(|_| {
                    let (running, peak) = (running.clone(), peak.clone());
                    tokio::task::spawn_blocking(move || {
                        let now = running.fetch_add(1, SeqCst) + 1;
                        peak.fetch_max(now, SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        running.fetch_sub(1, SeqCst);
                    })
                })
                .collect();
            for j in jobs {
                j.await.unwrap();
            }
        });
        assert_eq!(
            peak.load(SeqCst),
            1,
            "each extra blocking thread leaves a ~2 MiB malloc arena behind"
        );
    }
}
