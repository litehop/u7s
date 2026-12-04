#![allow(dead_code)]

use u7s_kcm::{informer::decode_page, narrow::Pod, store::Store};

pub fn budget() -> usize {
    include_str!("../../../../scripts/conformance/kcm-pod-bytes.txt")
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Ten replicas per ReplicaSet (the 100-pod rig is 10 Deployments x 10 replicas); each ReplicaSet
/// has its own labels, owner and namespace, and pods spread over three nodes.
pub fn pod(i: usize) -> serde_json::Value {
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
            "volumes": [{"name": "scratch", "emptyDir": {}}],
            "tolerations": [
                {"key": "node.kubernetes.io/not-ready", "operator": "Exists",
                 "effect": "NoExecute", "tolerationSeconds": 300},
                {"key": "node.kubernetes.io/unreachable", "operator": "Exists",
                 "effect": "NoExecute", "tolerationSeconds": 300}]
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

/// A pod the Job controller tracks: Job owner, the tracking finalizer and the index annotations
/// its projection reads, on top of the ReplicaSet-shaped pod.
pub fn job_pod(i: usize) -> serde_json::Value {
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

/// `Pss_Anon` in kB from `/proc/self/smaps_rollup`; None off Linux.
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

/// Number of tests in `src` that cargo would run by default.
pub fn runnable_tests(src: &str) -> usize {
    src.split("#[test]\n")
        .skip(1)
        .filter(|rest| !rest.trim_start().starts_with("#[ignore]"))
        .count()
}

/// Decodes `pods` Pods through the informer's LIST path into a Store and returns the Pss_Anon
/// growth per pod. The JSON pages are built before the baseline is read.
pub fn pss_per_pod(pods: usize, make: fn(usize) -> serde_json::Value) -> Option<usize> {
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
