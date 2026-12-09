//! Binds PersistentVolumeClaims to PersistentVolumes and tracks volume phases. u7s serves CSI
//! storage: without this no claim ever binds, whether to a static volume or to one an external
//! provisioner created for it.
//!
//! Matches upstream's `persistentvolume` controller for what u7s runs: static matching and
//! pre-binding, binding a volume the provisioner reserved for a claim, handing unmatched claims
//! of an out-of-tree class to their provisioner, delayed binding, Lost and Released handling.
//! Not ported: in-tree provisioners, deleters and recyclers, CSI migration and
//! `PersistentVolumeClaimUnusedSinceTime`; a request for one of those is reported, never ignored.

pub mod plan;

use super::Ctx;
use crate::{
    api::{merge_patch, require_rv, update_live, MERGE_PATCH},
    events::{Kind, Recorder, Subject},
    informer::{Config, Event, Informer, Object},
    narrow::{Pv, Pvc, StorageClass},
    workqueue::{self, Queue},
};
use hyper::{Method, StatusCode};
use plan::*;
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};

pub const NAME: &str = "persistentvolume-binder-controller";
const COMPONENT: &str = "persistentvolume-controller";
/// Upstream's `--pvclaimbinder-sync-period`.
const RESYNC: Duration = Duration::from_secs(15);
const PV_KEY: &str = "pv:";
const PVC_KEY: &str = "pvc:";

/// The status patch that moves `claim` to `phase` for `pv`, `None` if nothing changes. Without a
/// volume the claim forgets what it learned from one, as upstream's `updateClaimStatus`.
pub fn claim_status_patch(claim: &Claim, phase: &str, pv: Option<&Pv>) -> Option<Value> {
    let mut status = serde_json::Map::new();
    let phase_changes = claim.phase() != phase;
    if phase_changes {
        status.insert("phase".into(), json!(phase));
    }
    match pv {
        None => {
            if !claim.status.access_modes.is_empty() {
                status.insert("accessModes".into(), Value::Null);
            }
            if !claim.status.capacity.is_empty() {
                status.insert("capacity".into(), Value::Null);
            }
            if claim.status.current_volume_attributes_class_name.is_some() {
                status.insert("currentVolumeAttributesClassName".into(), Value::Null);
            }
        }
        Some(pv) => {
            if claim.status.access_modes != pv.spec.access_modes {
                status.insert("accessModes".into(), json!(pv.spec.access_modes));
            }
            if phase_changes && claim.status.capacity != pv.spec.capacity {
                status.insert("capacity".into(), json!(pv.spec.capacity));
            }
            if claim.phase() == "Pending"
                && phase == "Bound"
                && claim.status.current_volume_attributes_class_name
                    != pv.spec.volume_attributes_class_name
            {
                status.insert(
                    "currentVolumeAttributesClassName".into(),
                    json!(pv.spec.volume_attributes_class_name),
                );
            }
        }
    }
    (!status.is_empty()).then(|| json!({"status": status}))
}

fn claim_ref(claim: &Claim) -> Value {
    json!({"kind": "PersistentVolumeClaim", "apiVersion": "v1",
        "namespace": claim.metadata.namespace, "name": claim.metadata.name,
        "uid": claim.metadata.uid, "resourceVersion": claim.metadata.resource_version})
}

/// The patch reserving `pv` for `claim`, `None` if it already is. `bound_by_controller` marks a
/// reservation the controller made, so it knows to undo it when the claim goes away.
pub fn reserve_patch(pv: &Pv, claim: &Claim) -> Option<Value> {
    let current = pv.spec.claim_ref.as_ref();
    let ref_ok = current.is_some_and(|r| {
        r.name == claim.metadata.name
            && r.namespace == claim.metadata.namespace
            && r.uid == claim.metadata.uid
    });
    let mark = !is_bound_to(pv, claim) && !pv.metadata.annotations.contains_key(ANN_BOUND_BY_CONTROLLER);
    if ref_ok && !mark {
        return None;
    }
    let mut meta = json!({"resourceVersion": pv.metadata.resource_version});
    if mark {
        meta["annotations"] = json!({ANN_BOUND_BY_CONTROLLER: "yes"});
    }
    let mut body = json!({"metadata": meta});
    if !ref_ok {
        body["spec"] = json!({"claimRef": claim_ref(claim)});
    }
    Some(body)
}

/// The patch recording the binding on the claim, `None` if it is recorded.
pub fn claim_bind_patch(claim: &Claim, pv_name: &str) -> Option<Value> {
    let set_volume = claim.spec.volume_name != pv_name;
    let complete = !claim.metadata.annotations.contains_key(ANN_BIND_COMPLETED);
    if !set_volume && !complete {
        return None;
    }
    let mut ann = serde_json::Map::new();
    if set_volume && !claim.metadata.annotations.contains_key(ANN_BOUND_BY_CONTROLLER) {
        ann.insert(ANN_BOUND_BY_CONTROLLER.into(), json!("yes"));
    }
    if complete {
        ann.insert(ANN_BIND_COMPLETED.into(), json!("yes"));
    }
    let mut body = json!({"metadata": {
        "resourceVersion": claim.metadata.resource_version, "annotations": ann}});
    if set_volume {
        body["spec"] = json!({"volumeName": pv_name});
    }
    Some(body)
}

struct Binder<'a> {
    client: &'a HyperApiClient,
    recorder: &'a Recorder,
    pvs: &'a Informer<Pv>,
    classes: &'a Informer<StorageClass>,
    queue: &'a Queue,
}

async fn send(
    client: &HyperApiClient,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<(StatusCode, String), String> {
    client
        .request_with_content_type(method, path, body.map(Value::to_string), MERGE_PATCH)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Upstream's `Update` and `UpdateStatus`: GET the object, apply `change` as a merge patch and PUT
/// it to `path` (a `/status` path updates the subresource). A `resourceVersion` in `change` pins
/// the write to the version the decision was made on, so a concurrent writer makes the PUT answer
/// 409, which is returned for the work queue's rate-limited requeue, exactly as upstream returns
/// the conflict from its sync. Returns the written object's resourceVersion, which the next write to
/// the same object must pin: the cached copy is stale after it.
async fn update(client: &HyperApiClient, path: &str, change: &Value) -> Result<String, String> {
    require_pinned(path, change)?;
    let object = path.strip_suffix("/status").unwrap_or(path);
    update_live(client, object, path, |live| merge_patch(live, change))
        .await?
        .and_then(|o| o["metadata"]["resourceVersion"].as_str().map(str::to_owned))
        .ok_or_else(|| format!("{path}: not found or written without a resourceVersion"))
}

/// A null or absent `metadata.resourceVersion` in `change` would delete the pin in the merge
/// patch and turn the PUT into an unconditional overwrite.
fn require_pinned(path: &str, change: &Value) -> Result<(), String> {
    require_rv(path, change["metadata"]["resourceVersion"].as_str()).map(|_| ())
}

fn unbind_patch(pv: &Pv) -> Value {
    let rv = &pv.metadata.resource_version;
    if pv.metadata.annotations.contains_key(ANN_BOUND_BY_CONTROLLER) {
        json!({"metadata": {"resourceVersion": rv,
                            "annotations": {ANN_BOUND_BY_CONTROLLER: null}},
               "spec": {"claimRef": null}})
    } else {
        json!({"metadata": {"resourceVersion": rv}, "spec": {"claimRef": {"uid": ""}}})
    }
}

fn assign_class_patch(claim: &Claim, class: &str) -> Value {
    json!({"metadata": {"resourceVersion": claim.metadata.resource_version},
           "spec": {"storageClassName": class}})
}

fn provisioner_patch(claim: &Claim, provisioner: &str) -> Value {
    json!({"metadata": {
        "resourceVersion": claim.metadata.resource_version,
        "annotations": {ANN_BETA_STORAGE_PROVISIONER: provisioner,
                        ANN_STORAGE_PROVISIONER: provisioner}}})
}

fn claim_rv(c: &Claim) -> Result<String, String> {
    require_rv(&c.metadata.name, c.metadata.resource_version.as_deref()).map(str::to_owned)
}

fn cached_rv(pv: &Pv) -> Result<String, String> {
    require_rv(&pv.metadata.name, pv.metadata.resource_version.as_deref()).map(str::to_owned)
}

/// Pins a status write to the resourceVersion its decision was made on.
fn pin(mut patch: Value, rv: &str) -> Value {
    patch["metadata"] = json!({"resourceVersion": rv});
    patch
}

fn volume_phase_patch(phase: &str, message: &str, rv: &str) -> Value {
    pin(json!({"status": {"phase": phase, "message": message}}), rv)
}

fn pv_path(name: &str) -> String {
    format!("/api/v1/persistentvolumes/{name}")
}

fn claim_path(ns: &str, name: &str) -> String {
    format!("/api/v1/namespaces/{ns}/persistentvolumeclaims/{name}")
}

impl Binder<'_> {
    async fn live_claim(&self, ns: &str, name: &str) -> Result<Option<Claim>, String> {
        let path = claim_path(ns, name);
        let (st, body) = send(self.client, Method::GET, &path, None).await?;
        if st == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !st.is_success() {
            return Err(format!("GET {path}: HTTP {st}: {body}"));
        }
        serde_json::from_str(&body)
            .map(Some)
            .map_err(|e| format!("GET {path}: {e}"))
    }

    fn claim_event(&self, c: &Claim, warning: bool, reason: &str, message: String) {
        self.recorder.emit(
            &Subject {
                api_version: "v1",
                kind: "PersistentVolumeClaim",
                namespace: &c.metadata.namespace,
                name: &c.metadata.name,
                uid: &c.metadata.uid,
            },
            if warning { Kind::Warning } else { Kind::Normal },
            reason,
            message,
        );
    }

    fn volume_event(&self, pv: &Pv, warning: bool, reason: &str, message: String) {
        self.recorder.emit(
            &Subject {
                api_version: "v1",
                kind: "PersistentVolume",
                namespace: "",
                name: &pv.metadata.name,
                uid: pv.metadata.uid.as_deref().unwrap_or(""),
            },
            if warning { Kind::Warning } else { Kind::Normal },
            reason,
            message,
        );
    }

    /// `rv` is the claim's latest resourceVersion: the live read, or what our own earlier write returned.
    async fn set_claim_phase(
        &self,
        c: &Claim,
        phase: &str,
        pv: Option<&Pv>,
        rv: &str,
    ) -> Result<(), String> {
        match claim_status_patch(c, phase, pv) {
            Some(p) => {
                update(
                    self.client,
                    &format!("{}/status", claim_path(&c.metadata.namespace, &c.metadata.name)),
                    &pin(p, rv),
                )
                .await
                .map(|_| ())
            }
            None => Ok(()),
        }
    }

    /// Writes the phase pinned to `rv`, the volume's latest resourceVersion (the cached one, or what
    /// our own earlier write returned), and returns the version a follow-up write must pin.
    async fn set_volume_phase(
        &self,
        pv: &Pv,
        phase: &str,
        message: &str,
        rv: String,
    ) -> Result<String, String> {
        if pv.status.phase.as_deref() == Some(phase) {
            return Ok(rv);
        }
        update(
            self.client,
            &format!("{}/status", pv_path(&pv.metadata.name)),
            &volume_phase_patch(phase, message, &rv),
        )
        .await
    }

    async fn bind(&self, pv: &Pv, claim: &Claim) -> Result<(), String> {
        let mut pv_rv = cached_rv(pv)?;
        if let Some(p) = reserve_patch(pv, claim) {
            pv_rv = update(self.client, &pv_path(&pv.metadata.name), &p).await?;
        }
        self.set_volume_phase(pv, "Bound", "", pv_rv).await?;
        let mut claim_rv = claim_rv(claim)?;
        if let Some(p) = claim_bind_patch(claim, &pv.metadata.name) {
            claim_rv = update(
                self.client,
                &claim_path(&claim.metadata.namespace, &claim.metadata.name),
                &p,
            )
            .await?;
        }
        self.set_claim_phase(claim, "Bound", Some(pv), &claim_rv).await
    }

    async fn sync_claim(&self, ns: &str, name: &str) -> Result<(), String> {
        let Some(claim) = self.live_claim(ns, name).await? else {
            return Ok(());
        };
        let pvs: Vec<Arc<Pv>> = self.pvs.with(|s| s.iter_arc().cloned().collect());
        let classes: Vec<Arc<StorageClass>> =
            self.classes.with(|s| s.iter_arc().cloned().collect());
        match plan_claim(&claim, &pvs, &classes)? {
            ClaimPlan::Bind(v) => {
                let pv = pvs
                    .iter()
                    .find(|p| p.metadata.name == v)
                    .ok_or_else(|| format!("volume {v} vanished from the cache"))?;
                self.bind(pv, &claim).await
            }
            ClaimPlan::AssignClass(class) => {
                update(
                    self.client,
                    &claim_path(ns, name),
                    &assign_class_patch(&claim, &class),
                )
                .await
                .map(|_| ())
            }
            ClaimPlan::Pending(event) => {
                if let Some((warning, reason, message)) = event {
                    self.claim_event(&claim, warning, reason, message);
                }
                self.set_claim_phase(&claim, "Pending", None, &claim_rv(&claim)?).await
            }
            ClaimPlan::Provision { provisioner } => {
                if !claim.metadata.annotations.contains_key(ANN_STORAGE_PROVISIONER) {
                    update(
                        self.client,
                        &claim_path(ns, name),
                        &provisioner_patch(&claim, &provisioner),
                    )
                    .await?;
                }
                self.claim_event(
                    &claim,
                    false,
                    "ExternalProvisioning",
                    format!(
                        "Waiting for a volume to be created either by the external provisioner '{provisioner}' or manually by the system administrator. If volume creation is delayed, please verify that the provisioner is running and correctly registered."
                    ),
                );
                Ok(())
            }
            ClaimPlan::Lost(reason, message) => {
                if claim.phase() != "Lost" {
                    self.set_claim_phase(&claim, "Lost", None, &claim_rv(&claim)?).await?;
                    self.claim_event(&claim, true, reason, message.into());
                }
                Ok(())
            }
            ClaimPlan::Fail { reason, message } => {
                self.claim_event(&claim, true, reason, message);
                Ok(())
            }
        }
    }

    async fn sync_volume(&self, name: &str) -> Result<(), String> {
        let Some(pv) = self.pvs.get("", name) else {
            return Ok(());
        };
        let claim = match pv.spec.claim_ref.as_ref().filter(|r| !r.uid.is_empty()) {
            Some(r) => self
                .live_claim(&r.namespace, &r.name)
                .await?
                .filter(|c| c.metadata.uid == r.uid),
            None => None,
        };
        match plan_volume(&pv, claim.as_ref()) {
            VolumePlan::SetPhase(p) => {
                self.set_volume_phase(&pv, p, "", cached_rv(&pv)?).await.map(|_| ())
            }
            VolumePlan::Release => {
                let mut pv_rv = cached_rv(&pv)?;
                if !matches!(pv.status.phase.as_deref(), Some("Released" | "Failed")) {
                    pv_rv = self.set_volume_phase(&pv, "Released", "", pv_rv).await?;
                }
                match reclaim(&pv) {
                    Reclaim::Nothing => Ok(()),
                    Reclaim::Fail { reason, message } => {
                        if pv.status.phase.as_deref() != Some("Failed") {
                            update(
                                self.client,
                                &format!("{}/status", pv_path(name)),
                                &volume_phase_patch("Failed", &message, &pv_rv),
                            )
                            .await?;
                            self.volume_event(&pv, true, reason, message);
                        }
                        Ok(())
                    }
                }
            }
            VolumePlan::KickClaim => {
                if let Some(r) = &pv.spec.claim_ref {
                    self.queue.add(format!("{PVC_KEY}{}/{}", r.namespace, r.name));
                }
                Ok(())
            }
            VolumePlan::ModeMismatch => {
                if let (Some(c), Some(r)) = (&claim, &pv.spec.claim_ref) {
                    self.volume_event(
                        &pv,
                        true,
                        "VolumeMismatch",
                        format!("Cannot bind PersistentVolume to requested PersistentVolumeClaim {:?} due to incompatible volumeMode.", r.name),
                    );
                    self.claim_event(
                        c,
                        true,
                        "VolumeMismatch",
                        format!("Cannot bind PersistentVolume {name:?} to requested PersistentVolumeClaim due to incompatible volumeMode."),
                    );
                }
                Ok(())
            }
            VolumePlan::Unbind => {
                let rv = update(self.client, &pv_path(name), &unbind_patch(&pv)).await?;
                update(
                    self.client,
                    &format!("{}/status", pv_path(name)),
                    &volume_phase_patch("Available", "", &rv),
                )
                .await
                .map(|_| ())
            }
        }
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let pvs = ctx
        .informers
        .informer::<Pv>(Config::new("/api/v1/persistentvolumes"));
    let pvcs = ctx
        .informers
        .informer::<Pvc>(Config::new("/api/v1/persistentvolumeclaims"));
    let classes = ctx.informers.informer::<StorageClass>(Config::new(
        "/apis/storage.k8s.io/v1/storageclasses",
    ));

    let enqueue_unbound_claims = {
        let (q, pvcs) = (q.clone(), pvcs.clone());
        move || {
            pvcs.with(|s| {
                for c in s.iter().filter(|c| !c.status.bound) {
                    q.add(format!("{PVC_KEY}{}/{}", c.namespace(), c.name()));
                }
            })
        }
    };

    let (q_pv, wake) = (q.clone(), enqueue_unbound_claims.clone());
    pvs.subscribe(move |ev| match ev {
        Event::Applied { new, .. } => {
            q_pv.add(format!("{PV_KEY}{}", new.metadata.name));
            if new.spec.claim_ref.is_none() {
                wake();
            }
        }
        Event::Deleted(pv) => {
            if let Some(r) = &pv.spec.claim_ref {
                q_pv.add(format!("{PVC_KEY}{}/{}", r.namespace, r.name));
            }
        }
    });
    let (q_pvc, pvs_pvc) = (q.clone(), pvs.clone());
    pvcs.subscribe(move |ev| match ev {
        Event::Applied { new, .. } => q_pvc.add(format!("{PVC_KEY}{}/{}", new.namespace(), new.name())),
        Event::Deleted(c) => pvs_pvc.with(|s| {
            for pv in s.iter().filter(|pv| {
                pv.spec
                    .claim_ref
                    .as_ref()
                    .is_some_and(|r| r.namespace == c.namespace() && r.name == c.name())
            }) {
                q_pvc.add(format!("{PV_KEY}{}", pv.metadata.name));
            }
        }),
    });
    pvs.wait_synced().await?;
    pvcs.wait_synced().await?;
    classes.wait_synced().await?;

    let recorder = Recorder::new(ctx.client.clone(), COMPONENT);
    let binder = Binder {
        client: &ctx.client,
        recorder: &recorder,
        pvs: &pvs,
        classes: &classes,
        queue: &q,
    };
    let binder = &binder;
    let resync = {
        let (q, pvs) = (q.clone(), pvs.clone());
        async move {
            let mut tick = tokio::time::interval(RESYNC);
            loop {
                tick.tick().await;
                enqueue_unbound_claims();
                pvs.with(|s| {
                    for pv in s.iter().filter(|p| p.status.phase.as_deref() != Some("Bound")) {
                        q.add(format!("{PV_KEY}{}", pv.metadata.name));
                    }
                });
            }
        }
    };
    // One worker: a claim sync and a volume sync of the same pair must never interleave.
    let serve = workqueue::serve(NAME, q.clone(), 1, workqueue::RETRY, |key| async move {
        if let Some(name) = key.strip_prefix(PV_KEY) {
            binder.sync_volume(name).await
        } else if let Some(k) = key.strip_prefix(PVC_KEY) {
            let (ns, name) = k.split_once('/').ok_or(format!("bad key {key:?}"))?;
            binder.sync_claim(ns, name).await
        } else {
            Err(format!("bad key {key:?}"))
        }
    });
    tokio::select! {
        r = serve => r,
        () = resync => Err("resync ended".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(v: Value) -> Claim {
        let mut base = json!({"metadata": {"name": "c", "namespace": "n", "uid": "cu",
            "resourceVersion": "5"}, "spec": {}, "status": {"phase": "Pending"}});
        for (k, val) in v.as_object().unwrap() {
            base[k] = val.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    fn pv(v: Value) -> Pv {
        let mut base = json!({"metadata": {"name": "v", "resourceVersion": "9"},
            "spec": {"capacity": {"storage": "1Gi"}, "accessModes": ["ReadWriteOnce"]}});
        for (k, val) in v.as_object().unwrap() {
            base[k] = val.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_claim_without_a_resource_version_is_refused_not_written_unpinned() {
        let mut c = claim(json!({}));
        assert_eq!(claim_rv(&c).unwrap(), "5");
        c.metadata.resource_version = None;
        assert!(
            claim_rv(&c).is_err(),
            "an empty pin would turn the status PUT into an unconditional overwrite"
        );
    }

    #[test]
    fn a_spec_write_from_a_cached_object_without_a_resource_version_is_refused_not_sent_unconditionally()
    {
        let mut v = pv(json!({"spec": {"claimRef": {"uid": "u"}}}));
        v.metadata.resource_version = None;
        let mut c = claim(json!({}));
        c.metadata.resource_version = None;
        let mut bound_by_us = v.clone();
        bound_by_us.metadata.annotations.insert(ANN_BOUND_BY_CONTROLLER.into(), "yes".into());
        for (what, patch) in [
            ("unbind", unbind_patch(&v)),
            ("unbind of a controller-made reservation", unbind_patch(&bound_by_us)),
            ("reserve", reserve_patch(&v, &claim(json!({}))).unwrap()),
            ("claim bind", claim_bind_patch(&c, "other").unwrap()),
            ("assign class", assign_class_patch(&c, "gold")),
            ("provisioner annotations", provisioner_patch(&c, "csi.example")),
        ] {
            assert!(
                require_pinned("p", &patch).is_err(),
                "{what}: a null resourceVersion deletes the pin, so the PUT overwrites a concurrent bind and orphans a claim"
            );
        }
        assert!(require_pinned("p", &unbind_patch(&pv(json!({})))).is_ok());
    }

    #[tokio::test]
    async fn update_refuses_an_unpinned_change_before_any_request() {
        let dir = std::env::temp_dir().join(format!("u7s-pvb-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
        let d = dir.display();
        let kubeconfig = dir.join("kubeconfig");
        std::fs::write(
            &kubeconfig,
            format!(
                "server: https://127.0.0.1:1\ncertificate-authority: {d}/cert.pem\n\
                 client-certificate: {d}/cert.pem\nclient-key: {d}/key.pem\n"
            ),
        )
        .unwrap();
        let client = politeia::kubeconfig_client(kubeconfig.to_str().unwrap()).unwrap();
        let mut v = pv(json!({}));
        v.metadata.resource_version = None;
        let err = update(&client, "/api/v1/persistentvolumes/v", &unbind_patch(&v))
            .await
            .unwrap_err();
        assert!(
            err.contains("no resourceVersion"),
            "update() must apply the pin guard (the server is unreachable, so any request \
             would fail differently); got: {err}"
        );
    }

    #[test]
    fn a_status_write_decided_on_a_stale_cache_carries_the_cached_version_so_the_apiserver_rejects_it()
    {
        let live_after_another_writer = json!({"metadata": {"name": "v", "resourceVersion": "12"},
            "spec": {"claimRef": {"uid": "someone-else"}}, "status": {"phase": "Bound"}});
        for patch in [
            volume_phase_patch("Released", "", "9"),
            volume_phase_patch("Failed", "no recycler", "9"),
            volume_phase_patch("Available", "", "9"),
            pin(
                claim_status_patch(&claim(json!({})), "Bound", Some(&pv(json!({})))).unwrap(),
                "9",
            ),
        ] {
            let mut put = live_after_another_writer.clone();
            merge_patch(&mut put, &patch);
            assert_eq!(
                put["metadata"]["resourceVersion"], "9",
                "the PUT carried the live version, so a stale decision overwrote newer state: {patch}"
            );
        }
    }

    #[test]
    fn binding_a_free_volume_reserves_it_and_marks_the_controller_as_owner_of_the_reservation() {
        let p = reserve_patch(&pv(json!({})), &claim(json!({}))).unwrap();
        assert_eq!(p["spec"]["claimRef"]["uid"], "cu");
        assert_eq!(
            p["metadata"]["annotations"][ANN_BOUND_BY_CONTROLLER], "yes",
            "without the mark an unbind would keep the reservation forever"
        );
        assert_eq!(p["metadata"]["resourceVersion"], "9", "two claims racing for one volume must conflict");
    }

    #[test]
    fn volume_the_provisioner_reserved_is_not_marked_and_not_rewritten() {
        let reserved = pv(json!({"spec": {"capacity": {"storage": "1Gi"},
            "accessModes": ["ReadWriteOnce"],
            "claimRef": {"namespace": "n", "name": "c", "uid": "cu"}}}));
        assert!(reserve_patch(&reserved, &claim(json!({}))).is_none());
    }

    #[test]
    fn claim_is_stamped_bind_completed_and_never_re_stamped() {
        let p = claim_bind_patch(&claim(json!({})), "v").unwrap();
        assert_eq!(p["spec"]["volumeName"], "v");
        assert_eq!(p["metadata"]["annotations"][ANN_BIND_COMPLETED], "yes");
        let done = claim(json!({"spec": {"volumeName": "v"},
            "metadata": {"name": "c", "namespace": "n", "uid": "cu",
                         "annotations": {ANN_BIND_COMPLETED: "yes"}}}));
        assert!(claim_bind_patch(&done, "v").is_none());
    }

    #[test]
    fn bound_status_copies_capacity_and_access_modes_from_the_volume() {
        let p = claim_status_patch(&claim(json!({})), "Bound", Some(&pv(json!({})))).unwrap();
        assert_eq!(p["status"]["phase"], "Bound");
        assert_eq!(p["status"]["capacity"]["storage"], "1Gi");
        assert_eq!(p["status"]["accessModes"][0], "ReadWriteOnce");
    }

    #[test]
    fn settled_claim_status_is_not_rewritten() {
        let bound = claim(json!({"status": {"phase": "Bound", "accessModes": ["ReadWriteOnce"],
            "capacity": {"storage": "1Gi"}}}));
        assert!(claim_status_patch(&bound, "Bound", Some(&pv(json!({})))).is_none());
    }

    #[test]
    fn pending_clears_what_a_previous_volume_taught_the_claim() {
        let lost = claim(json!({"status": {"phase": "Bound", "accessModes": ["ReadWriteOnce"],
            "capacity": {"storage": "1Gi"}}}));
        let p = claim_status_patch(&lost, "Lost", None).unwrap();
        assert_eq!(p["status"]["phase"], "Lost");
        assert!(p["status"]["capacity"].is_null() && p["status"]["accessModes"].is_null());
    }
}
