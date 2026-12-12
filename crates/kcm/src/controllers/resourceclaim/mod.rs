//! Creates the ResourceClaims of a pod's `resourceClaimTemplates`, records them in
//! `pod.status.resourceClaimStatuses`, reserves allocated claims for scheduled pods, releases the
//! reservations of pods that are gone or done, and deletes generated claims that are no longer
//! needed. Without it a pod with a template claim never starts: its claim is never created.
//!
//! Follows upstream's `resourceclaim` controller with the `GenericWorkload` and
//! `DRAWorkloadResourceClaims` gates at their 1.37 default (off): PodGroups are not watched, and
//! a pod in a PodGroup is rejected as upstream does. The cache holds only what decisions read, so
//! a write re-reads the claim live and applies the decision to it.

mod logic;

use super::Ctx;
use crate::{
    client::ApiClient,
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer, Object},
    narrow::{Pod, PodClaim},
    workqueue::{self, Queue},
};
use hyper::Method;
use logic::{
    claim_body, is_pod_done, needs_reservation, node_name, pod_claims, pod_consumer, pod_may_run,
    pod_needs_work, references_claim, resolve, status_apply_body, uid, Claim, Consumer, Resolved,
    FINALIZER,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub const NAME: &str = "resourceclaim-controller";
/// Upstream default of `--concurrent-resource-claim-syncs`.
const WORKERS: usize = 50;
const COMPONENT: &str = "resource_claim";
const FIELD_MANAGER: &str = "ResourceClaimController";
const DELETED_UIDS: usize = 500;
const CLAIMS: &str = "/apis/resource.k8s.io/v1/resourceclaims";
const TEMPLATES: &str = "/apis/resource.k8s.io/v1/resourceclaimtemplates";
const APPLY: &str = "application/apply-patch+yaml";
const JSON: &str = "application/json";

/// A ResourceClaimTemplate. Read from the cache, not the apiserver: the controller's own role has
/// no access to templates, as upstream's, which also reads them through the shared informer.
#[derive(Deserialize)]
struct Template {
    metadata: TemplateName,
    /// The `ResourceClaimTemplateSpec`.
    #[serde(default)]
    spec: Value,
}

#[derive(Deserialize)]
struct TemplateName {
    name: String,
    namespace: Option<String>,
}

impl Object for Template {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// UIDs of pods seen deleted: a reservation of one is stale without asking the apiserver. Least
/// recently used entries go first.
struct UidCache {
    tick: u64,
    seen: HashMap<Box<str>, u64>,
}

impl UidCache {
    fn add(&mut self, uid: &str) {
        self.tick += 1;
        self.seen.insert(uid.into(), self.tick);
        if self.seen.len() > DELETED_UIDS {
            if let Some(oldest) = self.seen.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
                self.seen.remove(&oldest);
            }
        }
    }

    fn has(&mut self, uid: &str) -> bool {
        self.tick += 1;
        match self.seen.get_mut(uid) {
            Some(t) => {
                *t = self.tick;
                true
            }
            None => false,
        }
    }
}

struct State {
    client: Arc<ApiClient>,
    pods: Arc<Informer<Pod>>,
    claims: Arc<Informer<Claim>>,
    templates: Arc<Informer<Template>>,
    recorder: Recorder,
    deleted: Mutex<UidCache>,
    /// Claims this controller created whose pod status update did not happen yet, by
    /// `<ns>/<pod>/<pod uid>/<pod claim>`: the informer may not show them yet, and a retry must
    /// not create a second claim.
    created: Mutex<HashMap<String, Box<str>>>,
}

fn pod_key(ns: &str, name: &str) -> String {
    format!("pod:{ns}/{name}")
}

fn claim_key(ns: &str, name: &str) -> String {
    format!("claim:{ns}/{name}")
}

fn created_key(ns: &str, pod: &str, uid: &str, pod_claim: &str) -> String {
    format!("{ns}/{pod}/{uid}/{pod_claim}")
}

fn ns(pod: &Pod) -> &str {
    pod.metadata.namespace.as_deref().unwrap_or("")
}

/// `(status, body)` of a request; the body is `Null` when it is not JSON.
async fn call(
    c: &ApiClient,
    method: Method,
    path: &str,
    body: Option<&Value>,
    content_type: &str,
) -> Result<(u16, Value), String> {
    let (st, b) = c
        .request_with_content_type(method.clone(), path, body.map(Value::to_string), content_type)
        .await
        .map_err(|e| format!("{method} {path}: {e:#}"))?;
    Ok((st.as_u16(), serde_json::from_str(&b).unwrap_or(Value::Null)))
}

fn failed(method: &str, path: &str, st: u16, body: &Value) -> String {
    format!(
        "{method} {path}: HTTP {st}: {}",
        body["message"].as_str().unwrap_or("")
    )
}

impl State {
    fn enqueue_pod(&self, q: &Queue, pod: &Pod, deleted: bool) {
        if pod.dra.is_none() {
            return;
        }
        if deleted {
            self.deleted.lock().unwrap().add(uid(pod));
        }
        if !pod_may_run(pod, deleted) {
            for claim in pod_claims(pod) {
                q.add(claim_key(ns(pod), claim));
            }
        }
        if pod_needs_work(pod, |n| self.claims.get(ns(pod), n)) {
            q.add(pod_key(ns(pod), &pod.metadata.name));
        }
    }

    fn pods_in(&self, namespace: &str, wanted: impl Fn(&Pod) -> bool) -> Vec<Arc<Pod>> {
        self.pods.with(|s| {
            s.in_namespace_arc(namespace)
                .filter(|p| p.dra.is_some() && wanted(p))
                .cloned()
                .collect()
        })
    }

    fn enqueue_claim(&self, q: &Queue, claim: &Claim, deleted: bool) {
        let (namespace, name) = (claim.namespace(), claim.name());
        if !deleted {
            q.add(claim_key(namespace, name));
        }
        for pod in self.pods_in(namespace, |p| references_claim(p, name)) {
            self.enqueue_pod(q, &pod, false);
        }
    }

    fn enqueue_template(&self, q: &Queue, t: &Template) {
        let name = t.name();
        let uses = |p: &Pod| {
            p.dra.as_deref().is_some_and(|d| {
                d.claims
                    .iter()
                    .any(|c| c.template_name.as_deref() == Some(name))
            })
        };
        for pod in self.pods_in(t.namespace(), uses) {
            self.enqueue_pod(q, &pod, false);
        }
    }

    async fn sync(&self, key: &str) -> Result<(), String> {
        let (prefix, object) = key
            .split_once(':')
            .ok_or_else(|| format!("unexpected key: {key}"))?;
        let (namespace, name) = object
            .split_once('/')
            .ok_or_else(|| format!("unexpected key: {key}"))?;
        match prefix {
            "pod" => self.sync_pod(namespace, name).await,
            "claim" => self.sync_claim(namespace, name).await,
            _ => Err(format!("unexpected key prefix: {prefix}")),
        }
    }

    async fn sync_pod(&self, namespace: &str, name: &str) -> Result<(), String> {
        let Some(pod) = self.pods.get(namespace, name) else {
            let prefix = format!("{namespace}/{name}/");
            self.created.lock().unwrap().retain(|k, _| !k.starts_with(&prefix));
            return Ok(());
        };
        if pod.metadata.deletion_timestamp.is_some() {
            return Ok(());
        }
        let Some(dra) = pod.dra.as_deref() else {
            return Ok(());
        };
        if let Some(group) = &dra.in_pod_group {
            // Upstream does not retry this: the pod stays as it is until it changes.
            tracing::error!(
                "get PodGroup for Pod {namespace}/{name}: Pod is a member of PodGroup {group} but GenericWorkload feature is disabled"
            );
            return Ok(());
        }

        let mut new = vec![];
        for pc in dra.claims.iter() {
            if let Err(e) = self.handle_claim(&pod, pc, &mut new).await {
                let msg = format!("PodResourceClaim {}: {e}", pc.name);
                self.recorder.emit(
                    &Subject {
                        api_version: "v1",
                        kind: "Pod",
                        namespace,
                        name,
                        uid: uid(&pod),
                    },
                    Kind::Warning,
                    "FailedResourceClaimCreation",
                    msg,
                );
                return Err(format!("pod {namespace}/{name}, PodResourceClaim {}: {e}", pc.name));
            }
        }

        if !new.is_empty() {
            let path = format!(
                "/api/v1/namespaces/{namespace}/pods/{name}/status?fieldManager={FIELD_MANAGER}&force=true"
            );
            let body = status_apply_body(&pod, &new);
            let (st, resp) = call(&self.client, Method::PATCH, &path, Some(&body), APPLY).await?;
            if !(200..300).contains(&st) {
                return Err(format!(
                    "update pod {namespace}/{name} ResourceClaimStatuses: {}",
                    failed("PATCH", &path, st, &resp)
                ));
            }
            let mut created = self.created.lock().unwrap();
            for (pod_claim, _) in &new {
                created.remove(&created_key(namespace, name, uid(&pod), pod_claim));
            }
        }

        if node_name(&pod).is_empty() {
            return Ok(());
        }

        for pc in dra.claims.iter() {
            let (claim_name, check_owner) = match resolve(dra, pc) {
                Resolved::NotNeeded => continue,
                Resolved::Claim { name, check_owner } => (name, check_owner),
                Resolved::NotCreated => {
                    return Err(format!(
                        "pod \"{namespace}/{name}\": ResourceClaim not created yet"
                    ))
                }
                Resolved::Unsupported => return Err(unsupported(namespace, name, pc)),
            };
            let Some(claim) = self.claims.get(namespace, claim_name) else {
                return Ok(());
            };
            if check_owner && !claim.controlled_by(uid(&pod)) {
                return Err(not_owner(namespace, claim_name, name));
            }
            if needs_reservation(&pod, &claim) {
                self.reserve_for(&pod, namespace, claim_name).await?;
            }
        }
        Ok(())
    }

    async fn handle_claim(
        &self,
        pod: &Pod,
        pc: &PodClaim,
        new: &mut Vec<(Box<str>, Box<str>)>,
    ) -> Result<(), String> {
        let (namespace, name) = (ns(pod), &*pod.metadata.name);
        let dra = pod.dra.as_deref().expect("sync_pod checked");
        match resolve(dra, pc) {
            Resolved::Unsupported => {
                return Err(format!(
                    "checking for claim before creating it: {}",
                    unsupported(namespace, name, pc)
                ))
            }
            Resolved::NotNeeded => return Ok(()),
            Resolved::Claim { name: claim, check_owner } if !claim.is_empty() => {
                let owner = check_owner.then(|| uid(pod));
                if self.claim_exists(namespace, claim, owner).await? {
                    return Ok(());
                }
            }
            _ => {}
        }
        let Some(template) = pc.template_name.as_deref() else {
            return Ok(());
        };

        let created = created_key(namespace, name, uid(pod), &pc.name);
        let existing = self
            .created
            .lock()
            .unwrap()
            .get(&created)
            .cloned()
            .or_else(|| self.find_pod_claim(pod, pc));
        let claim_name = match existing {
            Some(n) => n,
            None => {
                let Some(t) = self.templates.get(namespace, template) else {
                    return Err(format!(
                        "resource claim template {template:?}: resourceclaimtemplate.resource.k8s.io \"{template}\" not found"
                    ));
                };
                let body = claim_body(pod, &pc.name, &t.spec);
                let path = format!("/apis/resource.k8s.io/v1/namespaces/{namespace}/resourceclaims");
                let (st, c) = call(&self.client, Method::POST, &path, Some(&body), JSON).await?;
                if !(200..300).contains(&st) {
                    return Err(format!(
                        "create ResourceClaim {}: {}",
                        body["metadata"]["generateName"].as_str().unwrap_or(""),
                        failed("POST", &path, st, &c)
                    ));
                }
                let n: Box<str> = c["metadata"]["name"].as_str().unwrap_or("").into();
                tracing::debug!("created ResourceClaim {namespace}/{n} for pod {name}");
                self.created.lock().unwrap().insert(created, n.clone());
                n
            }
        };
        new.push((pc.name.clone(), claim_name));
        Ok(())
    }

    /// Whether the claim exists and, for a generated one, is controlled by the pod; asks the
    /// apiserver when the cache does not have it.
    async fn claim_exists(
        &self,
        namespace: &str,
        name: &str,
        owner_uid: Option<&str>,
    ) -> Result<bool, String> {
        let claim = match self.claims.get(namespace, name) {
            Some(c) => c,
            None => {
                let path = format!("/apis/resource.k8s.io/v1/namespaces/{namespace}/resourceclaims/{name}");
                let (st, c) = call(&self.client, Method::GET, &path, None, JSON).await?;
                if st == 404 {
                    return Ok(false);
                }
                if !(200..300).contains(&st) {
                    return Err(failed("GET", &path, st, &c));
                }
                Arc::new(serde_json::from_value::<Claim>(c).map_err(|e| format!("claim: {e}"))?)
            }
        };
        match owner_uid {
            Some(uid) if !claim.controlled_by(uid) => {
                tracing::error!(
                    "ResourceClaim {namespace}/{name} that was created for the pod is no longer owned by it, creating a new one"
                );
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    /// A generated claim for this pod claim that exists already: tied to the pod by owner and to
    /// the pod claim by annotation.
    fn find_pod_claim(&self, pod: &Pod, pc: &PodClaim) -> Option<Box<str>> {
        self.claims.with(|s| {
            s.in_namespace(ns(pod))
                .find(|c| c.controlled_by(uid(pod)) && c.metadata.pod_claim.as_deref() == Some(&*pc.name))
                .map(|c| c.metadata.name.clone())
        })
    }

    async fn reserve_for(&self, pod: &Pod, namespace: &str, claim: &str) -> Result<(), String> {
        let path = format!("/apis/resource.k8s.io/v1/namespaces/{namespace}/resourceclaims/{claim}");
        let (st, mut live) = call(&self.client, Method::GET, &path, None, JSON).await?;
        if st == 404 {
            return Ok(());
        }
        if !(200..300).contains(&st) {
            return Err(failed("GET", &path, st, &live));
        }
        let reserved = serde_json::from_value::<Claim>(live.clone())
            .map_err(|e| format!("claim: {e}"))?;
        if !needs_reservation(pod, &reserved) {
            return Ok(());
        }
        let list = live["status"]["reservedFor"].take();
        let mut list = list.as_array().cloned().unwrap_or_default();
        list.push(pod_consumer(pod));
        live["status"]["reservedFor"] = Value::Array(list);
        let spath = format!("{path}/status");
        let (st, resp) = call(&self.client, Method::PUT, &spath, Some(&live), JSON).await?;
        if !(200..300).contains(&st) {
            return Err(format!(
                "reserve claim {namespace}/{claim}: {}",
                failed("PUT", &spath, st, &resp)
            ));
        }
        Ok(())
    }

    async fn sync_claim(&self, namespace: &str, name: &str) -> Result<(), String> {
        let Some(claim) = self.claims.get(namespace, name) else {
            return Ok(());
        };

        let mut stale: Vec<&str> = vec![];
        for r in &claim.status.reserved_for {
            if r.is_pod() && !self.pod_reservation_valid(namespace, r).await? {
                stale.push(&r.uid);
            }
        }
        let remaining = claim.status.reserved_for.len() - stale.len();
        if !stale.is_empty() {
            self.release(namespace, name, &stale).await?;
        } else if claim.metadata.has_finalizer
            && claim.metadata.deletion_timestamp.is_some()
            && remaining == 0
        {
            self.unblock_deletion(namespace, name).await?;
        }

        if remaining == 0 {
            // The garbage collector would delete a generated claim with its pod, but the pod
            // itself might not get deleted for a while.
            if let Some((pod_name, pod_uid)) = claim.owning_pod() {
                if let Some(pod) = self.pods.get(namespace, pod_name) {
                    if uid(&pod) != pod_uid || is_pod_done(&pod) {
                        let path = format!(
                            "/apis/resource.k8s.io/v1/namespaces/{namespace}/resourceclaims/{name}"
                        );
                        let (st, b) = call(&self.client, Method::DELETE, &path, None, JSON).await?;
                        if !(200..300).contains(&st) && st != 404 {
                            return Err(format!(
                                "delete unused generated claim {namespace}/{name}: {}",
                                failed("DELETE", &path, st, &b)
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the pod a claim is reserved for may still use it. A pod missing from the cache
    /// might only not be seen yet, so the apiserver decides.
    async fn pod_reservation_valid(&self, namespace: &str, r: &Consumer) -> Result<bool, String> {
        if self.deleted.lock().unwrap().has(&r.uid) {
            return Ok(false);
        }
        if let Some(pod) = self.pods.get(namespace, &r.name) {
            return Ok(uid(&pod) == &*r.uid && !is_pod_done(&pod));
        }
        let path = format!("/api/v1/namespaces/{namespace}/pods/{}", r.name);
        let (st, pod) = call(&self.client, Method::GET, &path, None, JSON).await?;
        match st {
            404 => Ok(false),
            200..=299 => Ok(pod["metadata"]["uid"].as_str() == Some(&r.uid)),
            _ => Err(failed("GET", &path, st, &pod)),
        }
    }

    /// Removes the reservations of the stale pods. The claim goes back to unallocated once
    /// nothing is left using it, and the delete protection goes with the allocation.
    async fn release(&self, namespace: &str, name: &str, stale: &[&str]) -> Result<(), String> {
        let path = format!("/apis/resource.k8s.io/v1/namespaces/{namespace}/resourceclaims/{name}");
        let (st, mut live) = call(&self.client, Method::GET, &path, None, JSON).await?;
        if st == 404 {
            return Ok(());
        }
        if !(200..300).contains(&st) {
            return Err(failed("GET", &path, st, &live));
        }
        let list = live["status"]["reservedFor"].take();
        let mut list = list.as_array().cloned().unwrap_or_default();
        let before = list.len();
        list.retain(|r| !r["uid"].as_str().is_some_and(|u| stale.contains(&u)));
        let changed = list.len() < before;
        let empty = list.is_empty();
        if empty {
            live["status"].as_object_mut().map(|s| s.remove("reservedFor"));
        } else {
            live["status"]["reservedFor"] = Value::Array(list);
        }
        if changed {
            if empty && has_finalizer(&live) {
                live["status"].as_object_mut().map(|s| s.remove("allocation"));
            }
            let spath = format!("{path}/status");
            let (st, resp) = call(&self.client, Method::PUT, &spath, Some(&live), JSON).await?;
            if !(200..300).contains(&st) {
                return Err(failed("PUT", &spath, st, &resp));
            }
            live = resp;
        }
        if has_finalizer(&live) && live["status"]["allocation"].is_null() {
            self.remove_finalizer(&path, live).await?;
        }
        Ok(())
    }

    /// A deleting claim nothing reserves: drop the allocation if any, then the delete
    /// protection.
    async fn unblock_deletion(&self, namespace: &str, name: &str) -> Result<(), String> {
        let path = format!("/apis/resource.k8s.io/v1/namespaces/{namespace}/resourceclaims/{name}");
        let (st, mut live) = call(&self.client, Method::GET, &path, None, JSON).await?;
        if st == 404 {
            return Ok(());
        }
        if !(200..300).contains(&st) {
            return Err(failed("GET", &path, st, &live));
        }
        let reserved = live["status"]["reservedFor"].as_array().is_some_and(|l| !l.is_empty());
        if reserved || !has_finalizer(&live) {
            return Ok(());
        }
        if !live["status"]["allocation"].is_null() {
            live["status"].as_object_mut().map(|s| s.remove("allocation"));
            let spath = format!("{path}/status");
            let (st, resp) = call(&self.client, Method::PUT, &spath, Some(&live), JSON).await?;
            if !(200..300).contains(&st) {
                return Err(failed("PUT", &spath, st, &resp));
            }
            live = resp;
        }
        self.remove_finalizer(&path, live).await
    }

    async fn remove_finalizer(&self, path: &str, mut claim: Value) -> Result<(), String> {
        if let Some(f) = claim["metadata"]["finalizers"].as_array_mut() {
            f.retain(|f| f.as_str() != Some(FINALIZER));
        }
        let (st, resp) = call(&self.client, Method::PUT, path, Some(&claim), JSON).await?;
        if (200..300).contains(&st) {
            Ok(())
        } else {
            Err(failed("PUT", path, st, &resp))
        }
    }
}

fn has_finalizer(claim: &Value) -> bool {
    claim["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|f| f.iter().any(|f| f.as_str() == Some(FINALIZER)))
}

fn unsupported(namespace: &str, pod: &str, pc: &PodClaim) -> String {
    format!(
        "pod \"{namespace}/{pod}\", spec.resourceClaim {:?}: none of the supported fields are set",
        pc.name
    )
}

fn not_owner(namespace: &str, claim: &str, pod: &str) -> String {
    format!("ResourceClaim {namespace}/{claim} was not created for Pod {namespace}/{pod} (Pod is not owner)")
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let pods = ctx.informers.informer::<Pod>(Config::new("/api/v1/pods"));
    let claims = ctx.informers.informer::<Claim>(Config::new(CLAIMS));
    let templates = ctx.informers.informer::<Template>(Config::new(TEMPLATES));
    pods.wait_synced().await?;
    claims.wait_synced().await?;
    templates.wait_synced().await?;

    let state = Arc::new(State {
        recorder: Recorder::new(ctx.client.clone(), COMPONENT),
        client: ctx.client.clone(),
        pods: pods.clone(),
        claims: claims.clone(),
        templates: templates.clone(),
        deleted: Mutex::new(UidCache { tick: 0, seen: HashMap::new() }),
        created: Mutex::default(),
    });
    let q = workqueue::queue();
    {
        let (s, q) = (state.clone(), q.clone());
        pods.subscribe(move |ev| match ev {
            Event::Applied { new, .. } => s.enqueue_pod(&q, new, false),
            Event::Deleted(p) => s.enqueue_pod(&q, p, true),
        });
    }
    {
        let (s, q) = (state.clone(), q.clone());
        claims.subscribe(move |ev| s.enqueue_claim(&q, ev.object(), matches!(ev, Event::Deleted(_))));
    }
    {
        let (s, q) = (state.clone(), q.clone());
        templates.subscribe(move |ev| {
            if let Event::Applied { new, .. } = ev {
                s.enqueue_template(&q, new);
            }
        });
    }
    let state = &state;
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |key| async move {
        state.sync(&key).await
    })
    .await
}

#[cfg(test)]
mod tests;
