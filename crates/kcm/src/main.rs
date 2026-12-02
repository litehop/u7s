//! u7s-kcm --kubeconfig <path> --root-ca-file <path> --controllers <name>[,<name>...]
//!         [--terminated-pod-gc-threshold <n>] [node flags: see `flags::NodeFlags`]
//!
//! Runs the named controllers; any controller failing ends the process so the
//! supervisor restarts it. Names are upstream KCM controller names.

use std::sync::Arc;
use u7s_kcm::{
    controllers::{self, Ctx},
    flags::NodeFlags,
    registry::Registry,
};

fn flags() -> Result<(String, String, Vec<String>, i32, NodeFlags), String> {
    let (mut kubeconfig, mut root_ca, mut names) = (None, None, None);
    let mut threshold = controllers::pod_gc::DEFAULT_THRESHOLD;
    let mut node = NodeFlags::default();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let (k, v) = match a.split_once('=') {
            Some((k, v)) => (k.to_owned(), v.to_owned()),
            None if NodeFlags::is_bool(&a) => (a, "true".to_owned()),
            None => (a.clone(), args.next().ok_or(format!("{a} needs a value"))?),
        };
        if node.set(&k, &v)? {
            continue;
        }
        match k.as_str() {
            "--kubeconfig" => kubeconfig = Some(v),
            "--root-ca-file" => root_ca = Some(v),
            "--controllers" => {
                names = Some(v.split(',').map(str::to_owned).collect::<Vec<_>>());
            }
            "--terminated-pod-gc-threshold" => {
                threshold = v.parse().map_err(|e| format!("{k}: {e}"))?;
            }
            _ => return Err(format!("unknown flag {k}")),
        }
    }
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
    node.validate()?;
    Ok((
        kubeconfig.ok_or("--kubeconfig is required")?,
        root_ca.ok_or("--root-ca-file is required")?,
        names,
        threshold,
        node,
    ))
}

// Single-threaded: controllers are I/O-bound, and every extra worker thread gets its own glibc
// malloc arena (~2 MiB resident each, measured), which dominated the idle footprint. The blocking
// pool (hostname lookups at informer start) is capped at one thread for the same reason: four
// concurrent lookups left four arenas behind.
fn main() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("tokio runtime")
        .block_on(run());
}

async fn run() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let (kubeconfig, root_ca_file, names, terminated_pod_gc_threshold, node) = flags()
        .unwrap_or_else(|e| {
            eprintln!("u7s-kcm: {e}");
            std::process::exit(2);
        });
    let client = Arc::new(
        politeia::kubeconfig_client(&kubeconfig).unwrap_or_else(|e| {
            eprintln!("u7s-kcm: kubeconfig {kubeconfig}: {e:#}");
            std::process::exit(1);
        }),
    );
    let ctx = Ctx {
        informers: Arc::new(Registry::new(client.clone())),
        client,
        root_ca_file,
        terminated_pod_gc_threshold,
        node,
    };
    let mut set = tokio::task::JoinSet::new();
    for name in names {
        let ctx = ctx.clone();
        set.spawn(async move { (name.clone(), controllers::run(&name, ctx).await) });
    }
    if let Some(done) = set.join_next().await {
        match done {
            Ok((name, Err(e))) => tracing::error!("controller {name} stopped: {e}"),
            Ok((name, Ok(()))) => tracing::error!("controller {name} returned"),
            Err(e) => tracing::error!("controller task failed: {e}"),
        }
    }
    std::process::exit(1);
}
