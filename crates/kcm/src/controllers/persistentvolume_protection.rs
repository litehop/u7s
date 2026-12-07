//! Keeps `kubernetes.io/pv-protection` on every PersistentVolume and removes it once a deleted
//! PV is no longer Bound, so a PV a claim still uses is never removed from under it.
//!
//! Matches upstream's `pvprotection`: the finalizer is added to PVs the apiserver did not stamp,
//! and "in use" is exactly `status.phase == Bound`.

use super::Ctx;
use crate::{
    informer::{Config, Event},
    narrow::Pv,
    protection::{self, Step, PV_FINALIZER},
    workqueue,
};

pub const NAME: &str = "persistentvolume-protection-controller";
const WORKERS: usize = 1;

pub fn plan(pv: &Pv) -> Step {
    protection::step(
        pv.metadata.deletion_timestamp.is_some(),
        &pv.metadata.finalizers,
        PV_FINALIZER,
        || Ok(pv.status.phase.as_deref() == Some("Bound")),
    )
    .expect("infallible usage check")
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let pvs = ctx
        .informers
        .informer::<Pv>(Config::new("/api/v1/persistentvolumes"));
    let q_pv = q.clone();
    pvs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            let m = &new.metadata;
            if protection::needs_sync(m.deletion_timestamp.is_some(), &m.finalizers, PV_FINALIZER) {
                q_pv.add(m.name.clone());
            }
        }
    });
    pvs.wait_synced().await?;
    let (client, pvs) = (&ctx.client, &pvs);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |name| async move {
        let Some(pv) = pvs.get("", &name) else {
            return Ok(());
        };
        let m = &pv.metadata;
        protection::apply(
            client,
            &format!("/api/v1/persistentvolumes/{name}"),
            plan(&pv),
            &m.finalizers,
            PV_FINALIZER,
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

    fn pv(phase: &str, deleting: bool, finalizers: &[&str]) -> Pv {
        let ts = deleting.then_some("2026-01-01T00:00:00Z");
        serde_json::from_value(json!({
            "metadata": {"name": "pv", "deletionTimestamp": ts, "finalizers": finalizers},
            "status": {"phase": phase},
        }))
        .unwrap()
    }

    #[test]
    fn bound_pv_survives_deletion_until_its_claim_releases_it() {
        assert_eq!(plan(&pv("Bound", true, &[PV_FINALIZER])), Step::None);
        assert_eq!(plan(&pv("Released", true, &[PV_FINALIZER])), Step::Remove);
        assert_eq!(plan(&pv("Available", true, &[PV_FINALIZER])), Step::Remove);
    }

    #[test]
    fn unstamped_pv_gets_the_finalizer() {
        assert_eq!(plan(&pv("Available", false, &[])), Step::Add);
        assert_eq!(plan(&pv("Available", false, &[PV_FINALIZER])), Step::None);
    }
}
