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
