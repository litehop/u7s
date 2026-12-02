//! Measurement harness, not a regression test: fixed `Pss_Anon` cost of N idle list+watch
//! informers on one registry, against a live apiserver. Needs Linux (smaps_rollup); on the rig it
//! was driven by `measure` called from a temporary hook in the KCM binary, so the number is the
//! same process the controllers run in.
//!
//! `U7S_KUBECONFIG` names the kubeconfig and `U7S_WATCH_PATHS` a file of list paths, one per line
//! (reused cyclically when shorter than the largest step). A selector matching nothing is added to every path, so
//! the cost is the watch itself, not cached objects. `U7S_WATCH_STEPS` is a comma list of informer counts,
//! default `0,1,12,70`; counts are cumulative within one process.

use politeia::HyperApiClient;
use std::{sync::Arc, time::Duration};
use u7s_kcm::{informer::Config, narrow::NarrowCm, registry::Registry};

pub fn pss_anon_kb() -> Option<usize> {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("Pss_Anon:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()
}

/// Spawns informers up to each step in turn, lets the process settle, and returns
/// `(informers, Pss_Anon kB)` per step.
pub async fn measure(
    client: Arc<HyperApiClient>,
    paths: &[String],
    steps: &[usize],
    settle: Duration,
) -> Vec<(usize, usize)> {
    let registry = Registry::new(client);
    let mut held = Vec::new();
    let mut out = Vec::new();
    for &n in steps {
        while held.len() < n {
            let i = held.len();
            let mut cfg = Config::new(paths[i % paths.len()].clone());
            cfg.field_selector = Some(format!("metadata.name=u7s-idle-probe-{i}"));
            let inf = registry.informer::<NarrowCm>(cfg);
            held.push(inf);
        }
        for inf in &held {
            inf.wait_synced().await;
        }
        tokio::time::sleep(settle).await;
        out.push((n, pss_anon_kb().unwrap_or(0)));
    }
    out
}

#[test]
#[ignore = "needs a live apiserver and a Linux host; see the module doc"]
fn idle_watch_cost() {
    let (Ok(kubeconfig), Ok(paths)) = (
        std::env::var("U7S_KUBECONFIG"),
        std::env::var("U7S_WATCH_PATHS"),
    ) else {
        return;
    };
    let paths: Vec<String> = std::fs::read_to_string(paths)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let steps: Vec<usize> = std::env::var("U7S_WATCH_STEPS")
        .unwrap_or_else(|_| "0,1,12,70".into())
        .split(',')
        .map(|s| s.parse().unwrap())
        .collect();
    let client = Arc::new(politeia::kubeconfig_client(&kubeconfig).unwrap());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    for (n, kb) in rt.block_on(measure(client, &paths, &steps, Duration::from_secs(15))) {
        eprintln!("IDLE_WATCH informers={n} pss_anon_kb={kb}");
    }
}
