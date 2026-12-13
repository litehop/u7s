//! Deletes PodCertificateRequests that have outlived the time any request flow needs, so a
//! kubelet that crashed mid-flow does not leave them behind.
//!
//! Matches upstream's `cleaner.PCRCleanerController` as KCM wires it: every 5 minutes the whole
//! cache is swept and a request created at least 15 minutes ago is deleted under a UID
//! precondition; a request already gone is fine.

use super::Ctx;
use crate::{
    api::api_error,
    informer::{Config, Object},
    time::{now_secs, parse_time},
};
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};

pub const NAME: &str = "podcertificaterequest-cleaner-controller";

const PATH: &str = "/apis/certificates.k8s.io/v1/podcertificaterequests";
pub const POLLING_INTERVAL: Duration = Duration::from_secs(5 * 60);
const THRESHOLD: i64 = 15 * 60;

#[derive(Debug, Deserialize)]
struct Meta {
    name: String,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    uid: String,
    #[serde(default, rename = "creationTimestamp")]
    creation_timestamp: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Pcr {
    metadata: Meta,
}

impl Object for Pcr {
    fn namespace(&self) -> &str {
        &self.metadata.namespace
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// Upstream deletes unless `now` is before `creation + threshold`; an unparseable or missing
/// timestamp is the zero time there, so it is deleted too.
fn expired(pcr: &Pcr, now: i64) -> bool {
    let created = pcr
        .metadata
        .creation_timestamp
        .as_deref()
        .and_then(parse_time)
        .unwrap_or(i64::MIN / 2);
    now >= created + THRESHOLD
}

fn delete_options(uid: &str) -> String {
    json!({"apiVersion": "v1", "kind": "DeleteOptions", "preconditions": {"uid": uid}}).to_string()
}

fn delete_outcome(what: &str, st: StatusCode, body: &str) -> Result<(), String> {
    if st.is_success() || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(format!(
            "unable to delete PodCertificateRequest {what:?}: {}",
            api_error(&format!("DELETE {what}"), st, body)
        ))
    }
}

async fn sweep<F, Fut>(pcrs: &[Arc<Pcr>], now: i64, delete: F)
where
    F: Fn(Arc<Pcr>) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    for pcr in pcrs.iter().filter(|p| expired(p, now)) {
        if let Err(e) = delete(pcr.clone()).await {
            tracing::warn!(
                "Error while attempting to clean PodCertificateRequest {}/{}: {e}",
                pcr.metadata.namespace,
                pcr.metadata.name
            );
        }
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let pcrs = ctx.informers.informer::<Pcr>(Config::new(PATH));
    pcrs.wait_synced().await?;
    tracing::info!("{NAME} started");
    let client = &ctx.client;
    loop {
        let all = pcrs.with(|s| s.iter_arc().cloned().collect::<Vec<_>>());
        sweep(&all, now_secs(), |p| async move {
            let (ns, name) = (&p.metadata.namespace, &p.metadata.name);
            let path = format!("/apis/certificates.k8s.io/v1/namespaces/{ns}/podcertificaterequests/{name}");
            let (st, body) = client
                .request(Method::DELETE, &path, Some(delete_options(&p.metadata.uid)))
                .await
                .map_err(|e| format!("DELETE {path}: {e:#}"))?;
            delete_outcome(&path, st, &body)
        })
        .await;
        tokio::time::sleep(POLLING_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const CREATED: &str = "2026-01-02T03:04:05Z";

    fn pcr(created: Option<&str>) -> Pcr {
        serde_json::from_value(json!({
            "metadata": {"name": "p", "namespace": "ns", "uid": "u1", "creationTimestamp": created},
        }))
        .unwrap()
    }

    #[test]
    fn request_is_kept_until_15_minutes_old_then_deleted_at_exactly_15() {
        let c = parse_time(CREATED).unwrap();
        let p = pcr(Some(CREATED));
        assert!(!expired(&p, c + 15 * 60 - 1), "an in-flight request must not be cut off");
        assert!(expired(&p, c + 15 * 60), "upstream deletes once now is not before creation+15m");
    }

    #[test]
    fn request_without_a_timestamp_is_cleaned_like_upstreams_zero_time() {
        assert!(expired(&pcr(None), 1_800_000_000));
    }

    #[test]
    fn delete_carries_the_uid_so_a_recreated_request_survives() {
        let v: serde_json::Value = serde_json::from_str(&delete_options("u1")).unwrap();
        assert_eq!(v["preconditions"]["uid"], "u1");
    }

    #[test]
    fn already_deleted_is_fine_other_failures_are_reported() {
        assert!(delete_outcome("p", StatusCode::NOT_FOUND, "").is_ok());
        assert!(delete_outcome("p", StatusCode::FORBIDDEN, "RBAC").is_err());
        assert!(delete_outcome("p", StatusCode::CONFLICT, "").is_err());
    }

    #[tokio::test]
    async fn sweep_deletes_only_expired_and_continues_after_a_failure() {
        let c = parse_time(CREATED).unwrap();
        let mut a = pcr(Some(CREATED));
        a.metadata.name = "a".into();
        let mut b = pcr(Some("2026-01-02T03:20:00Z"));
        b.metadata.name = "b".into();
        let mut d = pcr(Some(CREATED));
        d.metadata.name = "d".into();
        let all = [Arc::new(a), Arc::new(b), Arc::new(d)];
        let seen = Mutex::new(vec![]);
        sweep(&all, c + 16 * 60, |p| {
            seen.lock().unwrap().push(p.metadata.name.clone());
            let fail = p.metadata.name == "a";
            async move { if fail { Err("boom".into()) } else { Ok(()) } }
        })
        .await;
        assert_eq!(*seen.lock().unwrap(), ["a", "d"]);
    }
}
