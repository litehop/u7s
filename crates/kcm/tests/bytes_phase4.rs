//! Heap cost of one cached Node and one cached Namespace. A conformance run creates hundreds of
//! namespaces and a cluster has a Node per machine, so a projection that quietly keeps
//! `managedFields`, images or annotations multiplies straight into the 8 MiB Pss_Anon target.
//!
//! Same method as `bytes_per_pod`: the informer's real LIST decode over apiserver-shaped JSON,
//! counting live allocator bytes on the calling thread.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};
use u7s_kcm::{
    informer::{decode_page, Object},
    narrow::{NarrowNs, Node},
    store::Store,
};

struct Counting;
thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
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

fn bytes_per_object<T: Object>(n: usize, make: fn(usize) -> serde_json::Value) -> usize {
    let body = serde_json::json!({
        "metadata": {"resourceVersion": "9999"},
        "items": (0..n).map(make).collect::<Vec<_>>(),
    })
    .to_string();
    let before = LIVE.with(Cell::get);
    let mut m: Store<T> = Store::new();
    decode_page(&body, &mut m).unwrap();
    assert_eq!(m.len(), n);
    (LIVE.with(Cell::get) - before).max(0) as usize / n
}

fn condition(t: &str, status: &str, reason: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"type": t, "status": status, "reason": reason, "message": message,
        "lastHeartbeatTime": "2026-12-02T00:00:00Z", "lastTransitionTime": "2026-12-01T12:00:00Z"})
}

/// A kubelet-registered Node as the apiserver serves it: images, addresses and managedFields are
/// what the projection must not keep.
fn node(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("node-{i}"), "uid": format!("1c9e3f5a-7d1c-4c55-9b0e-{i:012}"),
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"kubernetes.io/hostname": format!("node-{i}"), "kubernetes.io/os": "linux",
                "kubernetes.io/arch": "arm64", "topology.kubernetes.io/zone": "z1",
                "topology.kubernetes.io/region": "r1", "node.kubernetes.io/instance-type": "lima"},
            "annotations": {"node.alpha.kubernetes.io/ttl": "0",
                "volumes.kubernetes.io/controller-managed-attach-detach": "true"},
            "managedFields": [{"manager": "kubelet", "operation": "Update", "apiVersion": "v1",
                "fieldsType": "FieldsV1", "fieldsV1": {"f:status": {"f:images": {}}}}]
        },
        "spec": {"podCIDR": "10.244.1.0/24", "podCIDRs": ["10.244.1.0/24", "fd00:244:0:1::/64"],
            "unschedulable": false,
            "taints": [{"key": "node.kubernetes.io/not-ready", "effect": "NoSchedule"}]},
        "status": {
            "conditions": [
                condition("MemoryPressure", "False", "KubeletHasSufficientMemory", "kubelet has sufficient memory available"),
                condition("DiskPressure", "False", "KubeletHasNoDiskPressure", "kubelet has no disk pressure"),
                condition("PIDPressure", "False", "KubeletHasSufficientPID", "kubelet has sufficient PID available"),
                condition("Ready", "True", "KubeletReady", "kubelet is posting ready status")],
            "addresses": [{"type": "InternalIP", "address": "192.168.104.5"}, {"type": "Hostname", "address": format!("node-{i}")}],
            "capacity": {"cpu": "8", "memory": "8000000Ki", "pods": "110"},
            "images": (0..30).map(|k| serde_json::json!({
                "names": [format!("registry.k8s.io/img-{k}@sha256:{k:064}"), format!("registry.k8s.io/img-{k}:v1")],
                "sizeBytes": 1234567})).collect::<Vec<_>>(),
            "nodeInfo": {"kubeletVersion": "v1.37.3", "osImage": "Ubuntu", "architecture": "arm64"}
        }
    })
}

fn namespace(i: usize) -> serde_json::Value {
    serde_json::json!({
        "metadata": {
            "name": format!("e2e-tests-{i}"), "uid": format!("2d9e3f5a-7d1c-4c55-9b0e-{i:012}"),
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "deletionTimestamp": "2026-12-02T00:00:00Z",
            "labels": {"kubernetes.io/metadata.name": format!("e2e-tests-{i}"),
                "pod-security.kubernetes.io/enforce": "baseline", "e2e-framework": "dns"},
            "annotations": {"openshift.io/description": "x".repeat(200)},
            "managedFields": [{"manager": "e2e.test", "operation": "Update", "apiVersion": "v1",
                "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {"f:labels": {}}}}]
        },
        "spec": {"finalizers": ["kubernetes", "example.com/hold"]},
        "status": {"phase": "Terminating", "conditions": [
            condition("NamespaceDeletionDiscoveryFailure", "False", "ResourcesDiscovered", "All resources successfully discovered"),
            condition("NamespaceDeletionContentFailure", "False", "ContentDeleted", "All content successfully deleted, may be waiting on finalization"),
            condition("NamespaceContentRemaining", "True", "SomeResourcesRemain", "Some resources are remaining: pods. has 2 resource instances"),
            condition("NamespaceFinalizersRemaining", "True", "SomeFinalizersRemain", "Some content in the namespace has finalizers remaining: example.com/hold in 1 resource instances")]}
    })
}

/// A cluster has one Node per machine, so only a pathological projection matters; the limit
/// catches an accidental copy of `status.images` (about 30 kB per node here).
const MAX_BYTES_PER_NODE: usize = 2560;

#[test]
fn cached_node_does_not_keep_images_or_managed_fields() {
    let per = bytes_per_object::<Node>(50, node);
    eprintln!("BYTES_PER_NODE allocator={per} limit={MAX_BYTES_PER_NODE}");
    assert!(
        per < MAX_BYTES_PER_NODE,
        "{per} allocator bytes per Node: the projection kept something a controller does not read, and every node pays it"
    );
}

/// Conformance creates and deletes hundreds of namespaces; each cached one carries its
/// condition set, which the namespace controller diffs on every sync.
const MAX_BYTES_PER_NAMESPACE: usize = 1280;

#[test]
fn cached_namespace_with_a_full_condition_set_stays_small() {
    let per = bytes_per_object::<NarrowNs>(200, namespace);
    eprintln!("BYTES_PER_NAMESPACE allocator={per} limit={MAX_BYTES_PER_NAMESPACE}");
    assert!(
        per < MAX_BYTES_PER_NAMESPACE,
        "{per} allocator bytes per Namespace: a few hundred namespaces must stay noise against the 8 MiB target"
    );
}

mod gc {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::Arc;
    use u7s_kcm::controllers::garbage_collector::{
        discovery::Resource,
        graph::{GcObject, Graph},
    };

    fn kind(group: &str, resource: &str, kind: &str) -> Arc<Resource> {
        let (base, api_version) = match group {
            "" => ("/api/v1".to_owned(), "v1".to_owned()),
            g => (format!("/apis/{g}/v1"), format!("{g}/v1")),
        };
        Arc::new(Resource {
            base,
            resource: resource.into(),
            api_version,
            kind: kind.into(),
            namespaced: true,
            verbs: vec![],
        })
    }

    /// A metadata-only item as the apiserver serves it, `managedFields` included.
    fn item(uid: &str, ns: &str, name: &str, owner: Option<(&str, &str, &str, &str)>) -> Value {
        let mut m = json!({
            "name": name, "uid": uid, "namespace": ns, "resourceVersion": "123456",
            "creationTimestamp": "2026-12-01T00:00:00Z",
            "labels": {"app": "web", "pod-template-hash": "6f7d8c9b5"},
            "annotations": {"deployment.kubernetes.io/revision": "1"},
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "v1", "fieldsType": "FieldsV1",
                "fieldsV1": {"f:metadata": {"f:ownerReferences": {}}}}]
        });
        if let Some((api, k, n, u)) = owner {
            m["ownerReferences"] = json!([{"apiVersion": api, "kind": k, "name": n, "uid": u,
                "controller": true, "blockOwnerDeletion": true}]);
        }
        json!({"metadata": m})
    }

    /// Allocator bytes one informer cache entry plus its graph node cost per object, for a
    /// cluster of `pods` pods (10 per ReplicaSet and Deployment, over 10 namespaces) plus 270
    /// fixed objects of a fresh cluster.
    pub fn bytes_per_object(pods: usize) -> (usize, usize) {
        let ns = |i: usize| format!("bench-{}", i % 10);
        let (mut deployments, mut replicasets, mut pod_items, mut config_maps) =
            (vec![], vec![], vec![], vec![]);
        for d in 0..pods / 10 {
            let rs_name = format!("web-{d}-6f7d8c9b5");
            let d_uid = format!("1000-{d:08}-0000-0000-000000000000");
            let rs_uid = format!("2000-{d:08}-0000-0000-000000000000");
            let d_name = format!("web-{d}");
            deployments.push(item(&d_uid, &ns(d), &d_name, None));
            replicasets.push(item(
                &rs_uid,
                &ns(d),
                &rs_name,
                Some(("apps/v1", "Deployment", &d_name, &d_uid)),
            ));
            for r in 0..10 {
                let uid = format!("3000-{:08}-0000-0000-000000000000", d * 10 + r);
                let name = format!("{rs_name}-x{r}k2p");
                pod_items.push(item(
                    &uid,
                    &ns(d),
                    &name,
                    Some(("apps/v1", "ReplicaSet", &rs_name, &rs_uid)),
                ));
            }
        }
        for i in 0..270 {
            let uid = format!("4000-{i:08}-0000-0000-000000000000");
            config_maps.push(item(&uid, &ns(i), &format!("bootstrap-object-{i}"), None));
        }
        let sets = [
            (kind("apps", "deployments", "Deployment"), deployments),
            (kind("apps", "replicasets", "ReplicaSet"), replicasets),
            (kind("", "pods", "Pod"), pod_items),
            (kind("", "configmaps", "ConfigMap"), config_maps),
        ];
        let bodies: Vec<String> = sets
            .iter()
            .map(|(_, items)| {
                json!({"metadata": {"resourceVersion": "9"}, "items": items}).to_string()
            })
            .collect();
        let total: usize = sets.iter().map(|(_, i)| i.len()).sum();

        let before = LIVE.with(Cell::get);
        let mut stores = Vec::new();
        let mut graph = Graph::default();
        for ((k, _), body) in sets.iter().zip(&bodies) {
            let mut store: Store<GcObject> = Store::new();
            decode_page(body, &mut store).unwrap();
            for o in store.iter_arc() {
                graph.upsert(k, None, o.clone());
            }
            stores.push(store);
        }
        let bytes = (LIVE.with(Cell::get) - before).max(0) as usize;
        assert_eq!(graph.len(), total);
        assert_eq!(
            graph.edges(),
            pods + pods / 10,
            "every pod and ReplicaSet has one tracked owner"
        );
        drop(stores);
        (total, bytes / total)
    }
}

/// N = 1.25 x 357 B (measured at 1470 objects; 327 at 390) rounded up to 64: the informer's
/// cache entry and the graph node together, per object. Over it, the owner graph at 100 pods
/// stops being noise against the 8 MiB target.
const MAX_BYTES_PER_GC_OBJECT: usize = 448;

#[test]
fn gc_cache_and_graph_bytes_per_object_stay_under_budget_at_both_fixture_sizes() {
    for pods in [100, 1000] {
        let (objects, per) = gc::bytes_per_object(pods);
        eprintln!("GC_GRAPH pods={pods} objects={objects} bytes_per_object={per} limit={MAX_BYTES_PER_GC_OBJECT}");
        assert!(
            per < MAX_BYTES_PER_GC_OBJECT,
            "{per} B/object at {objects} objects: the metadata cache plus owner graph no longer fits the budget"
        );
    }
}
