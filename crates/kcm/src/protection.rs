//! Finalizer arithmetic shared by the PV, PVC and VolumeAttributesClass protection controllers.

use crate::api::update_live;
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::{json, Value};

pub const PV_FINALIZER: &str = "kubernetes.io/pv-protection";
pub const PVC_FINALIZER: &str = "kubernetes.io/pvc-protection";
pub const VAC_FINALIZER: &str = "kubernetes.io/vac-protection";

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    None,
    Add,
    Remove,
}

/// What one sync does about `finalizer`. `in_use` is only asked for a deleting object that
/// carries the finalizer, because answering it can cost a live LIST. A deleting object that is
/// still in use falls through to `None`: it already has the finalizer, so nothing is added.
pub fn step(
    deleting: bool,
    finalizers: &[String],
    finalizer: &str,
    in_use: impl FnOnce() -> Result<bool, String>,
) -> Result<Step, String> {
    let has = finalizers.iter().any(|f| f == finalizer);
    if deleting && has {
        return Ok(if in_use()? { Step::None } else { Step::Remove });
    }
    Ok(if !deleting && !has {
        Step::Add
    } else {
        Step::None
    })
}

/// Whether an object event can change the outcome of `step`.
pub fn needs_sync(deleting: bool, finalizers: &[String], finalizer: &str) -> bool {
    let has = finalizers.iter().any(|f| f == finalizer);
    deleting == has
}

/// The finalizer list `step` leaves behind.
pub fn finalizers_after(step: &Step, finalizers: &[String], finalizer: &str) -> Vec<String> {
    let mut list: Vec<String> = finalizers
        .iter()
        .filter(|f| *f != finalizer)
        .cloned()
        .collect();
    if *step == Step::Add {
        list.push(finalizer.to_owned());
    }
    list
}

/// Applies `step` as upstream does: an Update of the full object. `rv` is the resourceVersion the
/// decision was made on; pinning it makes a concurrent writer fail the PUT with 409, and the sync
/// retries on fresh state instead of overwriting its finalizer list. A 404 means the object is
/// already gone.
pub async fn apply(
    client: &HyperApiClient,
    path: &str,
    step: Step,
    finalizers: &[String],
    finalizer: &str,
    rv: &str,
) -> Result<(), String> {
    if step == Step::None {
        return Ok(());
    }
    update_live(client, path, path, |obj| {
        decided(obj, &step, finalizers, finalizer, rv)
    })
    .await
    .map(|_| ())
}

fn decided(obj: &mut Value, step: &Step, finalizers: &[String], finalizer: &str, rv: &str) {
    obj["metadata"]["finalizers"] = json!(finalizers_after(step, finalizers, finalizer));
    obj["metadata"]["resourceVersion"] = json!(rv);
}

/// The fields a finalizer write is decided on, read live because a cached shape need not keep them.
#[derive(Deserialize)]
pub struct Live {
    pub metadata: LiveMeta,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveMeta {
    pub resource_version: Option<String>,
    pub deletion_timestamp: Option<String>,
    #[serde(default)]
    pub finalizers: Vec<String>,
}

/// `None` if the object is gone.
pub async fn fetch(client: &HyperApiClient, path: &str) -> Result<Option<Live>, String> {
    let (st, body) = client
        .request(Method::GET, path, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fins(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_removal_decided_on_a_stale_cache_is_pinned_to_it_so_a_newly_in_use_object_keeps_its_finalizer(
    ) {
        let mut live = serde_json::json!({"metadata": {"resourceVersion": "12",
            "finalizers": [PVC_FINALIZER, "other"]}});
        decided(
            &mut live,
            &Step::Remove,
            &fins(&[PVC_FINALIZER]),
            PVC_FINALIZER,
            "9",
        );
        assert_eq!(
            live["metadata"]["resourceVersion"], "9",
            "the removal carried the live version, so it was applied although the object changed"
        );
        assert_eq!(live["metadata"]["finalizers"], serde_json::json!([]));
    }

    #[test]
    fn live_object_without_finalizer_gets_it_so_deletion_is_later_blocked() {
        let s = step(false, &[], PVC_FINALIZER, || panic!("not asked")).unwrap();
        assert_eq!(s, Step::Add);
    }

    #[test]
    fn unused_deleting_object_loses_the_finalizer_so_deletion_completes() {
        let f = fins(&[PVC_FINALIZER]);
        assert_eq!(
            step(true, &f, PVC_FINALIZER, || Ok(false)).unwrap(),
            Step::Remove
        );
    }

    #[test]
    fn in_use_deleting_object_keeps_the_finalizer_and_is_not_re_added() {
        let f = fins(&[PVC_FINALIZER]);
        assert_eq!(
            step(true, &f, PVC_FINALIZER, || Ok(true)).unwrap(),
            Step::None
        );
    }

    #[test]
    fn deleting_object_without_finalizer_is_left_alone() {
        assert_eq!(
            step(true, &[], PVC_FINALIZER, || panic!("not asked")).unwrap(),
            Step::None,
            "adding a finalizer to a deleting object is rejected by the apiserver"
        );
    }

    #[test]
    fn usage_lookup_failure_never_releases_the_object() {
        let f = fins(&[PVC_FINALIZER]);
        assert!(step(true, &f, PVC_FINALIZER, || Err("list failed".into())).is_err());
    }

    #[test]
    fn needs_sync_filters_events_that_cannot_change_anything() {
        let f = fins(&[PV_FINALIZER]);
        assert!(needs_sync(false, &[], PV_FINALIZER));
        assert!(needs_sync(true, &f, PV_FINALIZER));
        assert!(!needs_sync(false, &f, PV_FINALIZER));
        assert!(!needs_sync(true, &[], PV_FINALIZER));
    }

    #[test]
    fn update_preserves_foreign_finalizers() {
        let f = fins(&["other/x", PVC_FINALIZER]);
        let l = finalizers_after(&Step::Remove, &f, PVC_FINALIZER);
        assert_eq!(
            l,
            ["other/x"],
            "removing ours must not drop another controller's finalizer"
        );
        let l = finalizers_after(&Step::Add, &fins(&["other/x"]), PVC_FINALIZER);
        assert_eq!(l, ["other/x", PVC_FINALIZER]);
    }
}
