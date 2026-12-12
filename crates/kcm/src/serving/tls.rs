//! The secure port's TLS: a serving certificate (from files, reloaded when they change, or a
//! self-signed one generated in memory) and a client-certificate verifier whose trust anchors are
//! swapped in as the `extension-apiserver-authentication` ConfigMap changes.

use rustls::{
    client::danger::HandshakeSignatureValid,
    crypto::CryptoProvider,
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, UnixTime},
    server::{
        danger::{ClientCertVerified, ClientCertVerifier},
        ClientHello, ResolvesServerCert, WebPkiClientVerifier,
    },
    sign::CertifiedKey,
    DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme,
};
use std::{
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::SystemTime,
};

pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

pub type Verifier = Arc<dyn ClientCertVerifier>;

/// A verifier for the PEM bundle's certificates; none if the bundle holds no certificate.
pub fn bundle_verifier(
    pem: &str,
    provider: &Arc<CryptoProvider>,
) -> Result<Option<Verifier>, String> {
    let mut roots = RootCertStore::empty();
    for der in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        let der = der.map_err(|e| format!("CA bundle: {e}"))?;
        roots.add(der).map_err(|e| format!("CA bundle: {e}"))?;
    }
    if roots.is_empty() {
        return Ok(None);
    }
    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .allow_unauthenticated()
        .build()
        .map(Some)
        .map_err(|e| format!("CA bundle: {e}"))
}

/// What the request-header front-proxy CA authenticates.
#[derive(Clone)]
pub struct RequestHeader {
    pub verifier: Verifier,
    pub allowed_names: Vec<String>,
    pub username_headers: Vec<String>,
    pub group_headers: Vec<String>,
    pub extra_prefixes: Vec<String>,
}

/// The trust anchors in force: client certificates signed by `client` are users named by their
/// subject; those signed by the request-header CA vouch for the identity headers.
#[derive(Default)]
pub struct Trust {
    pub client: Option<Verifier>,
    pub request_header: Option<RequestHeader>,
}

pub fn verifies(v: &Verifier, chain: &[CertificateDer<'_>]) -> bool {
    match chain.split_first() {
        Some((leaf, rest)) => v.verify_client_cert(leaf, rest, UnixTime::now()).is_ok(),
        None => false,
    }
}

pub struct ClientCas {
    provider: Arc<CryptoProvider>,
    trust: RwLock<Arc<Trust>>,
}

impl ClientCas {
    pub fn new(provider: Arc<CryptoProvider>) -> Arc<Self> {
        Arc::new(ClientCas {
            provider,
            trust: RwLock::default(),
        })
    }

    pub fn set(&self, trust: Trust) {
        *self.trust.write().unwrap() = Arc::new(trust);
    }

    pub fn current(&self) -> Arc<Trust> {
        self.trust.read().unwrap().clone()
    }
}

impl std::fmt::Debug for ClientCas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClientCas")
    }
}

impl ClientCertVerifier for ClientCas {
    fn offer_client_auth(&self) -> bool {
        let t = self.current();
        t.client.is_some() || t.request_header.is_some()
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let t = self.current();
        let rh = t.request_header.as_ref().map(|r| &r.verifier);
        let mut last = rustls::Error::General("no client CA is configured".into());
        for v in t.client.iter().chain(rh) {
            match v.verify_client_cert(end_entity, intermediates, now) {
                Ok(ok) => return Ok(ok),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The serving certificate, replaced when its files change.
#[derive(Debug)]
pub struct ServingCert(RwLock<Arc<CertifiedKey>>);

impl ResolvesServerCert for ServingCert {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.read().unwrap().clone())
    }
}

pub struct CertFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl CertFiles {
    fn load(&self, provider: &CryptoProvider) -> Result<CertifiedKey, String> {
        let chain = CertificateDer::pem_file_iter(&self.cert)
            .and_then(|it| it.collect::<Result<Vec<_>, _>>())
            .map_err(|e| format!("--tls-cert-file {}: {e}", self.cert.display()))?;
        let key = PrivateKeyDer::from_pem_file(&self.key)
            .map_err(|e| format!("--tls-private-key-file {}: {e}", self.key.display()))?;
        let key = provider
            .key_provider
            .load_private_key(key)
            .map_err(|e| format!("--tls-private-key-file {}: {e}", self.key.display()))?;
        let certified = CertifiedKey::new(chain, key);
        certified
            .keys_match()
            .map_err(|e| format!("--tls-cert-file and --tls-private-key-file do not match: {e}"))?;
        Ok(certified)
    }

    fn mtimes(&self) -> (Option<SystemTime>, Option<SystemTime>) {
        let m = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        (m(&self.cert), m(&self.key))
    }
}

/// Loads the certificate pair and returns it with a task that reloads it when a file's mtime
/// changes, as the apiserver's dynamic serving certificate does.
pub fn from_files(
    files: CertFiles,
    provider: &Arc<CryptoProvider>,
) -> Result<(Arc<ServingCert>, tokio::task::JoinHandle<()>), String> {
    let loaded = files.load(provider)?;
    let cert = Arc::new(ServingCert(RwLock::new(Arc::new(loaded))));
    let reloader = cert.clone();
    let provider = provider.clone();
    let task = tokio::spawn(async move {
        let mut seen = files.mtimes();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let now = files.mtimes();
            if now == seen {
                continue;
            }
            match files.load(&provider) {
                Ok(k) => {
                    *reloader.0.write().unwrap() = Arc::new(k);
                    seen = now;
                    tracing::info!("reloaded the serving certificate");
                }
                Err(e) => tracing::warn!("keeping the previous serving certificate: {e}"),
            }
        }
    });
    Ok((cert, task))
}

/// `--tls-cert-file` unset: a certificate for `localhost` and `127.0.0.1` (plus the bind
/// address when it is a specific one), valid for a year and kept in memory, as upstream does
/// when `--cert-dir` is empty.
pub fn self_signed(bind: IpAddr, provider: &CryptoProvider) -> Result<Arc<ServingCert>, String> {
    use rcgen::{CertificateParams, DnType, KeyPair, SanType};
    let mut params =
        CertificateParams::new(vec!["localhost".to_owned()]).map_err(|e| e.to_string())?;
    params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    let loopback = IpAddr::from([127, 0, 0, 1]);
    params.subject_alt_names.push(SanType::IpAddress(loopback));
    if !bind.is_unspecified() && bind != loopback {
        params.subject_alt_names.push(SanType::IpAddress(bind));
    }
    let now = jiff::Timestamp::now();
    let day = |t: jiff::Timestamp| {
        let d = jiff::tz::TimeZone::UTC.to_datetime(t).date();
        rcgen::date_time_ymd(d.year().into(), d.month() as u8, d.day() as u8)
    };
    params.not_before = day(now - jiff::SignedDuration::from_hours(24));
    params.not_after = day(now + jiff::SignedDuration::from_hours(24 * 365));
    let key = KeyPair::generate().map_err(|e| e.to_string())?;
    let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
    let der = PrivateKeyDer::try_from(key.serialize_der()).map_err(|e| e.to_string())?;
    let key = provider
        .key_provider
        .load_private_key(der)
        .map_err(|e| e.to_string())?;
    let certified = CertifiedKey::new(vec![cert.der().clone()], key);
    Ok(Arc::new(ServingCert(RwLock::new(Arc::new(certified)))))
}
