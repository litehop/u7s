//! Heap cost of one cached Pod must stay within the KCM per-pod budget
//! (scripts/conformance/kcm-pod-bytes.txt): a 10k-pod cluster multiplies any
//! regression here straight into the 1 GiB control-plane memory target.
//!
//! Runs the informer's real LIST decode path over apiserver-shaped Pod JSON
//! and counts live allocator bytes. That is an allocator count, a lower bound
//! of the Pss_Anon figure the budget derives from (no allocator slack or
//! chunk rounding). Pss_Anon itself is read in `pod_pss_budget`, a separate process.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};
use u7s_kcm::{informer::decode_page, narrow::Pod, store::Store};

mod pod_fixture;
use pod_fixture::{budget, pod};

struct Counting;
thread_local! {
    /// Net bytes allocated by the current thread. Per-thread so concurrent tests cannot leak into a
    /// window; every measured path (`decode_page`, `Store`) is synchronous on the calling thread.
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

fn live() -> isize {
    LIVE.with(Cell::get)
}

fn add_live(d: isize) {
    LIVE.with(|c| c.set(c.get() + d));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            add_live(l.size() as isize);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        add_live(-(l.size() as isize));
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let q = System.realloc(p, l, n);
        if !q.is_null() {
            add_live(n as isize - l.size() as isize);
        }
        q
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Decodes `pods` Pods through the informer's LIST path into a Store. The JSON pages are built
/// before the baseline is read, so the delta covers decode and the cache only.
fn bytes_per_pod(pods: usize, make: fn(usize) -> serde_json::Value) -> usize {
    let bodies: Vec<String> = (0..pods.div_ceil(500))
        .map(|page| {
            let items: Vec<_> = (page * 500..((page + 1) * 500).min(pods))
                .map(make)
                .collect();
            serde_json::json!({"metadata": {"resourceVersion": "9999"}, "items": items}).to_string()
        })
        .collect();
    let alloc0 = live();
    let mut m: Store<Pod> = Store::new();
    for body in &bodies {
        decode_page(body, &mut m).unwrap();
    }
    assert_eq!(m.len(), pods);
    (live() - alloc0).max(0) as usize / pods
}

/// Allocator count: the lower bound of Pss_Anon, which `pod_pss_budget` holds to the same budget.
#[test]
fn cached_pod_fits_kcm_per_pod_budget() {
    let per_pod = bytes_per_pod(5000, pod);
    eprintln!("BYTES_PER_POD allocator={per_pod} budget={}", budget());
    assert!(
        per_pod < budget(),
        "{per_pod} allocator bytes/pod exceeds the {} B/pod budget",
        budget()
    );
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
    let body = serde_json::json!({
        "metadata": {"resourceVersion": "9999"},
        "items": (0..n).map(replica_set).collect::<Vec<_>>(),
    })
    .to_string();
    let before = live();
    let mut m: Store<ReplicaSet> = Store::new();
    decode_page(&body, &mut m).unwrap();
    assert_eq!(m.len(), n);
    let per = (live() - before).max(0) as usize / n;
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
    let body = serde_json::json!({
        "metadata": {"resourceVersion": "9999"},
        "items": (0..n).map(make).collect::<Vec<_>>(),
    })
    .to_string();
    let before = live();
    let mut m: Store<T> = Store::new();
    decode_page(&body, &mut m).unwrap();
    assert_eq!(m.len(), n);
    (live() - before).max(0) as usize / n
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

fn stateful_set(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("db-{i}"), "namespace": format!("bench-{}", i % 10),
            "uid": format!("4f9e3f5a-7d1c-4c55-9b0e-{i:012}"), "generation": 2,
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "managedFields": [{"manager": "kubectl", "operation": "Update",
                "apiVersion": "apps/v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:spec": {}}}]
        },
        "spec": {"replicas": 3, "serviceName": "db", "minReadySeconds": 5,
            "revisionHistoryLimit": 10, "podManagementPolicy": "OrderedReady",
            "selector": {"matchLabels": {"app": "agent"}},
            "updateStrategy": {"type": "RollingUpdate",
                "rollingUpdate": {"partition": 0, "maxUnavailable": 1}},
            "persistentVolumeClaimRetentionPolicy": {"whenScaled": "Retain", "whenDeleted": "Retain"},
            "volumeClaimTemplates": [{"metadata": {"name": "data"},
                "spec": {"accessModes": ["ReadWriteOnce"],
                    "resources": {"requests": {"storage": "1Gi"}}}}],
            "template": daemon_set_template()},
        "status": {"replicas": 3, "readyReplicas": 3, "currentReplicas": 3, "updatedReplicas": 3,
            "availableReplicas": 3, "observedGeneration": 2,
            "currentRevision": "db-6f7d8c9b5", "updateRevision": "db-6f7d8c9b5"}
    })
}

/// Each StatefulSet keeps its template and claim templates as JSON text, not parsed values (a parsed
/// claim template alone cost about 3.5 kB), so it sits at a DaemonSet's size.
const MAX_BYTES_PER_STATEFUL_SET: usize = 2048;

#[test]
fn cached_stateful_set_stays_small_enough_that_a_hundred_of_them_are_noise() {
    use u7s_kcm::controllers::statefulset::types::StatefulSet;
    let per = bytes_per_object::<StatefulSet>(200, stateful_set);
    eprintln!("BYTES_PER_STATEFULSET allocator={per} limit={MAX_BYTES_PER_STATEFUL_SET}");
    assert!(
        per < MAX_BYTES_PER_STATEFUL_SET,
        "{per} allocator bytes per StatefulSet: the cached template grew past what 100 StatefulSets can afford in the 8 MiB target"
    );
}

/// A claim as the apiserver serves it: most of the object (spec, status, managedFields, the
/// selector labels) is dropped at decode, leaving name, namespace, version, deletion mark and
/// owner references.
fn pvc(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("data-db-{i}"), "namespace": format!("bench-{}", i % 10),
            "uid": format!("7a1e3f5a-7d1c-4c55-9b0e-{i:012}"),
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"app": "agent"},
            "finalizers": ["kubernetes.io/pvc-protection"],
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "StatefulSet",
                "name": format!("db-{}", i / 3),
                "uid": format!("4f9e3f5a-7d1c-4c55-9b0e-{:012}", i / 3),
                "controller": true, "blockOwnerDeletion": true}],
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "v1", "fieldsType": "FieldsV1",
                "fieldsV1": {"f:metadata": {"f:labels": {}, "f:ownerReferences": {}}}}]
        },
        "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}},
            "storageClassName": "standard", "volumeMode": "Filesystem",
            "volumeName": format!("pvc-{i:08}")},
        "status": {"phase": "Bound", "accessModes": ["ReadWriteOnce"],
            "capacity": {"storage": "1Gi"}}
    })
}

const MAX_BYTES_PER_PVC: usize = 768;

#[test]
fn cached_pvc_keeps_only_what_statefulset_ownership_decisions_read() {
    use u7s_kcm::narrow::Pvc;
    let per = bytes_per_object::<Pvc>(1000, pvc);
    eprintln!("BYTES_PER_PVC allocator={per} limit={MAX_BYTES_PER_PVC}");
    assert!(
        per < MAX_BYTES_PER_PVC,
        "{per} allocator bytes per PersistentVolumeClaim: a cluster has one per StatefulSet pod per claim template, so the cache grows with every replica"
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
    let per_pod = bytes_per_pod(5000, job_pod);
    assert!(
        per_pod < budget(),
        "{per_pod} allocator bytes/job-pod exceeds the {} B/pod budget: tracking metadata must stay packed",
        budget()
    );
}

/// Tests run in parallel; a sibling's allocations inside a measurement window would inflate
/// bytes-per-object and fail the budget at random.
#[test]
fn allocations_on_other_threads_do_not_leak_into_a_measurement_window() {
    let (started, resume) = (std::sync::Barrier::new(2), std::sync::Barrier::new(2));
    std::thread::scope(|s| {
        s.spawn(|| {
            started.wait();
            let big = vec![1u8; 8 << 20];
            resume.wait();
            std::hint::black_box(&big);
            resume.wait();
        });
        let before = live();
        let mine = std::hint::black_box(vec![1u8; 1000]);
        started.wait();
        resume.wait();
        let delta = live() - before;
        resume.wait();
        assert!(
            (mine.capacity() as isize..1 << 20).contains(&delta),
            "{delta} bytes counted: another thread's 8 MiB allocation leaked into this thread's window"
        );
    });
}
