//! Finalizer arithmetic shared by the PV, PVC and VolumeAttributesClass protection controllers.

use crate::api::MERGE_PATCH;
use hyper::{Method, StatusCode};
use politeia::HyperApiClient;
use serde::Deserialize;
use serde_json::json;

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

/// Merge-patch body for `step`. It carries the observed resourceVersion, so a concurrent writer
/// makes the apiserver answer 409 and the sync retries on fresh state instead of overwriting the
/// finalizer list.
pub fn patch(step: &Step, finalizers: &[String], finalizer: &str, rv: &str) -> serde_json::Value {
    let mut list: Vec<&str> = finalizers
        .iter()
        .map(String::as_str)
        .filter(|f| *f != finalizer)
        .collect();
    if *step == Step::Add {
        list.push(finalizer);
    }
    json!({"metadata": {"resourceVersion": rv, "finalizers": list}})
}

/// Applies `step` to the object at `path`. A 404 means it is already gone.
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
    let body = patch(&step, finalizers, finalizer, rv);
    let (st, resp) = client
        .request_with_content_type(Method::PATCH, path, Some(body.to_string()), MERGE_PATCH)
        .await
        .map_err(|e| format!("{e:#}"))?;
    if st.is_success() || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(format!("PATCH {path}: HTTP {st}: {resp}"))
    }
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
    fn patch_preserves_foreign_finalizers_and_pins_resource_version() {
        let f = fins(&["other/x", PVC_FINALIZER]);
        let p = patch(&Step::Remove, &f, PVC_FINALIZER, "7");
        assert_eq!(p["metadata"]["finalizers"], json!(["other/x"]));
        assert_eq!(p["metadata"]["resourceVersion"], "7");
        let p = patch(&Step::Add, &fins(&["other/x"]), PVC_FINALIZER, "7");
        assert_eq!(
            p["metadata"]["finalizers"],
            json!(["other/x", PVC_FINALIZER])
        );
    }
}
