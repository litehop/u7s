//! Deletes CertificateSigningRequests that are finished or abandoned, so kubelet rotation
//! requests do not accumulate in the store.
//!
//! Matches upstream's `cleaner.CSRCleanerController`: every hour the whole cache is swept and a
//! CSR is deleted (no preconditions) when any rule below holds. Ages are whole seconds.

use super::Ctx;
use crate::{
    api::api_error,
    csr::{NarrowCsr, CSR_PATH},
    informer::Config,
    time::now_secs,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::Method;
use std::time::Duration;
use x509_cert::{
    der::{Decode as _, Reader as _, SliceReader},
    Certificate,
};

pub const NAME: &str = "certificatesigningrequest-cleaner-controller";

pub const POLLING_INTERVAL: Duration = Duration::from_secs(3600);
const APPROVED_EXPIRATION: i64 = 3600;
const DENIED_EXPIRATION: i64 = 3600;
const PENDING_EXPIRATION: i64 = 24 * 3600;

/// Why a CSR is deleted, upstream's rule in the order it is tried.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Reason {
    IssuedPastDeadline,
    DeniedPastDeadline,
    FailedPastDeadline,
    PendingPastDeadline,
    IssuedExpired,
    ApprovedUnissuedPastDeadline,
}

/// Non-zero `t` strictly older than `d` seconds.
fn older_than(t: Option<i64>, d: i64, now: i64) -> bool {
    t.is_some_and(|t| now - t > d)
}

fn issued(csr: &NarrowCsr) -> bool {
    !csr.status.certificate.is_empty()
}

/// True when the first certificate of the issued bundle has a `NotAfter` before `now`; anything
/// unparseable counts as not expired.
fn issued_expired(csr: &NarrowCsr, now: i64) -> bool {
    let Ok(pem) = STANDARD.decode(&csr.status.certificate) else {
        return false;
    };
    let Some(start) = pem.windows(11).position(|w| w == b"-----BEGIN ") else {
        return false;
    };
    let Ok((_, der)) = x509_cert::der::pem::decode_vec(&pem[start..]) else {
        return false;
    };
    let Ok(mut r) = SliceReader::new(&der) else {
        return false;
    };
    let Ok(first) = Certificate::decode(&mut r) else {
        return false;
    };
    while !r.is_finished() {
        if Certificate::decode(&mut r).is_err() {
            return false;
        }
    }
    let not_after = first
        .tbs_certificate()
        .validity()
        .not_after
        .to_unix_duration()
        .as_secs() as i64;
    now > not_after
}

pub fn verdict(csr: &NarrowCsr, now: i64) -> Option<Reason> {
    let conds = &csr.status.conditions;
    let cond_older = |type_: &str, d: i64| {
        conds
            .iter()
            .any(|c| c.type_ == type_ && older_than(c.last_update_time, d, now))
    };
    let is_issued = issued(csr);
    if is_issued && cond_older("Approved", APPROVED_EXPIRATION) {
        Some(Reason::IssuedPastDeadline)
    } else if cond_older("Denied", DENIED_EXPIRATION) {
        Some(Reason::DeniedPastDeadline)
    } else if cond_older("Failed", DENIED_EXPIRATION) {
        Some(Reason::FailedPastDeadline)
    } else if conds.is_empty() && older_than(csr.metadata.creation_timestamp, PENDING_EXPIRATION, now)
    {
        Some(Reason::PendingPastDeadline)
    } else if is_issued && conds.iter().any(|c| c.type_ == "Approved") && issued_expired(csr, now) {
        Some(Reason::IssuedExpired)
    } else if !is_issued && cond_older("Approved", PENDING_EXPIRATION) {
        Some(Reason::ApprovedUnissuedPastDeadline)
    } else {
        None
    }
}

/// One pass over the cache; a failed delete is logged and the sweep continues.
async fn sweep<F, Fut>(csrs: &[std::sync::Arc<NarrowCsr>], now: i64, delete: F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    for csr in csrs {
        let Some(reason) = verdict(csr, now) else {
            continue;
        };
        tracing::info!("Cleaning CSR {}: {reason:?}", csr.metadata.name);
        if let Err(e) = delete(csr.metadata.name.clone()).await {
            tracing::warn!("Error while attempting to clean CSR {}: {e}", csr.metadata.name);
        }
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let csrs = ctx.informers.informer::<NarrowCsr>(Config::new(CSR_PATH));
    csrs.wait_synced().await?;
    tracing::info!("{NAME} started");
    let client = &ctx.client;
    loop {
        let all = csrs.with(|s| s.iter_arc().cloned().collect::<Vec<_>>());
        sweep(&all, now_secs(), |name| async move {
            let path = format!("{CSR_PATH}/{name}");
            let (st, body) = client
                .request(Method::DELETE, &path, Some("{}".into()))
                .await
                .map_err(|e| format!("unable to delete CSR {name:?}: {e:#}"))?;
            if st.is_success() {
                Ok(())
            } else {
                Err(format!(
                    "unable to delete CSR {name:?}: {}",
                    api_error(&format!("DELETE {path}"), st, &body)
                ))
            }
        })
        .await;
        tokio::time::sleep(POLLING_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::parse_time;
    use rcgen::{date_time_ymd, CertificateParams, KeyPair};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    const T0: i64 = 1_800_000_000;

    fn csr(created: i64, conds: &[(&str, i64)], cert: &str) -> NarrowCsr {
        let ts = |s: i64| {
            // Round-trips through the wire format the apiserver writes.
            let days = s.div_euclid(86400);
            let rem = s.rem_euclid(86400);
            let z = days + 719468;
            let era = z.div_euclid(146097);
            let doe = z - era * 146097;
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            format!(
                "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
                rem / 3600,
                rem % 3600 / 60,
                rem % 60
            )
        };
        let conditions: Vec<_> = conds
            .iter()
            .map(|(t, at)| json!({"type": t, "status": "True", "lastUpdateTime": ts(*at)}))
            .collect();
        let v = json!({
            "metadata": {"name": "c", "uid": "u", "creationTimestamp": ts(created)},
            "status": {"certificate": cert, "conditions": conditions},
        });
        let c: NarrowCsr = serde_json::from_value(v).unwrap();
        assert_eq!(c.metadata.creation_timestamp, parse_time(&ts(created)));
        c
    }

    fn cert_expiring(year: i32) -> (String, i64) {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut p = CertificateParams::default();
        p.not_before = date_time_ymd(2020, 1, 1);
        p.not_after = date_time_ymd(year, 1, 1);
        let pem = p.self_signed(&key).unwrap().pem();
        let na = parse_time(&format!("{year}-01-01T00:00:00Z")).unwrap();
        (STANDARD.encode(pem), na)
    }

    /// `kept` at exactly the threshold, `gone` one second later: the comparison is strict.
    fn boundary(mk: impl Fn(i64) -> NarrowCsr, threshold: i64, reason: Reason) {
        assert_eq!(verdict(&mk(0), T0 + threshold), None, "at the threshold it stays");
        assert_eq!(
            verdict(&mk(0), T0 + threshold + 1),
            Some(reason),
            "one second past the threshold it goes"
        );
    }

    #[test]
    fn issued_approved_goes_one_hour_after_approval() {
        boundary(
            |_| csr(T0, &[("Approved", T0)], "Y2VydA=="),
            3600,
            Reason::IssuedPastDeadline,
        );
    }

    #[test]
    fn denied_goes_one_hour_after_the_denial_not_after_creation() {
        boundary(
            |_| csr(T0 - 100_000, &[("Denied", T0)], ""),
            3600,
            Reason::DeniedPastDeadline,
        );
    }

    #[test]
    fn failed_goes_one_hour_after_failure() {
        boundary(
            |_| csr(T0, &[("Failed", T0)], ""),
            3600,
            Reason::FailedPastDeadline,
        );
    }

    #[test]
    fn pending_goes_24_hours_after_creation_so_a_slow_approver_has_a_day() {
        boundary(|_| csr(T0, &[], ""), 24 * 3600, Reason::PendingPastDeadline);
    }

    #[test]
    fn approved_but_never_issued_goes_24_hours_after_approval() {
        boundary(
            |_| csr(T0 - 100_000, &[("Approved", T0)], ""),
            24 * 3600,
            Reason::ApprovedUnissuedPastDeadline,
        );
    }

    #[test]
    fn issued_certificate_is_deleted_only_after_not_after_passes() {
        // The approval is newer than the issued deadline, so only expiry can trigger.
        let (cert, not_after) = cert_expiring(2031);
        let c = csr(not_after - 10, &[("Approved", not_after - 10)], &cert);
        assert_eq!(verdict(&c, not_after), None, "valid until NotAfter itself");
        let c = csr(not_after - 10, &[("Approved", not_after)], &cert);
        assert_eq!(
            verdict(&c, not_after + 1),
            Some(Reason::IssuedExpired),
            "an expired certificate is useless; the CSR must not outlive it"
        );
    }

    #[test]
    fn garbage_certificate_is_never_judged_expired() {
        let c = csr(T0, &[("Approved", T0)], &STANDARD.encode("not pem"));
        assert_eq!(verdict(&c, T0 + 10), None);
    }

    #[test]
    fn condition_without_timestamp_is_never_aged_out() {
        let mut c = csr(T0, &[("Denied", T0)], "");
        c.status.conditions[0].last_update_time = None;
        assert_eq!(verdict(&c, T0 + 10 * 86400), None, "a zero time is not 'old'");
    }

    #[test]
    fn pending_rule_ignores_a_csr_that_has_any_condition() {
        let c = csr(T0 - 10 * 86400, &[("Approved", T0)], "");
        assert_eq!(verdict(&c, T0 + 10), None);
    }

    #[tokio::test]
    async fn sweep_deletes_only_matching_csrs_and_survives_a_failed_delete() {
        let old = Arc::new(csr(T0 - 2 * 86400, &[], ""));
        let fresh = Arc::new(csr(T0, &[], ""));
        let mut old2 = csr(T0 - 2 * 86400, &[], "");
        old2.metadata.name = "d".into();
        let all = [old, fresh, Arc::new(old2)];
        let deleted = Mutex::new(vec![]);
        sweep(&all, T0, |n| {
            deleted.lock().unwrap().push(n.clone());
            async move {
                if n == "c" {
                    Err("boom".into())
                } else {
                    Ok(())
                }
            }
        })
        .await;
        assert_eq!(
            *deleted.lock().unwrap(),
            ["c", "d"],
            "one failing delete must not stop the sweep"
        );
    }
}
