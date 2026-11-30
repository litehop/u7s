//! Maintains the legacy Endpoints object of every selector Service: the ready and not-ready pod
//! addresses and the ports they serve, at most 1000 addresses per object. Clients that predate
//! EndpointSlices (and `kubectl get endpoints`) read these.
//!
//! Matches upstream's `endpoint` controller (release-1.37): the pod to address mapping,
//! truncation, repacking, the stale-cache guard, deleting the Endpoints of a deleted Service,
//! and its five concurrent workers.
//!
//! Not ported: the `last-change-trigger-time` annotation (it feeds only a latency metric, and
//! needs per-pod transition times in the shared Pod cache; an update clears it), the 15-retry
//! drop, Events on failed writes, and hash ordering of subsets. An update GETs the live object
//! and replaces only the fields owned here.

mod build;
#[cfg(test)]
mod tests;
mod types;

use super::{endpointslice::reconcile as slices, Ctx};
use crate::{
    informer::{Config, Event, Informer},
    narrow::Pod,
    workqueue::{self, RETRY},
};
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use types::Endpoints;

use super::endpointslice::types::Service;

pub const NAME: &str = "endpoint-controller";
/// Upstream default of `--concurrent-endpoint-syncs`.
const WORKERS: usize = 5;
/// Set on the object a leader-election lock lives in; it has no Service and must not be deleted.
const LEADER_ELECTION_ANNOTATION: &str = "control-plane.alpha.kubernetes.io/leader";

struct State {
    services: Arc<Informer<Service>>,
    pods: Arc<Informer<Pod>>,
    endpoints: Arc<Informer<Endpoints>>,
    /// `ns/name` to the resourceVersion this controller replaced: seeing it again in the cache
    /// means the cache has not caught up with our own write.
    stale: Mutex<HashMap<String, String>>,
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let reg = &ctx.informers;
    let state = State {
        services: reg.informer(Config::new("/api/v1/services")),
        pods: reg.informer(Config::new("/api/v1/pods")),
        endpoints: reg.informer(Config::new("/api/v1/endpoints")),
        stale: Mutex::default(),
    };

    let q = workqueue::queue();
    let q_svc = q.clone();
    state.services.subscribe(move |ev| {
        let s = ev.object();
        q_svc.add(format!(
            "{}/{}",
            s.metadata.namespace.as_deref().unwrap_or(""),
            s.metadata.name
        ));
    });
    let (pod_tx, mut pod_rx) = mpsc::unbounded_channel();
    state.pods.subscribe(move |ev| {
        if let Some(k) = slices::pod_key(ev) {
            let _ = pod_tx.send(k);
        }
    });
    let q_ep = q.clone();
    state.endpoints.subscribe(move |ev| {
        if let Event::Deleted(e) = ev {
            q_ep.add(format!(
                "{}/{}",
                e.metadata.namespace.as_deref().unwrap_or(""),
                e.metadata.name
            ));
        }
    });

    state.services.wait_synced().await;
    state.pods.wait_synced().await;
    state.endpoints.wait_synced().await;
    tracing::info!("{NAME} started");

    for key in state.endpoints.with(|eps| {
        eps.iter()
            .filter(|e| {
                !e.metadata
                    .annotations
                    .contains_key(LEADER_ELECTION_ANNOTATION)
            })
            .map(|e| {
                format!(
                    "{}/{}",
                    e.metadata.namespace.as_deref().unwrap_or(""),
                    e.metadata.name
                )
            })
            .collect::<Vec<_>>()
    }) {
        q.add(key);
    }

    let (q_pods, services) = (q.clone(), state.services.clone());
    let pod_worker = async move {
        while let Some(k) = pod_rx.recv().await {
            for key in services.with(|s| slices::services_to_update(s, &k)) {
                q_pods.add(key);
            }
        }
    };
    let (client, state) = (&ctx.client, &state);
    let sync = workqueue::run(q, WORKERS, RETRY, |key| async move {
        sync_service(client, state, &key).await
    });
    tokio::select! {
        () = pod_worker => Err("pod queue closed".into()),
        () = sync => Err("work queue closed".into()),
    }
}

async fn sync_service(client: &HyperApiClient, st: &State, key: &str) -> Result<(), String> {
    let (ns, name) = key
        .split_once('/')
        .ok_or_else(|| format!("bad key {key:?}"))?;
    let path = format!("/api/v1/namespaces/{ns}/endpoints");
    let Some(svc) = st.services.get(ns, name) else {
        let (status, body) = client
            .request(Method::DELETE, &format!("{path}/{name}"), None)
            .await
            .map_err(|e| format!("delete {path}/{name}: {e:#}"))?;
        if !status.is_success() && status != StatusCode::NOT_FOUND {
            return Err(format!("delete {path}/{name}: HTTP {status}: {body}"));
        }
        st.stale.lock().unwrap().remove(key);
        return Ok(());
    };
    let Some(selector) = svc
        .spec
        .selector
        .as_ref()
        .filter(|_| build::wants_endpoints(&svc))
    else {
        return Ok(());
    };
    let desired = st.pods.with(|pods| {
        let selected: Vec<&Pod> = pods
            .in_namespace(ns)
            .filter(|p| slices::selects(selector, p.metadata.labels.as_ref()))
            .collect();
        build::subsets_for(&svc, &selected)
    });

    let current = st.endpoints.get(ns, name);
    if let Some(c) = &current {
        let rv = c.metadata.resource_version.as_deref().unwrap_or("");
        if st.stale.lock().unwrap().get(key).is_some_and(|s| s == rv) {
            return Err(format!(
                "endpoints informer cache is out of date, resource version {rv} already processed for endpoints {key}"
            ));
        }
        if build::up_to_date(c, &svc, &desired) {
            return Ok(());
        }
    }

    let Some(current) = current else {
        let body = build::body(&svc, None, desired).to_string();
        let (status, resp) = client
            .request(Method::POST, &path, Some(body))
            .await
            .map_err(|e| format!("create {path}: {e:#}"))?;
        if status == StatusCode::FORBIDDEN && resp.contains("NamespaceTerminating") {
            return Ok(());
        }
        if !status.is_success() {
            return Err(format!("create {path}: HTTP {status}: {resp}"));
        }
        return Ok(());
    };

    let one = format!("{path}/{name}");
    let (status, live) = client
        .request(Method::GET, &one, None)
        .await
        .map_err(|e| format!("get {one}: {e:#}"))?;
    if !status.is_success() {
        return Err(format!("get {one}: HTTP {status}: {live}"));
    }
    let live: Value = serde_json::from_str(&live).map_err(|e| format!("decoding {one}: {e}"))?;
    let body = build::body(&svc, Some(live), desired).to_string();
    let (status, resp) = client
        .request(Method::PUT, &one, Some(body))
        .await
        .map_err(|e| format!("update {one}: {e:#}"))?;
    if !status.is_success() {
        return Err(format!("update {one}: HTTP {status}: {resp}"));
    }
    let old = current
        .metadata
        .resource_version
        .clone()
        .unwrap_or_default();
    let new = serde_json::from_str::<Value>(&resp)
        .ok()
        .and_then(|v| v["metadata"]["resourceVersion"].as_str().map(str::to_owned));
    if new.is_some_and(|n| n != old) {
        st.stale.lock().unwrap().insert(key.to_owned(), old);
    }
    Ok(())
}
