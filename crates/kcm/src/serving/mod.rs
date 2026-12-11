//! The kube-controller-manager secure port (`--secure-port`, default 10257): `/healthz` and
//! `/metrics` behind delegated authentication and authorization, as upstream's
//! `SecureServingOptions`, `DelegatingAuthenticationOptions` and
//! `DelegatingAuthorizationOptions` configure them.

mod authn;
mod authz;
mod cache;
mod handler;
mod review;
pub mod tls;

use crate::{
    client::ApiClient,
    controllers::node_lifecycle::parse_duration,
    informer::{Config, Informer, Object, WatchClient},
    narrow::Meta,
};
use authn::{Authenticator, TokenReview};
use authz::{Authorizer, Sar};
use cache::TtlCache;
use handler::State;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tls::{bundle_verifier, CertFiles, ClientCas, RequestHeader, Trust};
use tokio::{net::TcpListener, sync::Semaphore};

const CONFIGMAP_NAMESPACE: &str = "kube-system";
const CONFIGMAP_NAME: &str = "extension-apiserver-authentication";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 256;

#[derive(Clone, Debug)]
pub struct Options {
    pub bind_address: IpAddr,
    pub secure_port: u16,
    pub tls_cert_file: String,
    pub tls_private_key_file: String,
    pub client_ca_file: String,
    pub authentication_kubeconfig: String,
    pub authentication_skip_lookup: bool,
    pub authentication_tolerate_lookup_failure: bool,
    pub authentication_token_webhook_cache_ttl: Duration,
    pub requestheader_client_ca_file: String,
    pub requestheader_username_headers: Vec<String>,
    pub requestheader_group_headers: Vec<String>,
    pub requestheader_extra_headers_prefix: Vec<String>,
    pub requestheader_allowed_names: Vec<String>,
    pub authorization_kubeconfig: String,
    pub authorization_webhook_cache_authorized_ttl: Duration,
    pub authorization_webhook_cache_unauthorized_ttl: Duration,
    pub authorization_always_allow_paths: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        let list = |s: &[&str]| s.iter().map(|s| (*s).to_owned()).collect();
        Options {
            bind_address: IpAddr::from([0, 0, 0, 0]),
            secure_port: 10257,
            tls_cert_file: String::new(),
            tls_private_key_file: String::new(),
            client_ca_file: String::new(),
            authentication_kubeconfig: String::new(),
            authentication_skip_lookup: false,
            authentication_tolerate_lookup_failure: false,
            authentication_token_webhook_cache_ttl: Duration::from_secs(10),
            requestheader_client_ca_file: String::new(),
            requestheader_username_headers: list(&["x-remote-user"]),
            requestheader_group_headers: list(&["x-remote-group"]),
            requestheader_extra_headers_prefix: list(&["x-remote-extra-"]),
            requestheader_allowed_names: Vec::new(),
            authorization_kubeconfig: String::new(),
            authorization_webhook_cache_authorized_ttl: Duration::from_secs(10),
            authorization_webhook_cache_unauthorized_ttl: Duration::from_secs(10),
            authorization_always_allow_paths: list(&["/healthz", "/readyz", "/livez"]),
        }
    }
}

fn list(v: &str) -> Vec<String> {
    v.split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Options {
    /// Flags that stand alone as `true`.
    pub fn is_bool_flag(k: &str) -> bool {
        matches!(
            k,
            "--authentication-skip-lookup" | "--authentication-tolerate-lookup-failure"
        )
    }

    /// Applies one flag; `false` if it is not one of the serving flags.
    pub fn set(&mut self, k: &str, v: &str) -> Result<bool, String> {
        let dur = |v: &str| parse_duration(v).map_err(|e| format!("{k}: {e}"));
        let flag = |v: &str| v.parse::<bool>().map_err(|e| format!("{k}: {e}"));
        match k {
            "--bind-address" => self.bind_address = v.parse().map_err(|e| format!("{k}: {e}"))?,
            "--secure-port" => self.secure_port = v.parse().map_err(|e| format!("{k}: {e}"))?,
            "--tls-cert-file" => self.tls_cert_file = v.to_owned(),
            "--tls-private-key-file" => self.tls_private_key_file = v.to_owned(),
            "--client-ca-file" => self.client_ca_file = v.to_owned(),
            "--authentication-kubeconfig" => self.authentication_kubeconfig = v.to_owned(),
            "--authentication-skip-lookup" => self.authentication_skip_lookup = flag(v)?,
            "--authentication-tolerate-lookup-failure" => {
                self.authentication_tolerate_lookup_failure = flag(v)?;
            }
            "--authentication-token-webhook-cache-ttl" => {
                self.authentication_token_webhook_cache_ttl = dur(v)?;
            }
            "--requestheader-client-ca-file" => self.requestheader_client_ca_file = v.to_owned(),
            "--requestheader-username-headers" => self.requestheader_username_headers = list(v),
            "--requestheader-group-headers" => self.requestheader_group_headers = list(v),
            "--requestheader-extra-headers-prefix" => {
                self.requestheader_extra_headers_prefix = list(v);
            }
            "--requestheader-allowed-names" => self.requestheader_allowed_names = list(v),
            "--authorization-kubeconfig" => self.authorization_kubeconfig = v.to_owned(),
            "--authorization-webhook-cache-authorized-ttl" => {
                self.authorization_webhook_cache_authorized_ttl = dur(v)?;
            }
            "--authorization-webhook-cache-unauthorized-ttl" => {
                self.authorization_webhook_cache_unauthorized_ttl = dur(v)?;
            }
            "--authorization-always-allow-paths" => {
                self.authorization_always_allow_paths = list(v);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// Mismatches upstream rejects at startup.
    pub fn validate(&self) -> Result<(), String> {
        if self.tls_cert_file.is_empty() != self.tls_private_key_file.is_empty() {
            return Err(
                "--tls-cert-file and --tls-private-key-file must be set together".to_owned(),
            );
        }
        for (flag, v) in [
            (
                "requestheader-username-headers",
                &self.requestheader_username_headers,
            ),
            (
                "requestheader-group-headers",
                &self.requestheader_group_headers,
            ),
            (
                "requestheader-extra-headers-prefix",
                &self.requestheader_extra_headers_prefix,
            ),
            (
                "requestheader-allowed-names",
                &self.requestheader_allowed_names,
            ),
        ] {
            if v.iter().any(|s| s.trim().is_empty()) {
                return Err(format!("empty value in \"{flag}\""));
            }
        }
        Ok(())
    }
}

/// The ConfigMap the apiserver publishes its client and front-proxy trust in.
#[derive(Deserialize)]
struct AuthConfigMap {
    metadata: Meta,
    data: Option<BTreeMap<String, String>>,
}

impl Object for AuthConfigMap {
    fn namespace(&self) -> &str {
        self.metadata.namespace.as_deref().unwrap_or("")
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

/// Where each trust anchor comes from: a flag (read once at startup), or the ConfigMap.
struct TrustSource {
    provider: Arc<rustls::crypto::CryptoProvider>,
    client_from_flag: Option<tls::Verifier>,
    rh_from_flag: Option<RequestHeader>,
    client_from_configmap: bool,
    rh_from_configmap: bool,
}

fn json_list(data: &BTreeMap<String, String>, key: &str) -> Result<Option<Vec<String>>, String> {
    data.get(key)
        .map(|v| serde_json::from_str(v).map_err(|e| format!("{key}: {e}")))
        .transpose()
}

impl TrustSource {
    fn build(&self, cm: Option<&BTreeMap<String, String>>) -> Result<Trust, String> {
        let mut trust = Trust {
            client: self.client_from_flag.clone(),
            request_header: self.rh_from_flag.clone(),
        };
        let Some(data) = cm else { return Ok(trust) };
        if self.client_from_configmap {
            if let Some(pem) = data.get("client-ca-file") {
                trust.client = bundle_verifier(pem, &self.provider)?;
            }
        }
        if self.rh_from_configmap {
            if let Some(pem) = data.get("requestheader-client-ca-file") {
                trust.request_header =
                    bundle_verifier(pem, &self.provider)?.map(|verifier| RequestHeader {
                        verifier,
                        allowed_names: Vec::new(),
                        username_headers: Vec::new(),
                        group_headers: Vec::new(),
                        extra_prefixes: Vec::new(),
                    });
                if let Some(rh) = &mut trust.request_header {
                    let get = |k| json_list(data, k);
                    rh.allowed_names = get("requestheader-allowed-names")?.unwrap_or_default();
                    rh.username_headers =
                        get("requestheader-username-headers")?.unwrap_or_default();
                    rh.group_headers = get("requestheader-group-headers")?.unwrap_or_default();
                    rh.extra_prefixes =
                        get("requestheader-extra-headers-prefix")?.unwrap_or_default();
                }
            }
        }
        Ok(trust)
    }
}

fn delegated_client(path: &str) -> Result<Option<Arc<ApiClient>>, String> {
    let inner = if path.is_empty() {
        match politeia::in_cluster_client() {
            Ok(c) => c,
            Err(_) => return Ok(None),
        }
    } else {
        politeia::kubeconfig_client(path).map_err(|e| format!("kubeconfig {path}: {e:#}"))?
    };
    Ok(Some(Arc::new(ApiClient::with_limit(inner, 200.0, 400))))
}

fn read_bundle(path: &str) -> Result<tls::Verifier, String> {
    let pem = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    bundle_verifier(&pem, &tls::provider())?.ok_or_else(|| format!("{path}: no certificates"))
}

/// Binds the secure port and serves it in the background. An error is fatal: the process must
/// not run its controllers while its health and metrics endpoints are unreachable.
pub async fn start(opts: Options, checks: Vec<String>) -> Result<(), String> {
    if opts.secure_port == 0 {
        return Ok(());
    }
    let provider = tls::provider();
    let cas = ClientCas::new(provider.clone());

    let authn_client = delegated_client(&opts.authentication_kubeconfig)?;
    let authz_client = if opts.authorization_kubeconfig == opts.authentication_kubeconfig {
        authn_client.clone()
    } else {
        delegated_client(&opts.authorization_kubeconfig)?
    };

    let client_from_flag = (!opts.client_ca_file.is_empty())
        .then(|| read_bundle(&opts.client_ca_file))
        .transpose()?;
    let rh_from_flag = (!opts.requestheader_client_ca_file.is_empty())
        .then(|| {
            Ok::<_, String>(RequestHeader {
                verifier: read_bundle(&opts.requestheader_client_ca_file)?,
                allowed_names: opts.requestheader_allowed_names.clone(),
                username_headers: opts.requestheader_username_headers.clone(),
                group_headers: opts.requestheader_group_headers.clone(),
                extra_prefixes: opts.requestheader_extra_headers_prefix.clone(),
            })
        })
        .transpose()?;
    let lookup = !opts.authentication_skip_lookup;
    let source = Arc::new(TrustSource {
        provider: provider.clone(),
        client_from_configmap: lookup && client_from_flag.is_none(),
        rh_from_configmap: lookup && rh_from_flag.is_none(),
        client_from_flag,
        rh_from_flag,
    });
    cas.set(source.build(None)?);
    if source.client_from_configmap || source.rh_from_configmap {
        match &authn_client {
            None => tracing::warn!(
                "No authentication-kubeconfig provided in order to lookup client-ca-file in configmap/{CONFIGMAP_NAME} in {CONFIGMAP_NAMESPACE}, so client certificate authentication won't work."
            ),
            Some(c) => {
                if let Err(e) = watch_configmap(c.clone(), source.clone(), cas.clone()).await {
                    if !opts.authentication_tolerate_lookup_failure {
                        return Err(format!("unable to load configmap based client CA: {e}"));
                    }
                    tracing::warn!(
                        "Error looking up in-cluster authentication configuration: {e}; continuing without it, this may treat all requests as anonymous"
                    );
                }
            }
        }
    }

    if authz_client.is_none() {
        tracing::warn!(
            "No authorization-kubeconfig provided, so SubjectAccessReview of authorization tokens won't work."
        );
    }
    let state = Arc::new(State {
        authn: Authenticator {
            token: authn_client.map(|client| TokenReview {
                client,
                cache: TtlCache::new(4096),
                ttl: opts.authentication_token_webhook_cache_ttl,
            }),
            cas: cas.clone(),
        },
        authz: Authorizer {
            always_allow_groups: vec!["system:masters".to_owned()],
            always_allow_paths: opts.authorization_always_allow_paths.clone(),
            sar: authz_client.map(|client| Sar {
                client,
                cache: TtlCache::new(1024),
                allow_ttl: opts.authorization_webhook_cache_authorized_ttl,
                deny_ttl: opts.authorization_webhook_cache_unauthorized_ttl,
            }),
        },
        checks: if checks.is_empty() {
            vec!["ping".to_owned()]
        } else {
            checks
        },
    });

    let serving_cert = if opts.tls_cert_file.is_empty() {
        tls::self_signed(opts.bind_address, &provider)?
    } else {
        let (cert, _reloader) = tls::from_files(
            CertFiles {
                cert: PathBuf::from(&opts.tls_cert_file),
                key: PathBuf::from(&opts.tls_private_key_file),
            },
            &provider,
        )?;
        cert
    };
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_client_cert_verifier(cas)
        .with_cert_resolver(serving_cert);
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let addr = SocketAddr::new(opts.bind_address, opts.secure_port);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to listen on {addr}: {e}"))?;
    tracing::info!("Serving securely on {addr}");
    tokio::spawn(accept(
        listener,
        tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        state,
    ));
    Ok(())
}

async fn watch_configmap(
    client: Arc<ApiClient>,
    source: Arc<TrustSource>,
    cas: Arc<ClientCas>,
) -> Result<(), String> {
    let mut cfg = Config::new(format!(
        "/api/v1/namespaces/{CONFIGMAP_NAMESPACE}/configmaps"
    ));
    cfg.field_selector = Some(format!("metadata.name={CONFIGMAP_NAME}"));
    let informer = Arc::new(Informer::<AuthConfigMap>::spawn(
        WatchClient::new(client),
        cfg,
    ));
    informer.wait_synced().await?;
    let cm = informer
        .get(CONFIGMAP_NAMESPACE, CONFIGMAP_NAME)
        .ok_or_else(|| format!("configmaps \"{CONFIGMAP_NAME}\" not found"))?;
    cas.set(source.build(cm.data.as_ref())?);
    informer.subscribe(move |ev| {
        if let crate::informer::Event::Applied { new, .. } = ev {
            match source.build(new.data.as_ref()) {
                Ok(t) => cas.set(t),
                Err(e) => tracing::warn!("keeping the previous client CAs: {e}"),
            }
        }
    });
    tokio::spawn(async move {
        let _watching = informer;
        std::future::pending::<()>().await;
    });
    Ok(())
}

async fn accept(listener: TcpListener, acceptor: tokio_rustls::TlsAcceptor, state: Arc<State>) {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let tcp = match listener.accept().await {
            Ok((tcp, _)) => tcp,
            Err(e) => {
                tracing::warn!("accept on the secure port: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let (acceptor, state) = (acceptor.clone(), state.clone());
        tokio::spawn(async move {
            serve_connection(tcp, acceptor, state).await;
            drop(permit);
        });
    }
}

async fn serve_connection(
    tcp: tokio::net::TcpStream,
    acceptor: tokio_rustls::TlsAcceptor,
    state: Arc<State>,
) {
    let Ok(Ok(tls)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await else {
        return;
    };
    let certs: Arc<Vec<_>> = Arc::new(
        tls.get_ref()
            .1
            .peer_certificates()
            .map(<[_]>::to_vec)
            .unwrap_or_default(),
    );
    let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
        let (state, certs) = (state.clone(), certs.clone());
        async move {
            let (parts, _) = req.into_parts();
            Ok::<_, std::convert::Infallible>(
                handler::handle(&state, &parts.method, &parts.uri, &parts.headers, &certs).await,
            )
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .serve_connection(TokioIo::new(tls), service)
        .await;
}
