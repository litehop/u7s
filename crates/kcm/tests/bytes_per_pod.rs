//! Heap cost of one cached Pod must stay within the KCM per-pod budget
//! (scripts/conformance/kcm-pod-bytes.txt): a 10k-pod cluster multiplies any
//! regression here straight into the 1 GiB control-plane memory target.
//!
//! Runs the informer's real LIST decode path over apiserver-shaped Pod JSON
//! and counts live allocator bytes. That is an allocator count, a lower bound
//! of the Pss_Anon figure the budget derives from (no allocator slack or
//! chunk rounding). On Linux the test also reads Pss_Anon from smaps_rollup.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};
use u7s_kcm::{informer::decode_page, narrow::Pod, store::Store};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// The live-byte counter is process-wide, so measurements, fixture building included, must not overlap.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            LIVE.fetch_add(l.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size(), Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = System.realloc(p, l, n);
        if !q.is_null() {
            LIVE.fetch_sub(l.size(), Relaxed);
            LIVE.fetch_add(n, Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn budget() -> usize {
    include_str!("../../../scripts/conformance/kcm-pod-bytes.txt")
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Ten replicas per ReplicaSet (the 100-pod rig is 10 Deployments x 10 replicas); each ReplicaSet
/// has its own labels, owner and namespace, and pods spread over three nodes.
fn pod(i: usize) -> serde_json::Value {
    let set = i / 10;
    let ns = format!("bench-{}", set % 10);
    let rs = format!("web-{set}");
    serde_json::json!({
        "metadata": {
            "name": format!("{rs}-{i:05}"), "namespace": ns,
            "uid": format!("0b8e3f5a-7d1c-4c55-9b0e-{i:012}"),
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"app": rs, "pod-template-hash": format!("{:010x}", set * 7919)},
            "ownerReferences": [{
                "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": rs,
                "uid": format!("1c9e3f5a-7d1c-4c55-9b0e-{set:012}"),
                "controller": true, "blockOwnerDeletion": true
            }],
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {"f:labels": {}}}}]
        },
        "spec": {
            "nodeName": format!("bench-node-{}", i % 3),
            "containers": [
                {"name": "app", "image": "registry.k8s.io/pause:3.10",
                 "ports": [{"name": "http", "containerPort": 8080, "protocol": "TCP"}],
                 "env": [{"name": "A", "value": "1"}, {"name": "B", "value": "2"}],
                 "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}},
                {"name": "sidecar", "image": "registry.k8s.io/pause:3.10"}
            ],
            "volumes": [{"name": "scratch", "emptyDir": {}}]
        },
        "status": {
            "phase": "Running",
            "hostIP": "192.168.104.5", "hostIPs": [{"ip": "192.168.104.5"}],
            "podIP": format!("10.244.{}.{}", i / 250 % 250, i % 250 + 2),
            "podIPs": [{"ip": format!("10.244.{}.{}", i / 250 % 250, i % 250 + 2)}],
            "startTime": "2026-11-26T00:00:00Z",
            "conditions": [
                {"type": "Initialized", "status": "True", "lastTransitionTime": "2026-11-26T00:00:00Z"},
                {"type": "Ready", "status": "True", "lastTransitionTime": "2026-11-26T00:00:03Z"},
                {"type": "ContainersReady", "status": "True", "lastTransitionTime": "2026-11-26T00:00:03Z"},
                {"type": "PodScheduled", "status": "True", "lastTransitionTime": "2026-11-26T00:00:00Z"}],
            "containerStatuses": [
                {"name": "app", "ready": true, "restartCount": 0, "started": true,
                 "image": "registry.k8s.io/pause:3.10", "imageID": "sha256:0123456789abcdef",
                 "containerID": "cri-o://0123456789abcdef0123456789abcdef",
                 "state": {"running": {"startedAt": "2026-11-26T00:00:02Z"}}},
                {"name": "sidecar", "ready": true, "restartCount": 1, "started": true,
                 "image": "registry.k8s.io/pause:3.10", "imageID": "sha256:0123456789abcdef",
                 "containerID": "cri-o://fedcba9876543210fedcba9876543210",
                 "state": {"running": {"startedAt": "2026-11-26T00:00:02Z"}},
                 "lastState": {"terminated": {"exitCode": 137, "reason": "Error"}}}]
        }
    })
}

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

struct Measured {
    alloc_per_pod: usize,
    pss_per_pod: Option<usize>,
}

/// Decodes `pods` Pods through the informer's LIST path into a Store. The JSON pages are built
/// before the baseline is read, so the deltas cover decode and the cache only.
fn measure(pods: usize) -> Measured {
    measure_with(pods, pod)
}

fn measure_with(pods: usize, make: fn(usize) -> serde_json::Value) -> Measured {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let bodies: Vec<String> = (0..pods.div_ceil(500))
        .map(|page| {
            let items: Vec<_> = (page * 500..((page + 1) * 500).min(pods))
                .map(make)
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
    let (alloc0, pss0) = (LIVE.load(Relaxed), pss_anon_kb());
    let mut m: Store<Pod> = Store::new();
    for body in &bodies {
        decode_page(body, &mut m).unwrap();
    }
    assert_eq!(m.len(), pods);
    let alloc = LIVE.load(Relaxed).saturating_sub(alloc0);
    let pss_per_pod = pss0
        .zip(pss_anon_kb())
        .map(|(a, b)| b.saturating_sub(a) * 1024 / pods);
    let r = Measured {
        alloc_per_pod: alloc / pods,
        pss_per_pod,
    };
    eprintln!(
        "BYTES_PER_POD pods={pods} allocator={} pss_anon={:?} budget={}",
        r.alloc_per_pod,
        r.pss_per_pod,
        budget()
    );
    r
}

/// Allocator count: the lower bound of Pss_Anon. Where `/proc` exists, Pss_Anon per pod is
/// held to the same budget, since the budget derives from RSS.
#[test]
fn cached_pod_fits_kcm_per_pod_budget() {
    let r = measure(5000);
    assert!(
        r.alloc_per_pod < budget(),
        "{} allocator bytes/pod exceeds the {} B/pod budget",
        r.alloc_per_pod,
        budget()
    );
    if let Some(p) = r.pss_per_pod {
        assert!(
            p < budget(),
            "{p} Pss_Anon bytes/pod exceeds the {} B/pod budget",
            budget()
        );
    }
}

/// Scale points, one process each so a freed earlier run does not skew Pss_Anon; run on Linux
/// (glibc) for a Pss_Anon figure: `<test binary> --ignored --nocapture --exact scale_1000`.
#[test]
#[ignore]
fn scale_1000() {
    measure(1000);
}

#[test]
#[ignore]
fn scale_10000() {
    measure(10000);
}

/// A Deployment-created ReplicaSet as the apiserver serves it, with a realistic pod template.
fn replica_set(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("web-{i}-6f7d8c9b5"), "namespace": format!("bench-{}", i % 10),
            "uid": format!("1c9e3f5a-7d1c-4c55-9b0e-{i:012}"), "generation": 2,
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"app": format!("web-{i}"), "pod-template-hash": "6f7d8c9b5"},
            "annotations": {"deployment.kubernetes.io/desired-replicas": "10",
                "deployment.kubernetes.io/max-replicas": "13", "deployment.kubernetes.io/revision": "1"},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment",
                "name": format!("web-{i}"), "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{i:012}"),
                "controller": true, "blockOwnerDeletion": true}],
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "apps/v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {}}}]
        },
        "spec": {
            "replicas": 10, "minReadySeconds": 5,
            "selector": {"matchLabels": {"app": format!("web-{i}"), "pod-template-hash": "6f7d8c9b5"}},
            "template": {
                "metadata": {"labels": {"app": format!("web-{i}"), "pod-template-hash": "6f7d8c9b5"}},
                "spec": {"containers": [{"name": "app", "image": "registry.k8s.io/pause:3.10",
                    "ports": [{"name": "http", "containerPort": 8080, "protocol": "TCP"}],
                    "env": [{"name": "A", "value": "1"}],
                    "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}}]}}
        },
        "status": {"replicas": 10, "fullyLabeledReplicas": 10, "readyReplicas": 10,
            "availableReplicas": 10, "observedGeneration": 2}
    })
}

/// Workload objects are few (one per Deployment), but each keeps its pod template, so a cached
/// owner is far larger than a cached pod; this pins what it costs.
const MAX_BYTES_PER_REPLICA_SET: usize = 2048;

#[test]
fn cached_replicaset_stays_small_enough_that_a_hundred_of_them_are_noise() {
    use u7s_kcm::controllers::replicaset::types::ReplicaSet;
    let n = 200;
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::json!({
        "metadata": {"resourceVersion": "9999"},
        "items": (0..n).map(replica_set).collect::<Vec<_>>(),
    })
    .to_string();
    let before = LIVE.load(Relaxed);
    let mut m: Store<ReplicaSet> = Store::new();
    decode_page(&body, &mut m).unwrap();
    assert_eq!(m.len(), n);
    let per = LIVE.load(Relaxed).saturating_sub(before) / n;
    eprintln!("BYTES_PER_REPLICASET allocator={per} limit={MAX_BYTES_PER_REPLICA_SET}");
    assert!(
        per < MAX_BYTES_PER_REPLICA_SET,
        "{per} allocator bytes per ReplicaSet: the cached template grew past what 100 Deployments can afford in the 8 MiB target"
    );
}

/// A CronJob-created Job as the apiserver serves it, with a realistic pod template.
fn job(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("backup-{}", 29_000_000 + i), "namespace": format!("bench-{}", i % 10),
            "uid": format!("1c9e3f5a-7d1c-4c55-9b0e-{i:012}"), "generation": 1,
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"batch.kubernetes.io/job-name": format!("backup-{i}"), "app": "backup"},
            "annotations": {"batch.kubernetes.io/cronjob-scheduled-timestamp": "2026-11-26T00:00:00Z"},
            "ownerReferences": [{"apiVersion": "batch/v1", "kind": "CronJob",
                "name": "backup", "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{i:012}"),
                "controller": true, "blockOwnerDeletion": true}],
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "batch/v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {}}}]
        },
        "spec": {"completions": 1, "parallelism": 1, "backoffLimit": 6,
            "selector": {"matchLabels": {"batch.kubernetes.io/controller-uid": "x"}},
            "template": {"spec": {"restartPolicy": "OnFailure", "containers": [{
                "name": "app", "image": "registry.k8s.io/pause:3.10",
                "env": [{"name": "A", "value": "1"}],
                "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}}]}}},
        "status": {"startTime": "2026-11-26T00:00:01Z", "completionTime": "2026-11-26T00:00:09Z",
            "succeeded": 1, "conditions": [
                {"type": "Complete", "status": "True", "lastTransitionTime": "2026-11-26T00:00:09Z"}]}
    })
}

fn cron_job(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("backup-{i}"), "namespace": format!("bench-{}", i % 10),
            "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{i:012}"), "generation": 1,
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "managedFields": [{"manager": "kubectl", "operation": "Update",
                "apiVersion": "batch/v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:spec": {}}}]
        },
        "spec": {"schedule": "*/5 * * * *", "timeZone": "America/New_York",
            "concurrencyPolicy": "Forbid", "successfulJobsHistoryLimit": 3,
            "failedJobsHistoryLimit": 1,
            "jobTemplate": {"metadata": {"labels": {"app": "backup"}},
                "spec": {"backoffLimit": 6, "template": {"spec": {
                    "restartPolicy": "OnFailure", "containers": [{
                        "name": "app", "image": "registry.k8s.io/pause:3.10",
                        "env": [{"name": "A", "value": "1"}],
                        "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}}]}}}}},
        "status": {"lastScheduleTime": "2026-11-26T00:00:00Z", "lastSuccessfulTime": "2026-11-26T00:00:09Z",
            "active": [{"kind": "Job", "namespace": "bench-0", "name": "backup-1", "uid": "u",
                "apiVersion": "batch/v1", "resourceVersion": "1"}]}
    })
}

fn bytes_per_object<T: u7s_kcm::informer::Object>(
    n: usize,
    make: fn(usize) -> serde_json::Value,
) -> usize {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let body = serde_json::json!({
        "metadata": {"resourceVersion": "9999"},
        "items": (0..n).map(make).collect::<Vec<_>>(),
    })
    .to_string();
    let before = LIVE.load(Relaxed);
    let mut m: Store<T> = Store::new();
    decode_page(&body, &mut m).unwrap();
    assert_eq!(m.len(), n);
    LIVE.load(Relaxed).saturating_sub(before) / n
}

/// Every Job in the cluster is cached (as upstream does), so the controller keeps only ownership,
/// completion and timing, never the pod template.
const MAX_BYTES_PER_JOB: usize = 640;
const MAX_BYTES_PER_CRON_JOB: usize = 2048;

#[test]
fn cached_job_drops_its_pod_template() {
    use u7s_kcm::narrow::Job;
    let per = bytes_per_object::<Job>(500, job);
    eprintln!("BYTES_PER_JOB allocator={per} limit={MAX_BYTES_PER_JOB}");
    assert!(
        per < MAX_BYTES_PER_JOB,
        "{per} allocator bytes per cached Job: a cluster with thousands of finished Jobs pays this for each"
    );
}

#[test]
fn cached_cron_job_stays_small_enough_that_a_hundred_of_them_are_noise() {
    use u7s_kcm::controllers::cronjob::types::CronJob;
    let per = bytes_per_object::<CronJob>(200, cron_job);
    eprintln!("BYTES_PER_CRONJOB allocator={per} limit={MAX_BYTES_PER_CRON_JOB}");
    assert!(
        per < MAX_BYTES_PER_CRON_JOB,
        "{per} allocator bytes per CronJob: the cached template grew past what 100 CronJobs can afford in the 8 MiB target"
    );
}

/// A DaemonSet (flannel-sized template) and the ControllerRevision recording it.
fn daemon_set_template() -> serde_json::Value {
    serde_json::json!({
        "metadata": {"labels": {"app": "agent"}},
        "spec": {"hostNetwork": true,
            "tolerations": [{"operator": "Exists", "effect": "NoSchedule"}],
            "containers": [{"name": "agent", "image": "registry.k8s.io/pause:3.10",
                "args": ["--ip-masq", "--kube-subnet-mgr"],
                "env": [{"name": "A", "value": "1"}],
                "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}}]}
    })
}

fn daemon_set(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("agent-{i}"), "namespace": format!("bench-{}", i % 10),
            "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{i:012}"), "generation": 2,
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "annotations": {"deprecated.daemonset.template.generation": "2"},
            "managedFields": [{"manager": "kubectl", "operation": "Update",
                "apiVersion": "apps/v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:spec": {}}}]
        },
        "spec": {"minReadySeconds": 5, "revisionHistoryLimit": 10,
            "selector": {"matchLabels": {"app": "agent"}},
            "updateStrategy": {"type": "RollingUpdate",
                "rollingUpdate": {"maxUnavailable": 1, "maxSurge": 0}},
            "template": daemon_set_template()},
        "status": {"currentNumberScheduled": 3, "numberMisscheduled": 0, "desiredNumberScheduled": 3,
            "numberReady": 3, "observedGeneration": 2, "updatedNumberScheduled": 3,
            "numberAvailable": 3}
    })
}

fn controller_revision(i: usize) -> serde_json::Value {
    let mut template = daemon_set_template();
    template["$patch"] = serde_json::json!("replace");
    serde_json::json!({
        "metadata": {
            "name": format!("agent-{i}-6f7d8c9b5"), "namespace": format!("bench-{}", i % 10),
            "uid": format!("3e9e3f5a-7d1c-4c55-9b0e-{i:012}"),
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"app": "agent", "controller-revision-hash": "6f7d8c9b5"},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "DaemonSet",
                "name": format!("agent-{i}"), "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{i:012}"),
                "controller": true, "blockOwnerDeletion": true}],
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "apps/v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {}}}]
        },
        "data": {"spec": {"template": template}},
        "revision": 1
    })
}

/// Each DaemonSet keeps its template, and so does each of its (up to 11) revisions, canonicalised
/// and without the wrapper around it.
const MAX_BYTES_PER_DAEMON_SET: usize = 2048;
const MAX_BYTES_PER_CONTROLLER_REVISION: usize = 1536;

#[test]
fn cached_daemon_set_stays_small_enough_that_a_hundred_of_them_are_noise() {
    use u7s_kcm::controllers::daemonset::types::DaemonSet;
    let per = bytes_per_object::<DaemonSet>(200, daemon_set);
    eprintln!("BYTES_PER_DAEMONSET allocator={per} limit={MAX_BYTES_PER_DAEMON_SET}");
    assert!(
        per < MAX_BYTES_PER_DAEMON_SET,
        "{per} allocator bytes per DaemonSet: the cached template grew past what 100 DaemonSets can afford in the 8 MiB target"
    );
}

#[test]
fn cached_controller_revision_keeps_only_the_canonical_template() {
    use u7s_kcm::controllers::daemonset::types::ControllerRevision;
    let per = bytes_per_object::<ControllerRevision>(1000, controller_revision);
    eprintln!(
        "BYTES_PER_CONTROLLERREVISION allocator={per} limit={MAX_BYTES_PER_CONTROLLER_REVISION}"
    );
    assert!(
        per < MAX_BYTES_PER_CONTROLLER_REVISION,
        "{per} allocator bytes per ControllerRevision: every DaemonSet keeps up to 11 of them"
    );
}

/// A pod the Job controller tracks: Job owner, the tracking finalizer and the index annotations
/// its projection reads, on top of the ReplicaSet-shaped pod.
fn job_pod(i: usize) -> serde_json::Value {
    let mut p = pod(i);
    let job = format!("batch-{}", i / 10);
    p["metadata"]["ownerReferences"][0] = serde_json::json!({
        "apiVersion": "batch/v1", "kind": "Job", "name": job,
        "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{:012}", i / 10),
        "controller": true, "blockOwnerDeletion": true});
    p["metadata"]["finalizers"] = serde_json::json!(["batch.kubernetes.io/job-tracking"]);
    p["metadata"]["annotations"] = serde_json::json!({
        "batch.kubernetes.io/job-completion-index": (i % 10).to_string(),
        "batch.kubernetes.io/job-index-failure-count": "2",
        "batch.kubernetes.io/job-index-ignored-failure-count": "1"});
    p["metadata"]["labels"]["batch.kubernetes.io/job-name"] = job.into();
    p
}

#[test]
fn cached_job_pod_fits_kcm_per_pod_budget() {
    let r = measure_with(5000, job_pod);
    assert!(
        r.alloc_per_pod < budget(),
        "{} allocator bytes/job-pod exceeds the {} B/pod budget: tracking metadata must stay packed",
        r.alloc_per_pod,
        budget()
    );
    if let Some(p) = r.pss_per_pod {
        assert!(
            p < budget(),
            "{p} Pss_Anon bytes/job-pod exceeds the {} B/pod budget",
            budget()
        );
    }
}

#[test]
#[ignore]
fn scale_1000_job_pods() {
    measure_with(1000, job_pod);
}

#[test]
#[ignore]
fn scale_10000_job_pods() {
    measure_with(10000, job_pod);
}
