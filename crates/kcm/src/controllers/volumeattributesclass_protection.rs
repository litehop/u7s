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

fn is_referenced<'a>(
    pvs: impl IntoIterator<Item = &'a Pv>,
    pvcs: impl IntoIterator<Item = &'a Pvc>,
    name: &str,
) -> bool {
    pvs.into_iter()
        .any(|p| p.spec.volume_attributes_class_name.as_deref() == Some(name))
        || pvcs.into_iter().any(|c| c.vac_names().any(|n| n == name))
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
        let step = plan(&vac, || {
            pvs.with(|s| is_referenced(s.iter(), std::iter::empty(), &name))
                || pvcs.with(|s| is_referenced(std::iter::empty(), s.iter(), &name))
        });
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
    fn a_claim_or_volume_naming_the_class_keeps_its_finalizer() {
        let claim = pvc(json!({"spec": {"volumeAttributesClassName": "gold"}, "status": {}}));
        let pv: Pv = serde_json::from_value(json!({"metadata": {"name": "v"},
            "spec": {"volumeAttributesClassName": "silver"}}))
        .unwrap();
        let deleted = vac(true, &[VAC_FINALIZER]);
        let step = |name: &str| {
            plan(&deleted, || is_referenced([&pv], [&claim], name))
        };
        assert_eq!(step("gold"), Step::None, "claim-referenced class must be kept");
        assert_eq!(step("silver"), Step::None, "pv-referenced class must be kept");
        assert_eq!(step("bronze"), Step::Remove, "unreferenced class is released");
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
