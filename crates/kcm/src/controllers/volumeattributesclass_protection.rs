//! Keeps `kubernetes.io/vac-protection` on every VolumeAttributesClass and removes it from a
//! deleted class once no PersistentVolume or claim references it (desired, applied or in-flight
//! modification), so a class a volume still depends on cannot disappear.
//!
//! Matches upstream's `vacprotection`. The apiserver stamps the finalizer on create; this
//! controller is the only thing that removes it, so without it a deleted class stays Terminating.

use super::Ctx;
use crate::{
    informer::{Config, Event},
    narrow::{Pv, Pvc, Vac},
    protection::{self, Step, VAC_FINALIZER},
    workqueue,
};
use hyper::Method;
use politeia::HyperApiClient;
use serde::Deserialize;
use std::collections::BTreeSet;

pub const NAME: &str = "volumeattributesclass-protection-controller";
const WORKERS: usize = 1;

pub fn plan(vac: &Vac, referenced: impl FnOnce() -> bool) -> Step {
    protection::step(
        vac.metadata.deletion_timestamp.is_some(),
        &vac.metadata.finalizers,
        VAC_FINALIZER,
        || Ok(referenced()),
    )
    .expect("infallible usage check")
}

/// The classes `old` referenced that `new` no longer does; those may now be deletable.
fn released<'a>(old: &'a Pvc, new: &'a Pvc) -> impl Iterator<Item = &'a str> {
    let keep: BTreeSet<&str> = new.vac_names().collect();
    old.vac_names().filter(move |n| !keep.contains(n))
}

#[derive(Deserialize)]
struct Items<T> {
    items: Vec<T>,
}

/// Whether the live PV/PVC lists reference `name`. The informer caches can lag a just-created
/// claim behind the class's deletion event, so releasing is never decided on them alone.
pub fn referenced_in(pvcs_json: &str, pvs_json: &str, name: &str) -> Result<bool, String> {
    let pvcs: Items<Pvc> = serde_json::from_str(pvcs_json).map_err(|e| format!("pvc list: {e}"))?;
    let pvs: Items<Pv> = serde_json::from_str(pvs_json).map_err(|e| format!("pv list: {e}"))?;
    Ok(pvcs.items.iter().any(|c| c.vac_names().any(|n| n == name))
        || pvs
            .items
            .iter()
            .any(|p| p.spec.volume_attributes_class_name.as_deref() == Some(name)))
}

async fn live_list(client: &HyperApiClient, path: &str) -> Result<String, String> {
    let (st, body) = client
        .request(Method::GET, path, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if st.is_success() {
        Ok(body)
    } else {
        Err(format!("GET {path}: HTTP {st}: {body}"))
    }
}

async fn live_referenced(client: &HyperApiClient, name: &str) -> Result<bool, String> {
    let pvcs = live_list(client, "/api/v1/persistentvolumeclaims").await?;
    let pvs = live_list(client, "/api/v1/persistentvolumes").await?;
    referenced_in(&pvcs, &pvs, name)
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let vacs = ctx.informers.informer::<Vac>(Config::new(
        "/apis/storage.k8s.io/v1/volumeattributesclasses",
    ));
    let pvcs = ctx
        .informers
        .informer::<Pvc>(Config::new("/api/v1/persistentvolumeclaims"));
    let pvs = ctx
        .informers
        .informer::<Pv>(Config::new("/api/v1/persistentvolumes"));
    let q_vac = q.clone();
    vacs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            let m = &new.metadata;
            if protection::needs_sync(m.deletion_timestamp.is_some(), &m.finalizers, VAC_FINALIZER)
            {
                q_vac.add(m.name.clone());
            }
        }
    });
    let q_pvc = q.clone();
    pvcs.subscribe(move |ev| match ev {
        Event::Applied { old: Some(old), new } => released(old, new).for_each(|n| q_pvc.add(n)),
        Event::Applied { old: None, .. } => {}
        Event::Deleted(pvc) => pvc.vac_names().for_each(|n| q_pvc.add(n)),
    });
    let q_pv = q.clone();
    pvs.subscribe(move |ev| {
        let name = |pv: &Pv| pv.spec.volume_attributes_class_name.clone();
        match ev {
            Event::Applied { old: Some(old), new } => {
                if let Some(n) = name(old).filter(|n| Some(n) != name(new).as_ref()) {
                    q_pv.add(n);
                }
            }
            Event::Applied { old: None, .. } => {}
            Event::Deleted(pv) => {
                if let Some(n) = name(pv) {
                    q_pv.add(n);
                }
            }
        }
    });
    vacs.wait_synced().await?;
    pvcs.wait_synced().await?;
    pvs.wait_synced().await?;
    let (client, vacs, pvcs, pvs) = (&ctx.client, &vacs, &pvcs, &pvs);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |name| async move {
        let Some(vac) = vacs.get("", &name) else {
            return Ok(());
        };
        let m = &vac.metadata;
        let cached = pvs.with(|s| {
            s.iter()
                .any(|p| p.spec.volume_attributes_class_name.as_deref() == Some(&name))
        }) || pvcs.with(|s| s.iter().any(|c| c.vac_names().any(|n| n == name)));
        let releasing =
            m.deletion_timestamp.is_some() && m.finalizers.iter().any(|f| f == VAC_FINALIZER);
        let referenced = if releasing && !cached {
            live_referenced(client, &name).await?
        } else {
            cached
        };
        let step = plan(&vac, || referenced);
        protection::apply(
            client,
            &format!("/apis/storage.k8s.io/v1/volumeattributesclasses/{name}"),
            step,
            &m.finalizers,
            VAC_FINALIZER,
            m.resource_version.as_deref().unwrap_or(""),
        )
        .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vac(deleting: bool, finalizers: &[&str]) -> Vac {
        let ts = deleting.then_some("2026-01-01T00:00:00Z");
        serde_json::from_value(json!({"metadata": {"name": "gold",
            "deletionTimestamp": ts, "finalizers": finalizers}}))
        .unwrap()
    }

    fn pvc(v: serde_json::Value) -> Pvc {
        serde_json::from_value(json!({"metadata": {"name": "c"}, "spec": v["spec"],
            "status": v["status"]}))
        .unwrap()
    }

    #[test]
    fn referenced_class_keeps_its_finalizer_when_deleted() {
        assert_eq!(plan(&vac(true, &[VAC_FINALIZER]), || true), Step::None);
        assert_eq!(plan(&vac(true, &[VAC_FINALIZER]), || false), Step::Remove);
    }

    #[test]
    fn unstamped_class_gets_the_finalizer() {
        assert_eq!(plan(&vac(false, &[]), || panic!("not asked")), Step::Add);
    }

    #[test]
    fn claim_references_cover_desired_applied_and_in_flight_classes() {
        let c = pvc(json!({
            "spec": {"volumeAttributesClassName": "a"},
            "status": {"currentVolumeAttributesClassName": "b",
                       "modifyVolumeStatus": {"targetVolumeAttributesClassName": "c"}}}));
        let names: Vec<_> = c.vac_names().collect();
        assert_eq!(
            names,
            ["a", "b", "c"],
            "a class mid-modification must stay protected or the resizer loses its target"
        );
    }

    #[test]
    fn live_lists_protect_a_class_the_lagging_cache_has_not_seen_referenced() {
        let claims = json!({"items": [{"metadata": {"name": "c"},
            "spec": {"volumeAttributesClassName": "gold"}}]})
        .to_string();
        let volumes = json!({"items": [{"metadata": {"name": "v"},
            "spec": {"volumeAttributesClassName": "silver"}}]})
        .to_string();
        let none = json!({"items": []}).to_string();
        assert!(referenced_in(&claims, &none, "gold").unwrap(), "claim ref");
        assert!(referenced_in(&none, &volumes, "silver").unwrap(), "pv ref");
        assert!(!referenced_in(&claims, &volumes, "bronze").unwrap());
        assert!(
            referenced_in("garbage", &none, "gold").is_err(),
            "an unreadable list must never read as unreferenced"
        );
    }

    #[test]
    fn only_classes_a_claim_stopped_referencing_are_requeued() {
        let old = pvc(json!({"spec": {"volumeAttributesClassName": "a"},
            "status": {"currentVolumeAttributesClassName": "b"}}));
        let new = pvc(json!({"spec": {"volumeAttributesClassName": "b"},
            "status": {"currentVolumeAttributesClassName": "b"}}));
        assert_eq!(released(&old, &new).collect::<Vec<_>>(), ["a"]);
    }
}
