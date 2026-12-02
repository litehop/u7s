//! Process-wide `Pss_Anon` per cached Pod must stay within the KCM per-pod budget
//! (scripts/conformance/kcm-pod-bytes.txt), which derives from RSS.
//!
//! Pss_Anon is process-wide, so any concurrently allocating test in the same process would add to
//! the delta and fail the budget at random (headroom is under 1 MB over 5000 pods). This binary
//! therefore holds exactly one runnable test; cargo runs each test binary as its own process.
//! Allocator-level checks live in `bytes_per_pod`. Off Linux there is no smaps_rollup and the
//! test is a no-op.

use u7s_kcm::{informer::decode_page, narrow::Pod, store::Store};

mod pod_fixture;
use pod_fixture::{budget, pod};

/// `Pss_Anon` in kB from `/proc/self/smaps_rollup`; None off Linux.
fn pss_anon_kb() -> Option<usize> {
    let s = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    s.lines()
        .find_map(|l| l.strip_prefix("Pss_Anon:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()
}

/// Number of tests in `src` that cargo would run by default.
fn runnable_tests(src: &str) -> usize {
    src.split("#[test]\n")
        .skip(1)
        .filter(|rest| !rest.trim_start().starts_with("#[ignore]"))
        .count()
}

/// Decodes `pods` Pods through the informer's LIST path into a Store and returns the Pss_Anon
/// growth per pod. The JSON pages are built before the baseline is read.
fn pss_per_pod(pods: usize) -> Option<usize> {
    let bodies: Vec<String> = (0..pods.div_ceil(500))
        .map(|page| {
            let items: Vec<_> = (page * 500..((page + 1) * 500).min(pods))
                .map(pod)
                .collect();
            serde_json::json!({"metadata": {"resourceVersion": "9999"}, "items": items}).to_string()
        })
        .collect();
    // Fixture garbage would otherwise be reused by the decode and hide its Pss_Anon cost.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        unsafe { malloc_trim(0) };
    }
    let before = pss_anon_kb();
    let mut m: Store<Pod> = Store::new();
    for body in &bodies {
        decode_page(body, &mut m).unwrap();
    }
    assert_eq!(m.len(), pods);
    let per_pod = before
        .zip(pss_anon_kb())
        .map(|(a, b)| b.saturating_sub(a) * 1024 / pods);
    eprintln!(
        "BYTES_PER_POD pods={pods} pss_anon={per_pod:?} budget={}",
        budget()
    );
    per_pod
}

#[test]
fn cached_pod_pss_anon_fits_kcm_per_pod_budget() {
    assert_eq!(
        runnable_tests(include_str!("pod_pss_budget.rs")),
        1,
        "a second runnable test in this binary allocates concurrently with the Pss_Anon \
         measurement and makes the budget check flaky; put it in another test binary"
    );
    if let Some(p) = pss_per_pod(5000) {
        assert!(
            p < budget(),
            "{p} Pss_Anon bytes/pod exceeds the {} B/pod budget",
            budget()
        );
    }
}

/// Scale points, one process each so a freed earlier run does not skew Pss_Anon; run on Linux
/// (glibc): `<test binary> --ignored --nocapture --exact scale_1000`.
#[test]
#[ignore]
fn scale_1000() {
    pss_per_pod(1000);
}

#[test]
#[ignore]
fn scale_10000() {
    pss_per_pod(10000);
}
