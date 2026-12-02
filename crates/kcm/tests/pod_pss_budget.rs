//! Process-wide `Pss_Anon` per cached Pod must stay within the KCM per-pod budget
//! (scripts/conformance/kcm-pod-bytes.txt), which derives from RSS.
//!
//! Pss_Anon is process-wide, so any concurrently allocating test in the same process would add to
//! the delta and fail the budget at random (headroom is under 1 MB over 5000 pods). This binary
//! therefore holds exactly one runnable test; cargo runs each test binary as its own process.
//! Allocator-level checks live in `bytes_per_pod`; Job pods are measured in `pod_pss_budget_job`.
//! Off Linux there is no smaps_rollup and the test is a no-op.

mod pod_fixture;
use pod_fixture::{budget, pod, pss_per_pod, runnable_tests};

#[test]
fn cached_pod_pss_anon_fits_kcm_per_pod_budget() {
    assert_eq!(
        runnable_tests(include_str!("pod_pss_budget.rs")),
        1,
        "a second runnable test in this binary allocates concurrently with the Pss_Anon \
         measurement and makes the budget check flaky; put it in another test binary"
    );
    if let Some(p) = pss_per_pod(5000, pod) {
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
    pss_per_pod(1000, pod);
}

#[test]
#[ignore]
fn scale_10000() {
    pss_per_pod(10000, pod);
}
