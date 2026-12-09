//! Signs approved CertificateSigningRequests for the four built-in signers with the cluster
//! signing CA: `kubernetes.io/kubelet-serving`, `kubernetes.io/kube-apiserver-client-kubelet`,
//! `kubernetes.io/kube-apiserver-client` and `kubernetes.io/legacy-unknown`. Any other signerName
//! is left for its own signer.
//!
//! Matches upstream's `csrsigning`: an unapproved, denied or failed request is ignored; a request
//! the signer's rules reject gets a `Failed` condition (`SignerValidationFailure`) instead of a
//! certificate; the requested `expirationSeconds` can only shorten the configured duration. Only
//! `--cluster-signing-cert-file/--cluster-signing-key-file` are supported, not per-signer files.

pub mod authority;

use super::Ctx;
use crate::{
    api::{api_error, get_json},
    csr::{
        self, parse_spec_request, validate_kubelet_client, validate_kubelet_serving, NarrowCsr,
        Parsed, CSR_PATH,
    },
    informer::{Config, Event, Object},
    workqueue,
};
use authority::Authority;
use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::future::Future;
use std::time::{Duration, SystemTime};

pub const NAME: &str = "certificatesigningrequest-signing-controller";
/// Upstream runs five workers per signer.
const WORKERS: usize = 5;

#[derive(Clone, Debug)]
pub struct Flags {
    pub cert_file: String,
    pub key_file: String,
    pub duration: Duration,
}

impl Default for Flags {
    fn default() -> Self {
        Flags {
            cert_file: String::new(),
            key_file: String::new(),
            duration: Duration::from_secs(365 * 24 * 3600),
        }
    }
}

#[derive(Debug)]
pub enum Plan {
    Skip,
    /// The signer's rules reject the request: record `Failed` with this message.
    Fail(String),
    Sign(Box<Parsed>),
}

/// `Err` is a request that does not parse, which upstream retries rather than fails.
pub fn plan(csr: &NarrowCsr) -> Result<Plan, String> {
    if !csr.is_approved() || csr.has_true_condition("Failed") || !csr.status.certificate.is_empty()
    {
        return Ok(Plan::Skip);
    }
    let signer = csr.spec.signer_name.as_str();
    if ![
        csr::KUBELET_SERVING,
        csr::KUBELET_CLIENT,
        csr::API_SERVER_CLIENT,
        csr::LEGACY_UNKNOWN,
    ]
    .contains(&signer)
    {
        return Ok(Plan::Skip);
    }
    let parsed = parse_spec_request(&csr.spec.request)
        .map_err(|e| format!("unable to parse csr {:?}: {e}", csr.metadata.name))?;
    let usages = csr.usages();
    let rules = match signer {
        csr::KUBELET_SERVING => validate_kubelet_serving(&parsed, &usages),
        csr::KUBELET_CLIENT => validate_kubelet_client(&parsed, &usages),
        csr::API_SERVER_CLIENT => api_server_client_usages(&csr.spec.usages),
        _ => Ok(()),
    };
    Ok(match rules {
        Ok(()) => Plan::Sign(Box::new(parsed)),
        Err(m) => Plan::Fail(m),
    })
}

fn api_server_client_usages(usages: &[String]) -> Result<(), String> {
    let mut client_auth = false;
    for u in usages {
        match u.as_str() {
            "digital signature" | "key encipherment" => {}
            "client auth" => client_auth = true,
            other => return Err(format!("invalid usage for client certificate: {other}")),
        }
    }
    if client_auth {
        Ok(())
    } else {
        Err("missing required usage for client certificate: client auth".into())
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let flags = ctx.cluster_signing.clone();
    if flags.cert_file.is_empty() || flags.key_file.is_empty() {
        return Err(
            "--cluster-signing-cert-file and --cluster-signing-key-file are required".into(),
        );
    }
    Authority::load(&flags.cert_file, &flags.key_file)?;

    let q = workqueue::queue();
    let csrs = ctx.informers.informer::<NarrowCsr>(Config::new(CSR_PATH));
    let q_c = q.clone();
    csrs.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_c.add(new.name());
        }
    });
    csrs.wait_synced().await?;
    let (client, csrs, flags) = (&ctx.client, &csrs, &flags);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |name| async move {
        let Some(csr) = csrs.get("", &name) else {
            return Ok(());
        };
        let status = match plan(&csr)? {
            Plan::Skip => return Ok(()),
            Plan::Fail(message) => json!({"fail": message}),
            Plan::Sign(parsed) => {
                let (cert_file, key_file) = (flags.cert_file.clone(), flags.key_file.clone());
                let authority =
                    tokio::task::spawn_blocking(move || Authority::load(&cert_file, &key_file))
                        .await
                        .map_err(|e| format!("loading CA: {e}"))??;
                let ttl = authority::duration(flags.duration, csr.spec.expiration_seconds);
                let pem = authority
                    .sign(&parsed, &csr.spec.usages, ttl, SystemTime::now())
                    .map_err(|e| format!("error auto signing csr: {e}"))?;
                json!({"certificate": STANDARD.encode(pem)})
            }
        };
        write_status(client, &name, &csr.metadata.uid, &status).await
    })
    .await
}

/// Applies `outcome` (`{"fail": message}` or `{"certificate": base64}`) to the live CSR's status,
/// but only while it is still approved, unfailed and unsigned: the cache may be behind.
async fn write_status(
    client: &crate::client::ApiClient,
    name: &str,
    uid: &str,
    outcome: &Value,
) -> Result<(), String> {
    let path = format!("{CSR_PATH}/{name}");
    let url = format!("{path}/status");
    write_status_live(
        uid,
        outcome,
        &url,
        get_json(client, &path),
        |body| async {
            client
                .request(Method::PUT, &url, Some(body))
                .await
                .map_err(|e| format!("PUT {url}: {e:#}"))
        },
    )
    .await
}

async fn write_status_live<PF>(
    uid: &str,
    outcome: &Value,
    url: &str,
    get: impl Future<Output = Result<Option<Value>, String>>,
    put: impl FnOnce(String) -> PF,
) -> Result<(), String>
where
    PF: Future<Output = Result<(StatusCode, String), String>>,
{
    let Some(mut live) = get.await? else {
        return Ok(());
    };
    if !apply_outcome(&mut live, uid, outcome) {
        return Ok(());
    }
    // The body keeps live's metadata.resourceVersion: that is what turns a delete+recreate or
    // change after the UID check into a 409 instead of signing the new object.
    let (st, body) = put(live.to_string()).await?;
    if st.is_success() || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(api_error(&format!("PUT {url}"), st, &body))
    }
}

/// Edits `live` in place; false when it is not the judged CSR (`uid`) or no longer needs the
/// outcome.
pub fn apply_outcome(live: &mut Value, uid: &str, outcome: &Value) -> bool {
    if !csr::is_same_object(live, uid) {
        return false;
    }
    let conds = live["status"]["conditions"].as_array().cloned().unwrap_or_default();
    let has = |t: &str| conds.iter().any(|c| c["type"] == t);
    let failed = conds.iter().any(|c| c["type"] == "Failed" && c["status"] == "True");
    if live["status"]["certificate"].as_str().is_some_and(|c| !c.is_empty())
        || !has("Approved")
        || has("Denied")
        || failed
    {
        return false;
    }
    if let Some(cert) = outcome.get("certificate") {
        live["status"]["certificate"] = cert.clone();
    } else {
        let mut conds = conds;
        conds.push(json!({
            "type": "Failed", "status": "True",
            "reason": "SignerValidationFailure", "message": outcome["fail"],
        }));
        live["status"]["conditions"] = Value::Array(conds);
    }
    true
}

#[cfg(test)]
mod tests;
