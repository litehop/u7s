//! Node authorization mode.
//!
//! Scopes a `system:node:<name>` identity (group `system:nodes`) to objects related to its
//! OWN node, modeled on upstream's `plugin/pkg/auth/authorizer/node`. Consulted alongside
//! RBAC (see `AuthService::call` in `auth.rs`): a request is allowed if EITHER this authorizer
//! or RBAC allows it. Since the `system:node` ClusterRoleBinding is now seeded with no
//! subjects (matching upstream bootstrappolicy), RBAC alone grants a kubelet identity nothing
//! — this module is the only thing standing between a compromised node and every other node's
//! secrets, ServiceAccount tokens, and pod statuses.
//!
//! # Graph model
//!
//! Every object kind the graph reads (`Synced`: pods, PersistentVolumes, VolumeAttachments,
//! PodCertificateRequests) is mirrored from the store by a supervised watch (`run_sync`), so
//! no write handler can forget an edge. A pod's `spec.nodeName` is immutable once set, but
//! its resourceClaim statuses and ephemeral containers change afterward and a PV's
//! `spec.claimRef` changes at binding; the watch re-applies each. `apply_pod`/`remove_pod`
//! are also called directly from the pod create/bind/delete handlers so a freshly bound pod
//! is usable by its kubelet without waiting for the watch. A failing list/watch or a dead
//! watcher task drops every edge of its kind until a relist succeeds (fail closed).
//! `AppState::init_node_graph` lists every kind before the listener accepts traffic.
//!
//! Edges (all lead to a node): pod -> node; secret/configmap/pvc/serviceaccount/resourceclaim
//! -> pod; pv -> pvc (from the PV's `claimRef`, never the tenant-writable PVC
//! `spec.volumeName`); kubelet-visible PV secrets -> pv; VolumeAttachment and
//! PodCertificateRequest -> node. Mirror pods contribute no edge besides the pod itself.
//!
//! Secret/ConfigMap/ServiceAccount/ResourceClaim objects themselves are never observed —
//! only the objects that reference them, so deleting a referenced object needs no graph
//! update.
//!
//! # Deny by default
//!
//! Resources without an explicit arm in `authorize` are denied, except the short list upstream
//! leaves to the static `system:node` rules (`STATIC_NODE_RESOURCES`). Mirror-pod create is
//! authorized by the separate `authorize_pod_create` (it needs the request body, unavailable
//! where `authorize()` runs) — called directly by the pod-create handler
//! (`handlers/pods.rs::create_pod`) once the body is parsed; this authorizer's own
//! `"create"` arm only defers to the `system:node` ClusterRole's rule set, matching how
//! upstream's Node authorizer leaves pod-create to RBAC and relegates the actual restriction
//! to the NodeRestriction admission plugin. The
//! SelfSubjectAccessReview/SubjectAccessReview/LocalSubjectAccessReview endpoints
//! (`handlers/authorization.rs`) DO consult this authorizer, via the `authorized()` helper
//! defined there.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use crate::handlers::field_selector::FieldSelector;
use crate::rbac::{self, AuthzRequest, RbacIndex};

const NODE_USERNAME_PREFIX: &str = "system:node:";
const NODES_GROUP: &str = "system:nodes";
const NODE_LEASE_NAMESPACE: &str = "kube-node-lease";
const NODE_CLUSTER_ROLE: &str = "system:node";
const MIRROR_POD_ANNOTATION: &str = "kubernetes.io/config.mirror";

/// Reference edges extracted from a single pod's (immutable, post-creation) spec.
#[derive(Debug, Default, Clone)]
struct PodEdges {
    secrets: HashSet<String>,
    configmaps: HashSet<String>,
    pvcs: HashSet<String>,
    resource_claims: HashSet<String>,
    service_account: Option<String>,
}

type PodKey = (String, String); // (namespace, name)

/// What a PV contributes to the graph: the PVC its `spec.claimRef` names and the Secrets the
/// kubelet reads on its behalf.
#[derive(Debug, Clone, PartialEq)]
struct PvEdges {
    claim: PodKey,
    secrets: HashSet<PodKey>,
}

/// Max tombstones (and their `versions` entries) per kind before a relist is forced. They
/// only need to cover deletes since the last relist (the per-kind revision floor rejects
/// stale applies for anything older), so the cap is small: 512 deletes between relists is
/// far above normal churn, costs ~128 KiB per kind at worst, and a relist past it is cheap.
const TOMBSTONE_CAP: usize = 512;

#[derive(Default)]
struct NodeGraphInner {
    pods: HashMap<PodKey, (String /* node_name */, PodEdges)>,
    by_node: HashMap<String, HashSet<PodKey>>,
    /// PV name -> its edges; PVs without a complete claimRef are absent.
    pvs: HashMap<String, PvEdges>,
    /// VolumeAttachment name -> `spec.nodeName`; attachments without a node are absent.
    volume_attachments: HashMap<String, String>,
    /// PodCertificateRequest (namespace, name) -> `spec.nodeName`.
    pod_certificate_requests: HashMap<PodKey, String>,
    /// Highest resourceVersion applied per mirrored object, so an older write (a handler
    /// racing the watch) can never overwrite newer edges.
    versions: HashMap<(Synced, PodKey), u64>,
    /// Objects whose watch delete is recorded in `versions`; a write at or below that
    /// version is a late stale apply and must not resurrect edges. Dropped per kind on relist.
    tombstones: HashSet<(Synced, PodKey)>,
    /// Per-kind tombstone count, so the cap check is O(1) under the write lock.
    tombstone_counts: HashMap<Synced, usize>,
    #[cfg(test)]
    tombstone_peak: usize,
    /// Store revision of each kind's last full list. An object with no `versions` entry was
    /// neither in that snapshot nor applied since, so a write at or below the floor predates
    /// the list (a late apply for an object deleted before it) and must not create edges.
    floors: HashMap<Synced, u64>,
}

impl NodeGraphInner {
    /// False when `rv` is older than the version already applied for this object (or not
    /// newer than its delete, or not newer than the kind's relist floor when unseen).
    fn admit(&mut self, kind: Synced, key: &PodKey, rv: Option<u64>) -> bool {
        let Some(rv) = rv else {
            return true;
        };
        let id = (kind, key.clone());
        match self.versions.get_mut(&id) {
            Some(slot) => {
                if rv < *slot || (rv == *slot && self.tombstones.contains(&id)) {
                    return false;
                }
                *slot = rv;
            }
            None => {
                if rv <= self.floors.get(&kind).copied().unwrap_or(0) {
                    return false;
                }
                self.versions.insert(id.clone(), rv);
            }
        }
        if self.tombstones.remove(&id) {
            *self.tombstone_counts.entry(kind).or_default() -= 1;
        }
        true
    }
}

fn body_rv(body: &serde_json::Value) -> Option<u64> {
    body["metadata"]["resourceVersion"].as_str()?.parse().ok()
}

fn pv_claim(claim_ref: &serde_json::Value) -> Option<PodKey> {
    let ns = claim_ref["namespace"].as_str().filter(|s| !s.is_empty())?;
    let name = claim_ref["name"].as_str().filter(|s| !s.is_empty())?;
    Some((ns.to_owned(), name.to_owned()))
}

/// Secrets the kubelet reads for a PV, per upstream `VisitPVSecretNames` (only the
/// `kubeletVisible` ones: CSI controller-side refs are excluded). `claim_ns` is the default
/// namespace for sources whose ref may omit it.
fn pv_kubelet_secrets(spec: &serde_json::Value, claim_ns: &str) -> HashSet<PodKey> {
    let mut out = HashSet::new();
    let mut add = |ns: &serde_json::Value, name: &serde_json::Value, default_ns: &str| {
        let ns = ns.as_str().filter(|s| !s.is_empty()).unwrap_or(default_ns);
        if let Some(name) = name.as_str().filter(|s| !s.is_empty()) {
            if !ns.is_empty() {
                out.insert((ns.to_owned(), name.to_owned()));
            }
        }
    };
    let az = &spec["azureFile"];
    if !az.is_null() {
        add(&az["secretNamespace"], &az["secretName"], claim_ns);
    } else if let Some(src) = ["cephfs", "flexVolume", "rbd", "scaleIO", "iscsi"]
        .iter()
        .map(|k| &spec[*k]["secretRef"])
        .find(|r| !r.is_null())
    {
        add(&src["namespace"], &src["name"], claim_ns);
    } else if let Some(src) = ["cinder", "storageos"]
        .iter()
        .map(|k| &spec[*k]["secretRef"])
        .find(|r| !r.is_null())
    {
        add(&src["namespace"], &src["name"], "");
    } else if !spec["csi"].is_null() {
        for k in [
            "nodePublishSecretRef",
            "nodeStageSecretRef",
            "nodeExpandSecretRef",
        ] {
            let r = &spec["csi"][k];
            if !r.is_null() {
                add(&r["namespace"], &r["name"], "");
            }
        }
    }
    out
}

fn pv_edges(body: &serde_json::Value) -> Option<PvEdges> {
    let spec = &body["spec"];
    let claim = pv_claim(&spec["claimRef"])?;
    let secrets = pv_kubelet_secrets(spec, &claim.0);
    Some(PvEdges { claim, secrets })
}

fn pod_entry(
    namespace: &str,
    name: &str,
    body: &serde_json::Value,
) -> Option<(PodKey, String, PodEdges)> {
    let node_name = body["spec"]["nodeName"]
        .as_str()
        .filter(|n| !n.is_empty())?;
    let key = (namespace.to_owned(), name.to_owned());
    Some((key, node_name.to_owned(), extract_pod_edges(name, body)))
}

/// The node -> {pods, and what those pods reference} graph. See module docs for the
/// freshness model.
pub struct NodeGraph {
    inner: RwLock<NodeGraphInner>,
}

impl NodeGraph {
    pub fn new() -> Self {
        NodeGraph {
            inner: RwLock::new(NodeGraphInner::default()),
        }
    }

    /// Register a pod's node assignment and reference edges. A no-op when
    /// `spec.nodeName` is empty (not yet scheduled) — there is nothing to record until a
    /// node owns the pod, and `bind_pod`/a later `apply_pod` call will register it once one
    /// does. Safe to call more than once for the same pod; re-applying refreshes edges that
    /// change after binding (ephemeral containers, resourceClaim statuses).
    pub fn apply_pod(&self, namespace: &str, name: &str, body: &serde_json::Value) {
        self.apply_pod_at(namespace, name, body, body_rv(body));
    }

    fn apply_pod_at(&self, namespace: &str, name: &str, body: &serde_json::Value, rv: Option<u64>) {
        let Some((key, node_name, edges)) = pod_entry(namespace, name, body) else {
            return;
        };
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !inner.admit(Synced::Pods, &key, rv) {
            return;
        }
        inner
            .by_node
            .entry(node_name.clone())
            .or_default()
            .insert(key.clone());
        inner.pods.insert(key, (node_name, edges));
    }

    /// Deregister a pod on hard delete. A no-op if the pod was never registered (deleted
    /// before ever being scheduled, or never referenced anything worth tracking).
    pub fn remove_pod(&self, namespace: &str, name: &str) {
        let key: PodKey = (namespace.to_owned(), name.to_owned());
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some((node_name, _)) = inner.pods.remove(&key) {
            if let Some(set) = inner.by_node.get_mut(&node_name) {
                set.remove(&key);
            }
        }
    }

    /// Record (or clear, when `spec.claimRef` is absent) the claim a PV is bound or
    /// pre-bound to, and the Secrets the kubelet reads for it. The PV's own `claimRef` is the
    /// edge source, not the PVC's mutable `spec.volumeName`, so a tenant cannot point a claim
    /// at someone else's PV.
    pub fn apply_pv(&self, name: &str, body: &serde_json::Value) {
        self.apply_pv_at(name, body, body_rv(body));
    }

    fn apply_pv_at(&self, name: &str, body: &serde_json::Value, rv: Option<u64>) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !inner.admit(Synced::Pvs, &(String::new(), name.to_owned()), rv) {
            return;
        }
        match pv_edges(body) {
            Some(edges) => {
                inner.pvs.insert(name.to_owned(), edges);
            }
            None => {
                inner.pvs.remove(name);
            }
        }
    }

    /// Drop a deleted PV's edge.
    pub fn remove_pv(&self, name: &str) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.pvs.remove(name);
    }

    /// Record (or clear, when `spec.nodeName` is empty) the node a VolumeAttachment is for.
    pub fn apply_volume_attachment(&self, name: &str, body: &serde_json::Value) {
        self.apply_volume_attachment_at(name, body, body_rv(body));
    }

    fn apply_volume_attachment_at(&self, name: &str, body: &serde_json::Value, rv: Option<u64>) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !inner.admit(
            Synced::VolumeAttachments,
            &(String::new(), name.to_owned()),
            rv,
        ) {
            return;
        }
        match body["spec"]["nodeName"].as_str().filter(|n| !n.is_empty()) {
            Some(node) => {
                inner
                    .volume_attachments
                    .insert(name.to_owned(), node.to_owned());
            }
            None => {
                inner.volume_attachments.remove(name);
            }
        }
    }

    pub fn remove_volume_attachment(&self, name: &str) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner.volume_attachments.remove(name);
    }

    /// Record the node a PodCertificateRequest is for (`spec.nodeName`, immutable).
    pub fn apply_pod_certificate_request(
        &self,
        namespace: &str,
        name: &str,
        body: &serde_json::Value,
    ) {
        self.apply_pod_certificate_request_at(namespace, name, body, body_rv(body));
    }

    fn apply_pod_certificate_request_at(
        &self,
        namespace: &str,
        name: &str,
        body: &serde_json::Value,
        rv: Option<u64>,
    ) {
        let key = (namespace.to_owned(), name.to_owned());
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if !inner.admit(Synced::PodCertificateRequests, &key, rv) {
            return;
        }
        match body["spec"]["nodeName"].as_str().filter(|n| !n.is_empty()) {
            Some(node) => {
                inner.pod_certificate_requests.insert(key, node.to_owned());
            }
            None => {
                inner.pod_certificate_requests.remove(&key);
            }
        }
    }

    pub fn remove_pod_certificate_request(&self, namespace: &str, name: &str) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        inner
            .pod_certificate_requests
            .remove(&(namespace.to_owned(), name.to_owned()));
    }

    /// Apply one store object of `kind` (`key` is its store key).
    fn apply_synced(&self, kind: Synced, key: &str, rv: u64, body: &serde_json::Value) {
        let Some((ns, name)) = kind.parse_key(key) else {
            return;
        };
        let rv = Some(rv);
        match kind {
            Synced::Pods => self.apply_pod_at(ns, name, body, rv),
            Synced::Pvs => self.apply_pv_at(name, body, rv),
            Synced::VolumeAttachments => self.apply_volume_attachment_at(name, body, rv),
            Synced::PodCertificateRequests => {
                self.apply_pod_certificate_request_at(ns, name, body, rv)
            }
        }
    }

    /// Returns true when the kind's tombstones exceed `TOMBSTONE_CAP`; the caller must then
    /// relist, which drops them. The tripping tombstone is still recorded, so the count peaks
    /// at exactly `TOMBSTONE_CAP + 1` until the relist swaps in: refusing to record it would
    /// leave a window where a stale apply of that key (from a non-watch path) is admitted.
    /// After the relist the floor (the list's revision) rejects every older apply instead.
    fn remove_synced(&self, kind: Synced, key: &str, rv: u64) -> bool {
        let Some((ns, name)) = kind.parse_key(key) else {
            return false;
        };
        let over_cap = {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            let id = (kind, (ns.to_owned(), name.to_owned()));
            let slot = inner.versions.entry(id.clone()).or_insert(rv);
            *slot = (*slot).max(rv);
            if inner.tombstones.insert(id) {
                *inner.tombstone_counts.entry(kind).or_default() += 1;
            }
            #[cfg(test)]
            {
                inner.tombstone_peak = inner.tombstone_peak.max(inner.tombstone_counts[&kind]);
            }
            inner.tombstone_counts[&kind] > TOMBSTONE_CAP
        };
        match kind {
            Synced::Pods => self.remove_pod(ns, name),
            Synced::Pvs => self.remove_pv(name),
            Synced::VolumeAttachments => self.remove_volume_attachment(name),
            Synced::PodCertificateRequests => self.remove_pod_certificate_request(ns, name),
        }
        over_cap
    }

    /// Atomically replace every edge of `kind` (used on resync so a relist never opens a
    /// window where live objects briefly look unreferenced). An empty `objects` drops them
    /// all, which is how a dead or failing sync fails closed.
    /// `floor` is the store revision of the list `objects` came from (0 when dropping).
    fn replace_synced(
        &self,
        kind: Synced,
        floor: u64,
        objects: Vec<(String, u64, serde_json::Value)>,
    ) {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let slot = inner.floors.entry(kind).or_default();
        *slot = (*slot).max(floor);
        inner.versions.retain(|(k, _), _| *k != kind);
        inner.tombstones.retain(|(k, _)| *k != kind);
        inner.tombstone_counts.remove(&kind);
        for (key, rv, _) in &objects {
            if let Some((ns, name)) = kind.parse_key(key) {
                inner
                    .versions
                    .insert((kind, (ns.to_owned(), name.to_owned())), *rv);
            }
        }
        match kind {
            Synced::Pods => {
                inner.pods.clear();
                inner.by_node.clear();
                for (key, _, body) in &objects {
                    let Some((ns, name)) = kind.parse_key(key) else {
                        continue;
                    };
                    if let Some((k, node, edges)) = pod_entry(ns, name, body) {
                        inner
                            .by_node
                            .entry(node.clone())
                            .or_default()
                            .insert(k.clone());
                        inner.pods.insert(k, (node, edges));
                    }
                }
            }
            Synced::Pvs => {
                inner.pvs = objects
                    .iter()
                    .filter_map(|(key, _, body)| {
                        let (_, name) = kind.parse_key(key)?;
                        Some((name.to_owned(), pv_edges(body)?))
                    })
                    .collect();
            }
            Synced::VolumeAttachments => {
                inner.volume_attachments = objects
                    .iter()
                    .filter_map(|(key, _, body)| {
                        let (_, name) = kind.parse_key(key)?;
                        let node = body["spec"]["nodeName"]
                            .as_str()
                            .filter(|n| !n.is_empty())?;
                        Some((name.to_owned(), node.to_owned()))
                    })
                    .collect();
            }
            Synced::PodCertificateRequests => {
                inner.pod_certificate_requests = objects
                    .iter()
                    .filter_map(|(key, _, body)| {
                        let (ns, name) = kind.parse_key(key)?;
                        let node = body["spec"]["nodeName"]
                            .as_str()
                            .filter(|n| !n.is_empty())?;
                        Some(((ns.to_owned(), name.to_owned()), node.to_owned()))
                    })
                    .collect();
            }
        }
    }

    /// True if PV `pv_name`'s `claimRef` names a PVC that some pod scheduled on `node_name`
    /// references.
    pub fn pv_referenced(&self, node_name: &str, pv_name: &str) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner
            .pvs
            .get(pv_name)
            .is_some_and(|pv| inner.pv_claim_on_node(node_name, &pv.claim))
    }

    /// True if `namespace/secret_name` is read by a pod on `node_name` directly, or is a
    /// kubelet-visible Secret of a PV whose claim a pod on `node_name` uses.
    pub fn secret_referenced(&self, node_name: &str, namespace: &str, secret_name: &str) -> bool {
        if self.any_pod_edge(node_name, namespace, |e| e.secrets.contains(secret_name)) {
            return true;
        }
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let secret = (namespace.to_owned(), secret_name.to_owned());
        inner
            .pvs
            .values()
            .any(|pv| pv.secrets.contains(&secret) && inner.pv_claim_on_node(node_name, &pv.claim))
    }

    /// True if VolumeAttachment `name` is for `node_name`.
    pub fn volume_attachment_on_node(&self, node_name: &str, name: &str) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner.volume_attachments.get(name).map(String::as_str) == Some(node_name)
    }

    /// True if PodCertificateRequest `namespace/name` is for `node_name`.
    pub fn pod_certificate_request_on_node(
        &self,
        node_name: &str,
        namespace: &str,
        name: &str,
    ) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner
            .pod_certificate_requests
            .get(&(namespace.to_owned(), name.to_owned()))
            .map(String::as_str)
            == Some(node_name)
    }

    /// True if some pod scheduled on `node_name` uses ResourceClaim `claim_name`.
    pub fn resource_claim_referenced(
        &self,
        node_name: &str,
        namespace: &str,
        claim_name: &str,
    ) -> bool {
        self.any_pod_edge(node_name, namespace, |e| {
            e.resource_claims.contains(claim_name)
        })
    }

    fn any_pod_edge(
        &self,
        node_name: &str,
        namespace: &str,
        pred: impl Fn(&PodEdges) -> bool,
    ) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let Some(keys) = inner.by_node.get(node_name) else {
            return false;
        };
        keys.iter()
            .filter(|(ns, _)| ns == namespace)
            .filter_map(|k| inner.pods.get(k))
            .any(|(_, edges)| pred(edges))
    }

    /// True if a pod named `pod_name` in `namespace` is scheduled on `node_name`.
    pub fn pod_on_node(&self, node_name: &str, namespace: &str, pod_name: &str) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner
            .by_node
            .get(node_name)
            .is_some_and(|set| set.contains(&(namespace.to_owned(), pod_name.to_owned())))
    }

    /// True if some pod scheduled on `node_name` references ConfigMap `configmap_name`.
    pub fn configmap_referenced(
        &self,
        node_name: &str,
        namespace: &str,
        configmap_name: &str,
    ) -> bool {
        self.any_pod_edge(node_name, namespace, |e| {
            e.configmaps.contains(configmap_name)
        })
    }

    /// True if some pod scheduled on `node_name` references PersistentVolumeClaim `pvc_name`.
    pub fn pvc_referenced(&self, node_name: &str, namespace: &str, pvc_name: &str) -> bool {
        self.any_pod_edge(node_name, namespace, |e| e.pvcs.contains(pvc_name))
    }

    /// True if some pod scheduled on `node_name` runs as ServiceAccount `sa_name`.
    pub fn service_account_used(&self, node_name: &str, namespace: &str, sa_name: &str) -> bool {
        self.any_pod_edge(node_name, namespace, |e| {
            e.service_account.as_deref() == Some(sa_name)
        })
    }
}

impl NodeGraphInner {
    fn pv_claim_on_node(&self, node_name: &str, (claim_ns, claim_name): &PodKey) -> bool {
        let Some(keys) = self.by_node.get(node_name) else {
            return false;
        };
        keys.iter()
            .filter(|(ns, _)| ns == claim_ns)
            .filter_map(|k| self.pods.get(k))
            .any(|(_, edges)| edges.pvcs.contains(claim_name))
    }
}

/// The store-backed object kinds the graph mirrors by watching the store (see `run_sync`),
/// so no individual write handler can forget to update an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Synced {
    Pods,
    Pvs,
    VolumeAttachments,
    PodCertificateRequests,
}

impl Synced {
    pub const ALL: [Synced; 4] = [
        Synced::Pods,
        Synced::Pvs,
        Synced::VolumeAttachments,
        Synced::PodCertificateRequests,
    ];

    fn prefix(self) -> &'static str {
        match self {
            Synced::Pods => "/registry/pods/",
            Synced::Pvs => "/registry/persistentvolumes/",
            Synced::VolumeAttachments => "/registry/storage.k8s.io/volumeattachments/",
            Synced::PodCertificateRequests => {
                "/registry/certificates.k8s.io/podcertificaterequests/"
            }
        }
    }

    /// Splits a store key into (namespace, name); the namespace is empty for cluster-scoped
    /// kinds.
    fn parse_key(self, key: &str) -> Option<(&str, &str)> {
        let rest = key.strip_prefix(self.prefix())?;
        let (ns, name) = match self {
            Synced::Pods | Synced::PodCertificateRequests => rest.split_once('/')?,
            Synced::Pvs | Synced::VolumeAttachments => ("", rest),
        };
        (!name.is_empty() && !name.contains('/')).then_some((ns, name))
    }
}

impl Default for NodeGraph {
    fn default() -> Self {
        Self::new()
    }
}

fn push_ref(set: &mut HashSet<String>, v: &serde_json::Value) {
    if let Some(s) = v.as_str() {
        if !s.is_empty() {
            set.insert(s.to_owned());
        }
    }
}

/// Pure extraction of a pod's Secret/ConfigMap/PVC/ServiceAccount references from its spec —
/// the same fields kubelet itself must resolve to actually run the pod, listed in the bead:
/// volumes, envFrom, env valueFrom, imagePullSecrets, and projected volume sources.
fn extract_pod_edges(pod_name: &str, body: &serde_json::Value) -> PodEdges {
    let mut edges = PodEdges::default();
    let spec = &body["spec"];

    // A node must never gain access to other objects through a pod it created itself.
    if !body["metadata"]["annotations"][MIRROR_POD_ANNOTATION].is_null() {
        return edges;
    }

    if let Some(volumes) = spec["volumes"].as_array() {
        for vol in volumes {
            push_ref(&mut edges.secrets, &vol["secret"]["secretName"]);
            push_ref(&mut edges.configmaps, &vol["configMap"]["name"]);
            push_ref(&mut edges.pvcs, &vol["persistentVolumeClaim"]["claimName"]);
            // The ephemeral-volume controller names the claim `<pod>-<volume>`.
            if !vol["ephemeral"].is_null() {
                if let Some(vol_name) = vol["name"].as_str() {
                    edges.pvcs.insert(format!("{pod_name}-{vol_name}"));
                }
            }
            if let Some(sources) = vol["projected"]["sources"].as_array() {
                for src in sources {
                    push_ref(&mut edges.secrets, &src["secret"]["name"]);
                    push_ref(&mut edges.configmaps, &src["configMap"]["name"]);
                }
            }
        }
    }

    if let Some(pull_secrets) = spec["imagePullSecrets"].as_array() {
        for ps in pull_secrets {
            push_ref(&mut edges.secrets, &ps["name"]);
        }
    }

    for container_field in ["containers", "initContainers", "ephemeralContainers"] {
        let Some(containers) = spec[container_field].as_array() else {
            continue;
        };
        for c in containers {
            if let Some(env_from) = c["envFrom"].as_array() {
                for ef in env_from {
                    push_ref(&mut edges.secrets, &ef["secretRef"]["name"]);
                    push_ref(&mut edges.configmaps, &ef["configMapRef"]["name"]);
                }
            }
            if let Some(env) = c["env"].as_array() {
                for e in env {
                    push_ref(&mut edges.secrets, &e["valueFrom"]["secretKeyRef"]["name"]);
                    push_ref(
                        &mut edges.configmaps,
                        &e["valueFrom"]["configMapKeyRef"]["name"],
                    );
                }
            }
        }
    }

    if let Some(claims) = spec["resourceClaims"].as_array() {
        for claim in claims {
            if claim["resourceClaimName"].is_string() {
                push_ref(&mut edges.resource_claims, &claim["resourceClaimName"]);
            } else if claim["resourceClaimTemplateName"].is_string() {
                let generated = body["status"]["resourceClaimStatuses"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|s| s["name"] == claim["name"]);
                if let Some(s) = generated {
                    push_ref(&mut edges.resource_claims, &s["resourceClaimName"]);
                }
            }
        }
    }
    push_ref(
        &mut edges.resource_claims,
        &body["status"]["extendedResourceClaimStatus"]["resourceClaimName"],
    );

    edges.service_account = spec["serviceAccountName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    edges
}

/// Parses `username`/`groups` into a node name, matching upstream's
/// `nodeidentifier.NodeIdentifier`: the username must be `system:node:<name>` AND the caller
/// must actually carry the `system:nodes` group — a CN alone (without the matching
/// Organization) is not enough, since x509 CN is client-chosen but O is what the issuing CA
/// controls.
pub(crate) fn node_identity<'a>(username: &'a str, groups: &[String]) -> Option<&'a str> {
    let name = username.strip_prefix(NODE_USERNAME_PREFIX)?;
    if name.is_empty() || !groups.iter().any(|g| g == NODES_GROUP) {
        return None;
    }
    Some(name)
}

/// True if the request's `fieldSelector` requires `spec.nodeName=<node_name>` (possibly
/// combined with other terms, as kubelet's pod-list/watch query does:
/// `spec.nodeName=<node>,status.phase!=Succeeded,...`). Mirrors upstream's
/// `attrs.GetFieldSelector()` scoped-list check, needed because a bare LIST/WATCH pods request
/// has no `name` for the graph to key off.
///
/// Decided on the same query decoding (`Query`) and parse (`FieldSelector::parse`) the pod
/// list/watch handlers use, so authorizer and handler cannot read a selector differently (an
/// escaped comma once did). A selector the handler would reject is not authorized.
fn field_selector_selects_node(
    query: Option<&str>,
    node_name: &str,
    group: &str,
    plural: &str,
) -> bool {
    let Some(query) = query else {
        return false;
    };
    let Ok(uri) = format!("/?{query}").parse::<axum::http::Uri>() else {
        return false;
    };
    let Ok(axum::extract::Query(params)) =
        axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&uri)
    else {
        return false;
    };
    let mut selectors = params.iter().filter(|(k, _)| k == "fieldSelector");
    let (Some((_, raw)), None) = (selectors.next(), selectors.next()) else {
        return false;
    };
    FieldSelector::parse(Some(raw), group, plural)
        .is_ok_and(|s| s.requires_equal("spec.nodeName", node_name))
}

fn authorize_referenced_object(
    req: &AuthzRequest<'_>,
    check: impl FnOnce(&str, &str) -> bool,
) -> bool {
    if !matches!(req.verb, "get" | "list" | "watch") || !req.subresource.is_empty() {
        return false;
    }
    let (Some(ns), Some(name)) = (req.namespace, req.name) else {
        return false;
    };
    check(ns, name)
}

fn authorize_pvc(node_name: &str, req: &AuthzRequest<'_>, graph: &NodeGraph) -> bool {
    let (Some(ns), Some(name)) = (req.namespace, req.name) else {
        return false;
    };
    match (req.subresource, req.verb) {
        ("", "get") => graph.pvc_referenced(node_name, ns, name),
        ("status", "update") | ("status", "patch") => graph.pvc_referenced(node_name, ns, name),
        _ => false,
    }
}

fn authorize_sa_token(node_name: &str, req: &AuthzRequest<'_>, graph: &NodeGraph) -> bool {
    if req.verb != "create" {
        return false;
    }
    let (Some(ns), Some(name)) = (req.namespace, req.name) else {
        return false;
    };
    graph.service_account_used(node_name, ns, name)
}

fn authorize_lease(node_name: &str, req: &AuthzRequest<'_>) -> bool {
    if !matches!(req.verb, "get" | "create" | "update" | "patch" | "delete") {
        return false;
    }
    if req.namespace != Some(NODE_LEASE_NAMESPACE) {
        return false;
    }
    if req.verb == "create" {
        // No name in the URL on create; `restrict_node_create` checks the body's name.
        return true;
    }
    req.name == Some(node_name)
}

fn authorize_csinode(node_name: &str, req: &AuthzRequest<'_>) -> bool {
    if !req.subresource.is_empty()
        || !matches!(req.verb, "get" | "create" | "update" | "patch" | "delete")
    {
        return false;
    }
    // Create carries no name in the URL; `restrict_node_create` checks the body's name.
    req.verb == "create" || req.name == Some(node_name)
}

/// Mirrors upstream's `authorizeResourceSlice`: list/watch/deletecollection must carry
/// `spec.nodeName=<node>` (the handlers filter by the same selector), and per-slice
/// get/create/update/patch/delete are allowed here because the URL cannot name the owner node —
/// `restrict_node_resource_slice` checks the object's `spec.nodeName` in the handlers.
fn authorize_resource_slice(
    node_name: &str,
    req: &AuthzRequest<'_>,
    raw_query: Option<&str>,
) -> bool {
    if !req.subresource.is_empty() {
        return false;
    }
    match req.verb {
        "get" | "create" | "update" | "patch" | "delete" => true,
        "list" | "watch" | "deletecollection" => {
            field_selector_selects_node(raw_query, node_name, "resource.k8s.io", "resourceslices")
        }
        _ => false,
    }
}

/// Object-dependent half of node scoping for ResourceSlices, mirroring upstream's
/// NodeRestriction `admitResourceSlice` plus the node authorizer's graph edge: a node identity
/// may only read or write a slice whose `spec.nodeName` is itself, both before (`old`) and
/// after (`new`) the write, so it can neither touch another node's slice nor re-home its own onto another
/// node. No-op for non-node identities and other resources.
pub fn restrict_node_resource_slice(
    username: &str,
    groups: &[String],
    api_group: &str,
    resource: &str,
    old: Option<&serde_json::Value>,
    new: Option<&serde_json::Value>,
) -> Result<(), String> {
    let Some(node_name) = node_identity(username, groups) else {
        return Ok(());
    };
    if (api_group, resource) != ("resource.k8s.io", "resourceslices") {
        return Ok(());
    }
    for body in [old, new].into_iter().flatten() {
        if body["spec"]["nodeName"].as_str() != Some(node_name) {
            return Err(
                "can only access ResourceSlice with the same NodeName as the requesting node"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// Body-dependent half of node scoping for create requests, where the URL carries no name:
/// a node identity may only create the lease / CSINode named after itself. `name` is the
/// final object name (after `generateName` resolution). No-op for non-node identities and
/// for other resources.
pub fn restrict_node_create(
    username: &str,
    groups: &[String],
    api_group: &str,
    resource: &str,
    name: &str,
) -> Result<(), String> {
    let Some(node_name) = node_identity(username, groups) else {
        return Ok(());
    };
    let kind = match (api_group, resource) {
        ("coordination.k8s.io", "leases") => "node lease",
        ("storage.k8s.io", "csinodes") => "CSINode",
        _ => return Ok(()),
    };
    if name != node_name {
        return Err(format!(
            "can only access {kind} with the same name as the requesting node"
        ));
    }
    Ok(())
}

fn authorize_node(node_name: &str, req: &AuthzRequest<'_>) -> bool {
    match req.subresource {
        "" => match req.verb {
            // Self-registration: no name in the URL for a plain POST, so this can't be
            // scoped to "own node only" at this layer (same gap as leases' create, above).
            "create" => true,
            "get" | "list" | "watch" | "update" | "patch" => req.name == Some(node_name),
            _ => false,
        },
        "status" => matches!(req.verb, "update" | "patch") && req.name == Some(node_name),
        _ => false,
    }
}

fn authorize_pod(
    node_name: &str,
    req: &AuthzRequest<'_>,
    raw_query: Option<&str>,
    graph: &NodeGraph,
    rbac_index: &RbacIndex,
) -> bool {
    // A named single-pod check (get/delete/status, or the name-fallback branch of
    // list/watch below) always needs a namespace+name pair against the graph. The
    // fieldSelector=spec.nodeName=<node> list/watch path does NOT — a real kubelet's pod
    // informer lists ALL namespaces (`GET /api/v1/pods?fieldSelector=...`), matching
    // upstream's own `authorizePod`, which never calls `attrs.GetNamespace()` on that path
    // either. Requiring a namespace here would 403 every real kubelet's pod informer.
    let owns = |n: &str| {
        req.namespace
            .is_some_and(|ns| graph.pod_on_node(node_name, ns, n))
    };
    match req.subresource {
        "" => match req.verb {
            "get" | "delete" => req.name.is_some_and(owns),
            "list" | "watch" => {
                field_selector_selects_node(raw_query, node_name, "", "pods")
                    || req.name.is_some_and(owns)
            }
            // This layer can't tell a mirror pod (bound to this node) apart from any other
            // pod — that needs the request body (the `kubernetes.io/config.mirror`
            // annotation and `spec.nodeName`), which isn't available here — `authorize()`
            // runs in `AuthService::call` before the body is read (see module doc).
            // Mirroring upstream: the graph-based Node authorizer doesn't adjudicate
            // pod-create at all; RBAC (here, the same `system:node` ClusterRole rule set
            // `authorize()`'s own `_ =>` fallback arm already consults) grants it
            // unconditionally, and the NodeRestriction admission plugin — here,
            // `authorize_pod_create`, called directly by the create handler once the body is
            // parsed — does the actual mirror-pod-bound-to-self enforcement.
            "create" => rbac::rules_allow(&rbac_index.cluster_role_rules(NODE_CLUSTER_ROLE), req),
            _ => false,
        },
        "status" => matches!(req.verb, "update" | "patch") && req.name.is_some_and(owns),
        // Upstream's authorizePod allows `create` on eviction unconditionally at this
        // layer, relying on the NodeRestriction admission plugin (which u7s does not
        // implement) to limit a node to evicting pods bound to itself. Scope to owned
        // pods here instead, matching this function's existing compensating pattern for
        // get/delete/status above.
        "eviction" => req.verb == "create" && req.name.is_some_and(owns),
        _ => false,
    }
}

/// Why `authorize_pod_create` refused. A missing Node is a 404 (upstream returns the lookup's
/// NotFound as-is), everything else a 403.
#[derive(Debug, PartialEq, Eq)]
pub enum PodCreateDenied {
    Forbidden(String),
    NodeNotFound(String),
}

/// Authorizes a pod CREATE for a `system:node:<name>` identity, porting upstream's
/// NodeRestriction `admitPodCreate` (`plugin/pkg/admission/noderestriction`): only a mirror
/// pod (carries the `kubernetes.io/config.mirror` annotation) bound to the requesting node,
/// with a single controller owner reference to that Node (matching `node_uid`), and without
/// any reference to other API objects (`HasAPIObjectReference`), may be created this way.
/// Referenced Secrets/ConfigMaps/ServiceAccounts/PVCs become `NodeGraph` edges that widen the
/// node's read access, so a body that names any of them must never reach the store.
///
/// Not reachable from `authorize()`/`authorize_pod` above — see the `"create"` arm's comment
/// for why the pod body can't reach that layer. Called directly by `create_pod`
/// (`handlers/pods.rs`) once the create request's body has been parsed.
///
/// `node_uid` is the requesting Node's `metadata.uid`: `None` when the Node does not exist,
/// `Some("")` when it exists without one.
pub fn authorize_pod_create(
    username: &str,
    groups: &[String],
    pod_body: &serde_json::Value,
    node_uid: Option<&str>,
) -> Result<(), PodCreateDenied> {
    use PodCreateDenied::{Forbidden, NodeNotFound};
    let Some(node_name) = node_identity(username, groups) else {
        return Err(Forbidden(
            "only a node identity may create mirror pods".to_owned(),
        ));
    };
    if pod_body["metadata"]["annotations"]
        .get(MIRROR_POD_ANNOTATION)
        .is_none()
    {
        return Err(Forbidden(format!(
            "pod does not have \"{MIRROR_POD_ANNOTATION}\" annotation, node \"{node_name}\" can only create mirror pods"
        )));
    }
    if pod_body["spec"]["nodeName"].as_str() != Some(node_name) {
        return Err(Forbidden(format!(
            "node \"{node_name}\" can only create pods with spec.nodeName set to itself"
        )));
    }
    let owners = pod_body["metadata"]["ownerReferences"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let [owner] = owners else {
        return Err(Forbidden(if owners.is_empty() {
            format!(
                "node \"{node_name}\" can only create pods with an owner reference set to itself"
            )
        } else {
            format!(
                "node \"{node_name}\" can only create pods with a single owner reference set to itself"
            )
        }));
    };
    if owner["apiVersion"].as_str() != Some("v1")
        || owner["kind"].as_str() != Some("Node")
        || owner["name"].as_str() != Some(node_name)
    {
        return Err(Forbidden(format!(
            "node \"{node_name}\" can only create pods with an owner reference set to itself"
        )));
    }
    if owner["controller"].as_bool() != Some(true) {
        return Err(Forbidden(format!(
            "node \"{node_name}\" can only create pods with a controller owner reference set to itself"
        )));
    }
    if owner["blockOwnerDeletion"].as_bool() == Some(true) {
        return Err(Forbidden(format!(
            "node \"{node_name}\" must not set blockOwnerDeletion on an owner reference"
        )));
    }
    let owner_uid = owner["uid"].as_str().unwrap_or_default();
    match node_uid {
        None => return Err(NodeNotFound(node_name.to_owned())),
        Some("") => {
            return Err(Forbidden(format!(
                "node {node_name} has no uid to verify against"
            )));
        }
        Some(node_uid) if node_uid == owner_uid => {}
        Some(node_uid) => {
            return Err(Forbidden(format!(
                "node {node_name} UID mismatch: expected {owner_uid} got {node_uid}"
            )));
        }
    }
    match pod_api_object_reference(pod_body) {
        Err(e) => {
            return Err(Forbidden(format!(
                "error checking mirror pod for API references: {e}"
            )));
        }
        Ok(Some(resource)) => {
            return Err(Forbidden(format!(
                "node \"{node_name}\" can not create pods that reference {resource}"
            )));
        }
        Ok(None) => {}
    }
    Ok(())
}

/// Port of upstream `podutil.HasAPIObjectReference`: names the API resource a pod spec
/// depends on, if any. A volume with no recognised source, or an unrecognised projected
/// source, is an error with upstream's text.
fn pod_api_object_reference(pod: &serde_json::Value) -> Result<Option<&'static str>, String> {
    const ALLOWED_VOLUMES: &[&str] = &[
        "awsElasticBlockStore",
        "azureDisk",
        "cephfs",
        "cinder",
        "downwardAPI",
        "emptyDir",
        "fc",
        "flexVolume",
        "flocker",
        "gcePersistentDisk",
        "gitRepo",
        "hostPath",
        "image",
        "iscsi",
        "nfs",
        "photonPersistentDisk",
        "portworxVolume",
        "quobyte",
        "rbd",
        "scaleIO",
        "storageos",
        "vsphereVolume",
    ];
    let spec = &pod["spec"];
    let non_empty = |v: &serde_json::Value| v.as_array().is_some_and(|a| !a.is_empty());
    if spec["serviceAccountName"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        return Ok(Some("serviceaccounts"));
    }
    if spec["imagePullSecrets"].as_array().is_some_and(|a| {
        a.iter()
            .any(|r| r["name"].as_str().is_some_and(|n| !n.is_empty()))
    }) {
        return Ok(Some("secrets"));
    }
    let containers = ["containers", "initContainers", "ephemeralContainers"]
        .into_iter()
        .flat_map(|k| spec[k].as_array().into_iter().flatten());
    let mut has_config_map = false;
    for c in containers {
        for e in c["env"].as_array().into_iter().flatten() {
            if !e["valueFrom"]["secretKeyRef"].is_null() {
                return Ok(Some("secrets"));
            }
            has_config_map |= !e["valueFrom"]["configMapKeyRef"].is_null();
        }
        for e in c["envFrom"].as_array().into_iter().flatten() {
            if !e["secretRef"].is_null() {
                return Ok(Some("secrets"));
            }
            has_config_map |= !e["configMapRef"].is_null();
        }
    }
    let volumes = spec["volumes"].as_array().map_or(&[][..], Vec::as_slice);
    // A volume plugin's `secretRef` (rbd, cephfs, iscsi, flexVolume, ...) is a Secret
    // reference even on the types upstream otherwise allows.
    if volumes.iter().any(contains_secret_ref) {
        return Ok(Some("secrets"));
    }
    if has_config_map {
        return Ok(Some("configmaps"));
    }
    if non_empty(&spec["resourceClaims"]) {
        return Ok(Some("resourceclaims"));
    }
    for v in volumes {
        let Some(obj) = v.as_object() else {
            return Err(unknown_volume_type(v));
        };
        if obj.keys().all(|k| k == "name") {
            return Err(unknown_volume_type(v));
        }
        for (key, val) in obj {
            match key.as_str() {
                "name" => {}
                "configMap" => return Ok(Some("configmaps (via configmap volumes)")),
                "secret" => return Ok(Some("secrets (via secret volumes)")),
                "csi" => return Ok(Some("csidrivers (via CSI volumes)")),
                "glusterfs" => return Ok(Some("endpoints (via glusterFS volumes)")),
                "persistentVolumeClaim" => return Ok(Some("persistentvolumeclaims")),
                "ephemeral" => return Ok(Some("persistentvolumeclaims (via ephemeral volumes)")),
                "azureFile" => return Ok(Some("secrets (via azureFile volumes)")),
                "projected" => {
                    for s in val["sources"].as_array().into_iter().flatten() {
                        if !s["configMap"].is_null() {
                            return Ok(Some("configmaps (via projected volumes)"));
                        }
                        if !s["secret"].is_null() {
                            return Ok(Some("secrets (via projected volumes)"));
                        }
                        if !s["serviceAccountToken"].is_null() {
                            return Ok(Some("serviceaccounts (via projected volumes)"));
                        }
                        if !s["clusterTrustBundle"].is_null() {
                            return Ok(Some("clustertrustbundles"));
                        }
                        if !s["podCertificate"].is_null() {
                            return Ok(Some("podcertificates"));
                        }
                        if s["downwardAPI"].is_null() {
                            return Err(format!(
                                "unknown source for projected volume {:?}",
                                v["name"].as_str().unwrap_or_default()
                            ));
                        }
                    }
                }
                k if ALLOWED_VOLUMES.contains(&k) => {}
                _ => return Err(unknown_volume_type(v)),
            }
        }
    }
    Ok(None)
}

fn unknown_volume_type(v: &serde_json::Value) -> String {
    format!(
        "unknown volume type for volume  {:?}",
        v["name"].as_str().unwrap_or_default()
    )
}

fn contains_secret_ref(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Object(m) => m
            .iter()
            .any(|(k, v)| (k == "secretRef" && !v.is_null()) || contains_secret_ref(v)),
        serde_json::Value::Array(a) => a.iter().any(contains_secret_ref),
        _ => false,
    }
}

const NODE_RESTRICTION_LABEL_NAMESPACE: &str = "node-restriction.kubernetes.io";

/// Labels kubelet itself is known to set on its own Node object at registration, taken from
/// upstream's `k8s.io/kubelet/pkg/apis.KubeletLabels()` (release-1.36) — anything else in the
/// `kubernetes.io`/`k8s.io` namespace family is reserved for controllers/humans, not a node.
const KUBELET_LABELS: &[&str] = &[
    "kubernetes.io/hostname",
    "topology.kubernetes.io/zone",
    "topology.kubernetes.io/region",
    "failure-domain.beta.kubernetes.io/zone",
    "failure-domain.beta.kubernetes.io/region",
    "beta.kubernetes.io/instance-type",
    "node.kubernetes.io/instance-type",
    "kubernetes.io/os",
    "kubernetes.io/arch",
    "beta.kubernetes.io/os",
    "beta.kubernetes.io/arch",
];

/// Label namespaces kubelet may freely set under, per upstream's `KubeletLabelNamespaces()`.
const KUBELET_LABEL_NAMESPACES: &[&str] = &["kubelet.kubernetes.io", "node.kubernetes.io"];

fn label_namespace(key: &str) -> &str {
    key.split_once('/').map_or("", |(ns, _)| ns)
}

fn namespace_is_or_ends_with(namespace: &str, suffix: &str) -> bool {
    namespace == suffix || namespace.ends_with(&format!(".{suffix}"))
}

fn is_kubelet_label(key: &str) -> bool {
    KUBELET_LABELS.contains(&key)
        || KUBELET_LABEL_NAMESPACES
            .iter()
            .any(|ns| namespace_is_or_ends_with(label_namespace(key), ns))
}

fn is_kubernetes_label(key: &str) -> bool {
    let ns = label_namespace(key);
    namespace_is_or_ends_with(ns, "kubernetes.io") || namespace_is_or_ends_with(ns, "k8s.io")
}

/// Mirrors upstream's `getForbiddenLabels` (NodeRestriction admission,
/// `plugin/pkg/admission/noderestriction/admission.go`, release-1.36): a node may never
/// set/change a `node-restriction.kubernetes.io/*` label — that namespace exists precisely so
/// an RBAC-holding human/controller can place a trust marker a compromised kubelet cannot forge
/// for itself — nor any other `kubernetes.io`/`k8s.io` label outside the fixed set kubelet is
/// actually known to set (`is_kubelet_label`).
fn is_forbidden_node_label(key: &str) -> bool {
    namespace_is_or_ends_with(label_namespace(key), NODE_RESTRICTION_LABEL_NAMESPACE)
        || (is_kubernetes_label(key) && !is_kubelet_label(key))
}

/// First label key that changed value between `old`/`new` (mirrors upstream's
/// `getModifiedLabels`, which diffs both directions) AND is forbidden for a node to touch.
fn first_forbidden_modified_label(
    old: Option<&serde_json::Map<String, serde_json::Value>>,
    new: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let empty = serde_json::Map::new();
    let old = old.unwrap_or(&empty);
    let new = new.unwrap_or(&empty);
    old.keys()
        .chain(new.keys())
        .find(|k| old.get(k.as_str()) != new.get(k.as_str()) && is_forbidden_node_label(k))
        .cloned()
}

/// `true` for anything JSON would consider "actually set" — a bare absent/null field and an
/// explicit empty string/array both count as unset, matching how a real kubelet's client-go
/// struct marshals a zero-value field (it doesn't emit a literal `""`/`[]`, but some client
/// bodies do, and either must be treated as "no opinion", not as an assignment attempt).
fn field_is_set(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        _ => true,
    }
}

/// `true` if two possibly-array-or-null JSON values are the same once "absent" and "present but
/// empty" are treated as equivalent — needed for `spec.taints`/`metadata.ownerReferences` below,
/// since a client that never touches an empty array field commonly round-trips it as JSON
/// `null` instead of `[]`, which a plain `!=` would wrongly flag as "the node changed this".
fn array_or_null_eq(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    let is_empty = |v: &serde_json::Value| {
        matches!(v, serde_json::Value::Null)
            || matches!(v, serde_json::Value::Array(a) if a.is_empty())
    };
    if is_empty(a) && is_empty(b) {
        true
    } else {
        a == b
    }
}

/// NodeRestriction-equivalent admission for a `system:node:<name>` identity's own Node
/// create/update, mirroring upstream's `admitNode`
/// (`plugin/pkg/admission/noderestriction/admission.go`, release-1.36). `authorize_node` above
/// grants such an identity the same *broad* verb access upstream's own Node authorizer does
/// (full-object create/update/patch, not just `nodes/status`) and — like upstream — relies on
/// this check, not a narrower RBAC/authorizer grant, to restrict which fields that access can
/// actually touch. `old_node` is `None` on create.
///
/// `spec.podCIDR`/`spec.podCIDRs`/`spec.providerID` additionally get a from-empty-once-only
/// immutability check regardless of caller identity (`validate_node_spec_immutable`,
/// handlers/resource.rs) — upstream doesn't need an equivalent rule here because its
/// `system:node` ClusterRole never grants a plain (non-`status`) node update/patch at all, so a
/// kubelet can't reach `spec.podCIDR` in the first place. u7s's Node authorizer, by design,
/// grants that broader access instead (matching upstream's *newer*, admission-gated
/// `AuthorizeNodeWithSelectors` posture) — which makes this the ONLY thing stopping a
/// compromised kubelet from self-assigning its own pod CIDR / cloud-provider ID, so it is
/// forbidden unconditionally rather than only "once already set".
pub fn restrict_node_self_write(
    username: &str,
    groups: &[String],
    requested_name: &str,
    old_node: Option<&serde_json::Value>,
    new_node: &serde_json::Value,
) -> Result<(), String> {
    let Some(node_name) = node_identity(username, groups) else {
        return Ok(());
    };
    if requested_name != node_name {
        return Err(format!(
            "node {node_name:?} is not allowed to modify node {requested_name:?}"
        ));
    }

    let no_spec = serde_json::Value::Null;
    let old_spec = old_node.map_or(&no_spec, |n| &n["spec"]);
    let new_spec = &new_node["spec"];

    for field in ["podCIDR", "podCIDRs", "providerID", "configSource"] {
        if field_is_set(&new_spec[field]) && new_spec[field] != old_spec[field] {
            return Err(format!(
                "node {node_name:?} is not allowed to set spec.{field} — only a controller \
                 may assign it"
            ));
        }
    }

    // Taints/ownerReferences steer which workloads land on this node and who owns it; upstream
    // only checks these on UPDATE (a fresh registration's taints come from kubelet's own
    // `--register-with-taints` flag and are legitimate), hence the `old_node.is_some()` guard.
    if let Some(old) = old_node {
        if !array_or_null_eq(&new_spec["taints"], &old["spec"]["taints"]) {
            return Err(format!(
                "node {node_name:?} is not allowed to modify spec.taints"
            ));
        }
        if !array_or_null_eq(
            &new_node["metadata"]["ownerReferences"],
            &old["metadata"]["ownerReferences"],
        ) {
            return Err(format!(
                "node {node_name:?} is not allowed to modify metadata.ownerReferences"
            ));
        }
    }

    let old_labels = old_node.and_then(|n| n["metadata"]["labels"].as_object());
    let new_labels = new_node["metadata"]["labels"].as_object();
    if let Some(label) = first_forbidden_modified_label(old_labels, new_labels) {
        return Err(format!(
            "node {node_name:?} is not allowed to set label {label:?}"
        ));
    }

    Ok(())
}

/// Node authorization entry point. Returns `true` only for a genuine `system:node:<name>`
/// identity whose request targets something related to `<name>`'s own node; `false`
/// otherwise (including for every non-node caller), so callers must OR this with a normal
/// RBAC check rather than treat `false` as an explicit deny — matching upstream's
/// `DecisionNoOpinion` semantics, and how `AuthService::call` actually wires this in.
///
/// `raw_query` is the incoming request's raw HTTP query string (`req.uri().query()`), used
/// only to recognize kubelet's `fieldSelector=spec.nodeName=<node>` pod-list/watch pattern.
pub fn authorize(
    req: &AuthzRequest<'_>,
    raw_query: Option<&str>,
    graph: &NodeGraph,
    rbac_index: &RbacIndex,
) -> bool {
    let Some(node_name) = node_identity(req.username, req.groups) else {
        return false;
    };

    match (req.api_group, req.resource) {
        ("", "secrets") => authorize_referenced_object(req, |ns, name| {
            graph.secret_referenced(node_name, ns, name)
        }),
        ("", "configmaps") => authorize_referenced_object(req, |ns, name| {
            graph.configmap_referenced(node_name, ns, name)
        }),
        ("", "persistentvolumeclaims") => authorize_pvc(node_name, req, graph),
        ("", "persistentvolumes") => {
            req.verb == "get"
                && req.subresource.is_empty()
                && req
                    .name
                    .is_some_and(|pv| graph.pv_referenced(node_name, pv))
        }
        ("storage.k8s.io", "volumeattachments") => {
            req.verb == "get"
                && req.subresource.is_empty()
                && req
                    .name
                    .is_some_and(|va| graph.volume_attachment_on_node(node_name, va))
        }
        ("resource.k8s.io", "resourceclaims") => {
            req.verb == "get"
                && req.subresource.is_empty()
                && matches!((req.namespace, req.name), (Some(ns), Some(name))
                    if graph.resource_claim_referenced(node_name, ns, name))
        }
        ("", "serviceaccounts") => authorize_service_account(node_name, req, graph),
        ("certificates.k8s.io", "podcertificaterequests") => {
            authorize_pod_certificate_request(node_name, req, raw_query, graph)
        }
        ("coordination.k8s.io", "leases") => authorize_lease(node_name, req),
        ("storage.k8s.io", "csinodes") => authorize_csinode(node_name, req),
        ("resource.k8s.io", "resourceslices") => {
            authorize_resource_slice(node_name, req, raw_query)
        }
        ("", "nodes") => authorize_node(node_name, req),
        ("", "pods") => authorize_pod(node_name, req, raw_query, graph, rbac_index),
        // Resources upstream's node authorizer leaves to the static `system:node` rules. The
        // list is explicit so nothing else the role (or a stale copy of it) ever names becomes
        // reachable to every node; the verbs still come from the role itself.
        (group, resource) if STATIC_NODE_RESOURCES.contains(&(group, resource)) => {
            rbac::rules_allow(&rbac_index.cluster_role_rules(NODE_CLUSTER_ROLE), req)
        }
        _ => false,
    }
}

const STATIC_NODE_RESOURCES: &[(&str, &str)] = &[
    ("authentication.k8s.io", "tokenreviews"),
    ("authorization.k8s.io", "localsubjectaccessreviews"),
    ("authorization.k8s.io", "subjectaccessreviews"),
    ("", "services"),
    ("", "events"),
    ("events.k8s.io", "events"),
    ("", "endpoints"),
    ("certificates.k8s.io", "certificatesigningrequests"),
    ("certificates.k8s.io", "clustertrustbundles"),
    ("storage.k8s.io", "csidrivers"),
    ("node.k8s.io", "runtimeclasses"),
];

/// `get` of a ServiceAccount a pod on the node runs as, or `create` of its `token`.
/// Upstream gates SA `get` on `KubeletServiceAccountTokenForCredentialProviders` (Beta,
/// default on since 1.34) or `PodCertificateRequest` (GA, default on in 1.37); u7s has no
/// gate toggles, so the defaults are hard-wired and `get` is always graph-scoped.
fn authorize_service_account(node_name: &str, req: &AuthzRequest<'_>, graph: &NodeGraph) -> bool {
    match (req.subresource, req.verb) {
        ("token", _) => authorize_sa_token(node_name, req, graph),
        ("", "get") => authorize_referenced_object(req, |ns, name| {
            graph.service_account_used(node_name, ns, name)
        }),
        _ => false,
    }
}

/// Mirrors upstream's `authorizePodCertificateRequest`: create is open here (the
/// NodeRestriction admission checks the body), get follows the node edge, list/watch must
/// carry `spec.nodeName=<node>`; the status subresource is never a node's.
fn authorize_pod_certificate_request(
    node_name: &str,
    req: &AuthzRequest<'_>,
    raw_query: Option<&str>,
    graph: &NodeGraph,
) -> bool {
    if !req.subresource.is_empty() {
        return false;
    }
    match req.verb {
        "create" => true,
        "get" => matches!((req.namespace, req.name), (Some(ns), Some(name))
            if graph.pod_certificate_request_on_node(node_name, ns, name)),
        "list" | "watch" => field_selector_selects_node(
            raw_query,
            node_name,
            "certificates.k8s.io",
            "podcertificaterequests",
        ),
        _ => false,
    }
}

/// Replace one kind's graph edges from the store; returns the list revision to resume a
/// watch from.
pub async fn resync<S: u7s_store::Store>(
    store: &S,
    graph: &NodeGraph,
    kind: Synced,
) -> Result<u64, u7s_store::StoreError> {
    let resp = store
        .list(kind.prefix(), u7s_store::ListOptions::default())
        .await?;
    let objects = resp
        .items
        .iter()
        .filter_map(|obj| {
            let body = serde_json::from_slice(&obj.value).ok()?;
            Some((obj.key.clone(), obj.revision, body))
        })
        .collect();
    graph.replace_synced(kind, resp.revision, objects);
    Ok(resp.revision)
}

/// Mirror every write of `kind` (from any API path) into the graph by watching the store.
/// Always starts from a fresh list and relists (after a 1s pause when the watch lived under
/// 5s, so an instantly-ending watch can't spin), swapping the edges atomically,
/// whenever the watch ends or its history is compacted, like upstream's informer-backed
/// graph. Deliberate fail-closed deviation from upstream: while the relist itself is failing
/// the kind's edges are dropped (and again by `supervise_sync` if this task dies), because
/// serving grants from an unrefreshable graph could outlive a revocation.
pub async fn run_sync<S: u7s_store::Store>(
    store: std::sync::Arc<S>,
    graph: std::sync::Arc<NodeGraph>,
    kind: Synced,
) {
    use futures_util::StreamExt;
    use u7s_store::WatchEvent;
    loop {
        let mut rv = loop {
            match resync(&*store, &graph, kind).await {
                Ok(rv) => break rv,
                Err(e) => {
                    graph.replace_synced(kind, 0, Vec::new());
                    tracing::warn!("node graph {kind:?} sync: resync failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
            }
        };
        let started = tokio::time::Instant::now();
        match store.watch(kind.prefix(), rv).await {
            Ok(stream) => {
                let mut stream = std::pin::pin!(stream);
                while let Some(ev) = stream.next().await {
                    match ev {
                        WatchEvent::Added(o) | WatchEvent::Modified(o) => {
                            rv = rv.max(o.revision);
                            if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&o.value)
                            {
                                graph.apply_synced(kind, &o.key, o.revision, &body);
                            }
                        }
                        WatchEvent::Deleted { key, revision, .. } => {
                            rv = rv.max(revision);
                            if graph.remove_synced(kind, &key, revision) {
                                break;
                            }
                        }
                        WatchEvent::Bookmark { revision } => rv = rv.max(revision),
                        WatchEvent::Compacted { .. } => break,
                    }
                }
            }
            Err(e) => {
                tracing::warn!("node graph {kind:?} sync: watch failed: {e}");
            }
        }
        if started.elapsed() < std::time::Duration::from_secs(5) {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
}

/// Keep a graph-maintenance task alive. When `start`'s task exits (it only ever does so by
/// panicking), every edge of `kind` is dropped before the restart so a revoked grant cannot
/// outlive the dead watcher; the restarted task relists before granting anything again.
pub async fn supervise_sync<F, Fut>(graph: std::sync::Arc<NodeGraph>, kind: Synced, mut start: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    loop {
        let result = tokio::spawn(start()).await;
        graph.replace_synced(kind, 0, Vec::new());
        tracing::error!("node graph {kind:?} sync exited ({result:?}); grants cleared, restarting");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod_body(node_name: &str, sa: &str) -> serde_json::Value {
        serde_json::json!({
            "spec": {
                "nodeName": node_name,
                "serviceAccountName": sa,
                "volumes": [
                    {"name": "v1", "secret": {"secretName": "vol-secret"}},
                    {"name": "v2", "configMap": {"name": "vol-cm"}},
                    {"name": "v3", "persistentVolumeClaim": {"claimName": "vol-pvc"}},
                    {"name": "v4", "projected": {"sources": [
                        {"secret": {"name": "proj-secret"}},
                        {"configMap": {"name": "proj-cm"}},
                    ]}},
                ],
                "imagePullSecrets": [{"name": "pull-secret"}],
                "containers": [{
                    "name": "c",
                    "envFrom": [
                        {"secretRef": {"name": "envfrom-secret"}},
                        {"configMapRef": {"name": "envfrom-cm"}},
                    ],
                    "env": [
                        {"name": "A", "valueFrom": {"secretKeyRef": {"name": "envval-secret", "key": "k"}}},
                        {"name": "B", "valueFrom": {"configMapKeyRef": {"name": "envval-cm", "key": "k"}}},
                    ],
                }],
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn node_req<'a>(
        node: &'a str,
        groups: &'a [String],
        verb: &'a str,
        api_group: &'a str,
        resource: &'a str,
        subresource: &'a str,
        namespace: Option<&'a str>,
        name: Option<&'a str>,
    ) -> AuthzRequest<'a> {
        AuthzRequest {
            username: node,
            groups,
            verb,
            api_group,
            resource,
            subresource,
            namespace,
            name,
            non_resource_url: None,
        }
    }

    // -----------------------------------------------------------------------
    // extract_pod_edges: every reference kind the bead calls out must be found, and only
    // those — a missed one silently reopens the exact secret-exfiltration path this
    // authorizer exists to close; an over-eager one would falsely grant access.
    // -----------------------------------------------------------------------

    #[test]
    fn extract_pod_edges_finds_every_reference_kind() {
        let body = pod_body("node-a", "sa-a");
        let edges = extract_pod_edges("pod-a", &body);
        for expect in [
            "vol-secret",
            "proj-secret",
            "pull-secret",
            "envfrom-secret",
            "envval-secret",
        ] {
            assert!(
                edges.secrets.contains(expect),
                "must extract secret ref '{expect}' — a missed one lets a real kubelet's own \
                 mounted secret 403, breaking the pod it's supposed to run"
            );
        }
        for expect in ["vol-cm", "proj-cm", "envfrom-cm", "envval-cm"] {
            assert!(
                edges.configmaps.contains(expect),
                "must extract configmap ref '{expect}'"
            );
        }
        assert!(edges.pvcs.contains("vol-pvc"));
        assert_eq!(edges.service_account.as_deref(), Some("sa-a"));
        assert_eq!(edges.secrets.len(), 5, "must not invent extra secret refs");
    }

    #[test]
    fn extract_pod_edges_unscheduled_pod_has_no_node_name_and_is_never_registered() {
        // apply_pod must no-op for a pod with no nodeName — asserted via the graph, since
        // extract_pod_edges itself doesn't look at nodeName at all.
        let graph = NodeGraph::new();
        let body = serde_json::json!({"spec": {"serviceAccountName": "sa-a"}});
        graph.apply_pod("default", "pending-pod", &body);
        assert!(
            !graph.pod_on_node("", "default", "pending-pod"),
            "a pod with no nodeName must not be attributed to any node"
        );
    }

    // -----------------------------------------------------------------------
    // The bead's core invariant: node A's identity must reach only node A's own objects.
    // Each test below fails on a revert to a subject-full `system:node` binding (the bug),
    // because that binding path is gone — only this authorizer's graph check stands between
    // node A and node B's secrets/tokens/pods.
    // -----------------------------------------------------------------------

    /// A minimal pod body referencing exactly one Secret, distinct per pod — unlike
    /// `pod_body` above (which hardcodes the same reference names for every pod, fine for
    /// exercising extraction logic once but WRONG for a two-node fixture: if pod-a and pod-b
    /// referenced the same secret name, "node-a can read its own secret" and "node-a can
    /// read node-b's secret" would be indistinguishable).
    fn scoped_pod_body(node_name: &str, sa: &str, secret: &str) -> serde_json::Value {
        serde_json::json!({
            "spec": {
                "nodeName": node_name,
                "serviceAccountName": sa,
                "containers": [{"name": "c", "envFrom": [{"secretRef": {"name": secret}}]}],
            }
        })
    }

    fn seeded_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod(
            "default",
            "pod-a",
            &scoped_pod_body("node-a", "sa-a", "secret-a"),
        );
        graph.apply_pod(
            "default",
            "pod-b",
            &scoped_pod_body("node-b", "sa-b", "secret-b"),
        );
        graph
    }

    #[test]
    fn node_cannot_read_secret_referenced_only_by_another_nodes_pod() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        // node-a's identity asking for a secret only pod-b (on node-b) references.
        let req = node_req(
            "system:node:node-a",
            &groups,
            "get",
            "",
            "secrets",
            "",
            Some("default"),
            Some("secret-b"),
        );
        assert!(
            !authorize(&req, None, &graph, &idx),
            "a compromised node-a must NOT be able to read a secret mounted only by a pod on \
             node-b — that is exactly the cross-node secret exfiltration this authorizer exists \
             to stop"
        );
    }

    #[test]
    fn node_can_read_secret_referenced_by_its_own_pod() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "get",
            "",
            "secrets",
            "",
            Some("default"),
            Some("secret-a"),
        );
        assert!(
            authorize(&req, None, &graph, &idx),
            "node-a must still be able to read a secret its own pod actually mounts, or every \
             real pod on that node fails to start"
        );
    }

    fn ephemeral_pod_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod(
            "default",
            "eph-pod",
            &serde_json::json!({
                "spec": {
                    "nodeName": "node-a",
                    "volumes": [{"name": "scratch", "ephemeral": {"volumeClaimTemplate": {}}}],
                }
            }),
        );
        graph
    }

    fn get_pvc(node: &str, name: &str, graph: &NodeGraph) -> bool {
        get_pvc_in("default", node, name, graph)
    }

    fn get_pvc_in(ns: &str, node: &str, name: &str, graph: &NodeGraph) -> bool {
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            node,
            &groups,
            "get",
            "",
            "persistentvolumeclaims",
            "",
            Some(ns),
            Some(name),
        );
        authorize(&req, None, graph, &RbacIndex::new())
    }

    #[test]
    fn node_can_get_generic_ephemeral_volume_pvc_of_its_own_pod() {
        assert!(
            get_pvc(
                "system:node:node-a",
                "eph-pod-scratch",
                &ephemeral_pod_graph()
            ),
            "kubelet must read the `<pod>-<volume>` claim of an ephemeral volume or the pod \
             never leaves ContainerCreating"
        );
    }

    #[test]
    fn node_cannot_get_ephemeral_pvc_of_pod_on_another_node() {
        assert!(
            !get_pvc(
                "system:node:node-b",
                "eph-pod-scratch",
                &ephemeral_pod_graph()
            ),
            "a node must not read another node's ephemeral-volume claims"
        );
    }

    #[test]
    fn node_cannot_get_pvc_not_named_after_its_ephemeral_volume() {
        let graph = ephemeral_pod_graph();
        for name in ["eph-pod-other", "scratch", "eph-pod", "other-pod-scratch"] {
            assert!(
                !get_pvc("system:node:node-a", name, &graph),
                "ephemeral grant must cover only `<pod>-<volume>`, not '{name}'"
            );
        }
    }

    #[test]
    fn node_cannot_get_ephemeral_pvc_in_another_namespace() {
        let graph = ephemeral_pod_graph();
        assert!(
            get_pvc("system:node:node-a", "eph-pod-scratch", &graph),
            "precondition: the claim is readable in the pod's own namespace"
        );
        assert!(
            !get_pvc_in("other-ns", "system:node:node-a", "eph-pod-scratch", &graph),
            "the grant is scoped to the pod's namespace; a same-named claim elsewhere is another \
             tenant's data"
        );
    }

    // Upstream names the claim `<pod>-<volume>` too, so pod `a` + volume `b-c`
    // and pod `a-b` + volume `c` collide on `a-b-c`; both nodes are granted it.
    #[test]
    fn ephemeral_pvc_name_collision_grants_both_nodes_matching_upstream() {
        let graph = NodeGraph::new();
        for (pod, node, vol) in [("a", "node-a", "b-c"), ("a-b", "node-b", "c")] {
            graph.apply_pod(
                "default",
                pod,
                &serde_json::json!({
                    "spec": {"nodeName": node, "volumes": [{"name": vol, "ephemeral": {}}]}
                }),
            );
        }
        for node in ["node-a", "node-b"] {
            assert!(
                get_pvc(&format!("system:node:{node}"), "a-b-c", &graph),
                "{node} runs a pod whose ephemeral claim is `a-b-c`; upstream grants it too"
            );
        }
    }

    #[test]
    fn node_loses_ephemeral_pvc_access_when_pod_is_deleted() {
        let graph = ephemeral_pod_graph();
        assert!(
            get_pvc("system:node:node-a", "eph-pod-scratch", &graph),
            "precondition: a bound pod grants its claim, else the deny below proves nothing"
        );
        graph.remove_pod("default", "eph-pod");
        assert!(
            !get_pvc("system:node:node-a", "eph-pod-scratch", &graph),
            "access must not outlive the pod that justified it"
        );
    }

    #[test]
    fn unbound_ephemeral_pod_grants_no_pvc_access() {
        let graph = NodeGraph::new();
        let pod = |node: Option<&str>| {
            let mut spec = serde_json::json!({"volumes": [{"name": "scratch", "ephemeral": {}}]});
            if let Some(n) = node {
                spec["nodeName"] = n.into();
            }
            serde_json::json!({ "spec": spec })
        };
        let scheduled = NodeGraph::new();
        scheduled.apply_pod("default", "eph-pod", &pod(Some("node-a")));
        assert!(
            get_pvc("system:node:node-a", "eph-pod-scratch", &scheduled),
            "precondition: the same pod once scheduled grants its claim, else the deny below \
             proves nothing"
        );
        graph.apply_pod("default", "eph-pod", &pod(None));
        assert!(
            !get_pvc("system:node:node-a", "eph-pod-scratch", &graph),
            "an unscheduled pod belongs to no node, so no node may read its claims"
        );
    }

    #[test]
    fn node_cannot_mint_token_for_service_account_not_used_by_its_own_pods() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        // node-a asking to mint a token for sa-b, which only runs on node-b.
        let req = node_req(
            "system:node:node-a",
            &groups,
            "create",
            "",
            "serviceaccounts",
            "token",
            Some("default"),
            Some("sa-b"),
        );
        assert!(
            !authorize(&req, None, &graph, &idx),
            "node-a must NOT be able to mint a bound token for sa-b — sa-b belongs to a pod on \
             node-b, and a forged token is a direct escalation to whatever RBAC sa-b holds"
        );
    }

    #[test]
    fn node_can_mint_token_for_its_own_pods_service_account() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "create",
            "",
            "serviceaccounts",
            "token",
            Some("default"),
            Some("sa-a"),
        );
        assert!(
            authorize(&req, None, &graph, &idx),
            "node-a must be able to mint a projected token for sa-a, the ServiceAccount its \
             own pod actually runs as, or every in-cluster API call from that pod breaks"
        );
    }

    #[test]
    fn node_cannot_patch_status_of_a_pod_scheduled_on_another_node() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "patch",
            "",
            "pods",
            "status",
            Some("default"),
            Some("pod-b"),
        );
        assert!(
            !authorize(&req, None, &graph, &idx),
            "node-a must NOT be able to patch pod-b's status — pod-b runs on node-b; allowing \
             this lets one compromised kubelet forge status (podIP, phase) for pods everywhere, \
             feeding the pod-proxy SSRF surface"
        );
    }

    #[test]
    fn own_pod_status_get_and_log_are_denied_like_upstream() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        for (verb, sub) in [("get", "status"), ("get", "log"), ("create", "log")] {
            let req = node_req(
                "system:node:node-a",
                &groups,
                verb,
                "",
                "pods",
                sub,
                Some("default"),
                Some("pod-a"),
            );
            assert!(
                !authorize(&req, None, &graph, &idx),
                "{verb} pods/{sub} is not in upstream's node authorizer; a kubelet never needs \
                 it, and granting it widens a compromised node's read surface"
            );
        }
    }

    #[test]
    fn node_can_patch_status_of_its_own_pod() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "patch",
            "",
            "pods",
            "status",
            Some("default"),
            Some("pod-a"),
        );
        assert!(
            authorize(&req, None, &graph, &idx),
            "node-a must still be able to patch pod-a's own status — this is the routine \
             kubelet status-report path every running pod depends on"
        );
    }

    #[test]
    fn node_cannot_create_eviction_for_a_pod_scheduled_on_another_node() {
        // Regression test: u7s has no NodeRestriction admission plugin, so this authorizer is
        // the only thing stopping a compromised kubelet from evicting arbitrary pods cluster-
        // wide (upstream defers that restriction to admission and allows eviction
        // unconditionally at this layer — u7s must not copy that unconditional allow verbatim).
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "create",
            "",
            "pods",
            "eviction",
            Some("default"),
            Some("pod-b"),
        );
        assert!(
            !authorize(&req, None, &graph, &idx),
            "node-a must NOT be able to evict pod-b — pod-b runs on node-b; allowing this lets \
             one compromised kubelet evict any pod on any node cluster-wide"
        );
    }

    #[test]
    fn node_can_create_eviction_for_its_own_pod() {
        // Regression test: kubelet's node-pressure eviction path must actually
        // work end-to-end, not just have a matching ClusterRole rule that this authorizer's
        // `_ => false` fallback silently swallows for the "eviction" subresource.
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "create",
            "",
            "pods",
            "eviction",
            Some("default"),
            Some("pod-a"),
        );
        assert!(
            authorize(&req, None, &graph, &idx),
            "node-a must be able to evict pod-a, its own pod — otherwise kubelet's \
             node-pressure eviction workflow 403s for every pod it manages"
        );
    }

    #[test]
    fn node_pod_create_falls_back_to_the_system_node_cluster_role_rules_at_the_coarse_layer() {
        // Regression test for the coarse half of the mirror-pod-create wiring: this layer
        // can't tell a mirror pod from an ordinary one (no request body), so — mirroring
        // upstream, where the graph-based Node authorizer leaves pod-create to RBAC entirely —
        // it must defer to the `system:node` ClusterRole's own rule set instead of hard-denying
        // create. Reverting this arm back to an unconditional `false` never lets a create-pod
        // request reach `create_pod`'s body-level `authorize_pod_create` check at all, so a
        // kubelet's mirror-pod registration 403s before the body is even read.
        let idx = RbacIndex::new();
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:node",
            &serde_json::json!({"rules": [
                {"apiGroups": [""], "resources": ["pods"], "verbs": ["get", "list", "watch", "create", "delete"]}
            ]}),
        );
        let graph = NodeGraph::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "create",
            "",
            "pods",
            "",
            Some("default"),
            None,
        );
        assert!(
            authorize(&req, None, &graph, &idx),
            "a system:node identity's pod CREATE must reach the body-level \
             authorize_pod_create check, not be hard-denied before the body is even read"
        );
    }

    // -----------------------------------------------------------------------
    // authorize_pod_create: kubelet's mirror-pod registration path. A body-blind pass here
    // would let a compromised kubelet directly schedule arbitrary pods (bypassing the
    // scheduler) or forge another node's static-pod mirror — these tests fail if either gap
    // reopens.
    // -----------------------------------------------------------------------

    fn mirror_pod_body(node_name: &str) -> serde_json::Value {
        serde_json::json!({
            "metadata": {
                "annotations": { "kubernetes.io/config.mirror": "abc123" },
                "ownerReferences": [{
                    "apiVersion": "v1", "kind": "Node", "name": node_name,
                    "uid": "uid-1", "controller": true,
                }],
            },
            "spec": { "nodeName": node_name },
        })
    }

    fn create_result(body: &serde_json::Value) -> Result<(), PodCreateDenied> {
        authorize_pod_create(
            "system:node:node-a",
            &[NODES_GROUP.to_owned()],
            body,
            Some("uid-1"),
        )
    }

    #[test]
    fn node_can_create_a_mirror_pod_bound_to_itself() {
        assert!(
            create_result(&mirror_pod_body("node-a")).is_ok(),
            "a kubelet registering its own static pod as a mirror pod must be allowed to \
             create it — denying this breaks static pod support entirely"
        );
    }

    #[test]
    fn node_cannot_create_a_non_mirror_pod() {
        let body = serde_json::json!({"spec": {"nodeName": "node-a"}});
        assert!(
            create_result(&body).is_err(),
            "a node must NOT be able to create an ordinary (non-mirror) pod — that would let \
             a compromised kubelet directly schedule arbitrary pods onto itself, bypassing \
             the scheduler entirely"
        );
    }

    #[test]
    fn node_cannot_create_a_mirror_pod_bound_to_a_different_node() {
        assert!(
            create_result(&mirror_pod_body("node-b")).is_err(),
            "node-a must NOT be able to register a mirror pod claiming node-b — that would \
             let one compromised kubelet forge another node's static-pod mirror"
        );
    }

    #[test]
    fn mirror_pod_owner_reference_must_be_a_single_controller_ref_to_own_node_uid() {
        let mut cases: Vec<(&str, serde_json::Value)> = Vec::new();
        let with_owners = |owners: serde_json::Value| {
            let mut b = mirror_pod_body("node-a");
            b["metadata"]["ownerReferences"] = owners;
            b
        };
        let own = mirror_pod_body("node-a")["metadata"]["ownerReferences"][0].clone();
        let mut foreign_kind = own.clone();
        foreign_kind["kind"] = "ConfigMap".into();
        let mut other_node = own.clone();
        other_node["name"] = "node-b".into();
        let mut stale_uid = own.clone();
        stale_uid["uid"] = "other".into();
        let mut not_controller = own.clone();
        not_controller["controller"] = false.into();
        let mut blocks = own.clone();
        blocks["blockOwnerDeletion"] = true.into();
        cases.push(("none", with_owners(serde_json::json!([]))));
        cases.push(("two", with_owners(serde_json::json!([own.clone(), own]))));
        cases.push((
            "foreign kind",
            with_owners(serde_json::json!([foreign_kind])),
        ));
        cases.push(("other node", with_owners(serde_json::json!([other_node]))));
        cases.push(("uid mismatch", with_owners(serde_json::json!([stale_uid]))));
        cases.push((
            "not controller",
            with_owners(serde_json::json!([not_controller])),
        ));
        cases.push((
            "blockOwnerDeletion",
            with_owners(serde_json::json!([blocks])),
        ));
        for (name, body) in cases {
            assert!(
                create_result(&body).is_err(),
                "owner reference case {name:?} must be rejected — a mirror pod owned by \
                 anything but its own Node would let a kubelet attach pods to foreign owners \
                 or survive Node deletion GC"
            );
        }
    }

    #[test]
    fn mirror_pod_referencing_any_api_object_is_rejected_before_it_can_reach_the_graph() {
        let sites: Vec<(&str, serde_json::Value)> = vec![
            (
                "serviceAccountName",
                serde_json::json!({"serviceAccountName": "victim"}),
            ),
            (
                "volume secret",
                serde_json::json!({"volumes": [{"name": "v", "secret": {"secretName": "s"}}]}),
            ),
            (
                "volume configMap",
                serde_json::json!({"volumes": [{"name": "v", "configMap": {"name": "c"}}]}),
            ),
            (
                "volume pvc",
                serde_json::json!({"volumes": [{"name": "v", "persistentVolumeClaim": {"claimName": "p"}}]}),
            ),
            (
                "volume ephemeral",
                serde_json::json!({"volumes": [{"name": "v", "ephemeral": {"volumeClaimTemplate": {}}}]}),
            ),
            (
                "volume csi",
                serde_json::json!({"volumes": [{"name": "v", "csi": {"driver": "d"}}]}),
            ),
            (
                "volume azureFile",
                serde_json::json!({"volumes": [{"name": "v", "azureFile": {"secretName": "s", "shareName": "x"}}]}),
            ),
            (
                "volume rbd secretRef",
                serde_json::json!({"volumes": [{"name": "v", "rbd": {"secretRef": {"name": "s"}}}]}),
            ),
            (
                "projected secret",
                serde_json::json!({"volumes": [{"name": "v", "projected": {"sources": [{"secret": {"name": "s"}}]}}]}),
            ),
            (
                "projected configMap",
                serde_json::json!({"volumes": [{"name": "v", "projected": {"sources": [{"configMap": {"name": "c"}}]}}]}),
            ),
            (
                "projected serviceAccountToken",
                serde_json::json!({"volumes": [{"name": "v", "projected": {"sources": [{"serviceAccountToken": {"path": "t"}}]}}]}),
            ),
            (
                "volume glusterfs",
                serde_json::json!({"volumes": [{"name": "v", "glusterfs": {"endpoints": "e", "path": "p"}}]}),
            ),
            (
                "projected clusterTrustBundle",
                serde_json::json!({"volumes": [{"name": "v", "projected": {"sources": [{"clusterTrustBundle": {"name": "b", "path": "p"}}]}}]}),
            ),
            (
                "projected podCertificate",
                serde_json::json!({"volumes": [{"name": "v", "projected": {"sources": [{"podCertificate": {"signerName": "s", "keyType": "ED25519"}}]}}]}),
            ),
            (
                "env secretKeyRef",
                serde_json::json!({"containers": [{"name": "c", "env": [{"name": "A", "valueFrom": {"secretKeyRef": {"name": "s", "key": "k"}}}]}]}),
            ),
            (
                "env configMapKeyRef",
                serde_json::json!({"containers": [{"name": "c", "env": [{"name": "A", "valueFrom": {"configMapKeyRef": {"name": "c", "key": "k"}}}]}]}),
            ),
            (
                "envFrom secretRef",
                serde_json::json!({"containers": [{"name": "c", "envFrom": [{"secretRef": {"name": "s"}}]}]}),
            ),
            (
                "envFrom configMapRef",
                serde_json::json!({"containers": [{"name": "c", "envFrom": [{"configMapRef": {"name": "c"}}]}]}),
            ),
            (
                "initContainer env secretKeyRef",
                serde_json::json!({"initContainers": [{"name": "c", "env": [{"name": "A", "valueFrom": {"secretKeyRef": {"name": "s", "key": "k"}}}]}]}),
            ),
            (
                "initContainer envFrom configMapRef",
                serde_json::json!({"initContainers": [{"name": "c", "envFrom": [{"configMapRef": {"name": "c"}}]}]}),
            ),
            (
                "ephemeralContainer env secretKeyRef",
                serde_json::json!({"ephemeralContainers": [{"name": "c", "env": [{"name": "A", "valueFrom": {"secretKeyRef": {"name": "s", "key": "k"}}}]}]}),
            ),
            (
                "ephemeralContainer envFrom secretRef",
                serde_json::json!({"ephemeralContainers": [{"name": "c", "envFrom": [{"secretRef": {"name": "s"}}]}]}),
            ),
            (
                "imagePullSecrets",
                serde_json::json!({"imagePullSecrets": [{"name": "s"}]}),
            ),
            (
                "resourceClaims",
                serde_json::json!({"resourceClaims": [{"name": "rc"}]}),
            ),
        ];
        let mut rejected = 0;
        for (site, extra) in &sites {
            let mut body = mirror_pod_body("node-a");
            for (k, v) in extra.as_object().unwrap() {
                body["spec"][k] = v.clone();
            }
            let result = create_result(&body);
            assert!(
                result.is_err(),
                "mirror pod with {site} must be rejected: an accepted reference becomes a \
                 NodeGraph edge granting the node that Secret/ConfigMap/ServiceAccount token"
            );
            rejected += 1;
        }
        assert_eq!(rejected, sites.len());
    }

    #[test]
    fn mirror_pod_with_unrecognisable_volume_is_rejected_with_upstream_error_text() {
        let cases: Vec<(&str, serde_json::Value, &str)> = vec![
            (
                "name-only volume",
                serde_json::json!([{"name": "v"}]),
                "unknown volume type for volume  \"v\"",
            ),
            (
                "volume source this server does not know",
                serde_json::json!([{"name": "v", "futureVolume": {}}]),
                "unknown volume type for volume  \"v\"",
            ),
            (
                "non-object volume",
                serde_json::json!(["v"]),
                "unknown volume type for volume  \"\"",
            ),
            (
                "empty projected source",
                serde_json::json!([{"name": "v", "projected": {"sources": [{}]}}]),
                "unknown source for projected volume \"v\"",
            ),
        ];
        for (name, volumes, want) in cases {
            let mut body = mirror_pod_body("node-a");
            body["spec"]["volumes"] = volumes;
            let Err(PodCreateDenied::Forbidden(msg)) = create_result(&body) else {
                panic!("{name} must be rejected: a source-less volume would let a node slip past the API-reference check");
            };
            assert_eq!(
                msg,
                format!("error checking mirror pod for API references: {want}"),
                "{name}"
            );
        }
    }

    #[test]
    fn mirror_pod_image_pull_secrets_with_only_empty_names_are_admitted_like_upstream() {
        for pull_secrets in [
            serde_json::json!([{}]),
            serde_json::json!([{"name": ""}]),
            serde_json::json!([]),
        ] {
            let mut body = mirror_pod_body("node-a");
            body["spec"]["imagePullSecrets"] = pull_secrets.clone();
            assert!(
                create_result(&body).is_ok(),
                "{pull_secrets}: a nameless pull secret references no Secret, so a mirror pod \
                 carrying it must not be refused"
            );
        }
        let mut body = mirror_pod_body("node-a");
        body["spec"]["imagePullSecrets"] = serde_json::json!([{}, {"name": "s"}]);
        assert!(
            create_result(&body).is_err(),
            "a named pull secret next to an empty one still references a Secret"
        );
    }

    #[test]
    fn mirror_pod_create_distinguishes_missing_node_from_uid_problems() {
        let call = |uid: Option<&str>| {
            authorize_pod_create(
                "system:node:node-a",
                &[NODES_GROUP.to_owned()],
                &mirror_pod_body("node-a"),
                uid,
            )
        };
        assert_eq!(
            call(None),
            Err(PodCreateDenied::NodeNotFound("node-a".to_owned())),
            "a missing Node is NotFound, as upstream returns the lookup error unchanged"
        );
        assert!(
            matches!(call(Some("")), Err(PodCreateDenied::Forbidden(m)) if m.contains("no uid")),
            "a Node without a uid cannot be verified against, so the owner reference is refused"
        );
        assert!(
            matches!(call(Some("uid-2")), Err(PodCreateDenied::Forbidden(m)) if m.contains("UID mismatch")),
            "an owner reference naming another uid must be refused"
        );
        assert_eq!(call(Some("uid-1")), Ok(()));
    }

    #[test]
    fn mirror_pod_with_non_api_volumes_is_still_admitted() {
        let mut body = mirror_pod_body("node-a");
        body["spec"]["volumes"] = serde_json::json!([
            {"name": "a", "hostPath": {"path": "/x"}},
            {"name": "b", "emptyDir": {}},
            {"name": "c", "projected": {"sources": [{"downwardAPI": {}}]}},
        ]);
        body["spec"]["containers"] = serde_json::json!([
            {"name": "c", "env": [{"name": "A", "value": "1"}]}
        ]);
        assert!(
            create_result(&body).is_ok(),
            "static pods using hostPath/emptyDir/downwardAPI must still mirror — over-rejecting \
             breaks every static pod"
        );
    }

    #[test]
    fn node_can_list_pods_scoped_to_its_own_node_via_field_selector() {
        // Regression test: a real kubelet's pod informer lists ALL namespaces
        // (`GET /api/v1/pods?fieldSelector=spec.nodeName=<node>,...`, matching u7s's own
        // core.rs cluster-wide-pod-watch path and upstream's authorizePod, which never
        // checks GetNamespace() on this branch) — namespace is None here, not "default".
        // An earlier version of authorize_pod required a namespace unconditionally and
        // 403'd this exact request; caught live against a real apiserver, not by a unit
        // test with a namespace-carrying fixture that happened to sidestep the bug.
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "list",
            "",
            "pods",
            "",
            None,
            None,
        );
        assert!(
            authorize(
                &req,
                Some("fieldSelector=spec.nodeName%3Dnode-a%2Cstatus.phase!%3DSucceeded"),
                &graph,
                &idx
            ),
            "node-a's own pod informer (fieldSelector=spec.nodeName=node-a,...) must still be \
             authorized even as a cluster-wide (no-namespace) list — this is how a real \
             kubelet builds its whole view of cluster state"
        );
    }

    #[test]
    fn node_cannot_list_all_pods_with_another_nodes_field_selector() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "list",
            "",
            "pods",
            "",
            Some("default"),
            None,
        );
        assert!(
            !authorize(
                &req,
                Some("fieldSelector=spec.nodeName%3Dnode-b"),
                &graph,
                &idx
            ),
            "node-a must not be able to list node-b's pods by simply spoofing the \
             fieldSelector — the selector's node must match the caller's own identity"
        );
    }

    fn node_a_may_list_pods_with(query: &str) -> bool {
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "list",
            "",
            "pods",
            "",
            None,
            None,
        );
        authorize(&req, Some(query), &seeded_graph(), &RbacIndex::new())
    }

    #[test]
    fn escaped_comma_cannot_smuggle_the_node_term_past_the_parser() {
        // `\,` is a literal comma inside ONE term (value of status.phase), so the list handler
        // sees no spec.nodeName term and returns every pod, secrets-bearing env included. The
        // authorizer must read the selector exactly as the handler does.
        for q in [
            r"fieldSelector=status.phase!%3DFoo%5C%2Cspec.nodeName%3Dnode-a",
            r"fieldSelector=status.phase!=Foo\,spec.nodeName=node-a",
            r"fieldSelector=spec.nodeName%3Dnode-a%5C%2Cstatus.phase%3Dx",
            r"fieldSelector=spec.nodeName%5C%3Dnode-a",
        ] {
            assert!(
                !node_a_may_list_pods_with(q),
                "{q}: node-a must not list pods when the parsed selector has no unescaped \
                 spec.nodeName=node-a term"
            );
        }
    }

    #[test]
    fn unescaped_and_escaped_value_forms_authorize_like_the_parser_reads_them() {
        assert!(node_a_may_list_pods_with(
            "fieldSelector=spec.nodeName%3Dnode-a"
        ));
        assert!(node_a_may_list_pods_with(
            "fieldSelector=spec.nodeName%3D%3Dnode-a%2Cstatus.phase!%3DSucceeded"
        ));
        assert!(node_a_may_list_pods_with(
            "fieldSelector=status.phase!%3DFoo%2Cspec.nodeName%3Dnode-a&watch=true"
        ));
        // `\\` is a literal backslash, not an escape of the following comma.
        assert!(node_a_may_list_pods_with(
            r"fieldSelector=status.phase!%3DFoo%5C%5C%2Cspec.nodeName%3Dnode-a"
        ));
        assert!(
            !node_a_may_list_pods_with("fieldSelector=spec.nodeName!%3Dnode-a"),
            "a negated term does not scope the list to the node"
        );
    }

    #[test]
    fn malformed_or_duplicated_selector_is_not_authorized() {
        for q in [
            "fieldSelector=spec.nodeName%3Dnode-a%2Cbogus.field%3D1",
            "fieldSelector=spec.nodeName%3Dnode-a%2Cx",
            "fieldSelector=spec.nodeName%3Dnode-a&fieldSelector=status.phase%3DRunning",
            "fieldSelector=spec.nodeName%3Dnode-a%5Cx",
        ] {
            assert!(!node_a_may_list_pods_with(q), "{q}");
        }
    }

    #[test]
    fn node_cannot_get_or_patch_another_nodes_node_object() {
        let idx = RbacIndex::new();
        let graph = NodeGraph::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let get_req = node_req(
            "system:node:node-a",
            &groups,
            "get",
            "",
            "nodes",
            "",
            None,
            Some("node-b"),
        );
        assert!(
            !authorize(&get_req, None, &graph, &idx),
            "node-a must not be able to read node-b's Node object"
        );
        let patch_req = node_req(
            "system:node:node-a",
            &groups,
            "patch",
            "",
            "nodes",
            "status",
            None,
            Some("node-b"),
        );
        assert!(
            !authorize(&patch_req, None, &graph, &idx),
            "node-a must not be able to patch node-b's Node status"
        );
    }

    #[test]
    fn node_can_get_and_patch_its_own_node_object() {
        let idx = RbacIndex::new();
        let graph = NodeGraph::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let get_req = node_req(
            "system:node:node-a",
            &groups,
            "get",
            "",
            "nodes",
            "",
            None,
            Some("node-a"),
        );
        assert!(authorize(&get_req, None, &graph, &idx));
        let patch_req = node_req(
            "system:node:node-a",
            &groups,
            "patch",
            "",
            "nodes",
            "status",
            None,
            Some("node-a"),
        );
        assert!(authorize(&patch_req, None, &graph, &idx));
    }

    #[test]
    fn node_can_only_touch_its_own_named_lease() {
        let idx = RbacIndex::new();
        let graph = NodeGraph::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let own = node_req(
            "system:node:node-a",
            &groups,
            "update",
            "coordination.k8s.io",
            "leases",
            "",
            Some("kube-node-lease"),
            Some("node-a"),
        );
        assert!(authorize(&own, None, &graph, &idx));
        let other = node_req(
            "system:node:node-a",
            &groups,
            "update",
            "coordination.k8s.io",
            "leases",
            "",
            Some("kube-node-lease"),
            Some("node-b"),
        );
        assert!(
            !authorize(&other, None, &graph, &idx),
            "node-a must not be able to update node-b's heartbeat Lease"
        );
    }

    fn node_a_allowed(
        verb: &str,
        group: &str,
        resource: &str,
        subresource: &str,
        name: Option<&str>,
        query: Option<&str>,
    ) -> bool {
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            verb,
            group,
            resource,
            subresource,
            None,
            name,
        );
        authorize(&req, query, &NodeGraph::new(), &RbacIndex::new())
    }

    #[test]
    fn node_cannot_clobber_another_nodes_csinode() {
        for verb in ["get", "update", "patch", "delete"] {
            assert!(
                node_a_allowed(verb, "storage.k8s.io", "csinodes", "", Some("node-a"), None),
                "{verb} on its own CSINode is what kubelet's CSI registration does"
            );
            assert!(
                !node_a_allowed(verb, "storage.k8s.io", "csinodes", "", Some("node-b"), None),
                "{verb} on node-b's CSINode would let a compromised node break node-b's CSI drivers"
            );
        }
        assert!(
            !node_a_allowed("list", "storage.k8s.io", "csinodes", "", None, None),
            "upstream grants nodes no CSINode list/watch"
        );
    }

    #[test]
    fn node_cannot_create_a_lease_or_csinode_named_after_another_node() {
        let groups = vec![NODES_GROUP.to_owned()];
        for (group, resource) in [
            ("coordination.k8s.io", "leases"),
            ("storage.k8s.io", "csinodes"),
        ] {
            assert!(
                restrict_node_create("system:node:node-a", &groups, group, resource, "node-a")
                    .is_ok(),
                "{resource}: node-a must still create its own object"
            );
            assert!(
                restrict_node_create("system:node:node-a", &groups, group, resource, "node-b")
                    .is_err(),
                "{resource}: node-a creating node-b's object would spoof node-b before it registers"
            );
        }
        assert!(
            restrict_node_create("system:node:node-a", &groups, "", "configmaps", "node-b").is_ok(),
            "only leases and csinodes are name-bound"
        );
        assert!(
            restrict_node_create(
                "alice",
                &["system:masters".to_owned()],
                "coordination.k8s.io",
                "leases",
                "node-b"
            )
            .is_ok(),
            "non-node identities are not restricted"
        );
    }

    #[test]
    fn a_compromised_node_cannot_delete_another_nodes_dra_slices() {
        let group = "resource.k8s.io";
        let rs = "resourceslices";
        assert!(node_a_allowed(
            "deletecollection",
            group,
            rs,
            "",
            None,
            Some("fieldSelector=spec.nodeName%3Dnode-a")
        ));
        assert!(
            !node_a_allowed("deletecollection", group, rs, "", None, None),
            "an unscoped deletecollection would wipe every node's slices"
        );
        assert!(
            !node_a_allowed(
                "deletecollection",
                group,
                rs,
                "",
                None,
                Some("fieldSelector=spec.nodeName%3Dnode-b")
            ),
            "scoping to another node's slices must be refused"
        );
        for verb in ["get", "create", "update", "patch", "delete"] {
            assert!(
                node_a_allowed(verb, group, rs, "", Some("slice-1"), None),
                "{verb}: DRA drivers publish slices with node credentials; the handlers \
                 bind the object to the node"
            );
        }
        assert!(
            !node_a_allowed("update", group, rs, "status", Some("slice-1"), None),
            "slices have no node-writable subresource"
        );
        for verb in ["list", "watch"] {
            assert!(
                node_a_allowed(
                    verb,
                    group,
                    rs,
                    "",
                    None,
                    Some("fieldSelector=spec.nodeName%3Dnode-a")
                ),
                "{verb} scoped to own node is how a driver's slice informer starts"
            );
            assert!(
                !node_a_allowed(verb, group, rs, "", None, None),
                "unscoped {verb} would expose every node's devices"
            );
        }
    }

    #[test]
    fn node_resource_slice_writes_must_stay_bound_to_the_requesting_node() {
        let groups = vec![NODES_GROUP.to_owned()];
        let slice = |node: &str| serde_json::json!({"spec": {"nodeName": node}});
        let check = |old: Option<&serde_json::Value>, new: Option<&serde_json::Value>| {
            restrict_node_resource_slice(
                "system:node:node-a",
                &groups,
                "resource.k8s.io",
                "resourceslices",
                old,
                new,
            )
        };
        let (a, b) = (slice("node-a"), slice("node-b"));
        assert!(check(None, Some(&a)).is_ok(), "own create");
        assert!(check(Some(&a), Some(&a)).is_ok(), "own update");
        assert!(check(Some(&a), None).is_ok(), "own delete");
        assert!(
            check(None, Some(&b)).is_err(),
            "forging another node's slice"
        );
        assert!(
            check(Some(&b), None).is_err(),
            "deleting another node's slice"
        );
        assert!(
            check(Some(&b), Some(&b)).is_err(),
            "updating another node's slice"
        );
        assert!(
            check(Some(&b), Some(&a)).is_err(),
            "stealing another node's slice"
        );
        assert!(
            check(Some(&a), Some(&b)).is_err(),
            "re-homing own slice onto another node"
        );
        assert!(
            check(None, Some(&serde_json::json!({"spec": {"allNodes": true}}))).is_err(),
            "a node may not publish a cluster-wide slice"
        );
        assert!(
            restrict_node_resource_slice(
                "alice",
                &[],
                "resource.k8s.io",
                "resourceslices",
                None,
                Some(&b)
            )
            .is_ok(),
            "non-node identities are not restricted"
        );
    }

    #[test]
    fn slice_deletecollection_selector_shapes_that_could_widen_scope_are_refused() {
        let denied = [
            ("fieldSelector=spec.nodeName!%3Dnode-a", "!= is not an equality pin"),
            ("fieldSelector=spec.nodeName%20in%20(node-a)", "set-based syntax is not a field selector"),
            ("fieldSelector=spec.nodeName%20notin%20(node-b)", "set-based negation"),
            (
                "fieldSelector=spec.nodeName%3Dnode-a&fieldSelector=spec.driver%3Dx",
                "duplicate params: the handler reads one, so the authorizer must not pick the other",
            ),
            (
                "fieldSelector=spec.driver%3Dx&fieldSelector=spec.nodeName%3Dnode-a",
                "duplicate params in the opposite order",
            ),
            ("fieldSelector=spec.driver%3Dx", "no nodeName term"),
            ("labelSelector=spec.nodeName%3Dnode-a", "label selector is not a field selector"),
            ("fieldSelector=", "empty selector selects everything"),
        ];
        for (query, why) in denied {
            assert!(
                !node_a_allowed(
                    "deletecollection",
                    "resource.k8s.io",
                    "resourceslices",
                    "",
                    None,
                    Some(query)
                ),
                "{query}: {why}"
            );
        }
        assert!(
            node_a_allowed(
                "deletecollection",
                "resource.k8s.io",
                "resourceslices",
                "",
                None,
                Some("fieldSelector=spec.driver%3Dx%2Cspec.nodeName%3Dnode-a")
            ),
            "extra ANDed terms only narrow the delete, so they stay allowed"
        );
    }

    #[test]
    fn non_node_identity_gets_no_opinion_regardless_of_graph_state() {
        // A plain authenticated user (not system:node:*) must never be granted anything by
        // this authorizer — it must fall straight through to RBAC, unaffected.
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec!["system:authenticated".to_owned()];
        let req = node_req(
            "alice",
            &groups,
            "get",
            "",
            "secrets",
            "",
            Some("default"),
            Some("secret-a"),
        );
        assert!(!authorize(&req, None, &graph, &idx));
    }

    #[test]
    fn cn_without_the_system_nodes_group_is_not_treated_as_a_node() {
        // The CN half of an x509 subject is client-chosen; only the issuing CA controls O.
        // Trusting CN alone would let anyone self-sign a "system:node:victim" CN and inherit
        // victim's scoped access without ever being a real node.
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec!["system:authenticated".to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "get",
            "",
            "secrets",
            "",
            Some("default"),
            Some("secret-a"),
        );
        assert!(!authorize(&req, None, &graph, &idx));
    }

    #[test]
    fn unsubdivided_resource_falls_back_to_the_system_node_cluster_role_rules() {
        // "services" isn't graph-scoped (matches upstream); a node must still get it from the
        // ClusterRole's own (unbound) rules, not from the emptied ClusterRoleBinding.
        let idx = RbacIndex::new();
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:node",
            &serde_json::json!({"rules": [
                {"apiGroups": [""], "resources": ["services"], "verbs": ["get", "list", "watch"]}
            ]}),
        );
        let graph = NodeGraph::new();
        let groups = vec![NODES_GROUP.to_owned()];
        let req = node_req(
            "system:node:node-a",
            &groups,
            "list",
            "",
            "services",
            "",
            None,
            None,
        );
        assert!(
            authorize(&req, None, &graph, &idx),
            "a resource the Node authorizer doesn't subdivide must still fall back to the \
             system:node ClusterRole's rules, or kubelet's service-discovery informer breaks \
             even though the ClusterRole itself was never touched by this fix"
        );
    }

    #[test]
    fn removed_pod_no_longer_authorizes_access_to_what_it_referenced() {
        let graph = seeded_graph();
        let idx = RbacIndex::new();
        let groups = vec![NODES_GROUP.to_owned()];
        graph.remove_pod("default", "pod-a");
        let req = node_req(
            "system:node:node-a",
            &groups,
            "get",
            "",
            "secrets",
            "",
            Some("default"),
            Some("secret-a"),
        );
        assert!(
            !authorize(&req, None, &graph, &idx),
            "once pod-a is hard-deleted, node-a must lose access to what only pod-a \
             referenced — permissions must not outlive the object that granted them"
        );
    }

    // -----------------------------------------------------------------------
    // restrict_node_self_write: node_authz's own-node "" subresource grant above hands a
    // system:node identity update/patch on the FULL Node object, not just status — this is the
    // NodeRestriction-equivalent admission that must narrow it back down, or a single
    // compromised kubelet can rewrite its own Node's networking/scheduling fields (SSRF via a
    // forged podCIDR, workload steering via forged taints/labels) with nothing else in u7s
    // standing in the way.
    // -----------------------------------------------------------------------

    fn own_node(fields: serde_json::Value) -> serde_json::Value {
        let mut body = serde_json::json!({"metadata": {"name": "node-a"}, "spec": {}});
        if let Some(spec) = fields.get("spec") {
            body["spec"] = spec.clone();
        }
        if let Some(metadata) = fields.get("metadata") {
            for (k, v) in metadata.as_object().unwrap() {
                body["metadata"][k] = v.clone();
            }
        }
        body
    }

    #[test]
    fn node_cannot_set_its_own_pod_cidr_from_empty() {
        let groups = vec![NODES_GROUP.to_owned()];
        let old = own_node(serde_json::json!({}));
        let new = own_node(serde_json::json!({"spec": {"podCIDR": "10.244.99.0/24"}}));
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-a", Some(&old), &new)
                .is_err(),
            "a compromised kubelet must not be able to self-assign spec.podCIDR — this is the \
             live-confirmed PATCH (empty -> attacker value, 200 OK) this admission check exists \
             to close, since only kube-controller-manager's node-ipam-controller may assign it"
        );
    }

    #[test]
    fn node_cannot_set_its_own_taints() {
        let groups = vec![NODES_GROUP.to_owned()];
        let old = own_node(serde_json::json!({}));
        let new = own_node(serde_json::json!({"spec": {"taints": [
            {"key": "evil", "effect": "NoSchedule"}
        ]}}));
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-a", Some(&old), &new)
                .is_err(),
            "a compromised kubelet must not be able to add/remove its own taints — that would \
             let it steer disallowed workloads onto (or away from) itself"
        );
    }

    #[test]
    fn node_cannot_set_provider_id_or_config_source() {
        let groups = vec![NODES_GROUP.to_owned()];
        let old = own_node(serde_json::json!({}));
        for (field, value) in [
            (
                "providerID",
                serde_json::json!("aws:///us-east-1a/i-abc123"),
            ),
            (
                "configSource",
                serde_json::json!({"configMap": {"name": "evil"}}),
            ),
        ] {
            let mut new = own_node(serde_json::json!({}));
            new["spec"][field] = value;
            assert!(
                restrict_node_self_write("system:node:node-a", &groups, "node-a", Some(&old), &new)
                    .is_err(),
                "a compromised kubelet must not be able to set spec.{field} — configSource is a \
                 documented view-escalation vector upstream forbids for the same reason"
            );
        }
    }

    #[test]
    fn node_cannot_set_a_node_restriction_label_on_itself() {
        let groups = vec![NODES_GROUP.to_owned()];
        let old = own_node(serde_json::json!({}));
        let new = own_node(serde_json::json!({"metadata": {"labels": {
            "node-restriction.kubernetes.io/trusted": "true"
        }}}));
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-a", Some(&old), &new)
                .is_err(),
            "a compromised kubelet must not be able to forge a node-restriction.kubernetes.io/* \
             label on itself — that namespace exists so only RBAC-holding humans/controllers, \
             never a node, can place a trust marker workloads are scheduled against"
        );
    }

    #[test]
    fn node_can_still_register_itself_with_ordinary_kubelet_labels_and_taints() {
        // The kubelet registration flow this fix must not break: a fresh node's CREATE body
        // legitimately carries standard kubernetes.io labels and --register-with-taints.
        let groups = vec![NODES_GROUP.to_owned()];
        let new = own_node(serde_json::json!({
            "metadata": {"labels": {
                "kubernetes.io/hostname": "node-a",
                "kubernetes.io/os": "linux",
                "kubernetes.io/arch": "amd64",
            }},
            "spec": {"taints": [{"key": "node.kubernetes.io/not-ready", "effect": "NoSchedule"}]},
        }));
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-a", None, &new).is_ok(),
            "kubelet's own node registration (standard labels + --register-with-taints) must \
             still succeed, or every real node in the cluster fails to join"
        );
    }

    #[test]
    fn node_cannot_register_itself_with_a_pod_cidr_already_set() {
        // Unlike taints/labels, a FRESH node must never carry podCIDR/providerID either — only
        // a controller assigns those, never kubelet itself, even at first registration.
        let groups = vec![NODES_GROUP.to_owned()];
        let new = own_node(serde_json::json!({"spec": {"podCIDR": "10.244.5.0/24"}}));
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-a", None, &new).is_err(),
            "a node registering itself must not be able to walk in already claiming a \
             podCIDR — that value is controller-assigned, never kubelet-chosen"
        );
    }

    #[test]
    fn node_can_still_patch_its_own_unrelated_spec_fields() {
        // A narrow-but-real allowance: unschedulable is a legitimate field kubelet's own
        // drain/cordon-adjacent logic can toggle on itself, and isn't in any forbidden set
        // above — this must stay Ok or the fix has silently become "node can never PATCH
        // itself at all", failing every real heartbeat-adjacent path in a different way.
        let groups = vec![NODES_GROUP.to_owned()];
        let old = own_node(serde_json::json!({}));
        let new = own_node(serde_json::json!({"spec": {"unschedulable": true}}));
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-a", Some(&old), &new)
                .is_ok(),
            "fields outside the upstream-mirrored forbidden set must remain writable, or this \
             fix over-restricts far beyond what NodeRestriction actually blocks"
        );
    }

    #[test]
    fn node_cannot_modify_a_different_nodes_object() {
        let groups = vec![NODES_GROUP.to_owned()];
        let old = serde_json::json!({"metadata": {"name": "node-b"}, "spec": {}});
        let new =
            serde_json::json!({"metadata": {"name": "node-b"}, "spec": {"unschedulable": true}});
        assert!(
            restrict_node_self_write("system:node:node-a", &groups, "node-b", Some(&old), &new)
                .is_err(),
            "node-a's identity must not be able to touch node-b's Node object at all, \
             regardless of which field — own-node scoping must hold even if some other bug \
             ever let the request reach this admission check"
        );
    }

    #[test]
    fn non_node_identity_is_never_restricted_by_this_check() {
        // kube-controller-manager's node-ipam-controller (a controller/SA identity, never
        // system:node) must retain its empty -> valid podCIDR assignment path untouched, or
        // this fix breaks every real cluster's node bring-up.
        let old = serde_json::json!({"metadata": {"name": "node-a"}, "spec": {}});
        let new = serde_json::json!({
            "metadata": {"name": "node-a"},
            "spec": {"podCIDR": "10.244.7.0/24", "taints": [{"key": "x", "effect": "NoSchedule"}]},
        });
        assert!(
            restrict_node_self_write("kube-controller-manager", &[], "node-a", Some(&old), &new)
                .is_ok(),
            "a non-system:node caller (KCM, an admin) must be completely unaffected by this \
             check — it exists only to narrow what a NODE's own identity can write"
        );
    }

    // -----------------------------------------------------------------------
    // PersistentVolume scoping: pod -> pvc -> pv path. The index carries the real seeded
    // `system:node` rule (`persistentvolumes get`), so these fail if `authorize` falls back to
    // the static rule match for PVs.
    // -----------------------------------------------------------------------

    fn node_role_index() -> RbacIndex {
        let idx = RbacIndex::new();
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:node",
            &serde_json::json!({
                "metadata": {"name": "system:node"},
                "rules": [{"apiGroups": [""],
                    "resources": ["persistentvolumeclaims", "persistentvolumes"],
                    "verbs": ["get"]}],
            }),
        );
        idx
    }

    fn pod_with_claim(node: &str, claim: &str) -> serde_json::Value {
        serde_json::json!({"spec": {"nodeName": node, "volumes": [
            {"name": "v", "persistentVolumeClaim": {"claimName": claim}}]}})
    }

    fn pv_claimed_by(ns: &str, claim: &str) -> serde_json::Value {
        serde_json::json!({"spec": {"claimRef": {"namespace": ns, "name": claim}}})
    }

    fn node_pv_verb(graph: &NodeGraph, node: &str, verb: &str, pv: Option<&str>) -> bool {
        let groups = vec![NODES_GROUP.to_owned()];
        let user = format!("system:node:{node}");
        let req = node_req(&user, &groups, verb, "", "persistentvolumes", "", None, pv);
        authorize(&req, None, graph, &node_role_index())
    }

    fn pv_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        graph.apply_pod("default", "pod-b", &pod_with_claim("node-b", "claim-b"));
        graph.apply_pv("pv-a", &pv_claimed_by("default", "claim-a"));
        graph.apply_pv("pv-b", &pv_claimed_by("default", "claim-b"));
        graph.apply_pv("pv-unused", &pv_claimed_by("default", "claim-unused"));
        graph
    }

    #[test]
    fn node_can_get_the_pv_bound_to_its_own_pods_claim() {
        let graph = pv_graph();
        assert!(
            node_pv_verb(&graph, "node-a", "get", Some("pv-a")),
            "kubelet must read the PV behind its pod's claim or the volume never mounts"
        );
    }

    #[test]
    fn node_can_get_the_pv_of_its_pods_generic_ephemeral_claim() {
        let graph = NodeGraph::new();
        graph.apply_pod(
            "default",
            "eph",
            &serde_json::json!({"spec": {"nodeName": "node-a", "volumes": [
                {"name": "scratch", "ephemeral": {"volumeClaimTemplate": {}}}]}}),
        );
        graph.apply_pv("pv-eph", &pv_claimed_by("default", "eph-scratch"));
        assert!(
            node_pv_verb(&graph, "node-a", "get", Some("pv-eph")),
            "the PV behind a `<pod>-<volume>` ephemeral claim must be readable or the pod never starts"
        );
        assert!(!node_pv_verb(&graph, "node-b", "get", Some("pv-eph")));
    }

    #[test]
    fn node_cannot_get_a_pv_no_pod_on_it_claims() {
        let graph = pv_graph();
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-unused")),
            "an unrelated PV exposes CSI volumeAttributes and secret refs to any compromised node"
        );
        assert!(!node_pv_verb(&graph, "node-a", "get", Some("no-such-pv")));
    }

    #[test]
    fn node_cannot_get_the_pv_of_another_nodes_pod() {
        let graph = pv_graph();
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-b")),
            "node-a must not read the PV backing a pod that runs on node-b"
        );
        assert!(node_pv_verb(&graph, "node-b", "get", Some("pv-b")));
    }

    #[test]
    fn pv_claimed_by_a_same_named_pvc_in_another_namespace_is_denied() {
        let graph = pv_graph();
        graph.apply_pv("pv-other-ns", &pv_claimed_by("other-ns", "claim-a"));
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-other-ns")),
            "a same-named claim in another namespace is not the pod's claim"
        );
    }

    #[test]
    fn pv_claimref_changing_away_revokes_access() {
        let graph = pv_graph();
        graph.apply_pv("pv-a", &pv_claimed_by("default", "someone-else"));
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-a")),
            "a PV re-bound to another claim must stop being readable by the old claim's node"
        );
        graph.apply_pv("pv-a", &serde_json::json!({"spec": {}}));
        assert!(!node_pv_verb(&graph, "node-a", "get", Some("pv-a")));
        graph.apply_pv("pv-a", &pv_claimed_by("default", "claim-a"));
        assert!(node_pv_verb(&graph, "node-a", "get", Some("pv-a")));
    }

    #[test]
    fn pvc_volume_name_is_not_an_input_to_the_pv_graph() {
        // Structural: apply_pod only sees the pod (claim names), so a PVC's spec.volumeName has
        // no path into the graph; grants come solely from PV claimRef edges.
        let graph = pv_graph();
        graph.apply_pod("tenant", "evil", &pod_with_claim("node-a", "forged"));
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-b")),
            "a tenant PVC naming a victim PV in spec.volumeName must not grant that PV; only the PV's claimRef counts"
        );
        assert!(!node_pv_verb(&graph, "node-a", "get", Some("pv-unused")));
    }

    #[test]
    fn pre_bound_pv_is_readable_before_the_pvc_is_bound() {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        graph.apply_pv("pre-bound", &pv_claimed_by("default", "claim-a"));
        assert!(
            node_pv_verb(&graph, "node-a", "get", Some("pre-bound")),
            "upstream grants on the PV's claimRef alone; the PVC need not be bound yet"
        );
    }

    #[test]
    fn deleting_the_pv_revokes_access() {
        let graph = pv_graph();
        graph.remove_pv("pv-a");
        assert!(!node_pv_verb(&graph, "node-a", "get", Some("pv-a")));
    }

    #[test]
    fn deleting_the_pod_revokes_pv_access() {
        let graph = pv_graph();
        graph.remove_pod("default", "pod-a");
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-a")),
            "a node must lose the PV once its pod is gone"
        );
    }

    #[test]
    fn pv_with_incomplete_claimref_grants_nothing() {
        let graph = pv_graph();
        graph.apply_pv(
            "half",
            &serde_json::json!({"spec": {"claimRef": {"namespace": "default"}}}),
        );
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("half")),
            "a claimRef without a name must not match any claim"
        );
    }

    #[test]
    fn node_can_only_get_pvs_never_list_watch_or_write_them() {
        let graph = pv_graph();
        for verb in ["list", "watch", "update", "patch", "delete", "create"] {
            assert!(
                !node_pv_verb(&graph, "node-a", verb, Some("pv-a")),
                "{verb} on a PV must stay denied even for the node's own PV"
            );
        }
        assert!(!node_pv_verb(&graph, "node-a", "list", None));
    }

    #[test]
    fn pv_edges_are_replaced_atomically_on_resync() {
        let graph = pv_graph();
        graph.replace_synced(
            Synced::Pvs,
            1,
            vec![(
                "/registry/persistentvolumes/pv-new".to_owned(),
                1,
                pv_claimed_by("default", "claim-a"),
            )],
        );
        assert!(node_pv_verb(&graph, "node-a", "get", Some("pv-new")));
        assert!(!node_pv_verb(&graph, "node-a", "get", Some("pv-a")));
        assert!(!node_pv_verb(&graph, "node-b", "get", Some("pv-b")));
    }

    #[tokio::test]
    async fn pv_writes_through_the_store_reach_the_graph() {
        use u7s_store::{SqliteStore, Store};
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").unwrap());
        let graph = std::sync::Arc::new(NodeGraph::new());
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        tokio::spawn(run_sync(store.clone(), graph.clone(), Synced::Pvs));

        let key = "/registry/persistentvolumes/pv-a";
        store
            .put(
                key,
                bytes::Bytes::from(
                    r#"{"spec":{"claimRef":{"namespace":"default","name":"claim-a"}}}"#,
                ),
                None,
            )
            .await
            .unwrap();
        wait_for(|| node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        store
            .put(
                key,
                bytes::Bytes::from(
                    r#"{"spec":{"claimRef":{"namespace":"default","name":"other"}}}"#,
                ),
                None,
            )
            .await
            .unwrap();
        wait_for(|| !node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        store
            .put(
                key,
                bytes::Bytes::from(
                    r#"{"spec":{"claimRef":{"namespace":"default","name":"claim-a"}}}"#,
                ),
                None,
            )
            .await
            .unwrap();
        wait_for(|| node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        store.delete(key, None).await.unwrap();
        wait_for(|| !node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
    }

    #[tokio::test]
    async fn dead_pv_sync_task_cannot_leave_a_revoked_grant_in_place() {
        let graph = std::sync::Arc::new(pv_graph());
        assert!(node_pv_verb(&graph, "node-a", "get", Some("pv-a")));
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = starts.clone();
        let supervisor = tokio::spawn(supervise_sync(graph.clone(), Synced::Pvs, move || {
            let first = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            async move {
                if first {
                    panic!("simulated watcher death");
                }
                std::future::pending::<()>().await
            }
        }));
        wait_for(|| starts.load(std::sync::atomic::Ordering::SeqCst) >= 2).await;
        assert!(
            !node_pv_verb(&graph, "node-a", "get", Some("pv-a")),
            "after the watcher died the graph is stale, so every PV grant must be dropped until a relist"
        );
        supervisor.abort();
    }

    /// Delegates to an in-memory store; `list` fails while `fail_list` is set, and `watch`
    /// ends at once, flipping `fail_list` so the relist after it fails too.
    struct FlakyPvStore {
        inner: u7s_store::SqliteStore,
        fail_list: std::sync::atomic::AtomicBool,
        list_calls: std::sync::atomic::AtomicUsize,
        watch_calls: std::sync::atomic::AtomicUsize,
        fail_relist_after_end: bool,
        end_first_watch: bool,
        end_every_watch: bool,
    }

    impl FlakyPvStore {
        fn new(
            fail_list: bool,
            end_first_watch: bool,
            fail_relist_after_end: bool,
        ) -> std::sync::Arc<Self> {
            std::sync::Arc::new(Self {
                inner: u7s_store::SqliteStore::new(":memory:").unwrap(),
                fail_list: fail_list.into(),
                list_calls: 0.into(),
                watch_calls: 0.into(),
                fail_relist_after_end,
                end_first_watch,
                end_every_watch: false,
            })
        }
    }

    impl u7s_store::Store for FlakyPvStore {
        fn get(
            &self,
            key: impl Into<String> + Send,
        ) -> impl std::future::Future<Output = u7s_store::Result<Option<u7s_store::StoreObject>>> + Send
        {
            self.inner.get(key)
        }

        fn list(
            &self,
            prefix: impl Into<String> + Send,
            opts: u7s_store::ListOptions,
        ) -> impl std::future::Future<Output = u7s_store::Result<u7s_store::ListResponse>> + Send
        {
            use std::sync::atomic::Ordering::SeqCst;
            self.list_calls.fetch_add(1, SeqCst);
            let fail = self.fail_list.load(SeqCst);
            let fut = self.inner.list(prefix, opts);
            async move {
                if fail {
                    return Err(u7s_store::StoreError::Compacted {
                        requested: 0,
                        horizon: 0,
                    });
                }
                fut.await
            }
        }

        fn put(
            &self,
            key: impl Into<String> + Send,
            value: bytes::Bytes,
            expected_revision: Option<u64>,
        ) -> impl std::future::Future<Output = u7s_store::Result<u64>> + Send {
            self.inner.put(key, value, expected_revision)
        }

        fn delete(
            &self,
            key: impl Into<String> + Send,
            expected_revision: Option<u64>,
        ) -> impl std::future::Future<Output = u7s_store::Result<(u64, bytes::Bytes)>> + Send
        {
            self.inner.delete(key, expected_revision)
        }

        fn watch(
            &self,
            _prefix: &str,
            _from_revision: u64,
        ) -> impl std::future::Future<
            Output = u7s_store::Result<
                impl futures_core::Stream<Item = u7s_store::WatchEvent> + Send + 'static,
            >,
        > + Send {
            use std::sync::atomic::Ordering::SeqCst;
            let first = (self.watch_calls.fetch_add(1, SeqCst) == 0 && self.end_first_watch)
                || self.end_every_watch;
            if first && self.fail_relist_after_end {
                self.fail_list.store(true, SeqCst);
            }
            std::future::ready(Ok(futures_util::stream::unfold((), move |()| async move {
                if first {
                    None
                } else {
                    std::future::pending::<Option<(u7s_store::WatchEvent, ())>>().await
                }
            })))
        }

        fn list_namespace_objects(
            &self,
            namespace: &str,
        ) -> impl std::future::Future<Output = u7s_store::Result<Vec<u7s_store::StoreObject>>> + Send
        {
            self.inner.list_namespace_objects(namespace)
        }

        fn delete_namespace_resources(
            &self,
            namespace: &str,
        ) -> impl std::future::Future<Output = u7s_store::Result<Vec<String>>> + Send {
            self.inner.delete_namespace_resources(namespace)
        }

        fn compaction_horizon(&self) -> u64 {
            self.inner.compaction_horizon()
        }

        fn current_revision(&self) -> u64 {
            self.inner.current_revision()
        }

        fn watch_receiver_count(&self) -> usize {
            self.inner.watch_receiver_count()
        }
    }

    async fn put_pv_a(store: &FlakyPvStore) {
        use u7s_store::Store;
        store
            .put(
                "/registry/persistentvolumes/pv-a",
                bytes::Bytes::from(
                    r#"{"spec":{"claimRef":{"namespace":"default","name":"claim-a"}}}"#,
                ),
                None,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn failed_pv_resync_denies_previously_granted_pv_until_a_relist_succeeds() {
        use std::sync::atomic::Ordering::SeqCst;
        let store = FlakyPvStore::new(true, false, false);
        put_pv_a(&store).await;
        let graph = std::sync::Arc::new(pv_graph());
        assert!(node_pv_verb(&graph, "node-a", "get", Some("pv-a")));
        let sync = tokio::spawn(run_sync(store.clone(), graph.clone(), Synced::Pvs));
        wait_for(|| store.list_calls.load(SeqCst) >= 1).await;
        wait_for(|| !node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        store.fail_list.store(false, SeqCst);
        wait_for(|| node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        sync.abort();
    }

    #[tokio::test]
    async fn ended_pv_watch_relists_without_ever_denying_a_live_grant() {
        use std::sync::atomic::Ordering::SeqCst;
        let store = FlakyPvStore::new(false, true, false);
        put_pv_a(&store).await;
        let graph = std::sync::Arc::new(NodeGraph::new());
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        let sync = tokio::spawn(run_sync(store.clone(), graph.clone(), Synced::Pvs));
        wait_for(|| store.watch_calls.load(SeqCst) >= 1).await;
        for _ in 0..400 {
            assert!(
                node_pv_verb(&graph, "node-a", "get", Some("pv-a")),
                "a normal watch end must not open a window where kubelets get 403 for live PVs"
            );
            if store.watch_calls.load(SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            store.list_calls.load(SeqCst) >= 2,
            "the ended watch must be followed by a relist"
        );
        sync.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn instantly_ending_watch_cannot_spin_list_and_watch() {
        use std::sync::atomic::Ordering::SeqCst;
        let mut store = FlakyPvStore::new(false, false, false);
        std::sync::Arc::get_mut(&mut store).unwrap().end_every_watch = true;
        let graph = std::sync::Arc::new(NodeGraph::new());
        let sync = tokio::spawn(run_sync(store.clone(), graph, Synced::Pvs));
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
        let lists = store.list_calls.load(SeqCst);
        assert!(
            (5..=15).contains(&lists),
            "a store whose watch ends at once must be relisted about once a second, got {lists} in 10s"
        );
        sync.abort();
    }

    #[test]
    fn deleted_object_ignores_late_stale_apply_but_accepts_recreate() {
        let with_rv = |mut b: serde_json::Value, rv: &str| {
            b["metadata"] = serde_json::json!({"resourceVersion": rv});
            b
        };
        let graph = NodeGraph::new();
        let pod = |rv| with_rv(pod_with_claim("node-a", "c"), rv);
        graph.apply_synced(Synced::Pods, "/registry/pods/default/p", 10, &pod("10"));
        graph.remove_synced(Synced::Pods, "/registry/pods/default/p", 20);
        graph.apply_pod("default", "p", &pod("10"));
        graph.apply_pod("default", "p", &pod("20"));
        assert!(
            !graph.pvc_referenced("node-a", "default", "c"),
            "a handler apply racing the delete must not leave a ghost edge until the next relist"
        );
        graph.apply_pod("default", "p", &pod("30"));
        assert!(
            graph.pvc_referenced("node-a", "default", "c"),
            "re-creating the object after the delete must grant again"
        );
    }

    #[test]
    fn relist_drops_tombstones() {
        let graph = NodeGraph::new();
        graph.remove_synced(Synced::Pods, "/registry/pods/default/p", 20);
        graph.replace_synced(Synced::Pods, 0, Vec::new());
        assert!(graph.inner.read().unwrap().tombstones.is_empty());
    }

    #[tokio::test]
    async fn failed_relist_after_ended_watch_denies_until_a_relist_succeeds() {
        use std::sync::atomic::Ordering::SeqCst;
        let store = FlakyPvStore::new(false, true, true);
        put_pv_a(&store).await;
        let graph = std::sync::Arc::new(NodeGraph::new());
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        let sync = tokio::spawn(run_sync(store.clone(), graph.clone(), Synced::Pvs));
        wait_for(|| store.watch_calls.load(SeqCst) >= 1).await;
        wait_for(|| !node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        store.fail_list.store(false, SeqCst);
        wait_for(|| node_pv_verb(&graph, "node-a", "get", Some("pv-a"))).await;
        sync.abort();
    }

    #[test]
    fn older_apply_cannot_overwrite_newer_edges() {
        let rv = |body: serde_json::Value, rv: &str| {
            let mut b = body;
            b["metadata"] = serde_json::json!({"resourceVersion": rv});
            b
        };
        let graph = NodeGraph::new();
        graph.apply_pod(
            "default",
            "p",
            &rv(pod_with_claim("node-a", "new-claim"), "20"),
        );
        graph.apply_pod(
            "default",
            "p",
            &rv(pod_with_claim("node-a", "old-claim"), "10"),
        );
        assert!(
            graph.pvc_referenced("node-a", "default", "new-claim"),
            "a stale handler write must not drop edges the watch already applied"
        );
        assert!(!graph.pvc_referenced("node-a", "default", "old-claim"));

        graph.apply_pv("pv", &rv(pv_claimed_by("default", "c2"), "20"));
        graph.apply_pv("pv", &rv(pv_claimed_by("default", "c1"), "10"));
        assert_eq!(graph.inner.read().unwrap().pvs["pv"].claim.1, "c2");
    }

    // -----------------------------------------------------------------------
    // Remaining graph-scoped resources (VolumeAttachments, PV secrets, ResourceClaims,
    // ServiceAccounts, PodCertificateRequests) and deny-by-default. The index carries the
    // real upstream `system:node` rules for all of them, so every denial below fails if
    // `authorize` falls back to a static rule match.
    // -----------------------------------------------------------------------

    fn upstream_node_role_index() -> RbacIndex {
        let rule = |groups: &[&str], resources: &[&str], verbs: &[&str]| serde_json::json!({"apiGroups": groups, "resources": resources, "verbs": verbs});
        let idx = RbacIndex::new();
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:node",
            &serde_json::json!({
                "metadata": {"name": "system:node"},
                "rules": [
                    rule(&["authentication.k8s.io"], &["tokenreviews"], &["create"]),
                    rule(&["authorization.k8s.io"],
                        &["localsubjectaccessreviews", "subjectaccessreviews"], &["create"]),
                    rule(&[""], &["services"], &["get", "list", "watch"]),
                    rule(&["", "events.k8s.io"], &["events"], &["create", "patch", "update"]),
                    rule(&[""], &["configmaps", "secrets"], &["get", "list", "watch"]),
                    rule(&[""], &["persistentvolumeclaims", "persistentvolumes"], &["get"]),
                    rule(&[""], &["endpoints"], &["get"]),
                    rule(&["certificates.k8s.io"], &["certificatesigningrequests"],
                        &["create", "get", "list", "watch"]),
                    rule(&["storage.k8s.io"], &["volumeattachments"], &["get"]),
                    rule(&[""], &["serviceaccounts/token"], &["create"]),
                    rule(&["storage.k8s.io"], &["csidrivers"], &["get", "list", "watch"]),
                    rule(&["node.k8s.io"], &["runtimeclasses"], &["get", "list", "watch"]),
                    rule(&["resource.k8s.io"], &["resourceclaims"], &["get"]),
                    rule(&["certificates.k8s.io"], &["clustertrustbundles"],
                        &["get", "list", "watch"]),
                    rule(&[""], &["serviceaccounts"], &["get"]),
                    rule(&["certificates.k8s.io"], &["podcertificaterequests"],
                        &["create", "get", "list", "watch"]),
                    // Not in upstream's role: proves the explicit list, not the role, bounds
                    // what the fallback can reach.
                    rule(&["apps"], &["deployments"], &["get", "list"]),
                ],
            }),
        );
        idx
    }

    fn can(
        graph: &NodeGraph,
        node: &str,
        verb: &str,
        res: (&str, &str, &str),
        ns: Option<&str>,
        name: Option<&str>,
        query: Option<&str>,
    ) -> bool {
        let groups = vec![NODES_GROUP.to_owned()];
        let user = format!("system:node:{node}");
        let req = node_req(&user, &groups, verb, res.0, res.1, res.2, ns, name);
        authorize(&req, query, graph, &upstream_node_role_index())
    }

    const VA: (&str, &str, &str) = ("storage.k8s.io", "volumeattachments", "");
    const CLAIM: (&str, &str, &str) = ("resource.k8s.io", "resourceclaims", "");
    const SA: (&str, &str, &str) = ("", "serviceaccounts", "");
    const SA_TOKEN: (&str, &str, &str) = ("", "serviceaccounts", "token");
    const PCR: (&str, &str, &str) = ("certificates.k8s.io", "podcertificaterequests", "");
    const SECRET: (&str, &str, &str) = ("", "secrets", "");

    fn get(
        graph: &NodeGraph,
        node: &str,
        res: (&str, &str, &str),
        ns: Option<&str>,
        n: &str,
    ) -> bool {
        can(graph, node, "get", res, ns, Some(n), None)
    }

    /// Simulates the watcher task of `kind` dying: the supervisor must drop its edges.
    async fn kill_sync(graph: &std::sync::Arc<NodeGraph>, kind: Synced) {
        let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = starts.clone();
        let supervisor = tokio::spawn(supervise_sync(graph.clone(), kind, move || {
            let first = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            async move {
                if first {
                    panic!("simulated watcher death");
                }
                std::future::pending::<()>().await
            }
        }));
        wait_for(|| starts.load(std::sync::atomic::Ordering::SeqCst) >= 2).await;
        supervisor.abort();
    }

    // ---- VolumeAttachments ----

    fn va_body(node: &str) -> serde_json::Value {
        serde_json::json!({"spec": {"attacher": "csi", "nodeName": node}})
    }

    fn va_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_volume_attachment("va-a", &va_body("node-a"));
        graph.apply_volume_attachment("va-b", &va_body("node-b"));
        graph
    }

    #[test]
    fn node_can_get_the_volumeattachment_for_itself() {
        assert!(
            get(&va_graph(), "node-a", VA, None, "va-a"),
            "kubelet verifies attachments of its own volumes through this get"
        );
    }

    #[test]
    fn node_cannot_get_another_nodes_volumeattachment() {
        assert!(
            !get(&va_graph(), "node-a", VA, None, "va-b"),
            "attachment objects name the PV and node of other tenants' volumes"
        );
    }

    #[test]
    fn node_cannot_get_an_unknown_volumeattachment() {
        assert!(!get(&va_graph(), "node-a", VA, None, "va-missing"));
    }

    #[test]
    fn volumeattachment_is_get_only_and_never_a_subresource() {
        let graph = va_graph();
        for verb in ["list", "watch", "create", "update", "patch", "delete"] {
            assert!(
                !can(&graph, "node-a", verb, VA, None, Some("va-a"), None),
                "{verb} on a VolumeAttachment must stay denied, even for the node's own"
            );
        }
        assert!(!can(
            &graph,
            "node-a",
            "get",
            ("storage.k8s.io", "volumeattachments", "status"),
            None,
            Some("va-a"),
            None
        ));
    }

    #[test]
    fn volumeattachment_moved_to_another_node_revokes_the_old_node() {
        let graph = va_graph();
        graph.apply_volume_attachment("va-a", &va_body("node-b"));
        assert!(!get(&graph, "node-a", VA, None, "va-a"));
        assert!(get(&graph, "node-b", VA, None, "va-a"));
    }

    #[test]
    fn deleted_volumeattachment_revokes_access() {
        let graph = va_graph();
        graph.remove_volume_attachment("va-a");
        assert!(!get(&graph, "node-a", VA, None, "va-a"));
    }

    #[tokio::test]
    async fn dead_volumeattachment_sync_denies_every_attachment() {
        let graph = std::sync::Arc::new(va_graph());
        kill_sync(&graph, Synced::VolumeAttachments).await;
        assert!(
            !get(&graph, "node-a", VA, None, "va-a"),
            "a stale attachment graph must fail closed, not keep granting"
        );
    }

    // ---- Secrets reached through a PV ----

    fn csi_pv(ns: &str, claim: &str, refs: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"spec": {
            "claimRef": {"namespace": ns, "name": claim},
            "csi": refs,
        }})
    }

    fn secret_ref(ns: &str, name: &str) -> serde_json::Value {
        serde_json::json!({"namespace": ns, "name": name})
    }

    fn pv_secret_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        graph.apply_pod("default", "pod-b", &pod_with_claim("node-b", "claim-b"));
        graph.apply_pv(
            "pv-a",
            &csi_pv(
                "default",
                "claim-a",
                serde_json::json!({
                    "nodePublishSecretRef": secret_ref("csi-ns", "publish"),
                    "nodeStageSecretRef": secret_ref("csi-ns", "stage"),
                    "nodeExpandSecretRef": secret_ref("csi-ns", "expand"),
                    "controllerPublishSecretRef": secret_ref("csi-ns", "ctrl-publish"),
                    "controllerExpandSecretRef": secret_ref("csi-ns", "ctrl-expand"),
                }),
            ),
        );
        graph.apply_pv(
            "pv-b",
            &csi_pv(
                "default",
                "claim-b",
                serde_json::json!({"nodePublishSecretRef": secret_ref("csi-ns", "b-publish")}),
            ),
        );
        graph
    }

    fn get_secret(graph: &NodeGraph, node: &str, name: &str) -> bool {
        get(graph, node, SECRET, Some("csi-ns"), name)
    }

    #[test]
    fn node_can_read_the_kubelet_visible_csi_secrets_of_a_pv_its_pod_claims() {
        let graph = pv_secret_graph();
        for name in ["publish", "stage", "expand"] {
            assert!(
                get_secret(&graph, "node-a", name),
                "{name}: the CSI node plugin cannot mount the volume without this secret"
            );
        }
    }

    #[test]
    fn node_cannot_read_controller_side_csi_secrets_of_its_pv() {
        let graph = pv_secret_graph();
        for name in ["ctrl-publish", "ctrl-expand"] {
            assert!(
                !get_secret(&graph, "node-a", name),
                "{name} is for the controller, not kubelet; exposing it leaks storage admin creds"
            );
        }
    }

    #[test]
    fn node_cannot_read_a_pv_secret_of_another_nodes_pod() {
        let graph = pv_secret_graph();
        assert!(!get_secret(&graph, "node-a", "b-publish"));
        assert!(!get_secret(&graph, "node-b", "publish"));
    }

    #[test]
    fn node_cannot_read_an_unrelated_secret_in_the_pv_secret_namespace() {
        assert!(!get_secret(&pv_secret_graph(), "node-a", "unrelated"));
    }

    #[test]
    fn pv_secret_access_needs_the_pv_secret_namespace_to_match() {
        let graph = pv_secret_graph();
        assert!(!get(&graph, "node-a", SECRET, Some("default"), "publish"));
    }

    #[test]
    fn pv_secret_reads_follow_the_pod_secret_verbs_and_writes_stay_denied() {
        let graph = pv_secret_graph();
        assert!(can(
            &graph,
            "node-a",
            "list",
            SECRET,
            Some("csi-ns"),
            Some("publish"),
            None
        ));
        for verb in ["create", "update", "patch", "delete"] {
            assert!(!can(
                &graph,
                "node-a",
                verb,
                SECRET,
                Some("csi-ns"),
                Some("publish"),
                None
            ));
        }
    }

    #[test]
    fn pv_secret_access_is_revoked_when_claimref_moves_away() {
        let graph = pv_secret_graph();
        graph.apply_pv(
            "pv-a",
            &csi_pv(
                "default",
                "someone-else",
                serde_json::json!({"nodePublishSecretRef": secret_ref("csi-ns", "publish")}),
            ),
        );
        assert!(!get_secret(&graph, "node-a", "publish"));
    }

    #[test]
    fn pv_secret_access_is_revoked_when_the_pv_loses_its_claimref() {
        let graph = pv_secret_graph();
        graph.apply_pv(
            "pv-a",
            &serde_json::json!({"spec": {"csi": {
                "nodePublishSecretRef": secret_ref("csi-ns", "publish")}}}),
        );
        assert!(
            !get_secret(&graph, "node-a", "publish"),
            "an unbound PV is not reachable from any node (upstream adds secret edges only with a claimRef)"
        );
    }

    #[test]
    fn pv_secret_access_is_revoked_when_the_pod_or_pv_is_deleted() {
        let graph = pv_secret_graph();
        graph.remove_pod("default", "pod-a");
        assert!(!get_secret(&graph, "node-a", "publish"));

        let graph = pv_secret_graph();
        graph.remove_pv("pv-a");
        assert!(!get_secret(&graph, "node-a", "publish"));
    }

    #[test]
    fn legacy_pv_sources_use_the_claim_namespace_unless_the_ref_names_one() {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-a", &pod_with_claim("node-a", "claim-a"));
        graph.apply_pv(
            "ceph",
            &serde_json::json!({"spec": {
                "claimRef": {"namespace": "default", "name": "claim-a"},
                "cephfs": {"secretRef": {"name": "ceph-secret"}}}}),
        );
        graph.apply_pv(
            "azure",
            &serde_json::json!({"spec": {
                "claimRef": {"namespace": "default", "name": "claim-a"},
                "azureFile": {"secretName": "az-secret", "secretNamespace": "az-ns"}}}),
        );
        assert!(get(
            &graph,
            "node-a",
            SECRET,
            Some("default"),
            "ceph-secret"
        ));
        assert!(get(&graph, "node-a", SECRET, Some("az-ns"), "az-secret"));
        assert!(!get(&graph, "node-a", SECRET, Some("default"), "az-secret"));
        assert!(!get(
            &graph,
            "node-b",
            SECRET,
            Some("default"),
            "ceph-secret"
        ));
    }

    #[tokio::test]
    async fn dead_pv_or_pod_sync_denies_pv_secrets() {
        for kind in [Synced::Pvs, Synced::Pods] {
            let graph = std::sync::Arc::new(pv_secret_graph());
            assert!(get_secret(&graph, "node-a", "publish"));
            kill_sync(&graph, kind).await;
            assert!(
                !get_secret(&graph, "node-a", "publish"),
                "{kind:?} sync dead: the secret path depends on it, so it must fail closed"
            );
        }
    }

    // ---- ResourceClaims ----

    fn claim_pod(node: &str) -> serde_json::Value {
        serde_json::json!({
            "spec": {"nodeName": node, "resourceClaims": [
                {"name": "direct", "resourceClaimName": "claim-direct"},
                {"name": "templated", "resourceClaimTemplateName": "tmpl"},
                {"name": "unmade", "resourceClaimTemplateName": "tmpl2"},
            ]},
            "status": {
                "resourceClaimStatuses": [
                    {"name": "templated", "resourceClaimName": "pod-a-templated-xyz"},
                    {"name": "unmade", "resourceClaimName": null},
                ],
                "extendedResourceClaimStatus": {"resourceClaimName": "claim-extended"},
            },
        })
    }

    fn claim_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-a", &claim_pod("node-a"));
        graph.apply_pod("default", "pod-b", &claim_pod("node-b"));
        graph
    }

    #[test]
    fn node_can_get_every_resourceclaim_its_pod_uses() {
        let graph = claim_graph();
        for name in ["claim-direct", "pod-a-templated-xyz", "claim-extended"] {
            assert!(
                get(&graph, "node-a", CLAIM, Some("default"), name),
                "{name}: kubelet's DRA plugin manager reads the claim to prepare the devices"
            );
        }
    }

    #[test]
    fn node_cannot_get_a_resourceclaim_only_another_nodes_pod_uses() {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-b", &claim_pod("node-b"));
        assert!(!get(
            &graph,
            "node-a",
            CLAIM,
            Some("default"),
            "claim-direct"
        ));
    }

    #[test]
    fn node_cannot_get_an_unrelated_resourceclaim_or_one_in_another_namespace() {
        let graph = claim_graph();
        assert!(!get(&graph, "node-a", CLAIM, Some("default"), "unrelated"));
        assert!(!get(
            &graph,
            "node-a",
            CLAIM,
            Some("other-ns"),
            "claim-direct"
        ));
    }

    #[test]
    fn template_claim_without_a_created_claim_grants_nothing() {
        let graph = claim_graph();
        assert!(!get(&graph, "node-a", CLAIM, Some("default"), "tmpl"));
        assert!(!get(&graph, "node-a", CLAIM, Some("default"), "tmpl2"));
        assert!(!get(&graph, "node-a", CLAIM, Some("default"), ""));
    }

    #[test]
    fn resourceclaim_status_written_after_binding_grants_access_on_reapply() {
        let graph = NodeGraph::new();
        let mut pod = claim_pod("node-a");
        pod["status"] = serde_json::json!({});
        graph.apply_pod("default", "pod-a", &pod);
        assert!(!get(
            &graph,
            "node-a",
            CLAIM,
            Some("default"),
            "pod-a-templated-xyz"
        ));
        graph.apply_pod("default", "pod-a", &claim_pod("node-a"));
        assert!(get(
            &graph,
            "node-a",
            CLAIM,
            Some("default"),
            "pod-a-templated-xyz"
        ));
    }

    #[test]
    fn resourceclaim_is_get_only() {
        let graph = claim_graph();
        for verb in ["list", "watch", "create", "update", "patch", "delete"] {
            assert!(!can(
                &graph,
                "node-a",
                verb,
                CLAIM,
                Some("default"),
                Some("claim-direct"),
                None
            ));
        }
        assert!(!can(
            &graph,
            "node-a",
            "update",
            ("resource.k8s.io", "resourceclaims", "status"),
            Some("default"),
            Some("claim-direct"),
            None
        ));
    }

    #[test]
    fn deleted_pod_revokes_its_resourceclaims() {
        let graph = claim_graph();
        graph.remove_pod("default", "pod-a");
        assert!(!get(
            &graph,
            "node-a",
            CLAIM,
            Some("default"),
            "claim-direct"
        ));
    }

    #[tokio::test]
    async fn dead_pod_sync_denies_resourceclaims() {
        let graph = std::sync::Arc::new(claim_graph());
        kill_sync(&graph, Synced::Pods).await;
        assert!(!get(
            &graph,
            "node-a",
            CLAIM,
            Some("default"),
            "claim-direct"
        ));
    }

    // ---- ServiceAccounts ----

    fn sa_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod("default", "pod-a", &pod_body("node-a", "sa-a"));
        graph.apply_pod("default", "pod-b", &pod_body("node-b", "sa-b"));
        graph
    }

    #[test]
    fn node_can_get_the_service_account_its_pod_runs_as() {
        assert!(
            get(&sa_graph(), "node-a", SA, Some("default"), "sa-a"),
            "kubelet reads the SA to decide on credential-provider and PCR tokens"
        );
    }

    #[test]
    fn node_cannot_get_another_nodes_or_an_unrelated_service_account() {
        let graph = sa_graph();
        assert!(!get(&graph, "node-a", SA, Some("default"), "sa-b"));
        assert!(!get(&graph, "node-a", SA, Some("default"), "unrelated"));
        assert!(!get(&graph, "node-a", SA, Some("other-ns"), "sa-a"));
    }

    #[test]
    fn service_account_is_get_only_for_the_node() {
        let graph = sa_graph();
        for verb in ["list", "watch", "create", "update", "patch", "delete"] {
            assert!(!can(
                &graph,
                "node-a",
                verb,
                SA,
                Some("default"),
                Some("sa-a"),
                None
            ));
        }
    }

    #[test]
    fn node_can_create_a_token_for_its_pods_service_account_only() {
        let graph = sa_graph();
        assert!(can(
            &graph,
            "node-a",
            "create",
            SA_TOKEN,
            Some("default"),
            Some("sa-a"),
            None
        ));
        assert!(!can(
            &graph,
            "node-a",
            "create",
            SA_TOKEN,
            Some("default"),
            Some("sa-b"),
            None
        ));
        assert!(!can(
            &graph,
            "node-a",
            "get",
            SA_TOKEN,
            Some("default"),
            Some("sa-a"),
            None
        ));
    }

    #[test]
    fn deleted_pod_revokes_service_account_get_and_token() {
        let graph = sa_graph();
        graph.remove_pod("default", "pod-a");
        assert!(!get(&graph, "node-a", SA, Some("default"), "sa-a"));
        assert!(!can(
            &graph,
            "node-a",
            "create",
            SA_TOKEN,
            Some("default"),
            Some("sa-a"),
            None
        ));
    }

    #[tokio::test]
    async fn dead_pod_sync_denies_service_account_get_and_token() {
        let graph = std::sync::Arc::new(sa_graph());
        kill_sync(&graph, Synced::Pods).await;
        assert!(!get(&graph, "node-a", SA, Some("default"), "sa-a"));
        assert!(!can(
            &graph,
            "node-a",
            "create",
            SA_TOKEN,
            Some("default"),
            Some("sa-a"),
            None
        ));
    }

    // ---- PodCertificateRequests ----

    fn pcr_graph() -> NodeGraph {
        let graph = NodeGraph::new();
        graph.apply_pod_certificate_request(
            "default",
            "pcr-a",
            &serde_json::json!({"spec": {"nodeName": "node-a"}}),
        );
        graph.apply_pod_certificate_request(
            "default",
            "pcr-b",
            &serde_json::json!({"spec": {"nodeName": "node-b"}}),
        );
        graph
    }

    #[test]
    fn node_can_get_its_own_podcertificaterequest_and_not_others() {
        let graph = pcr_graph();
        assert!(get(&graph, "node-a", PCR, Some("default"), "pcr-a"));
        assert!(!get(&graph, "node-a", PCR, Some("default"), "pcr-b"));
        assert!(!get(&graph, "node-a", PCR, Some("default"), "missing"));
        assert!(!get(&graph, "node-a", PCR, Some("other-ns"), "pcr-a"));
    }

    #[test]
    fn node_can_create_podcertificaterequests_leaving_the_body_check_to_admission() {
        assert!(can(
            &NodeGraph::new(),
            "node-a",
            "create",
            PCR,
            Some("default"),
            None,
            None
        ));
    }

    #[test]
    fn podcertificaterequest_list_and_watch_need_the_own_node_field_selector() {
        let graph = pcr_graph();
        for verb in ["list", "watch"] {
            assert!(can(
                &graph,
                "node-a",
                verb,
                PCR,
                Some("default"),
                None,
                Some("fieldSelector=spec.nodeName%3Dnode-a")
            ));
            assert!(
                !can(&graph, "node-a", verb, PCR, Some("default"), None, None),
                "an unscoped {verb} would reveal every node's certificate requests"
            );
            assert!(!can(
                &graph,
                "node-a",
                verb,
                PCR,
                Some("default"),
                None,
                Some("fieldSelector=spec.nodeName%3Dnode-b")
            ));
        }
    }

    #[test]
    fn podcertificaterequest_status_and_writes_are_never_a_nodes() {
        let graph = pcr_graph();
        for verb in ["update", "patch", "delete", "deletecollection"] {
            assert!(!can(
                &graph,
                "node-a",
                verb,
                PCR,
                Some("default"),
                Some("pcr-a"),
                None
            ));
        }
        for verb in ["get", "update", "patch"] {
            assert!(!can(
                &graph,
                "node-a",
                verb,
                ("certificates.k8s.io", "podcertificaterequests", "status"),
                Some("default"),
                Some("pcr-a"),
                None
            ));
        }
    }

    #[test]
    fn deleted_podcertificaterequest_revokes_access() {
        let graph = pcr_graph();
        graph.remove_pod_certificate_request("default", "pcr-a");
        assert!(!get(&graph, "node-a", PCR, Some("default"), "pcr-a"));
    }

    #[tokio::test]
    async fn dead_podcertificaterequest_sync_denies_get() {
        let graph = std::sync::Arc::new(pcr_graph());
        kill_sync(&graph, Synced::PodCertificateRequests).await;
        assert!(!get(&graph, "node-a", PCR, Some("default"), "pcr-a"));
    }

    // ---- Store-driven population of every synced kind ----

    #[tokio::test]
    async fn store_writes_reach_the_graph_for_every_synced_kind() {
        use u7s_store::{SqliteStore, Store};
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").unwrap());
        let graph = std::sync::Arc::new(NodeGraph::new());
        for kind in Synced::ALL {
            tokio::spawn(run_sync(store.clone(), graph.clone(), kind));
        }
        let put = |key: &'static str, body: serde_json::Value| {
            let store = store.clone();
            async move {
                store
                    .put(key, bytes::Bytes::from(body.to_string()), None)
                    .await
                    .unwrap()
            }
        };

        put("/registry/pods/default/pod-a", claim_pod("node-a")).await;
        wait_for(|| {
            get(
                &graph,
                "node-a",
                CLAIM,
                Some("default"),
                "pod-a-templated-xyz",
            )
        })
        .await;

        put(
            "/registry/storage.k8s.io/volumeattachments/va-a",
            va_body("node-a"),
        )
        .await;
        wait_for(|| get(&graph, "node-a", VA, None, "va-a")).await;
        put(
            "/registry/storage.k8s.io/volumeattachments/va-a",
            va_body("node-b"),
        )
        .await;
        wait_for(|| !get(&graph, "node-a", VA, None, "va-a")).await;

        put(
            "/registry/certificates.k8s.io/podcertificaterequests/default/pcr-a",
            serde_json::json!({"spec": {"nodeName": "node-a"}}),
        )
        .await;
        wait_for(|| get(&graph, "node-a", PCR, Some("default"), "pcr-a")).await;
        store
            .delete(
                "/registry/certificates.k8s.io/podcertificaterequests/default/pcr-a",
                None,
            )
            .await
            .unwrap();
        wait_for(|| !get(&graph, "node-a", PCR, Some("default"), "pcr-a")).await;

        store
            .delete("/registry/pods/default/pod-a", None)
            .await
            .unwrap();
        wait_for(|| !get(&graph, "node-a", CLAIM, Some("default"), "claim-direct")).await;
    }

    // ---- Deny by default ----

    #[test]
    fn resources_without_an_explicit_arm_are_denied_even_if_the_role_names_them() {
        let graph = NodeGraph::new();
        assert!(
            !can(
                &graph,
                "node-a",
                "get",
                ("apps", "deployments", ""),
                Some("default"),
                Some("d"),
                None
            ),
            "the catch-all must not replay arbitrary role rules to every node"
        );
        assert!(!can(
            &graph,
            "node-a",
            "get",
            ("", "namespaces", ""),
            None,
            Some("default"),
            None
        ));
    }

    #[test]
    fn static_node_resources_keep_the_upstream_grants() {
        let graph = NodeGraph::new();
        let ok = |verb, res: (&str, &str, &str), name: Option<&str>| {
            can(&graph, "node-a", verb, res, Some("default"), name, None)
        };
        assert!(ok("create", ("", "events", ""), None));
        assert!(ok("patch", ("events.k8s.io", "events", ""), Some("e")));
        assert!(ok(
            "create",
            ("authentication.k8s.io", "tokenreviews", ""),
            None
        ));
        assert!(ok(
            "create",
            ("authorization.k8s.io", "subjectaccessreviews", ""),
            None
        ));
        assert!(ok("list", ("", "services", ""), None));
        assert!(ok("get", ("", "endpoints", ""), Some("e")));
        assert!(ok(
            "create",
            ("certificates.k8s.io", "certificatesigningrequests", ""),
            None
        ));
        assert!(ok(
            "watch",
            ("certificates.k8s.io", "clustertrustbundles", ""),
            None
        ));
        assert!(ok("get", ("storage.k8s.io", "csidrivers", ""), Some("d")));
        assert!(ok("list", ("node.k8s.io", "runtimeclasses", ""), None));
        assert!(!ok("delete", ("", "events", ""), Some("e")));
        assert!(!ok("create", ("", "services", ""), None));
    }

    fn tombstones_of(graph: &NodeGraph, kind: Synced) -> (usize, usize) {
        let inner = graph.inner.read().unwrap();
        (
            inner.tombstones.iter().filter(|(k, _)| *k == kind).count(),
            inner
                .versions
                .iter()
                .filter(|((k, _), _)| *k == kind)
                .count(),
        )
    }

    #[test]
    fn exceeding_the_tombstone_cap_asks_for_a_relist_which_empties_them() {
        let graph = NodeGraph::new();
        for i in 0..=TOMBSTONE_CAP as u64 {
            let asked =
                graph.remove_synced(Synced::Pods, &format!("/registry/pods/default/p{i}"), i + 1);
            assert_eq!(
                asked,
                i as usize == TOMBSTONE_CAP,
                "only the delete past the cap may ask for a relist"
            );
        }
        assert_eq!(
            tombstones_of(&graph, Synced::Pods),
            (TOMBSTONE_CAP + 1, TOMBSTONE_CAP + 1),
            "the tripping tombstone is kept, so the peak is exactly cap + 1"
        );
        graph.replace_synced(Synced::Pods, 0, Vec::new());
        assert_eq!(tombstones_of(&graph, Synced::Pods), (0, 0));
    }

    #[test]
    fn cap_counts_each_kind_separately() {
        let graph = NodeGraph::new();
        for i in 0..TOMBSTONE_CAP as u64 {
            graph.remove_synced(Synced::Pods, &format!("/registry/pods/default/p{i}"), i + 1);
        }
        assert!(
            !graph.remove_synced(Synced::Pvs, "/registry/persistentvolumes/pv", 1),
            "another kind's tombstones must not force this kind into relist loops"
        );
    }

    #[test]
    fn stale_apply_is_still_rejected_below_the_cap_and_recreate_applies() {
        let graph = NodeGraph::new();
        let pod = |rv: &str| {
            let mut b = pod_with_claim("node-a", "c");
            b["metadata"] = serde_json::json!({"resourceVersion": rv});
            b
        };
        for i in 0..100u64 {
            graph.remove_synced(Synced::Pods, &format!("/registry/pods/default/o{i}"), i + 1);
        }
        graph.remove_synced(Synced::Pods, "/registry/pods/default/p", 500);
        graph.apply_pod("default", "p", &pod("400"));
        assert!(
            !graph.pvc_referenced("node-a", "default", "c"),
            "a late stale apply must not resurrect edges while the tombstone is retained"
        );
        graph.apply_pod("default", "p", &pod("600"));
        assert!(graph.pvc_referenced("node-a", "default", "c"));
    }

    fn rv_pod(rv: &str) -> serde_json::Value {
        let mut b = pod_with_claim("node-a", "c");
        b["metadata"] = serde_json::json!({"resourceVersion": rv});
        b
    }

    #[test]
    fn stale_apply_for_an_object_deleted_before_a_relist_is_rejected() {
        let graph = NodeGraph::new();
        graph.remove_synced(Synced::Pods, "/registry/pods/default/p", 50);
        graph.replace_synced(Synced::Pods, 100, Vec::new());
        graph.apply_pod("default", "p", &rv_pod("40"));
        assert!(
            !graph.pvc_referenced("node-a", "default", "c"),
            "a late handler apply from before the relist must not recreate a ghost edge"
        );
        graph.apply_pod("default", "p", &rv_pod("100"));
        assert!(!graph.pvc_referenced("node-a", "default", "c"));
    }

    #[test]
    fn recreate_after_a_relist_applies() {
        let graph = NodeGraph::new();
        graph.replace_synced(Synced::Pods, 100, Vec::new());
        graph.apply_pod("default", "p", &rv_pod("101"));
        assert!(
            graph.pvc_referenced("node-a", "default", "c"),
            "objects created after the relist must still grant"
        );
    }

    #[test]
    fn snapshot_objects_keep_applying_updates_after_a_relist() {
        let graph = NodeGraph::new();
        graph.replace_synced(
            Synced::Pods,
            100,
            vec![("/registry/pods/default/p".to_owned(), 90, rv_pod("90"))],
        );
        graph.apply_pod("default", "p", &rv_pod("95"));
        assert!(
            graph.pvc_referenced("node-a", "default", "c"),
            "a snapshot object's own version entry must not be shadowed by the floor"
        );
    }

    #[test]
    fn tombstone_counter_matches_the_set_after_churn_and_relist() {
        let graph = NodeGraph::new();
        for i in 0..10u64 {
            graph.remove_synced(Synced::Pods, &format!("/registry/pods/default/p{i}"), i + 1);
        }
        graph.remove_synced(Synced::Pods, "/registry/pods/default/p0", 20);
        graph.apply_pod("default", "p1", &rv_pod("30"));
        let count = |g: &NodeGraph| {
            let inner = g.inner.read().unwrap();
            (
                inner
                    .tombstone_counts
                    .get(&Synced::Pods)
                    .copied()
                    .unwrap_or(0),
                inner
                    .tombstones
                    .iter()
                    .filter(|(k, _)| *k == Synced::Pods)
                    .count(),
            )
        };
        assert_eq!(count(&graph), (9, 9));
        graph.replace_synced(Synced::Pods, 100, Vec::new());
        assert_eq!(count(&graph), (0, 0));
    }

    /// Churn pods carry no claim, so only the sentinel (written last, after every delete) makes
    /// `claim-direct` visible. Without a relist the live watch would deliver the sentinel with
    /// the tombstones still in place, so the final `(0, 1)` proves the relist dropped them.
    /// The churn is staged so the relist can only be triggered by the one delete past the cap,
    /// whatever the paused clock does while the store's blocking calls run.
    #[tokio::test(start_paused = true)]
    async fn name_churn_on_a_live_watch_relists_and_leaves_tombstones_and_versions_bounded() {
        use u7s_store::{SqliteStore, Store};
        let store = std::sync::Arc::new(SqliteStore::new(":memory:").unwrap());
        let graph = std::sync::Arc::new(NodeGraph::new());
        let sync = tokio::spawn(run_sync(store.clone(), graph.clone(), Synced::Pods));
        wait_for(|| {
            graph
                .inner
                .read()
                .unwrap()
                .floors
                .contains_key(&Synced::Pods)
        })
        .await;
        let churn = bytes::Bytes::from(pod_body("node-a", "sa").to_string());
        let churn_once = |i: usize| {
            let (store, churn) = (store.clone(), churn.clone());
            async move {
                let key = format!("/registry/pods/default/churn-{i}");
                store.put(&key, churn, None).await.unwrap();
                store.delete(&key, None).await.unwrap();
            }
        };
        for i in 0..TOMBSTONE_CAP {
            churn_once(i).await;
        }
        wait_for(|| tombstones_of(&graph, Synced::Pods).0 == TOMBSTONE_CAP).await;
        assert_eq!(
            graph.inner.read().unwrap().tombstone_peak,
            TOMBSTONE_CAP,
            "deletes up to the cap must not have forced a relist"
        );
        churn_once(TOMBSTONE_CAP).await;
        wait_for(|| graph.inner.read().unwrap().tombstone_peak > TOMBSTONE_CAP).await;
        assert_eq!(
            graph.inner.read().unwrap().tombstone_peak,
            TOMBSTONE_CAP + 1,
            "the tripping tombstone is recorded, so the count peaks one past the cap"
        );
        let sentinel = bytes::Bytes::from(claim_pod("node-a").to_string());
        store
            .put("/registry/pods/default/sentinel", sentinel, None)
            .await
            .unwrap();
        wait_for(|| get(&graph, "node-a", CLAIM, Some("default"), "claim-direct")).await;
        assert_eq!(
            tombstones_of(&graph, Synced::Pods),
            (0, 1),
            "after the relist only the live sentinel keeps a version entry and no tombstones remain"
        );
        sync.abort();
    }

    async fn wait_for(cond: impl Fn() -> bool) {
        for _ in 0..100 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("graph never converged on the store's PVC state — kubelet would 403 on its PV");
    }
}
