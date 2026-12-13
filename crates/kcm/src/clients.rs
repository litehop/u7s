//! Per-controller ServiceAccount credentials, as upstream's `--use-service-account-credentials`
//! (DynamicControllerClientBuilder): each controller talks to the apiserver as
//! `system:serviceaccount:kube-system:<name>` with a TokenRequest token, so it holds exactly its
//! `system:controller:*` role. The root client (the KCM's own identity) only provisions the
//! ServiceAccounts and mints their tokens.
//!
//! Tokens last an hour and are re-minted once 20% of that lifetime is left. A failed re-mint is
//! retried indefinitely, also past expiry, as upstream does.

use crate::client::ApiClient;
use crate::{informer::WatchClient, time};
use hyper::{Method, StatusCode};
use politeia::{BearerSource, SwapConnector, TokenFile};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

pub const NAMESPACE: &str = "kube-system";
const EXPIRATION_SECONDS: u64 = 3600;
const LEEWAY_PERCENT: u32 = 20;
const MIN_LIFETIME: Duration = Duration::from_secs(600);
const MINT_ATTEMPTS: u32 = 4;
const MINT_BACKOFF: Duration = Duration::from_millis(500);
const REFRESH_RETRY: Duration = Duration::from_secs(10);

/// The ServiceAccount upstream KCM 1.37 builds the named controller's client for. Controllers
/// that share one (`node-controller`, `certificate-controller`) share its client.
pub fn service_account(controller: &str) -> Option<&'static str> {
    Some(match controller {
        "bootstrap-signer-controller" => "bootstrap-signer",
        "certificatesigningrequest-approving-controller"
        | "certificatesigningrequest-cleaner-controller"
        | "certificatesigningrequest-signing-controller" => "certificate-controller",
        "kube-apiserver-serving-clustertrustbundle-publisher-controller" => {
            "kube-apiserver-serving-clustertrustbundle-publisher"
        }
        "cronjob-controller" => "cronjob-controller",
        "daemonset-controller" => "daemon-set-controller",
        "deployment-controller" => "deployment-controller",
        "disruption-controller" => "disruption-controller",
        "endpoints-controller" => "endpoint-controller",
        "endpointslice-controller" => "endpointslice-controller",
        "endpointslice-mirroring-controller" => "endpointslicemirroring-controller",
        "ephemeral-volume-controller" => "ephemeral-volume-controller",
        "garbage-collector-controller" => "generic-garbage-collector",
        "horizontal-pod-autoscaler-controller" => "horizontal-pod-autoscaler",
        "job-controller" => "job-controller",
        "namespace-controller" => "namespace-controller",
        "node-ipam-controller" | "node-lifecycle-controller" | "taint-eviction-controller" => {
            "node-controller"
        }
        "persistentvolume-attach-detach-controller" => "attachdetach-controller",
        "persistentvolume-binder-controller" => "persistent-volume-binder",
        "persistentvolume-protection-controller" => "pv-protection-controller",
        "persistentvolumeclaim-protection-controller" => "pvc-protection-controller",
        "pod-garbage-collector-controller" => "pod-garbage-collector",
        "podcertificaterequest-cleaner-controller" => "podcertificaterequestcleaner",
        "replicaset-controller" => "replicaset-controller",
        "replicationcontroller-controller" => "replication-controller",
        "resourceclaim-controller" => "resource-claim-controller",
        "resourcequota-controller" => "resourcequota-controller",
        "root-ca-certificate-publisher-controller" => "root-ca-cert-publisher",
        "serviceaccount-controller" => "service-account-controller",
        "statefulset-controller" => "statefulset-controller",
        "token-cleaner-controller" => "token-cleaner",
        "ttl-after-finished-controller" => "ttl-after-finished-controller",
        "validatingadmissionpolicy-status-controller" => {
            "validatingadmissionpolicy-status-controller"
        }
        "volumeattributesclass-protection-controller" => {
            "volumeattributesclass-protection-controller"
        }
        _ => return None,
    })
}

pub struct Minted {
    pub token: String,
    pub lifetime: Duration,
}

/// When a token minted now must be replaced, and when it stops working. A lifetime under ten
/// minutes is taken as clock skew and treated as ten for the refresh point, as upstream does.
struct Window {
    refresh_at: Instant,
    expires_at: Instant,
}

impl Window {
    fn starting_now(lifetime: Duration) -> Self {
        let now = Instant::now();
        let planned = lifetime.max(MIN_LIFETIME);
        Window {
            refresh_at: now + planned * (100 - LEEWAY_PERCENT) / 100,
            expires_at: now + lifetime,
        }
    }
}

/// Mints with exponential backoff (500ms, doubling, four attempts).
async fn mint_with_backoff<M, F>(mint: &M) -> Result<Minted, String>
where
    M: Fn() -> F,
    F: Future<Output = Result<Minted, String>>,
{
    let mut delay = MINT_BACKOFF;
    let mut attempt = 1;
    loop {
        match mint().await {
            Ok(m) => return Ok(m),
            Err(e) if attempt == MINT_ATTEMPTS => return Err(e),
            Err(e) => {
                tracing::warn!("minting service account token failed (attempt {attempt}): {e}");
                tokio::time::sleep(delay).await;
                delay *= 2;
                attempt += 1;
            }
        }
    }
}

/// Re-mints before `first` runs out and hands every new token to `publish`, forever. As upstream,
/// an expired token is not fatal: that controller's requests fail with 401 and the refresh keeps
/// retrying, logged at error level, until it succeeds.
///
/// `TokenFile` re-reads the file at most once a minute, so a client can present the old token for
/// up to a minute after `publish`; the 20% leeway (twelve minutes) absorbs that.
async fn keep_fresh<M, F, P>(first: Minted, mint: M, publish: P, sa: String) -> !
where
    M: Fn() -> F,
    F: Future<Output = Result<Minted, String>>,
    P: Fn(&str) -> Result<(), String>,
{
    let mut window = Window::starting_now(first.lifetime);
    loop {
        tokio::time::sleep_until(window.refresh_at).await;
        loop {
            let renewed = match mint_with_backoff(&mint).await {
                Ok(m) => publish(&m.token).map(|()| m),
                Err(e) => Err(e),
            };
            match renewed {
                Ok(m) => {
                    window = Window::starting_now(m.lifetime);
                    break;
                }
                Err(e) if Instant::now() >= window.expires_at => {
                    tracing::error!(
                        "service account token for {NAMESPACE}/{sa} has expired, refresh failing: {e}"
                    );
                    tokio::time::sleep(REFRESH_RETRY).await;
                }
                Err(e) => {
                    tracing::warn!("refreshing service account token failed, retrying: {e}");
                    tokio::time::sleep(REFRESH_RETRY).await;
                }
            }
        }
    }
}

pub struct ClientFactory {
    root: Arc<ApiClient>,
    server: String,
    creds: politeia::ClientCreds,
    token_dir: PathBuf,
    clients: tokio::sync::Mutex<HashMap<String, Arc<ApiClient>>>,
}

impl ClientFactory {
    /// `kubeconfig` supplies the server address and CA the controller clients verify against;
    /// they present no client certificate. Tokens are kept in a private directory under
    /// `token_dir` because the HTTP client re-reads its bearer token from a file.
    pub fn new(root: Arc<ApiClient>, kubeconfig: &str, token_dir: &Path) -> Result<Self, String> {
        let creds = politeia::parse_kubeconfig(kubeconfig).map_err(|e| format!("{e:#}"))?;
        let token_dir = private_dir(token_dir)?;
        Ok(ClientFactory {
            root,
            server: creds.server.clone(),
            creds,
            token_dir,
            clients: Default::default(),
        })
    }

    /// The root client, for what upstream builds on `rootClientBuilder` (shared informers).
    pub fn root(&self) -> WatchClient {
        WatchClient::new(self.root.clone())
    }

    /// Removes the token directory; best effort, for use just before the process exits.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.token_dir);
    }

    /// The client authenticating as ServiceAccount `kube-system/<sa>`, created on first use and
    /// shared afterwards. Fails if the account or its token cannot be provisioned.
    pub async fn client_for(&self, sa: &str) -> Result<Arc<ApiClient>, String> {
        let mut clients = self.clients.lock().await;
        if let Some(c) = clients.get(sa) {
            return Ok(c.clone());
        }
        let mint = {
            let (root, sa) = (self.root.clone(), sa.to_owned());
            move || {
                let (root, sa) = (root.clone(), sa.clone());
                async move { mint(&root, &sa).await }
            }
        };
        let first = mint_with_backoff(&mint)
            .await
            .map_err(|e| format!("token for {NAMESPACE}/{sa}: {e}"))?;
        let path = self.token_dir.join(sa);
        write_token(&path, &first.token)?;
        let connector =
            politeia::build_ca_only_tls_connector(std::slice::from_ref(&self.creds.ca_cert))
                .map_err(|e| format!("{e:#}"))?;
        let token = TokenFile::new(&path).map_err(|e| format!("{e:#}"))?;
        let client = Arc::new(ApiClient::new(
            self.server.clone(),
            SwapConnector::from(connector),
            Some(BearerSource::File(token)),
        ));
        tokio::spawn(keep_fresh(
            first,
            mint,
            move |t| write_token(&path, t),
            sa.to_owned(),
        ));
        clients.insert(sa.to_owned(), client.clone());
        Ok(client)
    }
}

async fn mint(root: &ApiClient, sa: &str) -> Result<Minted, String> {
    ensure_service_account(root, sa).await?;
    let path = format!("/api/v1/namespaces/{NAMESPACE}/serviceaccounts/{sa}/token");
    let request = json!({
        "apiVersion": "authentication.k8s.io/v1", "kind": "TokenRequest",
        "spec": {"expirationSeconds": EXPIRATION_SECONDS},
    });
    let (st, body) = root
        .request(Method::POST, &path, Some(request.to_string()))
        .await
        .map_err(|e| format!("{path}: {e:#}"))?;
    if !st.is_success() {
        return Err(format!("{path}: HTTP {st}: {body}"));
    }
    parse_token(&body, time::now_secs())
}

async fn ensure_service_account(root: &ApiClient, sa: &str) -> Result<(), String> {
    let path = format!("/api/v1/namespaces/{NAMESPACE}/serviceaccounts");
    let (st, body) = root
        .request(Method::GET, &format!("{path}/{sa}"), None)
        .await
        .map_err(|e| format!("{path}/{sa}: {e:#}"))?;
    if st.is_success() {
        return Ok(());
    }
    if st != StatusCode::NOT_FOUND {
        return Err(format!("{path}/{sa}: HTTP {st}: {body}"));
    }
    let account = json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": sa}});
    let (st, body) = root
        .request(Method::POST, &path, Some(account.to_string()))
        .await
        .map_err(|e| format!("{path}: {e:#}"))?;
    if st.is_success() || st == StatusCode::CONFLICT {
        Ok(())
    } else {
        Err(format!("{path}: HTTP {st}: {body}"))
    }
}

fn parse_token(body: &str, now_secs: i64) -> Result<Minted, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("TokenRequest response: {e}"))?;
    let token = v["status"]["token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or("TokenRequest response has no status.token")?;
    let expiry = v["status"]["expirationTimestamp"]
        .as_str()
        .and_then(time::parse_time)
        .ok_or("TokenRequest response has no status.expirationTimestamp")?;
    Ok(Minted {
        token: token.to_owned(),
        lifetime: Duration::from_secs((expiry - now_secs).max(0) as u64),
    })
}

/// Creates a fresh directory with an unguessable name under `parent`. A non-recursive mkdir fails
/// if anything already sits at the path, so another host user cannot pre-plant the directory the
/// bearer tokens go into; owner and mode are verified afterwards.
fn private_dir(parent: &Path) -> Result<PathBuf, String> {
    let mut random = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut random))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    let suffix: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let dir = parent.join(format!("u7s-kcm-tokens-{suffix}"));
    create_private(&dir)?;
    Ok(dir)
}

fn create_private(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("create {}: {e}", dir.display()))?;
    verify_private(dir)
}

fn verify_private(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta =
        std::fs::symlink_metadata(dir).map_err(|e| format!("stat {}: {e}", dir.display()))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
        let _ = std::fs::remove_dir(dir);
        return Err(format!(
            "{} is not a private directory owned by uid {uid}",
            dir.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;

/// Replaces the file atomically so a concurrent reader never sees half a token.
fn write_token(path: &Path, token: &str) -> Result<(), String> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let tmp = path.with_extension("new");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    f.write_all(token.as_bytes())
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| format!("write {}: {e}", path.display()))
}
