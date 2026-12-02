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

/// Prototype of the garbage collector's owner graph over the metadata the apiserver feed would
/// carry. It is a measurement fixture, not the controller's implementation.
mod gc_graph {
    use std::collections::HashMap;
    use std::sync::Arc;

    pub struct Projected {
        pub gvr: &'static str,
        pub namespace: &'static str,
        pub name: String,
        pub uid: u128,
        pub owners: Vec<(u128, &'static str, String, bool)>,
    }

    struct Edge {
        uid: u128,
        kind: u16,
        name: Box<str>,
        controller: bool,
    }

    struct Node {
        uid: u128,
        namespace: u16,
        gvr: u16,
        name: Box<str>,
        owners: Box<[Edge]>,
        dependents: Vec<u32>,
        observed: bool,
    }

    #[derive(Default)]
    pub struct Graph {
        index: HashMap<u128, u32>,
        nodes: Vec<Node>,
        ids: HashMap<Arc<str>, u16>,
    }

    impl Graph {
        fn id(&mut self, s: &str) -> u16 {
            if let Some(i) = self.ids.get(s) {
                return *i;
            }
            let i = self.ids.len() as u16;
            self.ids.insert(s.into(), i);
            i
        }

        fn slot(&mut self, uid: u128) -> u32 {
            if let Some(i) = self.index.get(&uid) {
                return *i;
            }
            let i = self.nodes.len() as u32;
            self.nodes.push(Node {
                uid,
                namespace: 0,
                gvr: 0,
                name: "".into(),
                owners: Box::new([]),
                dependents: Vec::new(),
                observed: false,
            });
            self.index.insert(uid, i);
            i
        }

        /// Upstream's add path: fill in the node, give each owner a (possibly virtual) node and
        /// append this node to the owner's dependents.
        pub fn add(&mut self, o: &Projected) {
            let me = self.slot(o.uid);
            let (namespace, gvr) = (self.id(o.namespace), self.id(o.gvr));
            let mut edges = Vec::with_capacity(o.owners.len());
            for (uid, kind, name, controller) in &o.owners {
                let owner = self.slot(*uid);
                self.nodes[owner as usize].dependents.push(me);
                edges.push(Edge {
                    uid: *uid,
                    kind: self.id(kind),
                    name: name.as_str().into(),
                    controller: *controller,
                });
            }
            let n = &mut self.nodes[me as usize];
            n.namespace = namespace;
            n.gvr = gvr;
            n.name = o.name.as_str().into();
            n.owners = edges.into_boxed_slice();
            n.observed = true;
        }

        pub fn len(&self) -> usize {
            self.nodes.iter().filter(|n| n.observed).count()
        }

        pub fn dependents_of(&self, uid: u128) -> usize {
            self.index
                .get(&uid)
                .map_or(0, |i| self.nodes[*i as usize].dependents.len())
        }

        /// Reads every field so none is optimised away from the measured layout.
        pub fn checksum(&self) -> usize {
            self.nodes
                .iter()
                .map(|n| {
                    n.uid as usize
                        + usize::from(n.namespace)
                        + usize::from(n.gvr)
                        + n.name.len()
                        + n.owners
                            .iter()
                            .map(|e| {
                                e.uid as usize
                                    + usize::from(e.kind)
                                    + e.name.len()
                                    + usize::from(e.controller)
                            })
                            .sum::<usize>()
                })
                .sum()
        }
    }

    fn uid(kind: u128, i: usize) -> u128 {
        (kind << 100) | (i as u128 + 1)
    }

    pub const DEPLOYMENT_0: u128 = (1 << 100) | 1;

    /// `pods` pods (10 per ReplicaSet and Deployment, spread over 10 namespaces) plus the fixed
    /// objects of a fresh u7s cluster (RBAC, ConfigMaps, ServiceAccounts, flow-control).
    pub fn cluster(pods: usize) -> Vec<Projected> {
        let ns = [
            "bench-0", "bench-1", "bench-2", "bench-3", "bench-4", "bench-5", "bench-6", "bench-7",
            "bench-8", "bench-9",
        ];
        let mut v = Vec::new();
        for d in 0..pods / 10 {
            let (n, rs_name) = (ns[d % 10], format!("web-{d}-6f7d8c9b5"));
            v.push(Projected {
                gvr: "apps/v1/deployments",
                namespace: n,
                name: format!("web-{d}"),
                uid: uid(1, d),
                owners: vec![],
            });
            v.push(Projected {
                gvr: "apps/v1/replicasets",
                namespace: n,
                name: rs_name.clone(),
                uid: uid(2, d),
                owners: vec![(uid(1, d), "Deployment", format!("web-{d}"), true)],
            });
            for r in 0..10 {
                let suffix = ["x7k2p", "m4q9z", "b8w3t", "c2n6v", "h5j1r"][r % 5];
                v.push(Projected {
                    gvr: "v1/pods",
                    namespace: n,
                    name: format!("{rs_name}-{suffix}{r}"),
                    uid: uid(3, d * 10 + r),
                    owners: vec![(uid(2, d), "ReplicaSet", rs_name.clone(), true)],
                });
            }
        }
        let fixed = [
            "rbac.authorization.k8s.io/v1/clusterroles",
            "v1/configmaps",
            "v1/serviceaccounts",
            "flowcontrol.apiserver.k8s.io/v1/prioritylevelconfigurations",
        ];
        for i in 0..270 {
            v.push(Projected {
                gvr: fixed[i % 4],
                namespace: if i % 4 == 0 { "" } else { ns[i % 10] },
                name: format!("system:controller:bootstrap-object-{i}"),
                uid: uid(4, i),
                owners: vec![],
            });
        }
        v
    }
}

fn graph_bytes(pods: usize) -> (usize, usize) {
    let objs = gc_graph::cluster(pods);
    let before = LIVE.with(Cell::get);
    let mut g = gc_graph::Graph::default();
    for o in &objs {
        g.add(o);
    }
    let bytes = (LIVE.with(Cell::get) - before).max(0) as usize;
    assert_eq!(g.len(), objs.len());
    assert!(g.checksum() > 0);
    assert_eq!(
        g.dependents_of(gc_graph::DEPLOYMENT_0),
        1,
        "a Deployment's only dependent is its ReplicaSet"
    );
    (objs.len(), bytes / objs.len())
}

/// N from measurement times 1.25. Over it, the 0.14 MiB graph at 100 pods that makes the
/// apiserver-feed design fit the memory target stops being noise.
const MAX_BYTES_PER_GRAPH_OBJECT: usize = 300;

#[test]
fn gc_graph_bytes_per_object_stay_under_budget_at_both_fixture_sizes() {
    for pods in [100, 1000] {
        let (objects, per) = graph_bytes(pods);
        eprintln!("GC_GRAPH pods={pods} objects={objects} bytes_per_object={per} limit={MAX_BYTES_PER_GRAPH_OBJECT}");
        assert!(
            per < MAX_BYTES_PER_GRAPH_OBJECT,
            "{per} B/object at {objects} objects: the owner graph no longer fits the 0.14 MiB modeled at 100 pods"
        );
    }
}
