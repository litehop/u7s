//! Process-wide `Pss_Anon` per cached Job-tracked Pod must stay within the same KCM per-pod
//! budget as ReplicaSet pods. The allocator-level Job-pod check in `bytes_per_pod` is a lower
//! bound of Pss_Anon and cannot see allocator slack.
//!
//! One runnable test per binary, for the reason given in `pod_pss_budget`. Off Linux there is no
//! smaps_rollup and the test is a no-op.

mod pod_fixture;
use pod_fixture::{budget, job_pod, pss_per_pod, runnable_tests};

#[test]
fn cached_job_pod_pss_anon_fits_kcm_per_pod_budget() {
    assert_eq!(
        runnable_tests(include_str!("pod_pss_budget_job.rs")),
        1,
        "a second runnable test in this binary allocates concurrently with the Pss_Anon \
         measurement and makes the budget check flaky; put it in another test binary"
    );
    if let Some(p) = pss_per_pod(5000, job_pod) {
        assert!(
            p < budget(),
            "{p} Pss_Anon bytes/job-pod exceeds the {} B/pod budget: Job tracking metadata must \
             stay packed",
            budget()
        );
    }
}
