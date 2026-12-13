use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{Notify, Semaphore};
use u7s_store::{ListOptions, SqliteStore, Store};

use crate::admission::WebhookEntry;
use crate::auth::UserInfo;
use crate::node_authz::NodeGraph;
use crate::pki::Swap;
use crate::rbac::RbacIndex;
use crate::sa_sig_cache::SigCache;
use crate::types::{ResourceKey, ResourceMeta};

/// Sentinel key prefix for allocated service IPs.
/// Format: /registry/service-ips/<ip>
/// The UNIQUE constraint on `objects.key` in SQLite makes allocation race-safe.
pub const SERVICE_IP_PREFIX: &str = "/registry/service-ips/";

/// IP family of a Service range or ClusterIP, spelled as the API's `ipFamilies` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IpFamily {
    V4,
    V6,
}

impl IpFamily {
    pub fn of(ip: &IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => IpFamily::V4,
            IpAddr::V6(_) => IpFamily::V6,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            IpFamily::V4 => "IPv4",
            IpFamily::V6 => "IPv6",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "IPv4" => Some(IpFamily::V4),
            "IPv6" => Some(IpFamily::V6),
            _ => None,
        }
    }

    pub fn other(self) -> Self {
        match self {
            IpFamily::V4 => IpFamily::V6,
            IpFamily::V6 => IpFamily::V4,
        }
    }
}

/// Holds the CIDR parameters for clusterIP allocation of one IP family.
///
/// Correctness comes from the store's UNIQUE key constraint (CAS): each allocated address is
/// one sentinel key, so memory and time scale with the number of allocated addresses, never
/// with the size of the range.
pub struct ServiceIpAllocator {
    /// Network address of the service CIDR (e.g. 10.96.0.0 or fd00:96::).
    pub base: IpAddr,
    /// Number of addresses in the range (2^host bits).
    pub size: u128,
}

impl ServiceIpAllocator {
    /// Parse a CIDR string like "10.96.0.0/12" or "fd00:96::/108" into a `ServiceIpAllocator`.
    pub fn from_cidr(cidr: &str) -> Result<Self, String> {
        let (addr_str, prefix_str) = cidr
            .split_once('/')
            .ok_or_else(|| format!("invalid CIDR (no '/'): {cidr}"))?;
        let addr: IpAddr = addr_str
            .parse()
            .map_err(|e| format!("invalid CIDR address: {e}"))?;
        let prefix: u32 = prefix_str
            .parse()
            .map_err(|e| format!("invalid prefix length: {e}"))?;
        let bits: u32 = if addr.is_ipv4() { 32 } else { 128 };
        if prefix > bits - 2 {
            return Err(format!(
                "prefix length {prefix} too large (max {})",
                bits - 2
            ));
        }
        if addr.is_ipv6() && prefix < 64 {
            return Err(format!(
                "shortest allowed prefix length for service CIDR is 64, got {prefix}"
            ));
        }
        let host_bits = bits - prefix;
        let size = 1u128 << host_bits;
        let base = match addr {
            IpAddr::V4(a) => IpAddr::V4(Ipv4Addr::from(u32::from(a) & !((size - 1) as u32))),
            IpAddr::V6(a) => IpAddr::V6(Ipv6Addr::from(u128::from(a) & !(size - 1))),
        };
        Ok(ServiceIpAllocator { base, size })
    }

    pub fn family(&self) -> IpFamily {
        IpFamily::of(&self.base)
    }

    pub fn prefix_len(&self) -> u32 {
        let bits = if self.base.is_ipv4() { 32 } else { 128 };
        bits - self.size.trailing_zeros()
    }

    /// The address at `offset` from the network address. `offset` must be below `size`.
    pub fn ip_at(&self, offset: u128) -> IpAddr {
        match self.base {
            IpAddr::V4(b) => IpAddr::V4(Ipv4Addr::from(u32::from(b) + offset as u32)),
            IpAddr::V6(b) => IpAddr::V6(Ipv6Addr::from(u128::from(b) + offset)),
        }
    }

    /// Offset of `ip` from the network address, if it lies inside the range.
    pub fn offset_of(&self, ip: &IpAddr) -> Option<u128> {
        let off: u128 = match (self.base, ip) {
            (IpAddr::V4(b), IpAddr::V4(a)) => u32::from(*a).checked_sub(u32::from(b))?.into(),
            (IpAddr::V6(b), IpAddr::V6(a)) => u128::from(*a).checked_sub(u128::from(b))?,
            _ => return None,
        };
        Some(off).filter(|o| *o < self.size)
    }

    /// Highest allocatable offset. IPv4 reserves the broadcast address; IPv6 has none and
    /// uses the all-ones address (upstream `ipallocator.NewIPAllocator`).
    pub fn last_offset(&self) -> u128 {
        if self.base.is_ipv4() {
            self.size - 2
        } else {
            self.size - 1
        }
    }

    /// True if `ip` is an allocatable host of the range: not the network address and, for
    /// IPv4, not the broadcast address.
    pub fn contains_host(&self, ip: &IpAddr) -> bool {
        self.offset_of(ip)
            .is_some_and(|o| (1..=self.last_offset()).contains(&o))
    }

    /// Return the address at host offset `n` within the range (offset 1 is the
    /// first usable host, matching kubeadm's convention of reserving `.1` for the
    /// kubernetes Service and `.10` for kube-dns). Errs if the range is too small to
    /// contain that many hosts, so a misconfigured `--service-cluster-ip-range` fails
    /// loudly at startup instead of silently seeding a wrong bootstrap ClusterIP.
    pub fn nth_host(&self, n: u32) -> Result<IpAddr, String> {
        let n = u128::from(n);
        if n == 0 || n > self.last_offset() {
            return Err(format!(
                "offset {n} does not fit in range starting at {} (size {})",
                self.base, self.size
            ));
        }
        Ok(self.ip_at(n))
    }
}

/// Parse `--service-cluster-ip-range`: one CIDR, or two of different families with the
/// first as the primary family. Mirrors upstream's `ValidateServiceClusterIPRange`
/// (cmd/kube-apiserver/app/options/validation.go).
pub fn parse_service_cluster_ip_ranges(
    spec: &str,
) -> Result<(ServiceIpAllocator, Option<ServiceIpAllocator>), String> {
    let entries: Vec<&str> = spec.split(',').map(str::trim).collect();
    if entries.len() > 2 {
        return Err("--service-cluster-ip-range must not contain more than two entries".into());
    }
    let primary = ServiceIpAllocator::from_cidr(entries[0])
        .map_err(|e| format!("--service-cluster-ip-range[0]: {e}"))?;
    let Some(second) = entries.get(1) else {
        return Ok((primary, None));
    };
    let secondary = ServiceIpAllocator::from_cidr(second)
        .map_err(|e| format!("--service-cluster-ip-range[1]: {e}"))?;
    if primary.family() == secondary.family() {
        return Err(
            "--service-cluster-ip-range[0] and --service-cluster-ip-range[1] must be of different IP family"
                .into(),
        );
    }
    Ok((primary, Some(secondary)))
}

/// Maximum number of concurrent watch streams allowed per authenticated user.
/// A client that already has this many open watches gets HTTP 429 on the next attempt.
///
/// Must stay above 100: sonobuoy runs the e2e suite as the non-exempt
/// `system:serviceaccount:sonobuoy:sonobuoy-serviceaccount` (not the admin kubeconfig), and the
/// "concurrent watches in same order" conformance spec opens 100 simultaneous watches as that one
/// identity (64 fails it with 429s). The aggregate is bounded by `MAX_WATCHES_GLOBAL` instead.
pub const MAX_WATCHES_PER_CLIENT: usize = 256;
// A cap of 64 fails the 100-watch conformance spec with 429s.
const _: () = assert!(MAX_WATCHES_PER_CLIENT > 100);

/// Server-wide cap on concurrent watch streams from ordinary identities. The per-client
/// limit keys on username, so anyone who can mint ServiceAccounts gets a fresh
/// `MAX_WATCHES_PER_CLIENT` budget per SA; this bounds the aggregate (tasks, fds,
/// broadcast receivers). Half the 1024-connection cap in `serve.rs`, leaving the rest for
/// short requests. Per-watch cost (TLS session, h2 stream, task, receiver) is assumed, not
/// measured, at ~50 KiB: 512 watches is ~25 MiB on a ~1 GiB host.
pub const MAX_WATCHES_GLOBAL: usize = 512;

/// Seconds a rejected watch client is told to wait before retrying.
pub const WATCH_RETRY_AFTER_SECONDS: u64 = 1;

/// Service accounts KCM 1.37 authenticates controllers as under the u7s `--controllers` set.
/// `selinux-warning-controller` is absent on purpose: it is disabled by default and needs the
/// SELinuxChangePolicy gate, so `--controllers=*` never starts it.
pub(crate) const KCM_CONTROLLER_SERVICE_ACCOUNTS: &[&str] = &[
    "attachdetach-controller",
    "bootstrap-signer",
    "certificate-controller",
    "cronjob-controller",
    "daemon-set-controller",
    "deployment-controller",
    "device-taint-eviction-controller",
    "disruption-controller",
    "endpoint-controller",
    "endpointslice-controller",
    "endpointslicemirroring-controller",
    "ephemeral-volume-controller",
    "expand-controller",
    "generic-garbage-collector",
    "horizontal-pod-autoscaler",
    "job-controller",
    "kube-apiserver-serving-clustertrustbundle-publisher",
    "legacy-service-account-token-cleaner",
    "namespace-controller",
    "node-controller",
    "persistent-volume-binder",
    "pod-garbage-collector",
    "podcertificaterequestcleaner",
    "pv-protection-controller",
    "pvc-protection-controller",
    "replicaset-controller",
    "replication-controller",
    "resource-claim-controller",
    "resourcequota-controller",
    "root-ca-cert-publisher",
    "service-account-controller",
    "statefulset-controller",
    "storage-version-migrator-controller",
    "token-cleaner",
    "ttl-after-finished-controller",
    "ttl-controller",
    "validatingadmissionpolicy-status-controller",
    "volumeattributesclass-protection-controller",
];

/// Concurrent watches the controller-manager identity may hold. One informer per type plus
/// one garbage-collector watch per resource, so the count grows with the CRD count: 68 on a
/// live single-node stack, ~2 more per namespaced CRD. A cap, not a reservation: the
/// semaphore is created on first use and costs nothing until watches are open.
pub const MAX_KCM_WATCHES: usize = 1024;

/// Concurrent watches the scheduler may hold (7 measured).
pub const MAX_SCHEDULER_WATCHES: usize = 64;

/// Concurrent watches each controller-manager ServiceAccount may hold. The controllers watch
/// through the controller-manager identity, so the measured peak is 0.
pub const MAX_CONTROLLER_SA_WATCHES: usize = 8;

/// Concurrent watches each kubelet may hold (14 measured at idle). The kubelet's watch-based
/// configmap/secret manager opens one watch per distinct object a pod references, so it
/// grows with pod volume count: the "EmptyDir wrapper volumes ... race" conformance spec
/// mounts 50 configmaps in 5 pods on one node. A cap of 64 429s the last few, and the
/// kubelet never gets its reflector synced. The spec needs ~64-68 watches (14 idle + 50
/// configmaps + a few per-pod objects); 128 is 2x that, and 4 fully busy nodes still fit the
/// 512-watch node pool, so one heavy node cannot starve the others' baseline.
pub const MAX_NODE_WATCHES: usize = 128;
const KUBELET_IDLE_WATCHES: usize = 14;
const EMPTYDIR_WRAPPER_CONFIGMAPS: usize = 50;
// 2x headroom over the spec's idle + per-configmap watches.
const _: () = assert!(MAX_NODE_WATCHES >= 2 * (KUBELET_IDLE_WATCHES + EMPTYDIR_WRAPPER_CONFIGMAPS));
const _: () = assert!(4 * MAX_NODE_WATCHES <= MAX_NODE_WATCHES_GLOBAL);

/// Control-plane pool: the sum of every identity's cap, so the controller-manager can never
/// be starved by the scheduler or the ServiceAccounts, whatever they hold.
pub const MAX_CONTROL_PLANE_WATCHES_GLOBAL: usize = MAX_KCM_WATCHES
    + MAX_SCHEDULER_WATCHES
    + MAX_CONTROLLER_SA_WATCHES * KCM_CONTROLLER_SERVICE_ACCOUNTS.len();

/// Node-only pool, separate from the control-plane pool so kubelets can never starve the
/// controller-manager. 512 serves 36 nodes at the measured 14 watches each, or 4 at the
/// 128-watch cap, against u7s's small-cluster target.
pub const MAX_NODE_WATCHES_GLOBAL: usize = 512;

/// Pool for identities outside the username classes whose request APF classifies into a
/// reserved priority level (kube-proxy, CoreDNS and other kube-system addons under the
/// bootstrap FlowSchemas). Separate from the ordinary pool so tenants cannot starve them,
/// and from the control-plane pool so a compromised addon cannot eat the controller-manager's
/// budget. Addons hold single-digit watches each (kube-proxy ~5).
pub const MAX_PRIORITY_LEVEL_WATCHES_GLOBAL: usize = 256;

/// Per-identity cap inside the reserved pool. Addons hold single-digit watches (kube-proxy
/// ~5, CoreDNS ~3), so 16 is ~3x the largest and leaves room for an addon with a few more
/// informers. A runaway identity then holds 16 x ~16 KiB = 256 KiB and takes 1/16 of the
/// pool, so kube-proxy and CoreDNS keep their watches however it behaves.
pub const MAX_PRIORITY_LEVEL_WATCHES_PER_CLIENT: usize = 16;
const _: () =
    assert!(MAX_PRIORITY_LEVEL_WATCHES_PER_CLIENT * 8 <= MAX_PRIORITY_LEVEL_WATCHES_GLOBAL);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum WatchClass {
    Exempt,
    Kcm,
    Scheduler,
    ControllerSa,
    Node,
    /// Ordinary identity whose request APF classified into a system-critical priority level.
    PriorityLevel,
    Ordinary,
}

pub fn watch_class(username: &str) -> WatchClass {
    match username {
        "admin" => WatchClass::Exempt,
        "system:kube-controller-manager" => WatchClass::Kcm,
        "system:kube-scheduler" => WatchClass::Scheduler,
        _ if username.starts_with("system:node:") => WatchClass::Node,
        _ if is_system_priority_username(username) => WatchClass::ControllerSa,
        _ => WatchClass::Ordinary,
    }
}

/// The watch class of a request: the username classes above, plus any other identity whose
/// request APF classified into a reserved priority level (`apf::is_reserved_priority_level`),
/// as upstream protects system clients by level rather than by name.
pub fn watch_class_for(username: &str, priority_level: Option<&str>) -> WatchClass {
    match watch_class(username) {
        WatchClass::Ordinary
            if priority_level.is_some_and(crate::apf::is_reserved_priority_level) =>
        {
            WatchClass::PriorityLevel
        }
        class => class,
    }
}

/// Per-client cap of `class`.
pub fn client_cap(class: WatchClass) -> usize {
    match class {
        WatchClass::Exempt | WatchClass::Ordinary => MAX_WATCHES_PER_CLIENT,
        WatchClass::PriorityLevel => MAX_PRIORITY_LEVEL_WATCHES_PER_CLIENT,
        WatchClass::Kcm => MAX_KCM_WATCHES,
        WatchClass::Scheduler => MAX_SCHEDULER_WATCHES,
        WatchClass::ControllerSa => MAX_CONTROLLER_SA_WATCHES,
        WatchClass::Node => MAX_NODE_WATCHES,
    }
}

/// Size of the server-wide pool `class` draws from.
pub fn pool_capacity(class: WatchClass) -> usize {
    match class {
        WatchClass::Exempt | WatchClass::Ordinary => MAX_WATCHES_GLOBAL,
        WatchClass::PriorityLevel => MAX_PRIORITY_LEVEL_WATCHES_GLOBAL,
        WatchClass::Kcm | WatchClass::Scheduler | WatchClass::ControllerSa => {
            MAX_CONTROL_PLANE_WATCHES_GLOBAL
        }
        WatchClass::Node => MAX_NODE_WATCHES_GLOBAL,
    }
}

/// The only identity exempt from watch and in-flight limits: the provisioned admin
/// (CN=admin, O=system:masters), mirroring upstream's exempt level, which holds
/// system:masters alone.
pub fn is_exempt_username(username: &str) -> bool {
    username == "admin"
}

/// Identities with reserved capacity: they draw from the reserved watch pool and the
/// reserved in-flight seats, so a tenant exhausting the ordinary pools cannot lock out the
/// control plane, but each is still capped (per-class watch caps from `client_cap`:
/// `MAX_KCM_WATCHES`, `MAX_SCHEDULER_WATCHES`, `MAX_CONTROLLER_SA_WATCHES`,
/// `MAX_NODE_WATCHES`; per-identity in-flight share). Kubelets (`system:node:<name>`, O=system:nodes), the controller-manager,
/// the scheduler and the kube-system ServiceAccounts the controller-manager runs its
/// controllers as (`KCM_CONTROLLER_SERVICE_ACCOUNTS`). Other kube-system ServiceAccounts
/// (coredns, metrics-server, anything user-deployed) draw from the ordinary pools. Upstream
/// maps these to the shared-seat system and workload-high levels, not an exemption.
/// Matched on username, which is only as trustworthy as the cluster CA's
/// issuance: a principal allowed to approve and sign `kubernetes.io/kube-apiserver-client`
/// CSRs can mint a certificate with any CN here (upstream's signer likewise forbids only
/// O=system:masters), so that RBAC grant is effectively a control-plane grant. Likewise
/// whoever can mint tokens for a listed kube-system ServiceAccount.
pub fn is_system_priority_username(username: &str) -> bool {
    matches!(
        username,
        "admin" | "system:kube-controller-manager" | "system:kube-scheduler"
    ) || username.starts_with("system:node:")
        || username
            .strip_prefix("system:serviceaccount:kube-system:")
            .is_some_and(|sa| KCM_CONTROLLER_SERVICE_ACCOUNTS.contains(&sa))
}

type ClientSemaphores = HashMap<(String, WatchClass), Arc<Semaphore>>;

/// Watch stream concurrency limiter: a semaphore per authenticated username plus one
/// server-wide semaphore. Each watch stream acquires permits for its lifetime and releases
/// them when the stream ends (RAII). Attempts beyond MAX_WATCHES_PER_CLIENT, or beyond the
/// global cap for ordinary identities, are rejected with HTTP 429.
#[derive(Clone)]
pub struct WatchLimitState {
    inner: Arc<Mutex<ClientSemaphores>>,
    global: Arc<Semaphore>,
    control_plane: Arc<Semaphore>,
    node: Arc<Semaphore>,
    priority_level: Arc<Semaphore>,
}

impl Default for WatchLimitState {
    fn default() -> Self {
        Self::with_global_capacity(MAX_WATCHES_GLOBAL)
    }
}

impl WatchLimitState {
    pub fn new() -> Self {
        WatchLimitState::default()
    }

    pub fn with_global_capacity(capacity: usize) -> Self {
        Self::with_capacities(
            capacity,
            MAX_CONTROL_PLANE_WATCHES_GLOBAL,
            MAX_NODE_WATCHES_GLOBAL,
        )
    }

    pub fn with_capacities(global: usize, control_plane: usize, node: usize) -> Self {
        WatchLimitState {
            inner: Arc::default(),
            global: Arc::new(Semaphore::new(global)),
            control_plane: Arc::new(Semaphore::new(control_plane)),
            node: Arc::new(Semaphore::new(node)),
            priority_level: Arc::new(Semaphore::new(MAX_PRIORITY_LEVEL_WATCHES_GLOBAL)),
        }
    }

    /// Take one slot from the server-wide pool of `class` (the control plane, kubelets and
    /// priority-level-reserved identities each draw from their own pool), or `None` when
    /// it is exhausted.
    pub fn try_acquire_global(
        &self,
        class: WatchClass,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let pool = match class {
            WatchClass::Kcm | WatchClass::Scheduler | WatchClass::ControllerSa => {
                &self.control_plane
            }
            WatchClass::Node => &self.node,
            WatchClass::PriorityLevel => &self.priority_level,
            WatchClass::Exempt | WatchClass::Ordinary => &self.global,
        };
        pool.clone().try_acquire_owned().ok()
    }

    /// Return the Semaphore for the given client key, creating one if absent, sized by the
    /// key's class (`client_cap`).
    pub fn semaphore_for(&self, client_key: &str) -> Arc<Semaphore> {
        self.semaphore_for_class(client_key, watch_class(client_key))
    }

    /// Like `semaphore_for` with an explicit class, so identities classified into a reserved
    /// priority level get that class's per-client cap. The class is part of the map key: an
    /// identity that is `Ordinary` on a cold APF cache and `PriorityLevel` later does not
    /// keep the larger cap.
    pub fn semaphore_for_class(&self, client_key: &str, class: WatchClass) -> Arc<Semaphore> {
        let cap = client_cap(class);
        let mut map = self.inner.lock().unwrap();
        map.entry((client_key.to_string(), class))
            .or_insert_with(|| Arc::new(Semaphore::new(cap)))
            .clone()
    }

    /// Drop every entry whose semaphore has no live owned permit outstanding (no watch
    /// stream currently open for that identity). Unlike `QuotaAdmissionLocks`, a client
    /// identity (authenticated username) has no clean per-identity deletion event to hang
    /// eviction off — a ServiceAccount's token can simply stop being used, with no
    /// "this identity is gone" signal short of the owning namespace's deletion, which
    /// doesn't cover non-namespaced identities either. A periodic idle sweep is the only
    /// event that fits: `try_acquire_owned`/`acquire_owned` in `handlers::watch` convert
    /// the `Arc<Semaphore>` returned by `semaphore_for` into an `OwnedSemaphorePermit`,
    /// which itself holds a clone of that `Arc` for the watch stream's lifetime. So
    /// `strong_count() == 1` means only this map's own `Arc` remains — no watch currently
    /// holds a permit — and the entry is safe to drop; the client gets a fresh
    /// `Semaphore::new(MAX_WATCHES_PER_CLIENT)` next time it opens a watch, with no
    /// observable behavior change versus never having evicted it.
    pub fn sweep_idle(&self) {
        let mut map = self.inner.lock().unwrap();
        let before = map.len();
        map.retain(|_, sem| Arc::strong_count(sem) > 1);
        let evicted = before - map.len();
        if evicted > 0 {
            tracing::debug!(
                evicted,
                remaining = map.len(),
                "watch limit sweep: evicted idle client entries"
            );
        }
    }
}

/// Per-namespace serialization for ResourceQuota admission.
///
/// ResourceQuota admission is check-then-act: list current usage, compare to the hard
/// limit, then write the new object. Without a lock spanning both steps, concurrent
/// creates in the same namespace (e.g. a ReplicationController controller creating all
/// missing replicas in one burst) can each list pre-write usage, all pass the check, and
/// collectively exceed the quota — this is why KCM's RC controller never observed a
/// rejected create and so never set the `ReplicaFailure` condition. A namespace-scoped
/// Semaphore(1) serializes the check+write critical section per namespace without
/// blocking unrelated namespaces.
#[derive(Clone, Default)]
pub struct QuotaAdmissionLocks {
    inner: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
}

impl QuotaAdmissionLocks {
    pub fn new() -> Self {
        QuotaAdmissionLocks::default()
    }

    /// Acquire the per-namespace quota admission lock. Hold the returned permit across
    /// the whole check-then-write critical section (quota check through the store put)
    /// so no other create in the same namespace can interleave between them.
    pub async fn lock(&self, namespace: &str) -> tokio::sync::OwnedSemaphorePermit {
        let semaphore = {
            let mut map = self.inner.lock().unwrap();
            map.entry(namespace.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(1)))
                .clone()
        };
        semaphore
            .acquire_owned()
            .await
            .expect("quota admission semaphore is never closed")
    }

    /// Remove the namespace's lock entry. Called once the namespace itself is hard-deleted
    /// from the store (the namespace finalizer-drain-complete path, plus the handful of
    /// write paths that hard-delete a namespace directly) — without this, every namespace
    /// ever created and deleted leaves a permanent `HashMap` entry for the life of the
    /// process. Safe with a concurrent in-flight `lock()` for the same (now-deleted)
    /// namespace: that caller already holds its own clone of the `Arc<Semaphore>`, which
    /// removing the map entry does not affect; a namespace of the same name created later
    /// simply gets a fresh `Semaphore::new(1)`.
    pub fn evict(&self, namespace: &str) {
        if self.inner.lock().unwrap().remove(namespace).is_some() {
            tracing::debug!(
                namespace,
                "quota admission lock evicted after namespace hard-delete"
            );
        }
    }

    /// Non-blocking peek at whether `namespace`'s lock is currently held by anyone (0 available
    /// permits) versus free (1) or never yet contended (no entry). Production code has no
    /// legitimate use for a racy point-in-time read of lock state — this exists solely so a
    /// test can confirm, from inside a mocked store call, that the calling task is genuinely
    /// holding this namespace's lock at that exact point, without needing a second real thread
    /// or timing-based assertion.
    #[cfg(test)]
    pub(crate) fn available_permits(&self, namespace: &str) -> usize {
        let map = self.inner.lock().unwrap();
        match map.get(namespace) {
            Some(sem) => sem.available_permits(),
            None => 1,
        }
    }
}

/// In-memory cache for the 5 admission configuration object sets.
///
/// Cache invalidation strategy: inline, write-through.
/// Every handler that writes or deletes an admission config object (in
/// `handlers/resource.rs`) calls `AppState::refresh_admission_config` immediately
/// after the store write succeeds. The refresh re-lists only the affected prefix
/// (at most a handful of objects) and atomically replaces the cached `Arc`. On the
/// admission hot path, all 5 fetch functions read a clone of the `Arc` — zero store
/// round-trips. Reads dominate writes 1000:1, so `std::sync::RwLock` suffices; no
/// additional crate is needed.
///
/// Each slot is `Option<Arc<Vec<...>>>`:
/// - `None` = cache cold (not yet populated; fetch functions fall back to the store).
/// - `Some(v)` = cache warm; use directly.
///
/// The webhook slots store the already-parsed, flattened `WebhookEntry` list (not the
/// raw config `Value`s): parsing happens once per write-through refresh instead of once
/// per admission-gated request. See `crate::admission::parse_webhook_entries`.
///
/// The cache is warmed at startup by `init_admission_cache`. Tests that seed the store
/// directly (without going through the handler) may leave the cache cold; in that case
/// fetch functions fall back to the store, preserving existing test behaviour.
pub struct AdmissionConfigCache {
    /// MutatingWebhookConfiguration `webhooks[]` entries, flattened across all configs.
    pub(crate) mutating_webhooks: RwLock<Option<Arc<Vec<WebhookEntry>>>>,
    /// ValidatingWebhookConfiguration `webhooks[]` entries, flattened across all configs.
    pub(crate) validating_webhooks: RwLock<Option<Arc<Vec<WebhookEntry>>>>,
    /// MutatingAdmissionPolicy objects.
    pub(crate) mutating_policies: RwLock<Option<Arc<Vec<serde_json::Value>>>>,
    /// ValidatingAdmissionPolicy objects.
    pub(crate) validating_policies: RwLock<Option<Arc<Vec<serde_json::Value>>>>,
    /// ValidatingAdmissionPolicyBinding objects.
    pub(crate) validating_policy_bindings: RwLock<Option<Arc<Vec<serde_json::Value>>>>,
    /// MutatingAdmissionPolicyBinding objects.
    pub(crate) mutating_policy_bindings: RwLock<Option<Arc<Vec<serde_json::Value>>>>,
}

impl AdmissionConfigCache {
    pub fn new() -> Self {
        AdmissionConfigCache {
            mutating_webhooks: RwLock::new(None),
            validating_webhooks: RwLock::new(None),
            mutating_policies: RwLock::new(None),
            validating_policies: RwLock::new(None),
            validating_policy_bindings: RwLock::new(None),
            mutating_policy_bindings: RwLock::new(None),
        }
    }
}

/// In-memory cache of registered `APIService` objects, keyed by the store-key name segment
/// (`"{version}.{group}"`) rather than by `metadata.name` — this is the exact identity
/// `find_apiservice`'s single-object `store.get` used before this cache existed, so a stale or
/// missing `metadata.name` (as some tests seed directly) can never change a lookup's outcome.
///
/// Cache invalidation strategy: inline, write-through — identical to `AdmissionConfigCache`
/// (see its doc for the full rationale). Every handler that writes or deletes an `APIService`
/// object (in `handlers/resource.rs`) calls `AppState::refresh_apiservice_cache` immediately
/// after the store write succeeds. `find_apiservice` and `list_apiservice_groups` in
/// `handlers/aggregation.rs` — invoked on every `/apis/{group}/{version}/...` request via
/// `proxy_middleware` and every plain `/apis` discovery request, respectively — then read the
/// cached `Arc` instead of a store round-trip.
///
/// `None` = cache cold (not yet populated; callers fall back to the store, exactly as before
/// this cache existed). `Some(v)` = cache warm; use directly.
pub struct ApiServiceCache {
    pub apiservices: RwLock<Option<Arc<HashMap<String, serde_json::Value>>>>,
}

impl ApiServiceCache {
    pub fn new() -> Self {
        ApiServiceCache {
            apiservices: RwLock::new(None),
        }
    }
}

/// In-memory cache of the two `flowcontrol.apiserver.k8s.io/v1` resource sets
/// (FlowSchemas and PriorityLevelConfigurations), parsed into `crate::apf`'s typed
/// shapes so `AuthLayer` never re-parses raw JSON on the request-classification hot
/// path (`AuthService::call` reads a cloned `Arc` per request).
///
/// Cache invalidation strategy: inline, write-through — identical to
/// `AdmissionConfigCache` (see its doc for the full rationale). Every handler that
/// writes a FlowSchema/PriorityLevelConfiguration (`handlers/resource.rs`) calls
/// `AppState::refresh_flowcontrol_cache` immediately after the store write succeeds.
///
/// `None` = cache cold (not yet populated; `AuthLayer` skips classification rather
/// than fall back to a store round-trip on every single request — classification is
/// best-effort header-setting, not correctness-critical the way RBAC authorization
/// is). `Some(v)` = cache warm; use directly. The cache is warmed at startup by
/// `init_flowcontrol_cache`, after `seed_flowcontrol` has written the mandatory
/// defaults.
pub struct FlowControlCache {
    pub(crate) flow_schemas: RwLock<Option<Arc<Vec<crate::apf::FlowSchemaObj>>>>,
    pub(crate) priority_levels: RwLock<Option<Arc<Vec<crate::apf::PriorityLevelObj>>>>,
}

impl FlowControlCache {
    pub fn new() -> Self {
        FlowControlCache {
            flow_schemas: RwLock::new(None),
            priority_levels: RwLock::new(None),
        }
    }
}

/// One resolved, cache-safe (`STATIC_GROUPS`-or-CRD-backed, never `APIService`-backed) API
/// group's discovery entry, as plain owned data rather than `types::APIGroupDiscovery` — that
/// type derives only `Debug`/`Serialize` (deliberately kept minimal since it used to be built
/// fresh once per request), so it has no `Clone` for `DiscoveryCache` to hand out shared
/// snapshots with. `handlers/discovery.rs` converts between this and the typed
/// `APIGroupDiscovery` family on every cache write and read.
#[derive(Clone)]
pub struct CachedDiscoveryGroup {
    pub name: String,
    pub versions: Vec<CachedDiscoveryVersion>,
}

#[derive(Clone)]
pub struct CachedDiscoveryVersion {
    pub version: String,
    pub resources: Vec<CachedDiscoveryResource>,
}

#[derive(Clone)]
pub struct CachedDiscoveryResource {
    pub categories: Vec<String>,
    pub resource: String,
    pub kind: String,
    pub namespaced: bool,
    pub short_names: Vec<String>,
    pub singular_resource: String,
    pub subresources: Vec<CachedDiscoverySubresource>,
    pub verbs: Vec<String>,
}

#[derive(Clone)]
pub struct CachedDiscoverySubresource {
    pub kind: String,
    pub subresource: String,
    pub verbs: Vec<String>,
}

/// In-memory cache of the aggregated-discovery document's `STATIC_GROUPS` + CRD-backed portion
/// (`discovery.rs`'s `build_aggregated_discovery`/`core_and_crd_groups`) — never an
/// `APIService`-backed group, because a live `APIService` backend's discovery response can
/// legitimately depend on the caller's own forwarded `authorization` header (see
/// `build_aggregated_discovery`'s doc), and a cache keyed without that would leak one caller's
/// backend-authorized result to another.
///
/// One cache entry covers every `(include_core, discovery_version)` call-site combination:
/// `include_core` only controls whether a separately-built, always-static core-group item is
/// prepended, and `discovery_version` only affects the wrapping document's top-level
/// `apiVersion` string — neither changes this data, so there is nothing to key on.
///
/// Cache invalidation strategy: inline, write-through — identical to `AdmissionConfigCache` /
/// `ApiServiceCache` (see `AdmissionConfigCache`'s doc for the full rationale). Every CRD
/// create/replace/patch/delete handler (`handlers/crd.rs`) calls
/// `handlers::discovery::refresh_discovery_cache` immediately after the store write succeeds.
/// `APIService` writes do *not* need to refresh this cache: an `APIService`-backed group is
/// never part of its content, so doing so would only waste a rebuild.
///
/// `None` = cache cold (not yet populated); `build_aggregated_discovery` rebuilds it inline on
/// first use, then every later request reads the warm `Arc` snapshot.
pub struct DiscoveryCache {
    pub groups: RwLock<Option<Arc<Vec<CachedDiscoveryGroup>>>>,
}

impl DiscoveryCache {
    pub fn new() -> Self {
        DiscoveryCache {
            groups: RwLock::new(None),
        }
    }
}

/// A compiled CRD `openAPIV3Schema`: the `jsonschema::Validator`, plus every
/// `x-kubernetes-validations` CEL rule/`messageExpression` string reachable from the
/// schema, pre-parsed into a `cel::Program` — see `handlers/cr.rs::collect_cel_programs`.
/// Keying by the CEL source text itself (rather than by field path) means two rules with
/// identical text anywhere in the schema share one compiled program.
pub struct CompiledCrSchema {
    pub validator: jsonschema::Validator,
    pub cel_programs: HashMap<String, Arc<cel::Program>>,
}

/// (CRD `spec.group`, served version name, CRD's own `metadata.resourceVersion`) —
/// identifies exactly one compiled `openAPIV3Schema`.
pub type CrSchemaCacheKey = (String, String, String);

/// Cache of compiled CRD schemas, so building the validator runs once per CRD
/// generation instead of once per CR write.
///
/// The resourceVersion is part of the key (not just group+version) because it comes
/// from the store's global, never-reused revision counter and changes on every write
/// to the CRD — so a cache hit can only ever be the schema compiled from that exact
/// CRD generation, and a schema-changing CRD update is always a guaranteed miss with
/// no extra bookkeeping. Every code path that writes to or deletes a CRD calls `invalidate`
/// purely to reclaim the now-unreachable previous-generation entry rather than leaving it in
/// the map forever; correctness does not depend on it.
pub struct CrSchemaCache {
    inner: RwLock<HashMap<CrSchemaCacheKey, Arc<CompiledCrSchema>>>,
    /// Counts `insert` calls, i.e. cache-miss compiles. Per-instance (not a global static)
    /// so tests that each build their own `CrSchemaCache` get an isolated count even when
    /// `cargo test` runs them concurrently in the same process.
    #[cfg(test)]
    compile_count: std::sync::atomic::AtomicUsize,
    /// Counts `cel::Program::compile` calls made while building a `CompiledCrSchema`'s
    /// `cel_programs` (i.e. CEL parses that happened on a schema cache miss, not
    /// reused from a cached entry). Separate from `compile_count` so a regression that
    /// moves CEL parsing back onto the per-request hot path is caught even though it
    /// wouldn't touch the jsonschema compile count at all.
    #[cfg(test)]
    cel_compile_count: std::sync::atomic::AtomicUsize,
}

impl CrSchemaCache {
    pub fn new() -> Self {
        CrSchemaCache {
            inner: RwLock::new(HashMap::new()),
            #[cfg(test)]
            compile_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            cel_compile_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn get(&self, key: &CrSchemaCacheKey) -> Option<Arc<CompiledCrSchema>> {
        self.inner.read().unwrap().get(key).cloned()
    }

    pub fn insert(&self, key: CrSchemaCacheKey, value: Arc<CompiledCrSchema>) {
        #[cfg(test)]
        self.compile_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.write().unwrap().insert(key, value);
    }

    pub fn invalidate(&self, key: &CrSchemaCacheKey) {
        self.inner.write().unwrap().remove(key);
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: &CrSchemaCacheKey) -> bool {
        self.inner.read().unwrap().contains_key(key)
    }

    #[cfg(test)]
    pub(crate) fn compile_count(&self) -> usize {
        self.compile_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records that `n` CEL programs were freshly parsed while building a
    /// `CompiledCrSchema` (called once per schema cache miss — see
    /// `handlers/cr.rs::validate_cr_schema`).
    #[cfg(test)]
    pub(crate) fn record_cel_compiles(&self, n: usize) {
        self.cel_compile_count
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn cel_compile_count(&self) -> usize {
        self.cel_compile_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// (CRD `spec.group`, requested version name, CRD `spec.names.plural`) — identifies exactly
/// one `handlers::cr::find_crd` lookup.
pub type CrContextCacheKey = (String, String, String);

/// Cache of `handlers::cr::find_crd`'s resolved `CrContext`, so a CR request skips the
/// O(CRD-count) store list-scan + per-CRD JSON parse `find_crd` would otherwise run on every
/// single CR create/get/list/update/delete.
///
/// Unlike `CrSchemaCache`/`CrConversionCache`, this cache's key does NOT include the CRD's
/// own `resourceVersion`: at lookup time (before the matching CRD has even been found) the
/// current rv is exactly the information a store list-scan would produce, and looking it up
/// first would defeat the point of caching at all. That means a hit here cannot self-verify
/// freshness the way the rv-keyed caches do — every code path that writes to or deletes a CRD
/// MUST actively invalidate every served-version entry for it whenever its schema could have
/// changed (see `evict_cr_context_cache`), or a stale `CrContext` — and therefore a stale
/// `openAPIV3Schema` — would be served to every CR request indefinitely after a CRD update,
/// silently accepting bodies the new schema would have rejected (or rejecting ones it would
/// have allowed).
///
/// A second, narrower race sits on top of that: `find_crd` reads the CRD store, builds a
/// `CrContext`, and only then inserts it — a concurrent writer's `invalidate` can land in that
/// window, after which `find_crd`'s insert of data read *before* the write would silently
/// reinstate the stale entry with nothing left to evict it again. `epoch` closes this: it is
/// bumped inside the same write-lock critical section `invalidate` uses to remove a key, so a
/// caller that captures `epoch()` before its store scan and passes it to `insert_if_current`
/// is guaranteed to see the bump if a racing `invalidate` happened anywhere between — the two
/// operations can never interleave without one seeing the other's effect.
pub struct CrContextCache {
    inner: RwLock<CrContextCacheState>,
    /// Counts successful `insert_if_current` calls, i.e. cache-miss rebuilds (a fresh
    /// list-scan + CRD parse) that actually landed in the cache. Used only by tests to assert
    /// that a repeat `find_crd` call for an unchanged CRD is served from cache instead of
    /// re-scanning the store.
    #[cfg(test)]
    miss_count: std::sync::atomic::AtomicUsize,
}

struct CrContextCacheState {
    map: HashMap<CrContextCacheKey, Arc<crate::handlers::cr::CrContext>>,
    /// Bumped by every `invalidate` call. See `CrContextCache`'s doc for why this is what
    /// makes `insert_if_current` safe against the insert-after-evict race.
    epoch: u64,
    /// Keys `find_crd` found no CRD for. Cleared wholesale by every `invalidate` and
    /// `invalidate_absent` (a CRD create or version change can make any absent key resolve),
    /// and capped at `MAX_ABSENT` because the keys come from request URLs.
    absent: std::collections::HashSet<CrContextCacheKey>,
}

const MAX_ABSENT: usize = 1024;

impl CrContextCache {
    pub fn new() -> Self {
        CrContextCache {
            inner: RwLock::new(CrContextCacheState {
                map: HashMap::new(),
                epoch: 0,
                absent: std::collections::HashSet::new(),
            }),
            #[cfg(test)]
            miss_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn get(&self, key: &CrContextCacheKey) -> Option<Arc<crate::handlers::cr::CrContext>> {
        self.inner.read().unwrap().map.get(key).cloned()
    }

    /// Current invalidation epoch. A caller must capture this *before* starting the store scan
    /// it will use to build the value it later passes to `insert_if_current` — see that
    /// method's doc.
    pub fn epoch(&self) -> u64 {
        self.inner.read().unwrap().epoch
    }

    /// Insert `value` under `key` unless a racing `invalidate` bumped the epoch past
    /// `expected_epoch` since the caller last called `epoch()` — in which case the scan that
    /// produced `value` may already be stale and the insert is silently skipped (the caller's
    /// own in-hand `value` is still returned to its request; only the cache write is refused).
    /// `expected_epoch` is checked against the cache-wide epoch, not a per-key one: an
    /// `invalidate` for an unrelated key also refuses this insert. That is over-conservative
    /// (an avoidable cache miss) but never unsafe (never serves stale) — not worth a per-key
    /// epoch unless multi-key write contention is ever measured to matter.
    /// Returns whether the insert happened (test/observability only).
    pub fn insert_if_current(
        &self,
        key: CrContextCacheKey,
        value: Arc<crate::handlers::cr::CrContext>,
        expected_epoch: u64,
    ) -> bool {
        let mut state = self.inner.write().unwrap();
        if state.epoch != expected_epoch {
            return false;
        }
        #[cfg(test)]
        self.miss_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        state.map.insert(key, value);
        true
    }

    pub fn invalidate(&self, key: &CrContextCacheKey) {
        let mut state = self.inner.write().unwrap();
        state.epoch = state.epoch.wrapping_add(1);
        state.map.remove(key);
        state.absent.clear();
    }

    /// Drops every negative entry; called when a CRD is created.
    pub fn invalidate_absent(&self) {
        let mut state = self.inner.write().unwrap();
        state.epoch = state.epoch.wrapping_add(1);
        state.absent.clear();
    }

    pub fn is_absent(&self, key: &CrContextCacheKey) -> bool {
        self.inner.read().unwrap().absent.contains(key)
    }

    /// Records that a scan begun at `expected_epoch` found no CRD for `key`; refused if an
    /// invalidation raced the scan, like `insert_if_current`.
    pub fn insert_absent_if_current(&self, key: CrContextCacheKey, expected_epoch: u64) {
        let mut state = self.inner.write().unwrap();
        if state.epoch == expected_epoch && state.absent.len() < MAX_ABSENT {
            state.absent.insert(key);
        }
    }

    #[cfg(test)]
    pub(crate) fn miss_count(&self) -> usize {
        self.miss_count.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// (CR object's own stored `metadata.resourceVersion`, target `apiVersion`) — identifies
/// exactly one webhook-converted CR body.
pub type CrConversionCacheKey = (String, String);

struct CrConversionCacheState {
    /// Serialized (not parsed) conversion result — see `CrConversionCache`'s doc for why
    /// bytes rather than a live `Value` tree.
    map: HashMap<CrConversionCacheKey, Arc<Vec<u8>>>,
    /// Insertion-order queue used only to pick an eviction victim once `map` is at
    /// capacity — same FIFO-not-LRU tradeoff as `SigCache`'s `order` field (see that
    /// module's doc for why insertion order is sufficient here). Every removal path
    /// (`invalidate`, `invalidate_by_rv`, `invalidate_by_target_api_versions`, and the
    /// eviction loop itself) keeps this in exact sync with `map` so it can never grow
    /// past `map`'s own size — otherwise this queue would just relocate the unbounded
    /// growth this cache exists to fix, rather than close it.
    order: VecDeque<CrConversionCacheKey>,
}

/// Cache of CR conversion webhook results, so a cross-version conversion runs once per
/// (write, target version) instead of once per LIST request or watcher that happens to
/// observe that write.
///
/// The object's own resourceVersion is part of the key because the store stamps it from
/// its global, never-reused revision counter on every write (`sqlite.rs`'s
/// `stamp_resource_version`; see bd memory `store-revision-counter-monotonic-never-reused`)
/// — so a cache hit can only ever be the conversion computed for that exact write, and a
/// later write to the same object is always a guaranteed miss with no extra bookkeeping.
/// `target_api_version` is a mandatory, explicit part of the key (never inferred) because
/// the same source object+rv can be served at several different target versions to
/// different watchers concurrently. There is no invalidation-on-write here (unlike
/// `CrSchemaCache`, which invalidates because a CRD's schema can change under a fixed
/// group+version): the never-reused rv means a stale entry can never be served for a
/// different write, so `invalidate` exists purely so a future eviction pass (memory
/// hygiene, not correctness) has something to call.
///
/// Values are stored pre-serialized (`Vec<u8>` of the JSON body) rather than as a parsed
/// `Value` tree: `serde_json::Value`'s per-node overhead (enum tag + Vec/Map allocations
/// per nested field) runs roughly 10x the wire size, so caching the parsed form at CR-list
/// scale (thousands of live CRs times a handful of served target versions) projects to
/// gigabytes where the serialized form is a few hundred MB. It also means a hit
/// (`get`) hands back a freshly-deserialized, independently-owned `Value` with no clone of
/// a cached tree required, and an insert (`insert`/`resolve`) serializes from a borrow
/// instead of deep-cloning the caller's `Value` just to hand a copy to the cache.
///
/// `map` is bounded at `DEFAULT_CAPACITY` entries with FIFO eviction (`order`) — unlike
/// `CrSchemaCache`/`ReclaimedHorizons`-style caches, a `CrConversionCache` miss is always
/// safe to fall back on (`convert_cr_list_items` just re-invokes the conversion webhook),
/// so there is no correctness reason to keep an entry alive past its eviction turn.
pub struct CrConversionCache {
    capacity: usize,
    inner: RwLock<CrConversionCacheState>,
    /// Single-flight registry: while a key has an entry here, some caller has already
    /// claimed it via `claim` and is computing its conversion. Concurrent callers that
    /// hit the same cold key join that one computation (`claim` returns `Follow`) instead
    /// of each independently invoking the conversion webhook — without this, N concurrent
    /// watchers/LIST requests racing one write's first conversion produce N webhook calls
    /// instead of 1 (a real cost against an external service, unlike an in-process cache
    /// hit) even though the plain `inner` cache above eliminates the redundant work for
    /// staggered (non-concurrent) callers just fine.
    in_flight: Mutex<HashMap<CrConversionCacheKey, Arc<Notify>>>,
}

/// Outcome of `CrConversionCache::claim`: exactly one concurrent caller per cold key
/// becomes `Leader` (responsible for computing and publishing the result); every other
/// caller gets `Follow` and waits on the leader's `resolve` call instead of recomputing.
pub enum ConversionClaim {
    Leader,
    Follow(tokio::sync::futures::OwnedNotified),
}

impl CrConversionCache {
    /// 5x headroom over a single CRD's worth of served-version fanout at the CR-churn rates
    /// observed so far (see the bead's 10k-CR/2-target-version projection): bounds this
    /// cache's resident size independent of live-CR count, at the cost of a re-conversion
    /// webhook call on an evicted key's next request — see the struct doc for why that
    /// fallback is always safe here.
    const DEFAULT_CAPACITY: usize = 4096;

    pub fn new() -> Self {
        Self::new_with_capacity(Self::DEFAULT_CAPACITY)
    }

    /// `pub(crate)` (rather than test-gated) so a capacity-bound regression test can
    /// exercise eviction with a small cap instead of inserting `DEFAULT_CAPACITY` entries
    /// first.
    pub(crate) fn new_with_capacity(capacity: usize) -> Self {
        CrConversionCache {
            capacity: capacity.max(1),
            inner: RwLock::new(CrConversionCacheState {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the cached conversion result, freshly deserialized from the stored bytes —
    /// an owned `Value` with no cached tree to clone (see struct doc).
    pub fn get(&self, key: &CrConversionCacheKey) -> Option<serde_json::Value> {
        let bytes = self.inner.read().unwrap().map.get(key).cloned()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn insert(&self, key: CrConversionCacheKey, value: &serde_json::Value) {
        self.insert_bytes(key, serde_json::to_vec(value).unwrap_or_default());
    }

    /// Insert already-serialized bytes and, if this pushed `map` over `capacity`, evict the
    /// oldest-inserted entries until back at capacity. `order` is kept in exact sync with
    /// `map` by every removal path, so `pop_front` here always names a key still present in
    /// `map` — no stale-entry bookkeeping needed.
    fn insert_bytes(&self, key: CrConversionCacheKey, bytes: Vec<u8>) {
        let mut state = self.inner.write().unwrap();
        if !state.map.contains_key(&key) {
            state.order.push_back(key.clone());
        }
        state.map.insert(key, Arc::new(bytes));
        while state.map.len() > self.capacity {
            match state.order.pop_front() {
                Some(oldest) => {
                    state.map.remove(&oldest);
                }
                None => break,
            }
        }
    }

    pub fn invalidate(&self, key: &CrConversionCacheKey) {
        let mut state = self.inner.write().unwrap();
        state.map.remove(key);
        state.order.retain(|k| k != key);
    }

    /// Attempt to become the single leader responsible for computing `key`. The
    /// `notified_owned()` call for a `Follow` result happens while still holding the
    /// `in_flight` lock so it is strictly ordered (via that lock) against `resolve`'s own
    /// lock-guarded removal — without that ordering a follower could create its wait
    /// future after the leader already called `notify_waiters`, and hang forever waiting
    /// for a wakeup that already happened.
    pub fn claim(&self, key: &CrConversionCacheKey) -> ConversionClaim {
        let mut in_flight = self.in_flight.lock().unwrap();
        match in_flight.get(key) {
            Some(notify) => ConversionClaim::Follow(notify.clone().notified_owned()),
            None => {
                in_flight.insert(key.clone(), Arc::new(Notify::new()));
                ConversionClaim::Leader
            }
        }
    }

    /// Release a key claimed via `claim`'s `Leader` result. `Some(value)` publishes the
    /// computed result to the cache before releasing the slot, so every waiter that wakes
    /// after this sees a hit; `None` (the leader's compute failed) releases the slot
    /// without caching anything, so every waiter wakes to a cache miss and must retry
    /// (re-`claim`) rather than block forever on a value that will never arrive.
    pub fn resolve(&self, key: &CrConversionCacheKey, value: Option<&serde_json::Value>) {
        if let Some(v) = value {
            self.insert_bytes(key.clone(), serde_json::to_vec(v).unwrap_or_default());
        }
        if let Some(notify) = self.in_flight.lock().unwrap().remove(key) {
            notify.notify_waiters();
        }
    }

    /// Remove every entry keyed on `rv` (any target apiVersion) — called after a CR
    /// bearing that resourceVersion is hard-deleted, since the never-reused rv means none
    /// of its entries can ever be looked up again. Memory hygiene only.
    pub fn invalidate_by_rv(&self, rv: &str) {
        let mut state = self.inner.write().unwrap();
        state.map.retain(|key, _| key.0 != rv);
        state.order.retain(|key| key.0 != rv);
    }

    /// Remove every entry whose target apiVersion is in `target_api_versions` — called
    /// after a CRD is deleted, since none of its served versions can ever be requested
    /// again. Memory hygiene only, same rationale as `invalidate_by_rv`.
    pub fn invalidate_by_target_api_versions(&self, target_api_versions: &HashSet<String>) {
        let mut state = self.inner.write().unwrap();
        state
            .map
            .retain(|key, _| !target_api_versions.contains(&key.1));
        state
            .order
            .retain(|key| !target_api_versions.contains(&key.1));
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: &CrConversionCacheKey) -> bool {
        self.inner.read().unwrap().map.contains_key(key)
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.inner.read().unwrap().map.len()
    }

    #[cfg(test)]
    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight.lock().unwrap().len()
    }
}

pub struct AppState<S = SqliteStore> {
    pub store: Arc<S>,
    pub resource_registry: Arc<HashMap<ResourceKey, ResourceMeta>>,
    pub rbac_index: Arc<RbacIndex>,
    /// Node-authorization-mode graph: which pods are scheduled on which node, and what
    /// Secrets/ConfigMaps/PVCs/ServiceAccounts those pods reference. See `node_authz` module
    /// docs for the freshness model. Populated at startup by `init_node_graph` and kept
    /// current by hooks in `handlers::pods` and `handlers::resource`'s owner-cascade deletes.
    pub node_graph: Arc<NodeGraph>,
    /// Service-account signing and verification keys (ES256, rotated). None when unavailable.
    pub sa_keys: Option<crate::sa_keys::SaKeyring>,
    /// Static bearer-token map loaded from --token-auth-file. Empty when not configured.
    pub token_map: Arc<HashMap<String, UserInfo>>,
    /// Advertised server address returned in /api discovery (e.g. "https://1.2.3.4:6443").
    pub server_address: String,
    /// Per-client watch stream concurrency limiter.
    pub watch_limit: WatchLimitState,
    /// HTTP client for admission webhook calls.
    pub webhook_client: Swap<reqwest::Client>,
    /// Shared HTTP client for kubelet proxy calls (log/node-proxy). Built once at startup
    /// from the cluster CA and kubelet client identity so all requests share the connection
    /// pool — avoids per-request TLS handshakes that kubelet resets under concurrent load.
    /// None when no cluster CA is configured (tests / no-CA deployments); handlers return 503.
    pub kubelet_client: Swap<Option<reqwest::Client>>,
    /// DER-encoded cluster CA bundle (every trusted CA) used to verify kubelet, webhook and aggregated-backend TLS. None in tests.
    pub cluster_ca_ders: Swap<Option<Arc<Vec<Vec<u8>>>>>,
    /// Concatenated PEM (cert + key) for the kubelet proxy client certificate.
    /// Kubelet accepts clients with O=system:masters when --client-ca-file is our cluster CA.
    pub kubelet_client_identity_pem: Swap<Option<Arc<Vec<u8>>>>,
    /// When set, use this hostname/IP instead of node_address() for all kubelet proxy
    /// requests. Needed when the apiserver runs on a different host than the kubelet
    /// (e.g. Mac host + Lima VM) and the node's InternalIP is not reachable from the host.
    pub kubelet_preferred_address: Option<Arc<String>>,
    /// Host-side port the kubelet is reachable on. The kubelet always serves on 10250 inside
    /// the VM; this field carries the host port-forward target when it differs (per-worktree
    /// isolation). Default: 10250.
    pub kubelet_port: u16,
    /// Per-node override of `kubelet_port`, keyed by node name (`spec.nodeName` /
    /// the Node's `metadata.name`). VM InternalIPs are not host-routable, so every node's
    /// kubelet is reached through its own host port-forward to 127.0.0.1; a node absent
    /// from this map (every single-node deployment, and the primary once other nodes are
    /// mapped) falls back to `kubelet_port`. Populated from `--node-kubelet-port
    /// <name>=<port>`, one flag per non-primary node.
    pub node_kubelet_ports: HashMap<String, u16>,
    /// Service CIDR allocator. None means auto-allocation is disabled.
    pub service_ip_allocator: Option<Arc<ServiceIpAllocator>>,
    /// Allocator of the secondary IP family on a dual-stack cluster. Not part of
    /// `AppStateConfig`: `run()` sets it directly after construction.
    pub secondary_service_ip_allocator: Option<Arc<ServiceIpAllocator>>,
    /// 32-byte HMAC-SHA256 signing key for continue tokens.
    /// Generated fresh at server startup; tokens from a previous run are rejected (410).
    pub continue_token_key: Arc<[u8; 32]>,
    /// Address of the konnectivity HTTP CONNECT proxy used to reach pod IPs from the Mac host.
    /// Format: "host:port" (e.g. "127.0.0.1:8135"). None when konnectivity is not configured.
    pub konnectivity_proxy_addr: Option<String>,
    /// Concatenated PEM (cert + key) presented to AGGREGATED BACKENDS (not to u7s itself)
    /// by `handlers::aggregation::build_backend_client`. Signed by the dedicated front-proxy
    /// CA (`TlsMaterial::proxy_client_cert_pem`'s doc), never the admin cert. An aggregated backend
    /// trusts this one specifically via `requestheader-client-ca-file` to assert
    /// X-Remote-User/-Group identity. Webhook callouts present it only to konnectivity-server, and
    /// only when konnectivity is configured. Not part of `AppStateConfig`: no test caller
    /// needs a non-default value at construction time, so `run()` sets this field directly
    /// after construction, same pattern as `node_kubelet_ports`/`sa_sig_cache`.
    pub proxy_client_identity_pem: Swap<Option<Arc<Vec<u8>>>>,
    /// DER of the intermediate CA(s) that sign certificates through the CSR API, newest first.
    /// Appended to an issued `status.certificate` so the client presents a chain that verifies
    /// against the root it pins. Not part of `AppStateConfig`: `run()` sets it after construction.
    pub signing_intermediates: Swap<Arc<Vec<Vec<u8>>>>,
    /// In-memory cache for the 5 admission configuration object sets.
    /// See `AdmissionConfigCache` for the invalidation strategy.
    pub admission_cache: Arc<AdmissionConfigCache>,
    /// In-memory cache of registered `APIService` objects.
    /// See `ApiServiceCache` for the invalidation strategy.
    pub apiservice_cache: Arc<ApiServiceCache>,
    /// Cache of the aggregated-discovery document's `STATIC_GROUPS` + CRD-backed portion.
    /// See `DiscoveryCache` for the invalidation strategy.
    pub discovery_cache: Arc<DiscoveryCache>,
    /// Per-namespace lock serializing ResourceQuota check-then-write critical sections.
    /// See `QuotaAdmissionLocks` for why this is required.
    pub quota_admission_locks: QuotaAdmissionLocks,
    /// Wakes the CRD finalizer loop: signalled when a CRD enters Terminating or a custom
    /// resource finishes its own finalizer drain, so an idle server does no periodic CRD scans.
    pub crd_finalizer_wake: Arc<tokio::sync::Notify>,
    /// Cache of compiled CRD `openAPIV3Schema`s, keyed by CRD generation.
    /// See `CrSchemaCache` for the invalidation strategy.
    pub cr_schema_cache: Arc<CrSchemaCache>,
    /// Cache of CR conversion webhook results, keyed by (source object's own
    /// resourceVersion, target apiVersion). See `CrConversionCache` for the cache-key
    /// rationale and invalidation strategy.
    pub cr_conversion_cache: Arc<CrConversionCache>,
    /// Cache of `handlers::cr::find_crd`'s resolved `CrContext`, keyed by (group, version,
    /// plural). See `CrContextCache` for why this one requires active invalidation on every
    /// CRD write, unlike the rv-keyed caches above.
    pub cr_context_cache: Arc<CrContextCache>,
    /// Cache of SA-JWT signature-verification outcomes, so repeat presentation of the same
    /// token skips the RSA modexp. Not part of `AppStateConfig` (same reasoning as
    /// `node_kubelet_ports`: no test caller needs a non-default capacity at construction
    /// time) — `run()` overwrites this field directly once `--sa-sig-cache-size` /
    /// `U7S_SA_SIG_CACHE_SIZE` has been resolved. See `sa_sig_cache` module doc.
    pub sa_sig_cache: Arc<SigCache>,
    /// In-memory cache of the FlowSchema/PriorityLevelConfiguration object sets, used by
    /// `AuthLayer` to classify requests. See `FlowControlCache` for the invalidation
    /// strategy.
    pub flowcontrol_cache: Arc<FlowControlCache>,
    /// Whether the boot-time bootstrap manifest apply
    /// (`bootstrap_apply::apply_well_known_manifest_dir`, raced against `serve_tls` via
    /// `tokio::select!` in `run()`) has completed successfully. `/healthz` gates on this so a
    /// load balancer, or `scripts/install.sh`'s `wait_for_apiserver`, can never observe a 200
    /// before boot is actually done. A manifest-apply failure is fatal and takes the whole
    /// process down via that same `tokio::select!`, so this flag simply never flips to `true`
    /// in that case — closing the race a fixed sleep-and-recheck in install.sh could only
    /// narrow. Defaults to `true` (ready): only `run()`'s production boot sequence sets this
    /// `false` until the task resolves; no test needs the gated behavior at construction time,
    /// same pattern as `node_kubelet_ports`/`sa_sig_cache`.
    pub boot_ready: Arc<AtomicBool>,
    /// Cert inventory and clock feeding expiry Warning headers, Node Events and the expiry
    /// gauge. Empty (nothing at risk) unless `run()` overwrites it with the live inventory.
    pub cert_watch: crate::cert_expiry::CertWatch,
    /// PodSecurity admission defaults and exemptions. Not part of `AppStateConfig`: `run()`
    /// overwrites it from `--admission-control-config-file`; every test gets upstream's
    /// default (everything privileged, nothing exempt).
    pub pod_security: Arc<crate::pod_security::Config>,
    /// DenyServiceExternalIPs admission plugin switch. Not part of `AppStateConfig`: `run()`
    /// sets it from `--deny-service-external-ips`; every test gets upstream's default (off).
    pub deny_service_external_ips: bool,
    /// Name of the Node co-located with this apiserver (`--local-node-name`). Not part of
    /// `AppStateConfig`: `run()` sets it; tests default to none.
    pub local_node_name: Option<String>,
}

/// Configuration passed to [`AppState::new_with_config`].
///
/// Groups the parameters that previously caused `clippy::too_many_arguments` warnings
/// on the old `new_with_ca_and_kubelet_identity_and_address` constructor.
pub struct AppStateConfig<S> {
    pub store: Arc<S>,
    pub sa_keys: Option<crate::sa_keys::SaKeyring>,
    pub token_map: HashMap<String, UserInfo>,
    pub server_address: String,
    pub cluster_ca_ders: Option<Vec<Vec<u8>>>,
    pub service_ip_allocator: Option<ServiceIpAllocator>,
    /// Concatenated PEM bytes of (cert, key) for the kubelet proxy client cert.
    /// In production: `kubelet_client_cert_pem + kubelet_client_key_pem` from `TlsMaterial`.
    pub kubelet_client_identity_pem: Option<Vec<u8>>,
    pub kubelet_preferred_address: Option<String>,
    /// Host-side port for kubelet proxy requests. Defaults to 10250. Override when the
    /// lima port-forward maps guest 10250 to a different host port (per-worktree isolation).
    pub kubelet_port: u16,
    /// 32-byte HMAC-SHA256 signing key for continue tokens.
    /// Pass `None` to generate a fresh random key.
    pub continue_token_key: Option<[u8; 32]>,
    /// Address of an HTTP CONNECT proxy used to forward admission webhook calls through
    /// konnectivity so that pod IPs inside the VM are reachable from the Mac host.
    /// Format: "host:port" (e.g. "127.0.0.1:8135"). None disables the proxy.
    pub konnectivity_proxy_addr: Option<String>,
}

// Manual Clone so we don't impose S: Clone (Arc<S> is always Clone).
impl<S> Clone for AppState<S> {
    fn clone(&self) -> Self {
        AppState {
            store: self.store.clone(),
            resource_registry: self.resource_registry.clone(),
            rbac_index: self.rbac_index.clone(),
            node_graph: self.node_graph.clone(),
            sa_keys: self.sa_keys.clone(),
            token_map: self.token_map.clone(),
            server_address: self.server_address.clone(),
            watch_limit: self.watch_limit.clone(),
            webhook_client: self.webhook_client.clone(),
            kubelet_client: self.kubelet_client.clone(),
            cluster_ca_ders: self.cluster_ca_ders.clone(),
            kubelet_client_identity_pem: self.kubelet_client_identity_pem.clone(),
            kubelet_preferred_address: self.kubelet_preferred_address.clone(),
            kubelet_port: self.kubelet_port,
            node_kubelet_ports: self.node_kubelet_ports.clone(),
            service_ip_allocator: self.service_ip_allocator.clone(),
            secondary_service_ip_allocator: self.secondary_service_ip_allocator.clone(),
            continue_token_key: self.continue_token_key.clone(),
            konnectivity_proxy_addr: self.konnectivity_proxy_addr.clone(),
            proxy_client_identity_pem: self.proxy_client_identity_pem.clone(),
            signing_intermediates: self.signing_intermediates.clone(),
            admission_cache: self.admission_cache.clone(),
            apiservice_cache: self.apiservice_cache.clone(),
            discovery_cache: self.discovery_cache.clone(),
            quota_admission_locks: self.quota_admission_locks.clone(),
            crd_finalizer_wake: self.crd_finalizer_wake.clone(),
            cr_schema_cache: self.cr_schema_cache.clone(),
            cr_conversion_cache: self.cr_conversion_cache.clone(),
            cr_context_cache: self.cr_context_cache.clone(),
            sa_sig_cache: self.sa_sig_cache.clone(),
            flowcontrol_cache: self.flowcontrol_cache.clone(),
            boot_ready: self.boot_ready.clone(),
            cert_watch: self.cert_watch.clone(),
            pod_security: self.pod_security.clone(),
            deny_service_external_ips: self.deny_service_external_ips,
            local_node_name: self.local_node_name.clone(),
        }
    }
}

/// Namespaced creates are rejected when the namespace is missing, so test states carry the
/// namespaces a booted cluster always has. Runs on its own runtime thread because callers
/// are sync and usually already inside a current-thread test runtime.
#[cfg(test)]
fn seed_immortal_namespaces<S: Store>(store: &Arc<S>) {
    let store = store.clone();
    // A test that pre-seeds `default` owns its namespaces (and may wrap the store with a
    // put-counting double), so leave it alone.
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("seed runtime")
            .block_on(async move {
                let default_key = crate::keys::cluster_object_key("namespaces", "default");
                if matches!(store.get(&default_key).await, Ok(Some(_))) {
                    return;
                }
                for name in ["default", "kube-system", "kube-public", "kube-node-lease"] {
                    let body = serde_json::json!({
                        "apiVersion": "v1",
                        "kind": "Namespace",
                        "metadata": {"name": name},
                        "status": {"phase": "Active"}
                    });
                    let _ = store
                        .put(
                            &crate::keys::cluster_object_key("namespaces", name),
                            bytes::Bytes::from(body.to_string()),
                            Some(0),
                        )
                        .await;
                }
            });
    })
    .join()
    .expect("seed thread");
}

impl<S: Store> AppState<S> {
    /// Convenience constructor for tests: all optional fields default to None.
    #[cfg(test)]
    pub fn new(
        store: Arc<S>,
        sa_keys: Option<crate::sa_keys::SaKeyring>,
        token_map: HashMap<String, UserInfo>,
        server_address: String,
    ) -> Self {
        Self::new_with_config(AppStateConfig {
            store,
            sa_keys,
            token_map,
            server_address,
            cluster_ca_ders: None,
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        })
    }

    /// Build a pinned `reqwest::Client` for admission webhook calls.
    ///
    /// When `cluster_ca_ders` is `Some`, the client trusts only those CAs (not the system
    /// root store). This closes the SSRF/exfiltration vector where any user with webhook
    /// RBAC could route admission traffic to an arbitrary HTTPS server.
    ///
    /// When `konnectivity_proxy_addr` is `Some`, all requests are sent through an HTTP
    /// CONNECT proxy at that address. This is how the Mac-side apiserver reaches pod IPs
    /// inside the Lima VM: konnectivity-server (http-connect mode) listens on a local TCP
    /// port and the konnectivity-agent in the VM forwards the tunnel to the pod.
    ///
    /// Both CA and identity are `None` in tests, in which case the client falls back to a
    /// plain client with a 10-second timeout and no CA pinning — acceptable for unit tests
    /// that never make real HTTPS connections.
    fn build_webhook_client(
        cluster_ca_ders: Option<&[Vec<u8>]>,
        konnectivity_proxy_addr: Option<&str>,
    ) -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(10));

        if let Some(ca_ders) = cluster_ca_ders {
            // tls_certs_only disables the system/Mozilla root store and trusts only
            // the cluster CA. This closes the SSRF/exfiltration vector: a user with
            // webhook RBAC can only reach servers that present a cert signed by our CA.
            // A corrupt CA file is a configuration error — fail hard rather than falling
            // back to the system trust store (which would re-open the SSRF vector).
            let certs = ca_ders
                .iter()
                .map(|der| reqwest::Certificate::from_der(der))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("webhook client: failed to parse cluster CA DER: {e}"))?;
            builder = builder.tls_certs_only(certs);
        }

        if let Some(addr) = konnectivity_proxy_addr {
            let proxy_url = format!("https://{addr}");
            match reqwest::Proxy::all(&proxy_url) {
                Ok(proxy) => {
                    builder = builder.proxy(proxy);
                    tracing::info!("webhook client: routing through konnectivity proxy at {addr}");
                }
                Err(e) => {
                    tracing::error!(
                        "webhook client: failed to build konnectivity proxy for {addr}: {e}; proceeding without proxy"
                    );
                }
            }
        }

        builder
            .build()
            .map_err(|e| format!("webhook HTTP client failed to build: {e}"))
    }

    /// Build a `reqwest::Client` for kubelet proxy calls (log, node-proxy).
    ///
    /// Requires a cluster CA to pin TLS verification — returns `None` when no CA is
    /// provided so the apiserver fails with 503 rather than connecting to the kubelet
    /// without certificate verification (MITM vector).
    ///
    /// Uses rustls and `tls_certs_only` to trust only the cluster CA, not the system
    /// root store. Presents an mTLS client cert when `client_identity_pem` is `Some`.
    pub fn build_kubelet_client(
        ca_ders: Option<&[Vec<u8>]>,
        client_identity_pem: Option<&[u8]>,
    ) -> Option<reqwest::Client> {
        let certs = ca_ders?
            .iter()
            .map(|der| reqwest::Certificate::from_der(der))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| tracing::error!("kubelet client: failed to parse cluster CA DER: {e}"))
            .ok()?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .use_rustls_tls()
            .tls_certs_only(certs);
        if let Some(identity_pem) = client_identity_pem {
            match reqwest::Identity::from_pem(identity_pem) {
                Ok(identity) => {
                    builder = builder.identity(identity);
                }
                Err(e) => {
                    tracing::warn!(
                        "kubelet client: failed to build mTLS identity from PEM: {e}; proceeding without client cert"
                    );
                }
            }
        }
        builder
            .build()
            .map_err(|e| tracing::error!("kubelet client: failed to build: {e}"))
            .ok()
    }

    /// Present `pem` (cert + key) to kubelets from now on.
    pub fn set_kubelet_identity(&self, pem: Vec<u8>) {
        self.kubelet_client.set(Self::build_kubelet_client(
            self.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
            Some(&pem),
        ));
        self.kubelet_client_identity_pem.set(Some(Arc::new(pem)));
    }

    /// Build the webhook and kubelet clients for `ca_ders` without installing them, so a
    /// caller can make the whole trust change all-or-nothing.
    pub fn build_ca_bundle_clients(
        &self,
        ca_ders: &[Vec<u8>],
    ) -> Result<(reqwest::Client, reqwest::Client), String> {
        let webhook =
            Self::build_webhook_client(Some(ca_ders), self.konnectivity_proxy_addr.as_deref())?;
        let kubelet_identity = self.kubelet_client_identity_pem.get();
        let kubelet = Self::build_kubelet_client(
            Some(ca_ders),
            kubelet_identity.as_deref().map(|v| v.as_slice()),
        )
        .ok_or_else(|| "kubelet client failed to build with the new CA bundle".to_owned())?;
        Ok((webhook, kubelet))
    }

    /// Install the bundle and clients produced by [`Self::build_ca_bundle_clients`].
    pub fn install_ca_bundle(
        &self,
        ca_ders: Vec<Vec<u8>>,
        clients: (reqwest::Client, reqwest::Client),
    ) {
        self.cluster_ca_ders.set(Some(Arc::new(ca_ders)));
        self.webhook_client.set(clients.0);
        self.kubelet_client.set(Some(clients.1));
    }

    /// Construct an `AppState` from an [`AppStateConfig`].
    ///
    /// This is the primary constructor used by both production code (`main.rs`) and tests.
    /// Test helpers that need only a subset of fields should build an `AppStateConfig`
    /// with the remaining fields set to `None`.
    pub fn new_with_config(cfg: AppStateConfig<S>) -> Self {
        #[cfg(test)]
        seed_immortal_namespaces(&cfg.store);
        let registry = build_registry();
        let webhook_client = Self::build_webhook_client(
            cfg.cluster_ca_ders.as_deref(),
            cfg.konnectivity_proxy_addr.as_deref(),
        )
        .expect("corrupt cluster CA or invalid webhook client configuration — cannot start");
        let kubelet_client = Self::build_kubelet_client(
            cfg.cluster_ca_ders.as_deref(),
            cfg.kubelet_client_identity_pem.as_deref(),
        );
        // If no key is supplied, generate a fresh random 32-byte key from the OS CSPRNG.
        // uuid::Uuid::new_v4() uses getrandom internally — two UUIDs give 32 bytes.
        let continue_token_key: [u8; 32] = cfg.continue_token_key.unwrap_or_else(|| {
            let a = uuid::Uuid::new_v4().into_bytes();
            let b = uuid::Uuid::new_v4().into_bytes();
            let mut key = [0u8; 32];
            key[..16].copy_from_slice(&a);
            key[16..].copy_from_slice(&b);
            key
        });
        AppState {
            store: cfg.store,
            resource_registry: Arc::new(registry),
            rbac_index: Arc::new(RbacIndex::new()),
            node_graph: Arc::new(NodeGraph::new()),
            sa_keys: cfg.sa_keys,
            token_map: Arc::new(cfg.token_map),
            server_address: cfg.server_address,
            watch_limit: WatchLimitState::new(),
            webhook_client: Swap::new(webhook_client),
            kubelet_client: Swap::new(kubelet_client),
            cluster_ca_ders: Swap::new(cfg.cluster_ca_ders.map(Arc::new)),
            kubelet_client_identity_pem: Swap::new(cfg.kubelet_client_identity_pem.map(Arc::new)),
            kubelet_preferred_address: cfg.kubelet_preferred_address.map(Arc::new),
            kubelet_port: cfg.kubelet_port,
            // Not part of AppStateConfig: no production or test caller needs a non-empty
            // map at construction time. main.rs sets this field directly (it's pub) right
            // after construction, once --node-kubelet-port has been parsed — every other
            // caller (including every existing test) gets the empty map, which is exactly
            // today's global-port-only behavior via kubelet_port_for_node's fallback.
            node_kubelet_ports: HashMap::new(),
            service_ip_allocator: cfg.service_ip_allocator.map(Arc::new),
            secondary_service_ip_allocator: None,
            continue_token_key: Arc::new(continue_token_key),
            konnectivity_proxy_addr: cfg.konnectivity_proxy_addr,
            // Not part of AppStateConfig: see the field's own doc — run() sets this
            // directly after construction, same pattern as node_kubelet_ports above.
            proxy_client_identity_pem: Swap::new(None),
            signing_intermediates: Swap::new(Arc::new(Vec::new())),
            admission_cache: Arc::new(AdmissionConfigCache::new()),
            apiservice_cache: Arc::new(ApiServiceCache::new()),
            discovery_cache: Arc::new(DiscoveryCache::new()),
            quota_admission_locks: QuotaAdmissionLocks::new(),
            crd_finalizer_wake: Arc::new(tokio::sync::Notify::new()),
            cr_schema_cache: Arc::new(CrSchemaCache::new()),
            cr_conversion_cache: Arc::new(CrConversionCache::new()),
            cr_context_cache: Arc::new(CrContextCache::new()),
            // See the field's doc: overwritten by run() once the CLI/env-resolved capacity
            // is known; every test gets the default, matching node_kubelet_ports' pattern.
            sa_sig_cache: Arc::new(SigCache::new_with_capacity(
                crate::sa_sig_cache::DEFAULT_CAPACITY,
            )),
            flowcontrol_cache: Arc::new(FlowControlCache::new()),
            // See the field's doc: run() overwrites this with a fresh `false` flag before
            // spawning the boot-time manifest-apply task; every test (and any caller that
            // never boots that task) gets the ready default, matching node_kubelet_ports'
            // pattern.
            boot_ready: Arc::new(AtomicBool::new(true)),
            cert_watch: Default::default(),
            pod_security: Arc::new(crate::pod_security::Config::default()),
            deny_service_external_ips: false,
            local_node_name: None,
        }
    }

    /// Populate the RBAC index from objects already persisted in the store.
    ///
    /// Must be called once at startup before serving requests.  Scans the four
    /// RBAC prefixes and calls `rbac_index.apply_object` for every entry found.
    ///
    /// Errors from individual objects are logged and skipped so that a single
    /// corrupt entry does not prevent the server from starting.
    pub async fn init(&self) {
        const GROUP: &str = "rbac.authorization.k8s.io";

        // Cluster-scoped resources.
        for plural in &["clusterroles", "clusterrolebindings"] {
            let prefix = format!("/registry/{GROUP}/{plural}/");
            match self.store.list(&prefix, ListOptions::default()).await {
                Err(e) => tracing::warn!("rbac init: list {prefix} failed: {e}"),
                Ok(resp) => {
                    for obj in resp.items {
                        // Store key: /registry/<group>/<plural>/<name>
                        // apply_object expects: /apis/<group>/v1/<plural>/<name>
                        // Use strip_prefix (strips exactly once) instead of
                        // trim_start_matches (strips all occurrences of the pattern).
                        let name = obj.key.strip_prefix(prefix.as_str()).unwrap_or(&obj.key);
                        let api_key = format!("/apis/{GROUP}/v1/{plural}/{name}");
                        match serde_json::from_slice::<serde_json::Value>(&obj.value) {
                            Ok(val) => self.rbac_index.apply_object(&api_key, &val),
                            Err(e) => tracing::warn!("rbac init: parse error for {}: {e}", obj.key),
                        }
                    }
                }
            }
        }

        // Namespaced resources: /registry/<group>/<plural>/<ns>/<name>
        for plural in &["roles", "rolebindings"] {
            let prefix = format!("/registry/{GROUP}/{plural}/");
            match self.store.list(&prefix, ListOptions::default()).await {
                Err(e) => tracing::warn!("rbac init: list {prefix} failed: {e}"),
                Ok(resp) => {
                    for obj in resp.items {
                        // Store key: /registry/<group>/<plural>/<ns>/<name>
                        // apply_object expects: /apis/<group>/v1/namespaces/<ns>/<plural>/<name>
                        // Use strip_prefix (strips exactly once) instead of
                        // trim_start_matches (strips all occurrences of the pattern).
                        let rest = obj.key.strip_prefix(prefix.as_str()).unwrap_or(&obj.key);
                        // rest = "<ns>/<name>"
                        let api_key = match rest.split_once('/') {
                            Some((ns, name)) => {
                                format!("/apis/{GROUP}/v1/namespaces/{ns}/{plural}/{name}")
                            }
                            None => {
                                tracing::warn!("rbac init: unexpected key format: {}", obj.key);
                                continue;
                            }
                        };
                        match serde_json::from_slice::<serde_json::Value>(&obj.value) {
                            Ok(val) => self.rbac_index.apply_object(&api_key, &val),
                            Err(e) => tracing::warn!("rbac init: parse error for {}: {e}", obj.key),
                        }
                    }
                }
            }
        }

        tracing::info!("rbac init: index populated from store");
    }

    /// Populate the node-authorization graph from the store and keep it current.
    ///
    /// Must be called once at startup before serving requests, mirroring `init()` for the
    /// RBAC index — without this, every scheduled pod that existed before an apiserver
    /// restart is invisible to the Node authorizer until it's next written, so its node's
    /// kubelet would 403 on secrets/configmaps/tokens it legitimately needs. Each synced kind
    /// is listed once here and then watched by a supervised task.
    pub async fn init_node_graph(&self) {
        use crate::node_authz::Synced;
        for kind in Synced::ALL {
            if let Err(e) = crate::node_authz::resync(&*self.store, &self.node_graph, kind).await {
                tracing::warn!("node graph init: {kind:?} list failed: {e}");
            }
            let store = Arc::clone(&self.store);
            let graph = Arc::clone(&self.node_graph);
            tokio::spawn(crate::node_authz::supervise_sync(
                Arc::clone(&graph),
                kind,
                move || crate::node_authz::run_sync(Arc::clone(&store), Arc::clone(&graph), kind),
            ));
        }
        tracing::info!("node graph init: populated from store");
    }

    /// Configured Service IP allocators, primary family first.
    pub fn service_ip_allocators(&self) -> Vec<Arc<ServiceIpAllocator>> {
        self.service_ip_allocator
            .iter()
            .chain(self.secondary_service_ip_allocator.iter())
            .cloned()
            .collect()
    }

    pub fn service_ip_allocator_for(&self, family: IpFamily) -> Option<Arc<ServiceIpAllocator>> {
        self.service_ip_allocators()
            .into_iter()
            .find(|a| a.family() == family)
    }

    /// Families Services may use, primary first. An unconfigured range (allocation
    /// disabled) still accepts IPv4 Services, as it always has.
    pub fn service_ip_families(&self) -> Vec<IpFamily> {
        let fams: Vec<IpFamily> = self
            .service_ip_allocators()
            .iter()
            .map(|a| a.family())
            .collect();
        if fams.is_empty() {
            vec![IpFamily::V4]
        } else {
            fams
        }
    }

    /// Refresh the admission config cache for the given plural resource type.
    ///
    /// Called inline by write/delete handlers in `handlers/resource.rs` immediately after
    /// a successful store write for any admission config resource. Re-lists only the affected
    /// prefix (at most a handful of objects) and atomically swaps the cached `Arc`.
    ///
    /// This is the write-through invalidation that keeps the cache correct: after this returns,
    /// any concurrent read from `admission_cache` sees the updated config set.
    pub async fn refresh_admission_config(&self, plural: &str) {
        let prefix = format!("/registry/admissionregistration.k8s.io/{plural}/");
        let items: Vec<serde_json::Value> =
            match self.store.list(&prefix, ListOptions::default()).await {
                Ok(resp) => resp
                    .items
                    .into_iter()
                    .filter_map(|item| serde_json::from_slice(&item.value).ok())
                    .collect(),
                Err(e) => {
                    tracing::warn!(
                        "admission cache: failed to refresh {plural}: {e}; cache unchanged"
                    );
                    return;
                }
            };
        match plural {
            // Webhook slots cache the already-parsed, flattened WebhookEntry list so the
            // admission hot path never re-parses a config Value per request — see
            // crate::admission::parse_webhook_entries.
            "mutatingwebhookconfigurations" => {
                let entries = crate::admission::parse_webhook_entries(items);
                *self.admission_cache.mutating_webhooks.write().unwrap() = Some(Arc::new(entries));
            }
            "validatingwebhookconfigurations" => {
                let entries = crate::admission::parse_webhook_entries(items);
                *self.admission_cache.validating_webhooks.write().unwrap() =
                    Some(Arc::new(entries));
            }
            "mutatingadmissionpolicies" => {
                *self.admission_cache.mutating_policies.write().unwrap() = Some(Arc::new(items));
            }
            "validatingadmissionpolicies" => {
                *self.admission_cache.validating_policies.write().unwrap() = Some(Arc::new(items));
            }
            "validatingadmissionpolicybindings" => {
                *self
                    .admission_cache
                    .validating_policy_bindings
                    .write()
                    .unwrap() = Some(Arc::new(items));
            }
            "mutatingadmissionpolicybindings" => {
                *self
                    .admission_cache
                    .mutating_policy_bindings
                    .write()
                    .unwrap() = Some(Arc::new(items));
            }
            _ => {
                // Not an admission config type — nothing to refresh.
            }
        }
    }

    /// Populate the admission config cache from objects already persisted in the store.
    ///
    /// Must be called once at startup before serving requests, so the first admission check
    /// does not incur a cache miss and falls back to the store.
    pub async fn init_admission_cache(&self) {
        for plural in &[
            "mutatingwebhookconfigurations",
            "validatingwebhookconfigurations",
            "mutatingadmissionpolicies",
            "validatingadmissionpolicies",
            "validatingadmissionpolicybindings",
            "mutatingadmissionpolicybindings",
        ] {
            self.refresh_admission_config(plural).await;
        }
        tracing::info!("admission cache: initialized from store");
    }

    /// Refresh the `APIService` cache from the store.
    ///
    /// Called inline by write/delete handlers in `handlers/resource.rs` immediately after a
    /// successful store write to an `APIService` object (there is only one plural here, unlike
    /// `refresh_admission_config`'s 5, so no `plural` parameter is needed). Re-lists the whole
    /// (cluster-admin-only, in practice tiny) `apiservices` collection and atomically swaps the
    /// cached `Arc` — the same write-through invalidation `refresh_admission_config` uses.
    pub async fn refresh_apiservice_cache(&self) {
        let prefix = "/registry/apiregistration.k8s.io/apiservices/";
        let items: HashMap<String, serde_json::Value> =
            match self.store.list(prefix, ListOptions::default()).await {
                Ok(resp) => resp
                    .items
                    .into_iter()
                    .filter_map(|item| {
                        let name = item.key.strip_prefix(prefix)?.to_string();
                        let value = serde_json::from_slice(&item.value).ok()?;
                        Some((name, value))
                    })
                    .collect(),
                Err(e) => {
                    tracing::warn!("apiservice cache: failed to refresh: {e}; cache unchanged");
                    return;
                }
            };
        *self.apiservice_cache.apiservices.write().unwrap() = Some(Arc::new(items));
    }

    /// Populate the `APIService` cache from objects already persisted in the store.
    ///
    /// Must be called once at startup before serving requests, so the first
    /// `/apis/{group}/{version}/...` request does not incur a cache miss and fall back to the
    /// store. Mirrors `init_admission_cache`.
    pub async fn init_apiservice_cache(&self) {
        self.refresh_apiservice_cache().await;
        tracing::info!("apiservice cache: initialized from store");
    }

    /// Refresh the FlowSchema/PriorityLevelConfiguration cache from the store.
    ///
    /// Called inline by `handlers/resource.rs` immediately after a successful store write to
    /// either resource — mirrors `refresh_admission_config`'s write-through invalidation.
    /// Objects that fail to parse into `crate::apf`'s typed shapes (e.g. a `spec` missing the
    /// required `priorityLevelConfiguration.name`) are logged and skipped rather than aborting
    /// the whole refresh, so one malformed object cannot blind classification for every other
    /// FlowSchema/PriorityLevelConfiguration.
    pub async fn refresh_flowcontrol_cache(&self) {
        const GROUP: &str = "flowcontrol.apiserver.k8s.io";

        let fs_prefix = format!("/registry/{GROUP}/flowschemas/");
        match self.store.list(&fs_prefix, ListOptions::default()).await {
            Ok(resp) => {
                let items: Vec<crate::apf::FlowSchemaObj> = resp
                    .items
                    .into_iter()
                    .filter_map(|item| {
                        match serde_json::from_slice::<crate::apf::FlowSchemaObj>(&item.value) {
                            Ok(fs) => Some(fs),
                            Err(e) => {
                                tracing::warn!(
                                    "flowcontrol cache: failed to parse FlowSchema {}: {e}",
                                    item.key
                                );
                                None
                            }
                        }
                    })
                    .collect();
                *self.flowcontrol_cache.flow_schemas.write().unwrap() = Some(Arc::new(items));
            }
            Err(e) => {
                tracing::warn!(
                    "flowcontrol cache: failed to refresh flowschemas: {e}; cache unchanged"
                );
            }
        }

        let pl_prefix = format!("/registry/{GROUP}/prioritylevelconfigurations/");
        match self.store.list(&pl_prefix, ListOptions::default()).await {
            Ok(resp) => {
                let items: Vec<crate::apf::PriorityLevelObj> = resp
                    .items
                    .into_iter()
                    .filter_map(|item| {
                        match serde_json::from_slice::<crate::apf::PriorityLevelObj>(&item.value) {
                            Ok(pl) => Some(pl),
                            Err(e) => {
                                tracing::warn!(
                                    "flowcontrol cache: failed to parse PriorityLevelConfiguration {}: {e}",
                                    item.key
                                );
                                None
                            }
                        }
                    })
                    .collect();
                *self.flowcontrol_cache.priority_levels.write().unwrap() = Some(Arc::new(items));
            }
            Err(e) => {
                tracing::warn!(
                    "flowcontrol cache: failed to refresh prioritylevelconfigurations: {e}; cache unchanged"
                );
            }
        }
    }

    /// Populate the FlowSchema/PriorityLevelConfiguration cache from objects already persisted
    /// in the store. Must be called once at startup, after `seed_flowcontrol` has written the
    /// mandatory defaults, so `AuthLayer`'s APF classification has something to match against
    /// from the very first request instead of a cold cache (see `FlowControlCache`'s doc for
    /// why a cold cache means classification is silently skipped, not a store fallback).
    pub async fn init_flowcontrol_cache(&self) {
        self.refresh_flowcontrol_cache().await;
        tracing::info!("flowcontrol cache: initialized from store");
    }

    /// Attempt to allocate an available clusterIP of `family` from the service CIDR.
    ///
    /// Returns `Ok(Some(ip))` on success, `Ok(None)` when allocation is disabled
    /// (no CIDR configured), or `Err` (500, upstream's `ErrFull` text) when the CIDR is
    /// exhausted.
    ///
    /// Probing starts at a random offset and walks forward, so with `n` addresses held it
    /// finishes within `n + reserved + 1` store writes whatever the size of the range;
    /// exhaustion is only reported after every offset was tried, which a large range can
    /// never reach.
    ///
    /// **Reservation rules (matching Kubernetes upstream):**
    /// - offset 0 (network address) — always skipped
    /// - offset 1 (conventionally `.1`) — reserved for the `kubernetes` Service;
    ///   skip unless `is_kubernetes_service` is true
    /// - last IP (IPv4 broadcast) — always skipped
    ///
    /// **Concurrency safety:** uses `store.put(key, b"1", Some(0))` (create-only CAS).
    /// Two concurrent allocations racing for the same IP will have one succeed and one
    /// retry with the next candidate.
    pub async fn allocate_service_ip(
        &self,
        family: IpFamily,
        service_name: &str,
        is_kubernetes_service: bool,
    ) -> Result<Option<IpAddr>, crate::status::StatusError> {
        use crate::status::Status;

        let Some(alloc) = self.service_ip_allocator_for(family) else {
            return Ok(None);
        };
        let last_offset = alloc.last_offset();

        let mut offset = uuid::Uuid::new_v4().as_u128() % alloc.size;
        let mut tried = 0u128;

        loop {
            if tried >= alloc.size {
                return Err(Status::internal_actionable(format!(
                    "failed to allocate a serviceIP for Service {service_name:?}: range is full"
                )));
            }

            // Skip reserved offsets.
            let skip = offset == 0                          // network address
                || (offset == 1 && !is_kubernetes_service) // kubernetes Service reservation
                || offset > last_offset; // IPv4 broadcast

            if !skip {
                let candidate = alloc.ip_at(offset);
                let sentinel_key = format!("{}{}", SERVICE_IP_PREFIX, candidate);
                match self
                    .store
                    .put(
                        &sentinel_key,
                        bytes::Bytes::from_static(b"{\"kind\":\"ServiceIPAllocation\"}"),
                        Some(0), // create-only
                    )
                    .await
                {
                    Ok(_) => return Ok(Some(candidate)),
                    Err(u7s_store::StoreError::AlreadyExists { .. }) => {
                        // IP taken — try next.
                    }
                    Err(e) => {
                        return Err(Status::internal(format!(
                            "service IP allocation error: {e}"
                        )));
                    }
                }
            }

            offset = (offset + 1) % alloc.size;
            tried += 1;
        }
    }

    /// Release a previously allocated clusterIP sentinel.
    ///
    /// Called on Service DELETE. Ignores NotFound (already released or never allocated).
    /// Only releases IPs that look like valid addresses — "None" and empty are skipped.
    pub async fn release_service_ip(&self, cluster_ip: &str) {
        if cluster_ip.is_empty() || cluster_ip == "None" {
            return;
        }
        if self.service_ip_allocator.is_none() {
            return;
        }
        let sentinel_key = format!("{}{}", SERVICE_IP_PREFIX, cluster_ip);
        match self.store.delete(&sentinel_key, None).await {
            Ok(_) => tracing::debug!("released service IP sentinel: {cluster_ip}"),
            Err(u7s_store::StoreError::NotFound { .. }) => {} // already released
            Err(e) => tracing::warn!("failed to release service IP {cluster_ip}: {e}"),
        }
    }
}

fn rk(group: &str, version: &str, plural: &str) -> ResourceKey {
    ResourceKey {
        group: group.to_string(),
        version: version.to_string(),
        plural: plural.to_string(),
    }
}

fn rm(kind: &str, _namespaced: bool, has_status: bool) -> ResourceMeta {
    ResourceMeta {
        kind: kind.to_string(),
        #[cfg(test)]
        namespaced: _namespaced,
        has_status_subresource: has_status,
    }
}

pub(crate) fn build_registry() -> HashMap<ResourceKey, ResourceMeta> {
    let mut m = HashMap::new();

    // core/v1 — cluster-scoped
    m.insert(rk("", "v1", "nodes"), rm("Node", false, true));
    m.insert(
        rk("", "v1", "persistentvolumes"),
        rm("PersistentVolume", false, true),
    );

    // core/v1 — namespaced
    m.insert(rk("", "v1", "services"), rm("Service", true, true));
    m.insert(
        rk("", "v1", "serviceaccounts"),
        rm("ServiceAccount", true, false),
    );
    m.insert(rk("", "v1", "configmaps"), rm("ConfigMap", true, false));
    m.insert(rk("", "v1", "podtemplates"), rm("PodTemplate", true, false));
    m.insert(rk("", "v1", "secrets"), rm("Secret", true, false));
    m.insert(rk("", "v1", "events"), rm("Event", true, false));
    m.insert(rk("", "v1", "endpoints"), rm("Endpoints", true, false));
    m.insert(
        rk("", "v1", "persistentvolumeclaims"),
        rm("PersistentVolumeClaim", true, true),
    );
    m.insert(
        rk("", "v1", "replicationcontrollers"),
        rm("ReplicationController", true, true),
    );
    m.insert(
        rk("", "v1", "resourcequotas"),
        rm("ResourceQuota", true, true),
    );
    m.insert(rk("", "v1", "limitranges"), rm("LimitRange", true, false));

    // apps/v1
    m.insert(rk("apps", "v1", "daemonsets"), rm("DaemonSet", true, true));
    m.insert(
        rk("apps", "v1", "deployments"),
        rm("Deployment", true, true),
    );
    m.insert(
        rk("apps", "v1", "replicasets"),
        rm("ReplicaSet", true, true),
    );
    m.insert(
        rk("apps", "v1", "statefulsets"),
        rm("StatefulSet", true, true),
    );
    m.insert(
        rk("apps", "v1", "controllerrevisions"),
        rm("ControllerRevision", true, false),
    );

    // batch/v1
    m.insert(rk("batch", "v1", "jobs"), rm("Job", true, true));
    m.insert(rk("batch", "v1", "cronjobs"), rm("CronJob", true, true));

    // autoscaling/v1 and autoscaling/v2
    m.insert(
        rk("autoscaling", "v1", "horizontalpodautoscalers"),
        rm("HorizontalPodAutoscaler", true, true),
    );
    m.insert(
        rk("autoscaling", "v2", "horizontalpodautoscalers"),
        rm("HorizontalPodAutoscaler", true, true),
    );

    // rbac.authorization.k8s.io/v1
    m.insert(
        rk("rbac.authorization.k8s.io", "v1", "clusterroles"),
        rm("ClusterRole", false, false),
    );
    m.insert(
        rk("rbac.authorization.k8s.io", "v1", "clusterrolebindings"),
        rm("ClusterRoleBinding", false, false),
    );
    m.insert(
        rk("rbac.authorization.k8s.io", "v1", "roles"),
        rm("Role", true, false),
    );
    m.insert(
        rk("rbac.authorization.k8s.io", "v1", "rolebindings"),
        rm("RoleBinding", true, false),
    );

    // networking.k8s.io/v1
    m.insert(
        rk("networking.k8s.io", "v1", "networkpolicies"),
        rm("NetworkPolicy", true, false),
    );
    m.insert(
        rk("networking.k8s.io", "v1", "ingresses"),
        rm("Ingress", true, true),
    );
    m.insert(
        rk("networking.k8s.io", "v1", "ingressclasses"),
        rm("IngressClass", false, false),
    );
    m.insert(
        rk("networking.k8s.io", "v1", "ipaddresses"),
        rm("IPAddress", false, false),
    );
    m.insert(
        rk("networking.k8s.io", "v1", "servicecidrs"),
        rm("ServiceCIDR", false, true),
    );

    // storagemigration.k8s.io/v1 — cluster-scoped
    m.insert(
        rk("storagemigration.k8s.io", "v1", "storageversionmigrations"),
        rm("StorageVersionMigration", false, true),
    );

    // events.k8s.io/v1
    m.insert(
        rk("events.k8s.io", "v1", "events"),
        rm("Event", true, false),
    );

    // admissionregistration.k8s.io/v1
    m.insert(
        rk(
            "admissionregistration.k8s.io",
            "v1",
            "validatingwebhookconfigurations",
        ),
        rm("ValidatingWebhookConfiguration", false, false),
    );
    m.insert(
        rk(
            "admissionregistration.k8s.io",
            "v1",
            "mutatingwebhookconfigurations",
        ),
        rm("MutatingWebhookConfiguration", false, false),
    );
    m.insert(
        rk(
            "admissionregistration.k8s.io",
            "v1",
            "mutatingadmissionpolicies",
        ),
        rm("MutatingAdmissionPolicy", false, false),
    );
    m.insert(
        rk(
            "admissionregistration.k8s.io",
            "v1",
            "mutatingadmissionpolicybindings",
        ),
        rm("MutatingAdmissionPolicyBinding", false, false),
    );
    m.insert(
        rk(
            "admissionregistration.k8s.io",
            "v1",
            "validatingadmissionpolicies",
        ),
        rm("ValidatingAdmissionPolicy", false, true),
    );
    m.insert(
        rk(
            "admissionregistration.k8s.io",
            "v1",
            "validatingadmissionpolicybindings",
        ),
        rm("ValidatingAdmissionPolicyBinding", false, true),
    );

    // coordination.k8s.io/v1
    m.insert(
        rk("coordination.k8s.io", "v1", "leases"),
        rm("Lease", true, false),
    );

    // coordination.k8s.io/v1alpha2 — namespaced; no /status subresource (upstream types.go
    // declares Spec only — CoordinatedLeaderElection candidates are alpha).
    m.insert(
        rk("coordination.k8s.io", "v1alpha2", "leasecandidates"),
        rm("LeaseCandidate", true, false),
    );

    // discovery.k8s.io/v1
    m.insert(
        rk("discovery.k8s.io", "v1", "endpointslices"),
        rm("EndpointSlice", true, false),
    );

    // policy/v1
    m.insert(
        rk("policy", "v1", "poddisruptionbudgets"),
        rm("PodDisruptionBudget", true, true),
    );

    // storage.k8s.io/v1 — all cluster-scoped
    m.insert(
        rk("storage.k8s.io", "v1", "csinodes"),
        rm("CSINode", false, false),
    );
    m.insert(
        rk("storage.k8s.io", "v1", "csidrivers"),
        rm("CSIDriver", false, false),
    );
    m.insert(
        rk("storage.k8s.io", "v1", "storageclasses"),
        rm("StorageClass", false, false),
    );
    m.insert(
        rk("storage.k8s.io", "v1", "volumeattachments"),
        rm("VolumeAttachment", false, true),
    );
    m.insert(
        rk("storage.k8s.io", "v1", "volumeattributesclasses"),
        rm("VolumeAttributesClass", false, false),
    );
    m.insert(
        rk("storage.k8s.io", "v1", "csistoragecapacities"),
        rm("CSIStorageCapacity", true, false),
    );

    // scheduling.k8s.io/v1 — cluster-scoped
    m.insert(
        rk("scheduling.k8s.io", "v1", "priorityclasses"),
        rm("PriorityClass", false, false),
    );

    // flowcontrol.apiserver.k8s.io/v1 — cluster-scoped, both resources have status subresources
    m.insert(
        rk("flowcontrol.apiserver.k8s.io", "v1", "flowschemas"),
        rm("FlowSchema", false, true),
    );
    m.insert(
        rk(
            "flowcontrol.apiserver.k8s.io",
            "v1",
            "prioritylevelconfigurations",
        ),
        rm("PriorityLevelConfiguration", false, true),
    );

    // node.k8s.io/v1 — cluster-scoped
    // kubelet lists runtimeclasses on startup; serve as empty collection to stop the error loop.
    m.insert(
        rk("node.k8s.io", "v1", "runtimeclasses"),
        rm("RuntimeClass", false, false),
    );

    // certificates.k8s.io/v1 — cluster-scoped
    // has_status=true: spec is immutable after create; status.certificate is written via /status.
    m.insert(
        rk("certificates.k8s.io", "v1", "certificatesigningrequests"),
        rm("CertificateSigningRequest", false, true),
    );

    // certificates.k8s.io ClusterTrustBundle — cluster-scoped; no status field on this type at all
    // (kubelet reads spec.trustBundle directly via the clusterTrustBundle projection).
    m.insert(
        rk("certificates.k8s.io", "v1", "clustertrustbundles"),
        rm("ClusterTrustBundle", false, false),
    );
    // certificates.k8s.io PodCertificateRequest — namespaced; has_status=true: spec is immutable
    // after create, status.certificateChain is written by the signer via /status.
    m.insert(
        rk("certificates.k8s.io", "v1", "podcertificaterequests"),
        rm("PodCertificateRequest", true, true),
    );

    // apiregistration.k8s.io/v1 — cluster-scoped
    // The KCM GC graph builder lists every resource type it discovers. We advertise
    // apiregistration.k8s.io in discovery (STATIC_GROUPS); without a registry entry
    // the GC gets 404 on LIST, the informer never syncs, and WaitForCacheSync times
    // out after 30s — blocking the EndpointSlice mirroring controller informer.
    // Registering apiservices here causes LIST to return 200 OK with an empty list,
    // the informer syncs immediately, and the GC graph builder completes on time.
    m.insert(
        rk("apiregistration.k8s.io", "v1", "apiservices"),
        rm("APIService", false, true),
    );

    // resource.k8s.io/v1 — Dynamic Resource Allocation (DRA), GA since k8s 1.32
    m.insert(
        rk("resource.k8s.io", "v1", "deviceclasses"),
        rm("DeviceClass", false, true),
    );
    m.insert(
        rk("resource.k8s.io", "v1", "devicetaintrules"),
        rm("DeviceTaintRule", false, true),
    );
    m.insert(
        rk("resource.k8s.io", "v1", "resourceclaims"),
        rm("ResourceClaim", true, true),
    );
    m.insert(
        rk("resource.k8s.io", "v1", "resourceclaimtemplates"),
        rm("ResourceClaimTemplate", true, false),
    );
    m.insert(
        rk("resource.k8s.io", "v1", "resourceslices"),
        rm("ResourceSlice", false, false),
    );

    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_is_limited_to_kcm_controller_service_accounts() {
        for sa in KCM_CONTROLLER_SERVICE_ACCOUNTS {
            let u = format!("system:serviceaccount:kube-system:{sa}");
            assert!(
                is_system_priority_username(&u),
                "{u} runs a KCM controller; starving its watches stalls reconciliation"
            );
        }
        assert!(is_system_priority_username(
            "system:kube-controller-manager"
        ));
        for u in [
            "system:serviceaccount:kube-system:coredns",
            "system:serviceaccount:kube-system:metrics-server",
            "system:serviceaccount:default:deployment-controller",
            "system:serviceaccount:kube-system-evil:x",
            "system:serviceaccount:kube-system",
            "kube-system:x",
        ] {
            assert!(!is_system_priority_username(u), "{u} is tenant-mintable");
        }
    }

    #[test]
    fn watch_caps_follow_the_operator_class_table() {
        let sa = "system:serviceaccount:kube-system:deployment-controller";
        assert_eq!(
            client_cap(watch_class("system:kube-controller-manager")),
            1024
        );
        assert_eq!(client_cap(watch_class("system:kube-scheduler")), 64);
        assert_eq!(client_cap(watch_class(sa)), 8);
        assert_eq!(client_cap(watch_class("system:node:n1")), MAX_NODE_WATCHES);
        assert_eq!(client_cap(watch_class("alice")), MAX_WATCHES_PER_CLIENT);
    }

    #[test]
    fn kubelet_can_watch_every_configmap_of_the_emptydir_wrapper_race_spec() {
        // 14 idle watches + 50 per-configmap watches + 4 more for the pods' own
        // kube-root-ca.crt/token objects: a 64 cap left the last mounts 429ed forever and the
        // pods never started.
        let limits = WatchLimitState::new();
        let sem = limits.semaphore_for("system:node:n1");
        let held: Vec<_> = (0..14 + 50 + 4)
            .map(|_| {
                sem.clone()
                    .try_acquire_owned()
                    .expect("kubelet watch rejected below the per-node cap")
            })
            .collect();
        assert_eq!(held.len(), 68);
    }

    #[test]
    fn busy_kubelets_at_their_cap_leave_room_for_another_nodes_baseline() {
        // If the node pool were exhausted by heavy nodes, a fresh node's idle watches would
        // 429 and its kubelet could never sync.
        let limits = WatchLimitState::new();
        let mut held = Vec::new();
        for n in 0..3 {
            let name = format!("system:node:busy{n}");
            let sem = limits.semaphore_for(&name);
            for _ in 0..MAX_NODE_WATCHES {
                let global = limits
                    .try_acquire_global(watch_class(&name))
                    .expect("node pool exhausted early");
                held.push((
                    sem.clone().try_acquire_owned().expect("below node cap"),
                    global,
                ));
            }
            assert!(
                sem.clone().try_acquire_owned().is_err(),
                "a node over its cap must be refused"
            );
        }
        let name = "system:node:fresh";
        let sem = limits.semaphore_for(name);
        for _ in 0..KUBELET_IDLE_WATCHES {
            let global = limits
                .try_acquire_global(watch_class(name))
                .expect("busy nodes starved a fresh node's baseline watches");
            held.push((sem.clone().try_acquire_owned().unwrap(), global));
        }
    }

    #[test]
    fn control_plane_pool_holds_every_identity_at_its_cap() {
        // If the pool were smaller than the sum, the scheduler and SAs at their caps could
        // starve the controller-manager of watches it is entitled to.
        let sum = MAX_KCM_WATCHES
            + MAX_SCHEDULER_WATCHES
            + MAX_CONTROLLER_SA_WATCHES * KCM_CONTROLLER_SERVICE_ACCOUNTS.len();
        assert!(MAX_CONTROL_PLANE_WATCHES_GLOBAL >= sum);
    }

    const RESERVED_LEVELS: [&str; 5] = [
        "exempt",
        "system",
        "leader-election",
        "node-high",
        "workload-high",
    ];

    #[test]
    fn reserved_priority_levels_never_consume_ordinary_pool_permits() {
        let limits = WatchLimitState::with_capacities(1, 1, 1);
        let _tenant = limits.try_acquire_global(WatchClass::Ordinary).unwrap();
        let mut held = Vec::new();
        for level in RESERVED_LEVELS {
            let class =
                watch_class_for("system:serviceaccount:kube-system:kube-proxy", Some(level));
            assert_eq!(class, WatchClass::PriorityLevel, "level {level}");
            held.push(
                limits
                    .try_acquire_global(class)
                    .unwrap_or_else(|| panic!("level {level} starved by a full ordinary pool")),
            );
        }
        assert_eq!(
            limits.global.available_permits(),
            0,
            "only the tenant's own permit may be taken from the ordinary pool"
        );
        assert!(
            limits.try_acquire_global(WatchClass::Ordinary).is_none(),
            "the ordinary pool must stay full"
        );
    }

    #[test]
    fn one_reserved_level_identity_cannot_starve_kube_proxy_and_coredns() {
        let limits = WatchLimitState::default();
        let open = |user: &str| {
            let class = watch_class_for(user, Some("workload-high"));
            let client = limits
                .semaphore_for_class(user, class)
                .try_acquire_owned()
                .ok()?;
            let pool = limits.try_acquire_global(class)?;
            Some((client, pool))
        };
        let runaway = "system:serviceaccount:kube-system:compromised-addon";
        let mut held = Vec::new();
        while let Some(permits) = open(runaway) {
            held.push(permits);
        }
        assert_eq!(
            held.len(),
            MAX_PRIORITY_LEVEL_WATCHES_PER_CLIENT,
            "a reserved-level identity must stop at its own cap, not the pool size"
        );
        for addon in [
            "system:serviceaccount:kube-system:kube-proxy",
            "system:serviceaccount:kube-system:coredns",
        ] {
            for _ in 0..8 {
                held.push(open(addon).unwrap_or_else(|| {
                    panic!("{addon} starved by one runaway reserved-level identity")
                }));
            }
        }
    }

    #[test]
    fn tenant_levels_share_the_ordinary_pool() {
        for level in ["workload-low", "global-default", "catch-all"] {
            assert_eq!(
                watch_class_for("system:serviceaccount:tenant:sa", Some(level)),
                WatchClass::Ordinary,
                "level {level}"
            );
        }
        assert_eq!(
            watch_class_for("system:serviceaccount:kube-system:kube-proxy", None),
            WatchClass::Ordinary,
            "a cold FlowSchema cache must not grant reservations"
        );
    }

    #[test]
    fn username_classes_win_over_the_priority_level() {
        assert_eq!(
            watch_class_for("system:kube-controller-manager", Some("workload-low")),
            WatchClass::Kcm
        );
        assert_eq!(
            watch_class_for("admin", Some("workload-low")),
            WatchClass::Exempt
        );
        assert_eq!(
            watch_class_for("system:node:n1", Some("workload-high")),
            WatchClass::Node
        );
    }

    #[test]
    fn ordinary_watch_pool_is_unchanged() {
        assert_eq!(MAX_WATCHES_GLOBAL, 512);
        assert_eq!(MAX_WATCHES_PER_CLIENT, 256);
        assert_eq!(WatchLimitState::new().global.available_permits(), 512);
    }

    #[test]
    fn exhausting_the_node_pool_leaves_control_plane_and_ordinary_pools_untouched() {
        let limits = WatchLimitState::with_capacities(1, 1, 1);
        let _node = limits
            .try_acquire_global(watch_class("system:node:n1"))
            .unwrap();
        assert!(limits
            .try_acquire_global(watch_class("system:node:n2"))
            .is_none());
        assert!(
            limits
                .try_acquire_global(watch_class("system:kube-controller-manager"))
                .is_some(),
            "kubelets filling the node pool must not starve the controller-manager"
        );
        assert!(limits.try_acquire_global(watch_class("alice")).is_some());
    }

    // Regression test for the other half of the CrConversionCache memory-growth bug (the
    // namespace-cascade eviction gap has its own regression test in handlers/namespaces.rs):
    // even with every eviction call site wired correctly, a cluster whose CRs are converted
    // but never deleted/updated (or whose deletes lag behind churn) had no ceiling at all —
    // the map grew with live-CR-count times served-target-versions forever. Without a
    // capacity bound, this test's per-insert assertion would fail the moment entry_count
    // exceeds the configured cap.
    #[test]
    fn cr_conversion_cache_entry_count_never_exceeds_configured_capacity_under_churn() {
        let cache = CrConversionCache::new_with_capacity(2);
        let v = serde_json::json!({"apiVersion": "example.io/v1"});

        cache.insert(("1".to_string(), "example.io/v1".to_string()), &v);
        cache.insert(("2".to_string(), "example.io/v1".to_string()), &v);
        assert_eq!(
            cache.entry_count(),
            2,
            "cache at capacity must hold both entries"
        );

        for i in 3..1000 {
            cache.insert((i.to_string(), "example.io/v1".to_string()), &v);
            assert!(
                cache.entry_count() <= 2,
                "cache must never grow past its configured capacity, even under sustained \
                 CR-write churn — otherwise the cap is decorative and the unbounded-growth \
                 bug this cache exists to fix is still reachable"
            );
        }

        assert!(
            !cache.contains(&("1".to_string(), "example.io/v1".to_string())),
            "the oldest-inserted key must be the one evicted once capacity is exceeded"
        );
        assert!(
            cache.contains(&("999".to_string(), "example.io/v1".to_string())),
            "the most-recently-inserted key must survive its own insert"
        );
    }

    // A cached "no CRD" must not outlive the CRD's creation (or a version added to it), or
    // every request for the new resource would 404 until restart; and a scan that raced such
    // a write must not record its stale "absent" verdict.
    #[test]
    fn cr_context_cache_absent_entries_are_dropped_by_invalidation_and_refused_when_stale() {
        let cache = CrContextCache::new();
        let key: CrContextCacheKey = ("example.io".into(), "v1".into(), "widgets".into());

        cache.insert_absent_if_current(key.clone(), cache.epoch());
        assert!(cache.is_absent(&key));

        cache.invalidate_absent();
        assert!(!cache.is_absent(&key), "CRD create must clear absent keys");

        cache.insert_absent_if_current(key.clone(), cache.epoch());
        cache.invalidate(&("example.io".into(), "v2".into(), "gadgets".into()));
        assert!(
            !cache.is_absent(&key),
            "a CRD change for any key (e.g. a version added) can resolve an absent one"
        );

        let epoch_before_scan = cache.epoch();
        cache.invalidate_absent();
        cache.insert_absent_if_current(key.clone(), epoch_before_scan);
        assert!(
            !cache.is_absent(&key),
            "an absent verdict from a scan that raced a CRD write is stale"
        );
    }

    // Models find_crd's insert-after-evict race: a store scan captures `epoch()` before
    // reading the store, builds a `CrContext` from what it read, and only inserts afterward.
    // If a concurrent CRD write's `invalidate` lands in that window, the scan's data is
    // already stale and must not win — `insert_if_current` must refuse it, or a
    // replace_crd/patch_crd/delete_crd racing a slow find_crd scan would have its eviction
    // silently undone by the very insert it was supposed to prevent, permanently reinstating
    // a schema the write just replaced (no resourceVersion in this cache's key means nothing
    // would ever evict it again).
    #[test]
    fn cr_context_cache_insert_if_current_refuses_a_stale_insert_after_a_concurrent_evict() {
        let cache = CrContextCache::new();
        let key: CrContextCacheKey = ("example.io".into(), "v1".into(), "widgets".into());

        let epoch_before_scan = cache.epoch();

        // The concurrent writer's evict landing while our "scan" is still in flight — nothing
        // to remove yet (no prior insert), but the epoch bump is what insert_if_current below
        // must observe.
        cache.invalidate(&key);

        let stale_ctx = Arc::new(crate::handlers::cr::CrContext {
            kind: "Widget".to_string(),
            namespaced: true,
            has_status_subresource: false,
            schema: None,
            conversion_webhook_client_config: None,
            selectable_fields: vec![],
            schema_cache_key: ("example.io".to_string(), "v1".to_string(), "1".to_string()),
            storage_version: "v1".to_string(),
            served_versions: Vec::new(),
            scale: None,
            terminating: false,
            printer_columns: vec![],
        });
        let inserted = cache.insert_if_current(key.clone(), stale_ctx, epoch_before_scan);

        assert!(
            !inserted,
            "insert_if_current must refuse an insert whose captured epoch predates a \
             concurrent evict — otherwise the stale pre-write scan wins the race and silently \
             reinstates a CrContext a concurrent CRD write already invalidated"
        );
        assert!(
            cache.get(&key).is_none(),
            "the refused insert must not be visible in the cache"
        );
    }

    // A permanently-orphaned map entry for a deleted namespace isn't just a memory leak:
    // if a namespace of the same name is ever recreated, its quota-admission lock would
    // incorrectly serialize against a semaphore whose only permit some now-irrelevant
    // past holder may still be sitting on. evict() must let a namespace's successor
    // start clean.
    #[tokio::test]
    async fn quota_admission_locks_evict_lets_recreated_namespace_get_a_fresh_lock() {
        let locks = QuotaAdmissionLocks::new();
        let held = locks.lock("ns1").await; // takes the sole permit
        locks.evict("ns1");
        // If evict didn't actually remove the map entry, this would block forever on the
        // still-held old semaphore instead of getting a fresh Semaphore::new(1).
        let _fresh = tokio::time::timeout(std::time::Duration::from_millis(200), locks.lock("ns1"))
            .await
            .expect("evicted namespace must get a fresh, immediately-acquirable lock");
        drop(held);
    }

    // Every distinct client identity that ever opens a watch gets a permanent map entry
    // unless something reclaims it -- a long-uptime control plane serving many distinct
    // ServiceAccounts over its lifetime would otherwise grow this map forever.
    // sweep_idle must remove identities with no watch currently open, but must NOT evict
    // one that still has a live watch (that would let a second concurrent watch bypass
    // the per-client limit entirely, since semaphore_for would hand out a fresh
    // MAX_WATCHES_PER_CLIENT-permit semaphore instead of the shared one the live watch is
    // enforcing against).
    #[test]
    fn watch_limit_sweep_idle_evicts_only_entries_with_no_live_permit() {
        let limiter = WatchLimitState::new();

        // idle-user: acquire then immediately drop a permit, exactly like a watch stream
        // that already closed -- mirrors handlers::watch's real
        // `sem.try_acquire_owned()` usage, where the local `Arc<Semaphore>` from
        // `semaphore_for` is consumed into the permit and nothing else holds it.
        {
            let sem = limiter.semaphore_for("idle-user");
            let permit = sem
                .try_acquire_owned()
                .expect("fresh semaphore has permits");
            drop(permit);
        }

        // active-user: acquire every permit and keep them held, simulating a client
        // currently at its MAX_WATCHES_PER_CLIENT concurrent-watch limit.
        let mut held_permits = Vec::new();
        {
            let sem = limiter.semaphore_for("active-user");
            for _ in 0..MAX_WATCHES_PER_CLIENT {
                held_permits.push(sem.clone().try_acquire_owned().expect("permit available"));
            }
        }

        limiter.sweep_idle();

        // idle-user must have been evicted: semaphore_for now creates a brand new,
        // immediately-acquirable semaphore.
        let idle_after = limiter.semaphore_for("idle-user");
        assert!(
            idle_after.try_acquire_owned().is_ok(),
            "an identity with no live watch permit must be evicted so it gets a fresh \
             semaphore on its next watch -- otherwise every distinct client ever seen \
             accumulates a permanent map entry for the life of the process"
        );

        // active-user must still be fully exhausted -- sweep_idle must not evict (and
        // thereby reset) an identity with live permits.
        let active_after = limiter.semaphore_for("active-user");
        assert!(
            active_after.try_acquire_owned().is_err(),
            "an identity with live watch permits must survive the sweep -- evicting it \
             would hand out a fresh, fully-available semaphore, silently letting a client \
             already at its MAX_WATCHES_PER_CLIENT limit open even more concurrent watches"
        );

        drop(held_permits);
    }

    #[test]
    fn csinodes_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("storage.k8s.io", "v1", "csinodes");
        let meta = registry
            .get(&key)
            .expect("csinodes must be in build_registry");
        assert!(!meta.namespaced, "csinodes is cluster-scoped");
    }

    // Helper: mirrors the cluster-scoped key-to-api-path transformation used in init().
    fn cluster_key_to_api_path(group: &str, plural: &str, store_key: &str) -> String {
        let prefix = format!("/registry/{group}/{plural}/");
        let name = store_key.strip_prefix(prefix.as_str()).unwrap_or(store_key);
        format!("/apis/{group}/v1/{plural}/{name}")
    }

    // Helper: mirrors the namespaced key-to-api-path transformation used in init().
    fn namespaced_key_to_api_path(group: &str, plural: &str, store_key: &str) -> Option<String> {
        let prefix = format!("/registry/{group}/{plural}/");
        let rest = store_key.strip_prefix(prefix.as_str()).unwrap_or(store_key);
        rest.split_once('/')
            .map(|(ns, name)| format!("/apis/{group}/v1/namespaces/{ns}/{plural}/{name}"))
    }

    const GROUP: &str = "rbac.authorization.k8s.io";

    #[test]
    fn clusterrolebinding_store_key_parses_to_correct_name() {
        // A store key /registry/<group>/clusterrolebindings/system:node must produce
        // an api path ending in /clusterrolebindings/system:node so the RBAC index
        // receives the right key when AppState::init() populates it at startup.
        let store_key = format!("/registry/{GROUP}/clusterrolebindings/system:node");
        let api_path = cluster_key_to_api_path(GROUP, "clusterrolebindings", &store_key);
        assert_eq!(
            api_path,
            format!("/apis/{GROUP}/v1/clusterrolebindings/system:node"),
            "clusterrolebinding store key must map to correct api path"
        );
    }

    #[test]
    fn rolebinding_store_key_parses_to_correct_namespace_and_name() {
        // A store key /registry/<group>/rolebindings/<ns>/<name> must produce an api
        // path of /apis/<group>/v1/namespaces/<ns>/rolebindings/<name> so namespaced
        // RBAC policies are indexed under the right key at startup.
        let store_key = format!("/registry/{GROUP}/rolebindings/kube-system/my-binding");
        let api_path = namespaced_key_to_api_path(GROUP, "rolebindings", &store_key)
            .expect("valid namespaced key must produce Some");
        assert_eq!(
            api_path,
            format!("/apis/{GROUP}/v1/namespaces/kube-system/rolebindings/my-binding"),
            "rolebinding store key must map to correct namespaced api path"
        );
    }

    #[test]
    fn strip_prefix_strips_exactly_once_not_repeatedly() {
        // trim_start_matches would strip all leading occurrences of the pattern; strip_prefix
        // strips exactly one. This test encodes why we use strip_prefix: a name that begins
        // with the same characters as the suffix of the prefix must not be double-stripped.
        let group = "rbac.authorization.k8s.io";
        let plural = "clusterroles";
        let prefix = format!("/registry/{group}/{plural}/");
        let doubled = format!("{prefix}{prefix}");
        let name = doubled.strip_prefix(prefix.as_str()).unwrap_or(&doubled);
        assert_eq!(
            name,
            prefix.as_str(),
            "strip_prefix must strip exactly one prefix occurrence, not recursively"
        );
    }

    /// IngressClass is a cluster-scoped resource in networking.k8s.io/v1. Without this entry
    /// GET/LIST/WATCH on /apis/networking.k8s.io/v1/ingressclasses falls through to the CR
    /// handler which returns 404 (no CRD installed), breaking ingress controller discovery.
    #[test]
    fn ingressclass_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("networking.k8s.io", "v1", "ingressclasses");
        let meta = registry
            .get(&key)
            .expect("ingressclasses must be in build_registry");
        assert!(!meta.namespaced, "IngressClass is cluster-scoped");
        assert!(
            !meta.has_status_subresource,
            "IngressClass has no status subresource"
        );
        assert_eq!(meta.kind, "IngressClass");
    }

    /// LeaseCandidate (coordination.k8s.io/v1alpha2) must be registered so CoordinatedLeaderElection
    /// clients (client-go's typed clientset, used by the e2e CLE specs) can create/list/watch
    /// candidate objects. Without this entry, `kubectl apply`/client-go writes to this GVK 404
    /// via the CR-handler fallback (no CRD installed) instead of being served as a built-in type.
    #[test]
    fn leasecandidate_registered_as_namespaced_with_no_status_subresource() {
        let registry = build_registry();
        let key = rk("coordination.k8s.io", "v1alpha2", "leasecandidates");
        let meta = registry
            .get(&key)
            .expect("leasecandidates must be in build_registry");
        assert!(meta.namespaced, "LeaseCandidate is namespaced");
        assert!(
            !meta.has_status_subresource,
            "LeaseCandidate has no status field at all upstream (spec-only type)"
        );
        assert_eq!(meta.kind, "LeaseCandidate");
    }

    /// kubelet lists node.k8s.io/v1/runtimeclasses on startup. Without this entry the
    /// generic handler falls through to the CR handler which returns 404 (no CRD installed),
    /// causing a tight error loop and log spam every few seconds.
    #[test]
    fn runtimeclasses_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("node.k8s.io", "v1", "runtimeclasses");
        let meta = registry
            .get(&key)
            .expect("runtimeclasses must be in build_registry");
        assert!(!meta.namespaced, "runtimeclasses is cluster-scoped");
        assert_eq!(meta.kind, "RuntimeClass");
    }

    /// EndpointSlice must be registered in discovery.k8s.io/v1. Without this entry the
    /// generic handler falls through to the CR handler (no CRD installed) and returns 404.
    /// KCM's endpointslice-controller lists this resource at startup; 404 causes it to
    /// enter exponential back-off and log "failed to list *v1.EndpointSlice" every ~45 s.
    #[test]
    fn endpointslice_registered_in_discovery_v1() {
        let registry = build_registry();
        let key = rk("discovery.k8s.io", "v1", "endpointslices");
        let meta = registry
            .get(&key)
            .expect("endpointslices must be in build_registry");
        assert!(meta.namespaced, "EndpointSlice is namespaced");
        assert!(
            !meta.has_status_subresource,
            "EndpointSlice has no status subresource"
        );
        assert_eq!(meta.kind, "EndpointSlice");
    }

    /// DaemonSet must be in apps/v1. Without this, POST/GET/LIST on
    /// /apis/apps/v1/namespaces/{ns}/daemonsets falls through to the CR handler,
    /// returning 404. System DaemonSets (CNI, kube-proxy) break silently.
    #[test]
    fn daemonset_registered_in_apps_v1() {
        let registry = build_registry();
        let key = rk("apps", "v1", "daemonsets");
        let meta = registry
            .get(&key)
            .expect("daemonsets must be in build_registry");
        assert!(meta.namespaced, "DaemonSet is namespaced");
        assert!(
            meta.has_status_subresource,
            "DaemonSet has a status subresource"
        );
        assert_eq!(meta.kind, "DaemonSet");
    }

    /// Job and CronJob must be registered in batch/v1. Without these entries,
    /// requests to /apis/batch/v1/namespaces/{ns}/jobs fall through to the CR handler
    /// which returns 404, making `kubectl get jobs` fail.
    #[test]
    fn job_and_cronjob_registered_in_batch_v1() {
        let registry = build_registry();

        let job_key = rk("batch", "v1", "jobs");
        let job_meta = registry
            .get(&job_key)
            .expect("jobs must be in build_registry");
        assert!(job_meta.namespaced, "Job is namespaced");
        assert!(
            job_meta.has_status_subresource,
            "Job has a status subresource"
        );
        assert_eq!(job_meta.kind, "Job");

        let cj_key = rk("batch", "v1", "cronjobs");
        let cj_meta = registry
            .get(&cj_key)
            .expect("cronjobs must be in build_registry");
        assert!(cj_meta.namespaced, "CronJob is namespaced");
        assert_eq!(cj_meta.kind, "CronJob");
    }

    /// HorizontalPodAutoscaler must be registered in both autoscaling/v1 and autoscaling/v2.
    /// HPA controllers negotiate the version to use; if v2 is missing they may fall back to
    /// v1, but both must be served to avoid 404 during version discovery.
    #[test]
    fn hpa_registered_in_autoscaling_v1_and_v2() {
        let registry = build_registry();

        let v1_key = rk("autoscaling", "v1", "horizontalpodautoscalers");
        let v1_meta = registry
            .get(&v1_key)
            .expect("horizontalpodautoscalers must be in autoscaling/v1");
        assert!(v1_meta.namespaced, "HPA is namespaced");
        assert_eq!(v1_meta.kind, "HorizontalPodAutoscaler");

        let v2_key = rk("autoscaling", "v2", "horizontalpodautoscalers");
        let v2_meta = registry
            .get(&v2_key)
            .expect("horizontalpodautoscalers must be in autoscaling/v2");
        assert!(v2_meta.namespaced, "HPA is namespaced");
        assert_eq!(v2_meta.kind, "HorizontalPodAutoscaler");
    }

    /// Endpoints, PVC, and PV must be in the core/v1 registry. Without them,
    /// requests fall through to the CR handler (no CRD) and return 404.
    /// kube-proxy watches Endpoints; controllers watch PVCs and PVs.
    #[test]
    fn core_v1_storage_and_network_resources_registered() {
        let registry = build_registry();

        let ep_key = rk("", "v1", "endpoints");
        let ep_meta = registry
            .get(&ep_key)
            .expect("endpoints must be in build_registry");
        assert!(ep_meta.namespaced, "Endpoints is namespaced");
        assert_eq!(ep_meta.kind, "Endpoints");

        let pvc_key = rk("", "v1", "persistentvolumeclaims");
        let pvc_meta = registry
            .get(&pvc_key)
            .expect("persistentvolumeclaims must be in build_registry");
        assert!(pvc_meta.namespaced, "PVC is namespaced");
        assert!(
            pvc_meta.has_status_subresource,
            "PVC has a status subresource"
        );
        assert_eq!(pvc_meta.kind, "PersistentVolumeClaim");

        let pv_key = rk("", "v1", "persistentvolumes");
        let pv_meta = registry
            .get(&pv_key)
            .expect("persistentvolumes must be in build_registry");
        assert!(!pv_meta.namespaced, "PV is cluster-scoped");
        assert!(
            pv_meta.has_status_subresource,
            "PV has a status subresource"
        );
        assert_eq!(pv_meta.kind, "PersistentVolume");

        let rc_key = rk("", "v1", "replicationcontrollers");
        let rc_meta = registry
            .get(&rc_key)
            .expect("replicationcontrollers must be in build_registry");
        assert!(rc_meta.namespaced, "ReplicationController is namespaced");
        assert_eq!(rc_meta.kind, "ReplicationController");
    }

    // ---------------------------------------------------------------------------
    // Regression tests: webhook client CA pinning
    //
    // These tests verify that build_webhook_client correctly constructs a pinned
    // reqwest::Client. The security property under test: a user with webhook RBAC
    // must not be able to route admission traffic to an arbitrary HTTPS server
    // (SSRF/exfiltration). The fix is `.tls_built_in_root_certs(false)` + cluster CA.
    // ---------------------------------------------------------------------------

    /// build_webhook_client succeeds when given valid DER-encoded CA bytes.
    ///
    /// This is the happy-path construction test. If it fails, the apiserver cannot
    /// start at all (new_with_config panics). The security property: the CA must be
    /// parseable so CA-pinning is actually applied.
    #[test]
    fn build_webhook_client_succeeds_with_valid_ca_der() {
        // Use rcgen to produce a self-signed DER cert that mimics the cluster CA.
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("generate self-signed cert");
        let ca_der = cert.cert.der().to_vec();

        // Must succeed — if CA DER is valid, client construction returns Ok.
        let _client = AppState::<SqliteStore>::build_webhook_client(
            Some(std::slice::from_ref(&ca_der)),
            None,
        )
        .expect("valid CA DER must produce Ok client");
    }

    /// build_webhook_client succeeds with no CA and no identity (test path).
    ///
    /// The cfg(test) AppState::new() constructor passes None for both. Verifying
    /// that None+None produces a working client ensures test helpers keep compiling
    /// after the security fix is applied.
    #[test]
    fn build_webhook_client_succeeds_with_no_ca_no_identity() {
        let _client = AppState::<SqliteStore>::build_webhook_client(None, None)
            .expect("no-CA no-identity must produce Ok client");
    }

    /// The shared webhook client is the fallback for every webhook call; following a 307
    /// would re-POST the AdmissionReview to a host validate_webhook_url never vetted.
    #[tokio::test]
    async fn build_webhook_client_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(
                            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/x\r\n\
                              Content-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        let client = AppState::<SqliteStore>::build_webhook_client(None, None).unwrap();
        let resp = client
            .post(format!("http://{addr}/"))
            .body("x")
            .send()
            .await
            .expect("a 307 must surface as a response, not a followed redirect error");
        assert_eq!(resp.status(), 307);
    }

    /// build_webhook_client succeeds with a konnectivity proxy addr configured.
    ///
    /// When the apiserver runs on the Mac host and webhook pods run inside a Lima VM,
    /// the Mac cannot reach pod IPs directly. The proxy routes webhook HTTPS CONNECT
    /// tunnels through konnectivity-server so 10.85.0.x pod IPs become reachable.
    /// If this panics, all webhook calls fail when the proxy is configured.
    #[test]
    fn build_webhook_client_succeeds_with_konnectivity_proxy_addr() {
        let _client = AppState::<SqliteStore>::build_webhook_client(None, Some("127.0.0.1:8135"))
            .expect("konnectivity proxy must produce Ok client");
    }

    /// build_webhook_client returns Err when given invalid CA DER bytes.
    ///
    /// Security regression test: before the fix, a corrupt or replaced
    /// ca.crt caused Certificate::from_der to fail silently, and the webhook client
    /// fell back to the system/Mozilla CA trust store. That allowed an attacker with
    /// webhook RBAC to register a webhook pointing to any system-trusted HTTPS server
    /// and receive full object bodies (SSRF/exfiltration). After the fix, bad DER
    /// produces Err and the apiserver refuses to start rather than degrading security.
    #[test]
    fn build_webhook_client_fails_with_invalid_ca_der() {
        // Garbage bytes are not valid DER — Certificate::from_der must return Err.
        let bad_der: &[u8] = b"this is not valid DER";
        let result = AppState::<SqliteStore>::build_webhook_client(Some(&[bad_der.to_vec()]), None);
        assert!(
            result.is_err(),
            "invalid CA DER must cause Err so the server fails at startup \
             rather than falling back to the system trust store"
        );
    }

    /// The shared webhook client carries every admission and CRD-conversion call that is not
    /// given a per-webhook CA; one that fell back to classical key exchange would expose
    /// object bodies to harvest-now-decrypt-later.
    #[tokio::test]
    async fn build_webhook_client_negotiates_x25519mlkem768() {
        crate::tls::install_pq_provider().unwrap();
        let server = crate::test_tls::pq_only_server("localhost").await;
        let client = AppState::<SqliteStore>::build_webhook_client(
            Some(std::slice::from_ref(&server.cert_der)),
            None,
        )
        .unwrap();
        crate::test_tls::assert_pq_request(
            "apiserver -> webhook (shared client)",
            &client,
            &format!("https://localhost:{}/", server.port),
            &server,
        )
        .await;
    }

    /// Kubelet log and node-proxy calls use this client; a classical-only handshake would
    /// expose the kubelet client certificate exchange and streamed logs.
    #[tokio::test]
    async fn build_kubelet_client_negotiates_x25519mlkem768() {
        crate::tls::install_pq_provider().unwrap();
        let server = crate::test_tls::pq_only_server("localhost").await;
        let client = AppState::<SqliteStore>::build_kubelet_client(
            Some(std::slice::from_ref(&server.cert_der)),
            Some(format!("{}{}", server.cert_pem, server.key_pem).as_bytes()),
        )
        .unwrap();
        crate::test_tls::assert_pq_request(
            "apiserver -> kubelet (shared client)",
            &client,
            &format!("https://localhost:{}/", server.port),
            &server,
        )
        .await;
    }

    // ---------------------------------------------------------------------------
    // ServiceIpAllocator unit tests
    // ---------------------------------------------------------------------------

    fn make_state_with_cidr(cidr: &str) -> AppState<SqliteStore> {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let alloc = ServiceIpAllocator::from_cidr(cidr).expect("valid CIDR");
        AppState::new_with_config(AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: None,
            service_ip_allocator: Some(alloc),
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        })
    }

    /// Two successive allocations must return different IPs.
    ///
    /// This is the fundamental correctness requirement: if two services got the same
    /// clusterIP, traffic would be mis-routed and DNS would return ambiguous results.
    #[tokio::test]
    async fn two_allocations_return_different_ips() {
        // Use a /29 (8 IPs: .0 network, .1 reserved, .2-.6 usable, .7 broadcast)
        let state = make_state_with_cidr("10.0.0.0/29");
        let ip1 = state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("allocation must not error")
            .expect("allocation must return Some");
        let ip2 = state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("allocation must not error")
            .expect("allocation must return Some");
        assert_ne!(
            ip1, ip2,
            "two allocations must return different IPs — duplicate clusterIPs mis-route traffic"
        );
    }

    /// After releasing an IP, a subsequent allocation may re-use it.
    ///
    /// Without release, the CIDR would fill up after O(size) service creates/deletes.
    #[tokio::test]
    async fn released_ip_can_be_reallocated() {
        // /30: 4 IPs — .0 network, .1 reserved, .2 only usable, .3 broadcast
        let state = make_state_with_cidr("10.0.0.0/30");
        let ip = state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("first allocation must succeed")
            .expect("must return Some");
        // Release it.
        state.release_service_ip(&ip.to_string()).await;
        // Must be re-allocatable (only one usable IP in /30).
        let ip2 = state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("second allocation must succeed")
            .expect("must return Some");
        assert_eq!(
            ip, ip2,
            "the only usable IP in a /30 must be re-usable after release"
        );
    }

    /// Exhausted CIDR must return an error, not hang or panic.
    ///
    /// Controllers must receive a clear error (503) rather than an infinite loop
    /// when no IPs remain. A /30 has only one usable IP (skipping .0, .1, .3).
    #[tokio::test]
    async fn exhausted_cidr_returns_error() {
        // /30: 4 IPs — .0 network, .1 reserved, .2 only usable, .3 broadcast
        let state = make_state_with_cidr("10.0.0.0/30");
        // Allocate the only usable IP.
        state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("first allocation must succeed");
        // Second allocation must fail.
        let result = state.allocate_service_ip(IpFamily::V4, "svc", false).await;
        let err = result.expect_err("exhausted CIDR must return Err, not loop forever");
        assert_eq!(
            err.0,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "upstream answers a full range with 500 InternalError; clients retry on it"
        );
        assert_eq!(
            err.1.message,
            "Internal error occurred: failed to allocate a serviceIP for Service \"svc\": range is full"
        );
        let details = err
            .1
            .details
            .as_ref()
            .expect("upstream NewInternalError sets details");
        assert_eq!(
            details["causes"],
            serde_json::json!([{"message": "failed to allocate a serviceIP for Service \"svc\": range is full"}]),
            "upstream NewInternalError carries one cause with only the message (no type/field)"
        );
    }

    /// Offset 1 (.1) is skipped for normal services but used for the kubernetes Service.
    ///
    /// The `kubernetes` Service in `default` namespace conventionally gets the first
    /// IP in the range (offset 1 = .1 for 10.x.x.0/y CIDRs). Without this reservation,
    /// a regular service created before `kubernetes` would steal .1, breaking in-cluster
    /// DNS resolution (kubernetes.default.svc.cluster.local → .1).
    #[tokio::test]
    async fn dot_one_reserved_for_kubernetes_service() {
        // /29: .0 network, .1 reserved-for-kubernetes, .2-.6 normal, .7 broadcast
        let state = make_state_with_cidr("10.0.0.0/29");

        // Normal service must NOT get .1.
        let ip = state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("allocation must succeed")
            .expect("must return Some");
        assert_ne!(
            ip,
            "10.0.0.1".parse::<Ipv4Addr>().unwrap(),
            "normal service must not receive the reserved .1 address"
        );

        // kubernetes service explicitly IS allowed to get .1.
        // Reset the state so .1 is free.
        // Only .1-.6 are allocatable and a /29 holds six: the kubernetes Service must be
        // able to reach .1, which no other Service may take.
        let state2 = make_state_with_cidr("10.0.0.0/29");
        let mut got = HashSet::new();
        for _ in 0..5 {
            got.insert(
                state2
                    .allocate_service_ip(IpFamily::V4, "svc", false)
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert!(!got.contains(&"10.0.0.1".parse().unwrap()));
        let k8s_ip = state2
            .allocate_service_ip(IpFamily::V4, "kubernetes", true)
            .await
            .expect("the kubernetes Service must still get the reserved address")
            .expect("must return Some");
        assert_eq!(k8s_ip, "10.0.0.1".parse::<Ipv4Addr>().unwrap());
    }

    /// Offset .10 (kube-dns) must never be handed to an ordinary dynamic Service.
    ///
    /// kube-dns's Service gets its fixed clusterIP written directly to the store,
    /// bypassing `allocate_service_ip`. If `seed_services` didn't also write the
    /// allocator's own sentinel key for that IP, the allocator would eventually hand it
    /// out: kube-proxy ends up programming two Services onto one VIP and cluster DNS
    /// breaks unpredictably. A /28 makes that certain: filling every free host must
    /// skip .10.
    #[tokio::test]
    async fn dot_ten_reserved_for_kube_dns() {
        let store = SqliteStore::new(":memory:").expect("in-memory store");
        crate::seed_services(&store, "192.168.5.2", 6443, "10.96.0.0/28", None)
            .await
            .expect("seed_services must not fail");

        let alloc = ServiceIpAllocator::from_cidr("10.96.0.0/28").expect("valid CIDR");
        let state = AppState::new_with_config(AppStateConfig {
            store: Arc::new(store),
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: None,
            service_ip_allocator: Some(alloc),
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let kube_dns_ip: Ipv4Addr = "10.96.0.10".parse().unwrap();

        // Hosts .1-.14; .1 (kubernetes) and .10 (kube-dns) are held: 12 remain.
        for _ in 0..12 {
            let ip = state
                .allocate_service_ip(IpFamily::V4, "svc", false)
                .await
                .expect("allocation must succeed")
                .expect("must return Some");
            assert_ne!(
                ip, kube_dns_ip,
                "kube-dns's fixed clusterIP must never be handed to a dynamic Service"
            );
        }
    }

    /// `ServiceIpAllocator::from_cidr` must reject invalid inputs.
    #[test]
    fn from_cidr_rejects_invalid_input() {
        assert!(
            ServiceIpAllocator::from_cidr("not-a-cidr").is_err(),
            "from_cidr must reject input with no slash"
        );
        assert!(
            ServiceIpAllocator::from_cidr("10.0.0.0/31").is_err(),
            "from_cidr must reject prefix > 30 (no usable host IPs)"
        );
        assert!(
            ServiceIpAllocator::from_cidr("999.0.0.0/24").is_err(),
            "from_cidr must reject invalid IP address"
        );
    }

    /// Upstream `ipallocator.NewIPAllocator` rejects IPv6 prefixes shorter than /64; without
    /// that bound `::/0` computed `1u128 << 128` (panic in debug, size 1 in release). Every
    /// prefix of either family must return Ok or Err, never panic.
    #[test]
    fn from_cidr_rejects_short_ipv6_prefixes_and_never_panics() {
        for p in 0..64 {
            let err = ServiceIpAllocator::from_cidr(&format!("::/{p}"))
                .err()
                .unwrap_or_else(|| panic!("::/{p} must be rejected"));
            assert_eq!(
                err,
                format!("shortest allowed prefix length for service CIDR is 64, got {p}")
            );
        }
        for p in 64..=126 {
            assert!(
                ServiceIpAllocator::from_cidr(&format!("fd00::/{p}")).is_ok(),
                "/{p}"
            );
        }
        for p in 127..=128 {
            assert!(
                ServiceIpAllocator::from_cidr(&format!("fd00::/{p}")).is_err(),
                "/{p}"
            );
        }
        let v4_zero = ServiceIpAllocator::from_cidr("0.0.0.0/0").unwrap();
        assert_eq!((v4_zero.size, v4_zero.prefix_len()), (1 << 32, 0));
        for p in 0..=30 {
            assert!(
                ServiceIpAllocator::from_cidr(&format!("10.0.0.0/{p}")).is_ok(),
                "/{p}"
            );
        }
        for p in 31..=32 {
            assert!(
                ServiceIpAllocator::from_cidr(&format!("10.0.0.0/{p}")).is_err(),
                "/{p}"
            );
        }
        assert!(
            parse_service_cluster_ip_ranges("10.96.0.0/12,::/0").is_err(),
            "a short secondary range must fail startup parsing too"
        );
    }

    /// Upstream 1.37 enforces no range-size bound (MultiCIDRServiceAllocator is GA), so a
    /// /8 IPv4 or /64 IPv6 range must work. Allocation state is one store row per held IP:
    /// 200 allocations leave exactly 200 rows, so memory and time never scale with the
    /// range, and every address lies inside its range.
    #[tokio::test]
    async fn huge_ranges_allocate_in_time_proportional_to_held_addresses() {
        let st = make_dual_state("10.0.0.0/8", "fd00:1:2:3::/64");
        let started = std::time::Instant::now();
        let mut held = HashSet::new();
        for _ in 0..100 {
            for family in [IpFamily::V4, IpFamily::V6] {
                let ip = st
                    .allocate_service_ip(family, "svc", false)
                    .await
                    .unwrap()
                    .unwrap();
                let alloc = st.service_ip_allocator_for(family).unwrap();
                assert!(alloc.contains_host(&ip), "{ip} escaped its range");
                assert!(held.insert(ip), "{ip} was handed out twice");
            }
        }
        let rows = st
            .store
            .list(SERVICE_IP_PREFIX, ListOptions::default())
            .await
            .unwrap()
            .items
            .len();
        assert_eq!(rows, 200, "state must be one row per held address");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "allocation walked the range instead of probing: {:?}",
            started.elapsed()
        );
    }

    /// Operators with a /8 or /64 service range (valid upstream) must be able to start.
    #[test]
    fn from_cidr_accepts_ranges_of_any_size_the_family_can_hold() {
        let v4 = ServiceIpAllocator::from_cidr("10.0.0.0/8").unwrap();
        assert_eq!((v4.size, v4.prefix_len()), (1 << 24, 8));
        let v6 = ServiceIpAllocator::from_cidr("fd00::/64").unwrap();
        assert_eq!((v6.size, v6.prefix_len()), (1 << 64, 64));
    }

    /// `--service-cluster-ip-range` takes one CIDR or two of different families, the
    /// first being the primary; the upstream error texts must be preserved so operators
    /// recognise them.
    #[test]
    fn parse_ranges_accepts_one_or_two_families_and_rejects_the_rest() {
        let (p, s) = parse_service_cluster_ip_ranges("10.96.0.0/12").unwrap();
        assert_eq!((p.family(), s.is_none()), (IpFamily::V4, true));
        let (p, s) = parse_service_cluster_ip_ranges("fd00:96::/108,10.96.0.0/12").unwrap();
        assert_eq!(
            (p.family(), s.unwrap().family()),
            (IpFamily::V6, IpFamily::V4),
            "order defines the primary family"
        );
        assert_eq!(
            parse_service_cluster_ip_ranges("10.96.0.0/12,10.97.0.0/16").err().unwrap(),
            "--service-cluster-ip-range[0] and --service-cluster-ip-range[1] must be of different IP family"
        );
        assert_eq!(
            parse_service_cluster_ip_ranges("10.96.0.0/12,fd00::/108,fd01::/108")
                .err()
                .unwrap(),
            "--service-cluster-ip-range must not contain more than two entries"
        );
        assert!(parse_service_cluster_ip_ranges("10.96.0.0/12,fd00::/64").is_ok());
    }

    /// IPv4 reserves its broadcast address, IPv6 has none and its all-ones address is
    /// allocatable (upstream `ipallocator.NewIPAllocator`); both reserve the network address.
    #[test]
    fn host_range_reserves_network_and_only_v4_broadcast() {
        let v4 = ServiceIpAllocator::from_cidr("10.0.0.0/29").unwrap();
        let v6 = ServiceIpAllocator::from_cidr("fd00::/125").unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(!v4.contains_host(&ip("10.0.0.0")) && v4.contains_host(&ip("10.0.0.6")));
        assert!(
            !v4.contains_host(&ip("10.0.0.7")),
            "IPv4 broadcast is not a host"
        );
        assert!(!v6.contains_host(&ip("fd00::")) && v6.contains_host(&ip("fd00::7")));
        assert!(!v6.contains_host(&ip("fd00::8")) && !v6.contains_host(&ip("10.0.0.3")));
    }

    fn make_dual_state(v4: &str, v6: &str) -> AppState<SqliteStore> {
        let mut st = make_state_with_cidr(v4);
        st.secondary_service_ip_allocator = Some(Arc::new(
            ServiceIpAllocator::from_cidr(v6).expect("valid CIDR"),
        ));
        st
    }

    /// Exhausting one family must fail only that family: a dual-stack cluster whose IPv6
    /// pool is full still has to serve IPv4 Services.
    #[tokio::test]
    async fn exhausting_one_family_does_not_touch_the_other() {
        // fd00::/126 holds ::1 (kubernetes) .. ::3; ::1 is reserved, leaving two.
        let st = make_dual_state("10.0.0.0/24", "fd00::/126");
        let mut got = HashSet::new();
        for _ in 0..2 {
            let ip = st
                .allocate_service_ip(IpFamily::V6, "svc", false)
                .await
                .unwrap()
                .unwrap();
            got.insert(ip.to_string());
        }
        assert_eq!(
            got,
            HashSet::from(["fd00::2".to_string(), "fd00::3".to_string()]),
            "IPv6 all-ones address is allocatable"
        );
        let err = st
            .allocate_service_ip(IpFamily::V6, "svc", false)
            .await
            .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let v4 = st
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .unwrap()
            .unwrap();
        assert!(st
            .service_ip_allocator_for(IpFamily::V4)
            .unwrap()
            .contains_host(&v4));
    }

    /// Held addresses live only in the store, so a restarted apiserver must never re-issue
    /// them, and an IPv4 sentinel must not occupy an IPv6 slot.
    #[tokio::test]
    async fn addresses_held_in_the_store_survive_restart_per_family() {
        let st = make_dual_state("10.0.0.0/29", "fd00::/126");
        for key in ["fd00::2", "10.0.0.3"] {
            st.store
                .put(
                    &format!("{SERVICE_IP_PREFIX}{key}"),
                    bytes::Bytes::from_static(b"{}"),
                    Some(0),
                )
                .await
                .unwrap();
        }
        let v6 = st
            .allocate_service_ip(IpFamily::V6, "svc", false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v6.to_string(), "fd00::3", "::2 is held, ::1 is reserved");
        assert!(st
            .allocate_service_ip(IpFamily::V6, "svc", false)
            .await
            .is_err());
        let mut v4 = HashSet::new();
        for _ in 0..4 {
            v4.insert(
                st.allocate_service_ip(IpFamily::V4, "svc", false)
                    .await
                    .unwrap()
                    .unwrap()
                    .to_string(),
            );
        }
        assert_eq!(
            v4,
            ["10.0.0.2", "10.0.0.4", "10.0.0.5", "10.0.0.6"]
                .map(String::from)
                .into()
        );
    }

    /// `nth_host` must derive the kubernetes and kube-dns bootstrap ClusterIPs from
    /// whatever `--service-cluster-ip-range` is configured, not just the default
    /// 10.96.0.0/12 — an operator running a non-default range (e.g. 172.20.0.0/16)
    /// still needs both bootstrap Services to land inside their configured range.
    #[test]
    fn nth_host_derives_bootstrap_ips_for_default_and_custom_ranges() {
        let default_alloc = ServiceIpAllocator::from_cidr("10.96.0.0/12").unwrap();
        assert_eq!(
            default_alloc.nth_host(1).unwrap(),
            "10.96.0.1".parse::<Ipv4Addr>().unwrap(),
            "first host of the default range must remain 10.96.0.1 — every conformance \
             fixture and kubeconfig in this repo assumes the kubernetes Service is there"
        );
        assert_eq!(
            default_alloc.nth_host(10).unwrap(),
            "10.96.0.10".parse::<Ipv4Addr>().unwrap(),
            "tenth host of the default range must remain 10.96.0.10 — kubelet hardcodes \
             this as the in-pod nameserver"
        );

        let custom_alloc = ServiceIpAllocator::from_cidr("172.20.0.0/16").unwrap();
        assert_eq!(
            custom_alloc.nth_host(1).unwrap(),
            "172.20.0.1".parse::<Ipv4Addr>().unwrap(),
            "first host of a non-default range must derive from that range, not fall \
             back to the 10.96.x.x hardcode"
        );
        assert_eq!(
            custom_alloc.nth_host(10).unwrap(),
            "172.20.0.10".parse::<Ipv4Addr>().unwrap(),
            "tenth host of a non-default range must derive from that range, not fall \
             back to the 10.96.x.x hardcode"
        );
    }

    /// A range too small to hold 10 hosts must be rejected, not silently truncated —
    /// a wrong kube-dns ClusterIP would black-hole in-cluster DNS instead of failing
    /// loudly at startup.
    #[test]
    fn nth_host_rejects_offset_that_does_not_fit_in_range() {
        let tiny = ServiceIpAllocator::from_cidr("10.0.0.0/30").unwrap();
        assert!(
            tiny.nth_host(10).is_err(),
            "a /30 has only 4 addresses; offset 10 must not silently wrap or overflow \
             into a bogus address outside the range"
        );
    }

    /// Allocator with disabled allocation (None) must return Ok(None) without touching the store.
    #[tokio::test]
    async fn allocation_disabled_returns_none() {
        // State with no allocator.
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state: AppState<SqliteStore> = AppState::new(
            store,
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        let result = state
            .allocate_service_ip(IpFamily::V4, "svc", false)
            .await
            .expect("disabled allocation must not error");
        assert!(
            result.is_none(),
            "allocation must return None when no CIDR is configured"
        );
    }

    /// ControllerRevision must be registered as namespaced in apps/v1.
    /// DaemonSet and StatefulSet controllers write ControllerRevisions to track rollout
    /// history. Without this entry, POST to /apis/apps/v1/namespaces/{ns}/controllerrevisions
    /// returns 404, breaking rollback and update history.
    #[test]
    fn controllerrevisions_registered_as_namespaced_in_apps_v1() {
        let registry = build_registry();
        let key = rk("apps", "v1", "controllerrevisions");
        let meta = registry
            .get(&key)
            .expect("controllerrevisions must be in build_registry");
        assert!(meta.namespaced, "ControllerRevision is namespaced");
        assert!(
            !meta.has_status_subresource,
            "ControllerRevision has no status subresource"
        );
        assert_eq!(meta.kind, "ControllerRevision");
    }

    /// PriorityClass must be registered as cluster-scoped in scheduling.k8s.io/v1.
    /// kube-scheduler probes this resource at startup; 404 causes a tight error loop.
    #[test]
    fn priorityclasses_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("scheduling.k8s.io", "v1", "priorityclasses");
        let meta = registry
            .get(&key)
            .expect("priorityclasses must be in build_registry");
        assert!(!meta.namespaced, "PriorityClass is cluster-scoped");
        assert_eq!(meta.kind, "PriorityClass");
    }

    /// IPAddress must be registered as cluster-scoped in networking.k8s.io/v1.
    /// KCM's service IP controller watches this resource; 404 causes a continuous informer
    /// retry loop.
    #[test]
    fn ipaddresses_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("networking.k8s.io", "v1", "ipaddresses");
        let meta = registry
            .get(&key)
            .expect("ipaddresses must be in build_registry");
        assert!(!meta.namespaced, "IPAddress is cluster-scoped");
        assert_eq!(meta.kind, "IPAddress");
    }

    /// ServiceCIDR must be registered as cluster-scoped in networking.k8s.io/v1.
    /// KCM manages service CIDR allocation through this resource; 404 breaks IP allocation.
    #[test]
    fn servicecidrs_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("networking.k8s.io", "v1", "servicecidrs");
        let meta = registry
            .get(&key)
            .expect("servicecidrs must be in build_registry");
        assert!(!meta.namespaced, "ServiceCIDR is cluster-scoped");
        assert_eq!(meta.kind, "ServiceCIDR");
    }

    /// StorageVersionMigration must be a cluster-scoped kind with a /status subresource: the
    /// migrator controller writes progress via /status, and has_status_subresource is what
    /// makes the main resource ignore client-supplied status.
    #[test]
    fn storageversionmigrations_registered_as_cluster_scoped_with_status() {
        let registry = build_registry();
        let key = rk("storagemigration.k8s.io", "v1", "storageversionmigrations");
        let meta = registry
            .get(&key)
            .expect("storageversionmigrations must be in build_registry");
        assert!(
            !meta.namespaced,
            "StorageVersionMigration is cluster-scoped"
        );
        assert!(meta.has_status_subresource);
        assert_eq!(meta.kind, "StorageVersionMigration");
    }

    /// DRA types must be registered under resource.k8s.io/v1 (GA since k8s 1.32).
    /// Without these entries, GET/LIST on /apis/resource.k8s.io/v1/{resource} returns 404,
    /// breaking the DRA scheduler plugin and `kubectl get resourceclaims`.
    #[test]
    fn dra_types_registered_in_resource_v1() {
        let registry = build_registry();

        let dc_key = rk("resource.k8s.io", "v1", "deviceclasses");
        let dc_meta = registry
            .get(&dc_key)
            .expect("deviceclasses must be in build_registry under resource.k8s.io/v1");
        assert!(!dc_meta.namespaced, "DeviceClass is cluster-scoped");
        assert!(
            dc_meta.has_status_subresource,
            "DeviceClass has a status subresource"
        );
        assert_eq!(dc_meta.kind, "DeviceClass");

        let rc_key = rk("resource.k8s.io", "v1", "resourceclaims");
        let rc_meta = registry
            .get(&rc_key)
            .expect("resourceclaims must be in build_registry under resource.k8s.io/v1");
        assert!(rc_meta.namespaced, "ResourceClaim is namespaced");
        assert!(
            rc_meta.has_status_subresource,
            "ResourceClaim has a status subresource"
        );
        assert_eq!(rc_meta.kind, "ResourceClaim");

        let rct_key = rk("resource.k8s.io", "v1", "resourceclaimtemplates");
        let rct_meta = registry
            .get(&rct_key)
            .expect("resourceclaimtemplates must be in build_registry under resource.k8s.io/v1");
        assert!(rct_meta.namespaced, "ResourceClaimTemplate is namespaced");
        assert!(
            !rct_meta.has_status_subresource,
            "ResourceClaimTemplate has no status subresource"
        );
        assert_eq!(rct_meta.kind, "ResourceClaimTemplate");

        let rs_key = rk("resource.k8s.io", "v1", "resourceslices");
        let rs_meta = registry
            .get(&rs_key)
            .expect("resourceslices must be in build_registry under resource.k8s.io/v1");
        assert!(!rs_meta.namespaced, "ResourceSlice is cluster-scoped");
        assert!(
            !rs_meta.has_status_subresource,
            "ResourceSlice has no status subresource"
        );
        assert_eq!(rs_meta.kind, "ResourceSlice");
    }

    /// VolumeAttributesClass must be registered as cluster-scoped in storage.k8s.io/v1.
    /// KCM watches this resource; 404 causes it to enter an exponential backoff loop.
    #[test]
    fn volumeattributesclasses_registered_as_cluster_scoped() {
        let registry = build_registry();
        let key = rk("storage.k8s.io", "v1", "volumeattributesclasses");
        let meta = registry
            .get(&key)
            .expect("volumeattributesclasses must be in build_registry");
        assert!(!meta.namespaced, "VolumeAttributesClass is cluster-scoped");
        assert_eq!(meta.kind, "VolumeAttributesClass");
    }

    /// The four admission policy resources must be registered as cluster-scoped in
    /// admissionregistration.k8s.io/v1. Without these entries, the admission controller
    /// informers receive 404 and retry continuously, causing log spam and CPU waste.
    #[test]
    fn admission_policy_resources_registered_as_cluster_scoped() {
        let registry = build_registry();

        let map_key = rk(
            "admissionregistration.k8s.io",
            "v1",
            "mutatingadmissionpolicies",
        );
        let map_meta = registry
            .get(&map_key)
            .expect("mutatingadmissionpolicies must be in build_registry");
        assert!(
            !map_meta.namespaced,
            "MutatingAdmissionPolicy is cluster-scoped"
        );
        assert_eq!(map_meta.kind, "MutatingAdmissionPolicy");

        let mapb_key = rk(
            "admissionregistration.k8s.io",
            "v1",
            "mutatingadmissionpolicybindings",
        );
        let mapb_meta = registry
            .get(&mapb_key)
            .expect("mutatingadmissionpolicybindings must be in build_registry");
        assert!(
            !mapb_meta.namespaced,
            "MutatingAdmissionPolicyBinding is cluster-scoped"
        );
        assert_eq!(mapb_meta.kind, "MutatingAdmissionPolicyBinding");

        let vap_key = rk(
            "admissionregistration.k8s.io",
            "v1",
            "validatingadmissionpolicies",
        );
        let vap_meta = registry
            .get(&vap_key)
            .expect("validatingadmissionpolicies must be in build_registry");
        assert!(
            !vap_meta.namespaced,
            "ValidatingAdmissionPolicy is cluster-scoped"
        );
        assert_eq!(vap_meta.kind, "ValidatingAdmissionPolicy");

        let vapb_key = rk(
            "admissionregistration.k8s.io",
            "v1",
            "validatingadmissionpolicybindings",
        );
        let vapb_meta = registry
            .get(&vapb_key)
            .expect("validatingadmissionpolicybindings must be in build_registry");
        assert!(
            !vapb_meta.namespaced,
            "ValidatingAdmissionPolicyBinding is cluster-scoped"
        );
        assert_eq!(vapb_meta.kind, "ValidatingAdmissionPolicyBinding");
    }

    /// apiregistration.k8s.io/v1/apiservices must be in build_registry so that GC LIST
    /// returns 200 OK with an empty list rather than 404.
    ///
    /// Root cause of GC graph builder sync timeout: the KCM GC graph builder discovers
    /// apiregistration.k8s.io/v1/apiservices via the discovery API (we advertise it in
    /// STATIC_GROUPS) and issues GET /apis/apiregistration.k8s.io/v1/apiservices?limit=500
    /// for each resource type. Without a registry entry the generic handler falls through to
    /// the CR handler, which returns 404. The reflector in client-go retries on 404 and the
    /// informer never reaches synced=true. WaitForCacheSync times out after 30s, preventing
    /// the EndpointSlice mirroring controller informer from establishing its Watch.
    ///
    /// With the registry entry, LIST returns 200 OK with an empty list, the informer syncs
    /// immediately, and the GC graph builder completes within the 30s window.
    #[test]
    fn apiservices_registered_so_gc_list_returns_200_not_404() {
        let registry = build_registry();
        let key = rk("apiregistration.k8s.io", "v1", "apiservices");
        let meta = registry.get(&key).expect(
            "apiservices must be in build_registry — without this entry the GC graph \
                     builder gets 404 on LIST, the informer never syncs, and \
                     WaitForCacheSync times out after 30s blocking EndpointSlice mirroring",
        );
        assert!(!meta.namespaced, "APIService is cluster-scoped");
        assert_eq!(meta.kind, "APIService");
    }
}
