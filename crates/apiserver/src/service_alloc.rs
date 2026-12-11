//! Cluster-wide reservation of Service clusterIPs, nodePorts and healthCheckNodePorts.
//!
//! Every reservation is a create-only sentinel key, so two Services can never hold the same
//! VIP or node port. A Service write computes the difference between the stored spec and the
//! spec about to be persisted: values newly present are reserved (a preset value that is
//! out of range or already held yields 422, matching upstream's
//! `pkg/registry/core/service/storage/alloc.go`), values no longer present are released once
//! the write succeeds.

use std::collections::BTreeSet;
use std::net::IpAddr;
use std::sync::Arc;

use serde_json::Value;
use u7s_store::{CreateNamespacedError, ListOptions, Store, StoreError};

use crate::state::{AppState, IpFamily, SERVICE_IP_PREFIX};
use crate::status::{Status, StatusError};

/// Sentinel key prefix for reserved node ports. Format: /registry/service-nodeports/<port>
pub const NODE_PORT_PREFIX: &str = "/registry/service-nodeports/";

const NODE_PORT_MIN: i64 = 30000;
const NODE_PORT_MAX: i64 = 32767;
const SENTINEL: &[u8] = b"{\"kind\":\"ServiceAllocation\"}";

/// Reservations made for one Service write, pending its outcome.
///
/// Dropping it without `commit` gives back everything it reserved, so every early return
/// and a handler future cancelled by a client disconnect cannot leak a VIP or node port.
pub(crate) struct ServiceAllocTxn<S: Store> {
    store: Arc<S>,
    created: Vec<String>,
    stale: Vec<String>,
}

impl<S: Store> ServiceAllocTxn<S> {
    fn new(store: Arc<S>) -> Self {
        Self {
            store,
            created: Vec::new(),
            stale: Vec::new(),
        }
    }

    /// The write succeeded: keep the reservations, free what the Service no longer holds.
    pub(crate) async fn commit(mut self) {
        self.created.clear();
        for key in std::mem::take(&mut self.stale) {
            delete_sentinel(&*self.store, &key).await;
        }
    }

    /// Give back what this attempt reserved, awaiting completion.
    pub(crate) async fn rollback(mut self) {
        for key in std::mem::take(&mut self.created) {
            delete_sentinel(&*self.store, &key).await;
        }
    }
}

impl<S: Store> Drop for ServiceAllocTxn<S> {
    fn drop(&mut self) {
        if self.created.is_empty() {
            return;
        }
        let store = self.store.clone();
        let created = std::mem::take(&mut self.created);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                for key in created {
                    delete_sentinel(&*store, &key).await;
                }
            });
        }
    }
}

/// The clusterIPs (one per family) taken from the pools before the Service is admitted.
/// Dropping it frees them, so a rejection between allocation and `begin` — or a failure
/// allocating the second family — cannot leak an address.
pub(crate) struct AutoClusterIp<S: Store> {
    ips: BTreeSet<String>,
    txn: ServiceAllocTxn<S>,
}

impl<S: Store> AutoClusterIp<S> {
    pub(crate) fn new(store: Arc<S>) -> Self {
        Self {
            ips: BTreeSet::new(),
            txn: ServiceAllocTxn::new(store),
        }
    }

    pub(crate) fn push(&mut self, ip: IpAddr) {
        let ip = ip.to_string();
        self.txn.created.push(ip_key(&ip));
        self.ips.insert(ip);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.ips.is_empty()
    }
}

/// Run `write` while holding a Service's reservations. With a transaction, the write and the
/// commit run on a spawned task so a client disconnect cannot drop the transaction after the
/// write has landed. Without one (not a Service) the write runs inline.
///
/// Returns the write's outcome plus the transaction when the write failed, so the caller can
/// retry or roll it back. A task that did not finish (runtime shutdown) is a 500.
pub(crate) async fn commit_on_task<S, T, E>(
    txn: Option<ServiceAllocTxn<S>>,
    write: impl std::future::Future<Output = Result<T, E>> + Send + 'static,
) -> Result<(Result<T, E>, Option<ServiceAllocTxn<S>>), StatusError>
where
    S: Store,
    T: Send + 'static,
    E: Send + 'static,
{
    let Some(txn) = txn else {
        return Ok((write.await, None));
    };
    tokio::spawn(async move {
        match write.await {
            Ok(v) => {
                txn.commit().await;
                (Ok(v), None)
            }
            Err(e) => (Err(e), Some(txn)),
        }
    })
    .await
    .map_err(|e| Status::internal(format!("service write task did not complete: {e}")))
}

/// `create_if_namespace_active` under `commit_on_task`.
pub(crate) async fn create_committing<S: Store>(
    store: Arc<S>,
    ns_key: Option<String>,
    key: String,
    value: bytes::Bytes,
    txn: Option<ServiceAllocTxn<S>>,
) -> Result<
    (
        Result<u64, CreateNamespacedError>,
        Option<ServiceAllocTxn<S>>,
    ),
    StatusError,
> {
    commit_on_task(txn, async move {
        store
            .create_if_namespace_active(ns_key.as_deref(), key, value)
            .await
    })
    .await
}

/// `put` under `commit_on_task`.
pub(crate) async fn put_committing<S: Store>(
    store: Arc<S>,
    key: String,
    value: bytes::Bytes,
    expected_revision: Option<u64>,
    txn: Option<ServiceAllocTxn<S>>,
) -> Result<(Result<u64, StoreError>, Option<ServiceAllocTxn<S>>), StatusError> {
    commit_on_task(txn, async move {
        store.put(key, value, expected_revision).await
    })
    .await
}

async fn delete_sentinel<S: Store>(store: &S, key: &str) {
    match store.delete(key, None).await {
        Ok(_) | Err(StoreError::NotFound { .. }) => {}
        Err(e) => tracing::warn!("failed to release service allocation {key}: {e}"),
    }
}

pub(crate) fn spec_ips(spec: &Value) -> BTreeSet<String> {
    let mut ips = BTreeSet::new();
    let single = spec["clusterIP"].as_str().into_iter();
    let list = spec["clusterIPs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for ip in single.chain(list) {
        if !ip.is_empty() && ip != "None" {
            ips.insert(ip.to_string());
        }
    }
    ips
}

fn spec_ports(spec: &Value) -> BTreeSet<i64> {
    let mut ports = BTreeSet::new();
    for p in spec["ports"].as_array().into_iter().flatten() {
        if let Some(np) = p["nodePort"].as_i64().filter(|&n| n != 0) {
            ports.insert(np);
        }
    }
    if let Some(h) = spec["healthCheckNodePort"].as_i64().filter(|&n| n != 0) {
        ports.insert(h);
    }
    ports
}

/// Sentinel body for a clusterIP reserved ahead of its Service's creation: only that
/// Service may later claim it.
pub(crate) fn owned_ip_sentinel(ns: &str, name: &str) -> bytes::Bytes {
    bytes::Bytes::from(
        serde_json::json!({"kind": "ServiceIPAllocation", "owner": format!("{ns}/{name}")})
            .to_string(),
    )
}

fn ip_key(ip: &str) -> String {
    format!("{SERVICE_IP_PREFIX}{ip}")
}

fn port_key(port: i64) -> String {
    format!("{NODE_PORT_PREFIX}{port}")
}

/// Release every reservation held by a deleted Service's `spec`.
pub(crate) async fn release_service_allocations<S: Store>(state: &AppState<S>, spec: &Value) {
    for ip in spec_ips(spec) {
        state.release_service_ip(&ip).await;
    }
    for port in spec_ports(spec) {
        delete_sentinel(&*state.store, &port_key(port)).await;
    }
}

fn invalid(name: &str, field: &str, value: &str, detail: &str) -> StatusError {
    Status::unprocessable_entity(format!(
        "Service \"{name}\" is invalid: {field}: Invalid value: {value}: {detail}"
    ))
}

struct Reserver<'a, S: Store> {
    state: &'a AppState<S>,
    dry_run: bool,
    txn: ServiceAllocTxn<S>,
}

impl<S: Store> Reserver<'_, S> {
    /// `Ok(true)` if the key is now held by the caller, `Ok(false)` if someone else holds it.
    async fn reserve(&mut self, key: String) -> Result<bool, StatusError> {
        if self.dry_run {
            return self
                .state
                .store
                .get(&key)
                .await
                .map(|held| held.is_none())
                .map_err(|e| Status::internal(e.to_string()));
        }
        match self
            .state
            .store
            .put(&key, bytes::Bytes::from_static(SENTINEL), Some(0))
            .await
        {
            Ok(_) => {
                self.txn.created.push(key);
                Ok(true)
            }
            Err(StoreError::AlreadyExists { .. }) => Ok(false),
            Err(e) => Err(Status::internal(format!("service allocation error: {e}"))),
        }
    }

    /// True if the key's sentinel was reserved ahead of time for exactly this Service.
    async fn pre_reserved_for(&self, key: &str, ns: &str, name: &str) -> Result<bool, StatusError> {
        let held = self
            .state
            .store
            .get(key)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(held
            .and_then(|o| serde_json::from_slice::<Value>(&o.value).ok())
            .is_some_and(|v| v["owner"].as_str() == Some(&format!("{ns}/{name}"))))
    }

    async fn used_ports(&self) -> Result<BTreeSet<i64>, StatusError> {
        let resp = self
            .state
            .store
            .list(NODE_PORT_PREFIX, ListOptions::default())
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        Ok(resp
            .items
            .iter()
            .filter_map(|o| o.key.strip_prefix(NODE_PORT_PREFIX)?.parse().ok())
            .collect())
    }

    /// Reserve the lowest free port in the node-port range.
    async fn allocate_next_port(&mut self, taken: &BTreeSet<i64>) -> Result<i64, StatusError> {
        let used = self.used_ports().await?;
        for port in NODE_PORT_MIN..=NODE_PORT_MAX {
            if used.contains(&port) || taken.contains(&port) {
                continue;
            }
            if self.reserve(port_key(port)).await? {
                return Ok(port);
            }
        }
        Err(Status::internal_actionable(
            "failed to allocate a nodePort: range is full".to_string(),
        ))
    }
}

/// Drop fields that are meaningless for the Service's type, as upstream's
/// `dropTypeDependentFields` does, so a type change away from NodePort/LoadBalancer frees
/// the node ports.
fn drop_type_dependent_fields(spec: &mut Value) {
    let svc_type = spec["type"].as_str().unwrap_or("ClusterIP").to_string();
    if svc_type != "NodePort" && svc_type != "LoadBalancer" {
        for p in crate::util::array_mut(spec, "ports").into_iter().flatten() {
            if let Some(o) = p.as_object_mut() {
                o.remove("nodePort");
            }
        }
    }
    let needs_health_check =
        svc_type == "LoadBalancer" && spec["externalTrafficPolicy"].as_str() == Some("Local");
    if !needs_health_check {
        if let Some(o) = spec.as_object_mut() {
            o.remove("healthCheckNodePort");
        }
    }
}

/// Reserve what `body` (a defaulted Service about to be persisted) needs beyond what
/// `old_spec` (the stored spec, `None` on create) already holds, auto-assigning node ports
/// that are unset. `auto_ip` is a clusterIP the caller already allocated for this write.
///
/// `dry_run` performs the same validation and picks ports without taking any reservation.
pub(crate) async fn begin<S: Store>(
    state: &AppState<S>,
    ns: &str,
    name: &str,
    old_spec: Option<&Value>,
    body: &mut Value,
    auto_ip: Option<AutoClusterIp<S>>,
    dry_run: bool,
) -> Result<ServiceAllocTxn<S>, StatusError> {
    let (txn, auto_ips) = match auto_ip {
        Some(a) => (a.txn, a.ips),
        None => (ServiceAllocTxn::new(state.store.clone()), BTreeSet::new()),
    };
    let mut r = Reserver {
        state,
        dry_run,
        txn,
    };
    r.txn.stale = reserve_all(&mut r, ns, name, old_spec, body, auto_ips).await?;
    Ok(r.txn)
}

async fn reserve_all<S: Store>(
    r: &mut Reserver<'_, S>,
    ns: &str,
    name: &str,
    old_spec: Option<&Value>,
    body: &mut Value,
    auto_ips: BTreeSet<String>,
) -> Result<Vec<String>, StatusError> {
    let null = Value::Null;
    let old_spec = old_spec.unwrap_or(&null);
    let mut absent = Value::Null;
    let spec = body.get_mut("spec").unwrap_or(&mut absent);
    drop_type_dependent_fields(spec);
    let mut stale = Vec::new();

    if let Some(primary) = r.state.service_ip_allocator.clone() {
        let new_ips = spec_ips(spec);
        let old_ips = spec_ips(old_spec);
        let listed = format!(
            "[{}]",
            new_ips
                .iter()
                .map(|ip| format!("\"{ip}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for ip in new_ips
            .iter()
            .filter(|ip| !old_ips.contains(*ip) && !auto_ips.contains(*ip))
        {
            let parsed = ip.parse::<IpAddr>().ok();
            let alloc = parsed
                .and_then(|a| r.state.service_ip_allocator_for(IpFamily::of(&a)))
                .unwrap_or_else(|| primary.clone());
            if !parsed.is_some_and(|a| alloc.contains_host(&a)) {
                return Err(invalid(
                    name,
                    "spec.clusterIPs",
                    &listed,
                    &format!(
                        "failed to allocate IP {ip}: the provided IP ({ip}) is not in the valid range. The range of valid IPs is {}/{}",
                        alloc.base,
                        alloc.prefix_len()
                    ),
                ));
            }
            if !r.reserve(ip_key(ip)).await? && !r.pre_reserved_for(&ip_key(ip), ns, name).await? {
                return Err(invalid(
                    name,
                    "spec.clusterIPs",
                    &listed,
                    &format!("failed to allocate IP {ip}: provided IP is already allocated"),
                ));
            }
        }
        stale.extend(old_ips.difference(&new_ips).map(|ip| ip_key(ip)));
    }

    let old_ports = spec_ports(old_spec);
    let mut taken: BTreeSet<i64> = BTreeSet::new();
    let svc_type = spec["type"].as_str().unwrap_or("ClusterIP").to_string();
    let allocate_node_ports = svc_type == "NodePort"
        || (svc_type == "LoadBalancer"
            && spec["allocateLoadBalancerNodePorts"].as_bool() != Some(false));

    let port_count = spec["ports"].as_array().map_or(0, Vec::len);
    for i in 0..port_count {
        let Some(np) = spec["ports"][i]["nodePort"].as_i64().filter(|&n| n != 0) else {
            continue;
        };
        if taken.contains(&np) || old_ports.contains(&np) {
            taken.insert(np);
            continue;
        }
        let field = format!("spec.ports[{i}].nodePort");
        if !(NODE_PORT_MIN..=NODE_PORT_MAX).contains(&np) {
            return Err(invalid(
                name,
                &field,
                &np.to_string(),
                &format!(
                    "provided port is not in the valid range. The range of valid ports is {NODE_PORT_MIN}-{NODE_PORT_MAX}"
                ),
            ));
        }
        if !r.reserve(port_key(np)).await? {
            return Err(invalid(
                name,
                &field,
                &np.to_string(),
                "provided port is already allocated",
            ));
        }
        taken.insert(np);
    }

    if let Some(hc) = spec["healthCheckNodePort"]
        .as_i64()
        .filter(|&n| n != 0 && !old_ports.contains(&n) && !taken.contains(&n))
    {
        let field = "spec.healthCheckNodePort";
        if !(NODE_PORT_MIN..=NODE_PORT_MAX).contains(&hc) {
            return Err(invalid(
                name,
                field,
                &hc.to_string(),
                &format!(
                    "provided port is not in the valid range. The range of valid ports is {NODE_PORT_MIN}-{NODE_PORT_MAX}"
                ),
            ));
        }
        // Upstream answers a healthCheckNodePort conflict with 500 (alloc.go); 422 is kept
        // deliberately as the actionable, client-caused status.
        if !r.reserve(port_key(hc)).await? {
            return Err(invalid(
                name,
                field,
                &hc.to_string(),
                "provided port is already allocated",
            ));
        }
    }

    if allocate_node_ports {
        // A Service port number exposed over several protocols shares one nodePort.
        let mut by_port: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
        for i in 0..port_count {
            if let (Some(p), Some(np)) = (
                spec["ports"][i]["port"].as_i64(),
                spec["ports"][i]["nodePort"].as_i64().filter(|&n| n != 0),
            ) {
                by_port.entry(p).or_insert(np);
            }
        }
        for i in 0..port_count {
            if spec["ports"][i]["nodePort"].as_i64().unwrap_or(0) != 0 {
                continue;
            }
            let svc_port = spec["ports"][i]["port"].as_i64().unwrap_or(0);
            let np = match by_port.get(&svc_port) {
                Some(&np) => np,
                None => {
                    let np = r.allocate_next_port(&taken).await?;
                    taken.insert(np);
                    by_port.insert(svc_port, np);
                    np
                }
            };
            spec["ports"][i]["nodePort"] = Value::from(np);
        }
    }

    if svc_type == "LoadBalancer"
        && spec["externalTrafficPolicy"].as_str() == Some("Local")
        && spec["healthCheckNodePort"].as_i64().unwrap_or(0) == 0
    {
        let hc = r.allocate_next_port(&taken).await?;
        spec["healthCheckNodePort"] = Value::from(hc);
    }

    let new_ports = spec_ports(spec);
    stale.extend(old_ports.difference(&new_ports).map(|p| port_key(*p)));
    Ok(stale)
}

/// How often the periodic pass runs (upstream's repair interval).
pub(crate) const REPAIR_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3 * 60);

/// A sentinel must be seen orphaned this many times in a row, unchanged, before it is
/// released (upstream `numRepairsBeforeLeakCleanup`): a write holds its reservation before
/// its object is stored, so one sighting may be a write in flight.
const LEAK_SIGHTINGS: u32 = 3;

/// Orphan sightings across periodic passes: sentinel key -> (revision, sightings). A changed
/// revision means the reservation was released and taken again, so the count restarts.
#[derive(Debug, Default)]
pub(crate) struct RepairLeaks(std::collections::BTreeMap<String, (u64, u32)>);

/// Delete each sentinel at the revision it was seen orphaned; one re-taken since is a live
/// reservation and survives (RevisionMismatch).
async fn release_orphans<S: Store>(store: &S, release: Vec<(String, u64)>) -> usize {
    let mut released = 0;
    for (key, revision) in release {
        match store.delete(&key, Some(revision)).await {
            Ok(_) => released += 1,
            Err(StoreError::NotFound { .. } | StoreError::RevisionMismatch { .. }) => {}
            Err(e) => tracing::warn!("failed to release orphaned service allocation {key}: {e}"),
        }
    }
    released
}

/// Outcome of one `repair` pass.
#[derive(Debug, Default)]
pub(crate) struct RepairReport {
    pub seeded: usize,
    pub released: usize,
    pub conflicts: Vec<String>,
}

struct Sentinel {
    owner: Option<String>,
    revision: u64,
}

/// Sentinel key -> its owner (a sentinel reserved ahead of its Service; None: plain) and revision.
async fn list_sentinels<S: Store>(
    store: &S,
    prefix: &str,
) -> anyhow::Result<std::collections::BTreeMap<String, Sentinel>> {
    let resp = store.list(prefix, ListOptions::default()).await?;
    Ok(resp
        .items
        .into_iter()
        .map(|o| {
            let owner = serde_json::from_slice::<Value>(&o.value)
                .ok()
                .and_then(|v| v["owner"].as_str().map(str::to_string));
            (
                o.key,
                Sentinel {
                    owner,
                    revision: o.revision,
                },
            )
        })
        .collect())
}

/// A Warning Event about a stored Service, with upstream's reasons and messages.
struct RepairEvent {
    namespace: String,
    name: String,
    uid: Value,
    reason: &'static str,
    subject: String,
    message: String,
}

impl RepairEvent {
    fn new(id: &str, uid: Value, reason: &'static str, subject: &str, message: String) -> Self {
        let (namespace, name) = id.split_once('/').unwrap_or(("", id));
        Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            uid,
            reason,
            subject: subject.to_string(),
            message,
        }
    }
}

/// The upstream repair controller that emits `reason`, and the Event action it sets.
fn controller_and_action(reason: &str) -> (&'static str, &'static str) {
    match reason {
        "ClusterIPNotValid" => ("ipallocator-repair-controller", "ClusterIPValidation"),
        r if r.starts_with("ClusterIP") => ("ipallocator-repair-controller", "ClusterIPAllocation"),
        _ => ("portallocator-repair-controller", "PortAllocation"),
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .unwrap_or_default()
}

async fn upsert_event<S: Store>(store: &S, ev: &RepairEvent) -> anyhow::Result<()> {
    let name = format!(
        "{}.u7s-repair-{}-{}",
        ev.name,
        ev.reason.to_lowercase(),
        ev.subject.replace([':', '.'], "-")
    );
    let key = crate::keys::group_object_key("", "events", Some(&ev.namespace), &name);
    let ts = crate::util::secs_to_rfc3339(time::OffsetDateTime::now_utc().unix_timestamp());
    let previous = match store.get(key.clone()).await? {
        Some(obj) => serde_json::from_slice::<Value>(&obj.value).ok(),
        None => None,
    };
    let (uid, created, first, count) = match &previous {
        Some(p) => (
            p["metadata"]["uid"].clone(),
            p["metadata"]["creationTimestamp"].clone(),
            p["firstTimestamp"].clone(),
            p["count"].as_i64().unwrap_or(0) + 1,
        ),
        None => (
            Value::from(uuid::Uuid::new_v4().to_string()),
            Value::from(ts.clone()),
            Value::from(ts.clone()),
            1,
        ),
    };
    let (controller, action) = controller_and_action(ev.reason);
    let event = serde_json::json!({
        "apiVersion": "v1",
        "kind": "Event",
        "metadata": {
            "name": name, "namespace": ev.namespace, "uid": uid, "creationTimestamp": created,
        },
        "involvedObject": {
            "apiVersion": "v1", "kind": "Service", "name": ev.name,
            "namespace": ev.namespace, "uid": ev.uid,
        },
        "reason": ev.reason,
        "message": ev.message,
        "type": "Warning",
        "count": count,
        "firstTimestamp": first,
        "lastTimestamp": ts,
        "action": action,
        "source": { "component": controller },
        "reportingComponent": controller,
        "reportingInstance": format!("{controller}-{}", hostname()),
    });
    store
        .put(key, bytes::Bytes::from(serde_json::to_vec(&event)?), None)
        .await?;
    Ok(())
}

/// What one reservation key means for reporting: the wording of upstream's Events for it.
struct Wanted<'a> {
    key: String,
    what: String,
    subject: String,
    holders: &'a [String],
    duplicate: (&'static str, String),
    unallocated: (&'static str, String),
}

/// Reconcile reservations with stored Services, as upstream's repair controllers do
/// (`ipallocator/controller/repair.go`, `portallocator/controller/repair.go`): reserve what
/// a Service holds but no sentinel records, release sentinels no Service holds, and report
/// (log, `conflicts`, and a Warning Event on the Service, with upstream's reasons) a value
/// held by several Services, outside its range, or reserved for another owner, without
/// changing any Service. Values outside their range are never reserved.
///
/// `leaks` is `None` at boot, before the server accepts writes: plain orphans go at once and
/// owned sentinels (reserved ahead of a Service the bootstrap has yet to apply) stay. `Some`
/// is a periodic pass while writes are in flight: a sentinel, owned ones whose Service is
/// gone included, is released only after `LEAK_SIGHTINGS` consecutive passes saw it orphaned
/// at the same revision, and the release fails if its revision moved since.
pub(crate) async fn repair<S: Store>(
    store: &S,
    ranges: &[crate::state::ServiceIpAllocator],
    leaks: Option<&mut RepairLeaks>,
) -> anyhow::Result<RepairReport> {
    let services = store
        .list("/registry/services/", ListOptions::default())
        .await?;
    let mut ip_holders: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut port_holders: std::collections::BTreeMap<i64, Vec<String>> = Default::default();
    let mut uids: std::collections::BTreeMap<String, Value> = Default::default();
    let mut events = Vec::new();
    let mut report = RepairReport::default();
    for obj in &services.items {
        let Some(id) = obj.key.strip_prefix("/registry/services/") else {
            continue;
        };
        let Ok(svc) = serde_json::from_slice::<Value>(&obj.value) else {
            continue;
        };
        let uid = svc["metadata"]["uid"].clone();
        uids.insert(id.to_string(), uid.clone());
        let mut warn = |reason: &'static str, subject: &str, message: String| {
            report.conflicts.push(format!("{id}: {message}"));
            events.push(RepairEvent::new(id, uid.clone(), reason, subject, message));
        };
        for ip in spec_ips(&svc["spec"]) {
            let Ok(addr) = ip.parse::<IpAddr>() else {
                let m = format!("Cluster IP {ip} is not a valid IP; please recreate service");
                warn("ClusterIPNotValid", &ip, m);
                continue;
            };
            let family = IpFamily::of(&addr).as_str();
            let Some(range) = ranges.iter().find(|r| r.family().as_str() == family) else {
                let m = format!(
                    "Cluster IP {ip}({family}) is of ip family that is no longer configured on \
                     cluster; please recreate service"
                );
                warn("ClusterIPNotValid", &ip, m);
                continue;
            };
            if !range.contains_host(&addr) {
                let m = format!(
                    "Cluster IP [{family}]:{ip} is not within the service CIDR {}/{}; \
                     please recreate service",
                    range.base,
                    range.prefix_len()
                );
                warn("ClusterIPOutOfRange", &ip, m);
                continue;
            }
            ip_holders.entry(ip).or_default().push(id.to_string());
        }
        for port in spec_ports(&svc["spec"]) {
            if !(NODE_PORT_MIN..=NODE_PORT_MAX).contains(&port) {
                let m = format!(
                    "Port {port} is not within the port range {NODE_PORT_MIN}-{NODE_PORT_MAX}; \
                     please recreate service"
                );
                warn("PortOutOfRange", &port.to_string(), m);
                continue;
            }
            port_holders.entry(port).or_default().push(id.to_string());
        }
    }

    let ip_sentinels = list_sentinels(store, SERVICE_IP_PREFIX).await?;
    let port_sentinels = list_sentinels(store, NODE_PORT_PREFIX).await?;
    let wanted = ip_holders
        .iter()
        .map(|(ip, holders)| {
            let family = ip
                .parse::<IpAddr>()
                .map_or("", |a| IpFamily::of(&a).as_str());
            Wanted {
                key: ip_key(ip),
                what: format!("clusterIP {ip}"),
                subject: ip.clone(),
                holders,
                duplicate: (
                    "ClusterIPAlreadyAllocated",
                    format!("Cluster IP [{family}]:{ip} was assigned to multiple services; please recreate service"),
                ),
                unallocated: (
                    "ClusterIPNotAllocated",
                    format!("Cluster IP [{family}]:{ip} is not allocated; repairing"),
                ),
            }
        })
        .chain(port_holders.iter().map(|(p, holders)| Wanted {
            key: port_key(*p),
            what: format!("nodePort {p}"),
            subject: p.to_string(),
            holders,
            duplicate: (
                "PortAlreadyAllocated",
                format!("Port {p} was assigned to multiple services; please recreate service"),
            ),
            unallocated: (
                "PortNotAllocated",
                format!("Port {p} is not allocated; repairing"),
            ),
        }));

    let mut wanted_keys = BTreeSet::new();
    for w in wanted {
        wanted_keys.insert(w.key.clone());
        let Wanted {
            key,
            what,
            subject,
            holders,
            duplicate,
            unallocated,
        } = w;
        if holders.len() > 1 {
            report
                .conflicts
                .push(format!("{what} is held by several Services: {holders:?}"));
            for id in &holders[1..] {
                let uid = uids[id].clone();
                events.push(RepairEvent::new(
                    id,
                    uid,
                    duplicate.0,
                    &subject,
                    duplicate.1.clone(),
                ));
            }
        }
        match ip_sentinels.get(&key).or_else(|| port_sentinels.get(&key)) {
            None => match store
                .put(&key, bytes::Bytes::from_static(SENTINEL), Some(0))
                .await
            {
                Ok(_) => {
                    report.seeded += 1;
                    let uid = uids[&holders[0]].clone();
                    events.push(RepairEvent::new(
                        &holders[0],
                        uid,
                        unallocated.0,
                        &subject,
                        unallocated.1,
                    ));
                }
                Err(StoreError::AlreadyExists { .. }) => {}
                Err(e) => return Err(anyhow::anyhow!("seed reservation {key}: {e}")),
            },
            Some(Sentinel {
                owner: Some(owner), ..
            }) if !holders.contains(owner) => report.conflicts.push(format!(
                "{what} is held by {holders:?} but reserved for {owner}"
            )),
            Some(_) => {}
        }
    }

    let periodic = leaks.is_some();
    let orphans: Vec<(&String, u64)> = ip_sentinels
        .iter()
        .chain(port_sentinels.iter())
        .filter(|(key, s)| {
            !wanted_keys.contains(*key)
                && match &s.owner {
                    None => true,
                    Some(owner) => periodic && !uids.contains_key(owner),
                }
        })
        .map(|(key, s)| (key, s.revision))
        .collect();
    let mut release: Vec<(String, u64)> = Vec::new();
    match leaks {
        None => release.extend(orphans.iter().map(|(k, r)| ((*k).clone(), *r))),
        Some(leaks) => {
            let seen: BTreeSet<&String> = orphans.iter().map(|(k, _)| *k).collect();
            leaks.0.retain(|k, _| seen.contains(k));
            for (key, revision) in &orphans {
                let entry = leaks.0.entry((*key).clone()).or_insert((*revision, 0));
                if entry.0 != *revision {
                    *entry = (*revision, 0);
                }
                entry.1 += 1;
                if entry.1 >= LEAK_SIGHTINGS {
                    leaks.0.remove(*key);
                    release.push(((*key).clone(), *revision));
                }
            }
        }
    }
    report.released += release_orphans(store, release).await;

    for c in &report.conflicts {
        tracing::warn!("service allocation repair: {c}");
    }
    for ev in &events {
        if let Err(e) = upsert_event(store, ev).await {
            tracing::warn!(
                "service allocation repair: event {} for {}/{}: {e:#}",
                ev.reason,
                ev.namespace,
                ev.name
            );
        }
    }
    tracing::info!(
        "service allocation repair: seeded {} reservations, released {} orphans, {} conflicts",
        report.seeded,
        report.released,
        report.conflicts.len()
    );
    Ok(report)
}

/// Run `repair` every `REPAIR_INTERVAL` for the life of the server.
pub(crate) async fn run_repair<S: Store>(
    store: Arc<S>,
    ranges: Vec<crate::state::ServiceIpAllocator>,
) {
    let mut leaks = RepairLeaks::default();
    let mut tick = tokio::time::interval(REPAIR_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tick.tick().await;
        if let Err(e) = repair(&*store, &ranges, Some(&mut leaks)).await {
            tracing::warn!("service allocation repair: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests;
