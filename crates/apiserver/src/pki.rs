//! Single issuance path for every certificate u7s mints, plus the in-memory inventory of
//! what was issued. rcgen's `CertificateParams::default()` validity is 1975..4096, so no
//! `CertificateParams` is built anywhere except `Pki::params`.

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use time::OffsetDateTime;

pub(crate) const ROOT_CA_LIFETIME: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
pub(crate) const INTERMEDIATE_CA_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);
pub(crate) const CLIENT_CERT_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);
pub(crate) const SERVING_CERT_LIFETIME: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// Leaves are valid from slightly before issuance so a peer whose clock lags a little does
/// not reject a freshly minted cert. The window is shifted, not widened: the cert lives
/// exactly its lifetime. Capped at a twelfth of the lifetime so a short-lived cert is not
/// born (nearly) expired.
const BACKDATE: Duration = Duration::from_secs(5 * 60);

/// Lifetime, in seconds, applied to the apiserver serving cert, the apiserver-held
/// kubelet-client and proxy-client identities, and the KCM and scheduler client certs so rotation can be observed in
/// real time.
/// Compiled only with the `pki-test-knobs` feature, which no shipped build enables, so a
/// production binary neither reads the variable nor can be made to issue short-lived certs.
#[cfg(feature = "pki-test-knobs")]
pub(crate) fn test_lifetime() -> Option<Duration> {
    let secs: u64 = std::env::var("U7S_PKI_TEST_LIFETIME_SECS")
        .ok()?
        .parse()
        .expect("U7S_PKI_TEST_LIFETIME_SECS must be an integer number of seconds");
    tracing::warn!("pki-test-knobs: serving, kubelet-client, proxy-client, kcm-client and scheduler-client lifetime is {secs}s");
    Some(Duration::from_secs(secs))
}

#[cfg(not(feature = "pki-test-knobs"))]
pub(crate) fn test_lifetime() -> Option<Duration> {
    None
}

/// Lifetime, in seconds, of the signing intermediate CA. Same feature gate as
/// [`test_lifetime`].
#[cfg(feature = "pki-test-knobs")]
pub(crate) fn test_intermediate_lifetime() -> Option<Duration> {
    let secs: u64 = std::env::var("U7S_PKI_TEST_INTERMEDIATE_LIFETIME_SECS")
        .ok()?
        .parse()
        .expect("U7S_PKI_TEST_INTERMEDIATE_LIFETIME_SECS must be an integer number of seconds");
    tracing::warn!("pki-test-knobs: intermediate CA lifetime is {secs}s");
    Some(Duration::from_secs(secs))
}

#[cfg(not(feature = "pki-test-knobs"))]
pub(crate) fn test_intermediate_lifetime() -> Option<Duration> {
    None
}

/// Renew once this fraction of a cert's lifetime has elapsed.
pub(crate) const RENEW_FRACTION: f64 = 2.0 / 3.0;

/// A cert whose window exceeds its policy lifetime by more than this was not issued under
/// the current policy (legacy rcgen default: 1975..4096) and is due immediately.
const LEGACY_SLACK: Duration = Duration::from_secs(60);

/// Time source for issuance and renewal decisions, injectable so tests can move time.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> OffsetDateTime + Send + Sync>);

impl Clock {
    pub fn new(now: impl Fn() -> OffsetDateTime + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    pub fn now(&self) -> OffsetDateTime {
        (self.0)()
    }
}

impl Default for Clock {
    fn default() -> Self {
        Self::new(OffsetDateTime::now_utc)
    }
}

/// When a cert valid over `not_before..not_after` is due for renewal under a policy that
/// issues `lifetime`-long certs: `fraction` of the way through its window, or immediately
/// if its window is longer than the policy allows.
pub(crate) fn renew_at(
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
    lifetime: Duration,
    fraction: f64,
) -> OffsetDateTime {
    let window = not_after - not_before;
    if window > lifetime + LEGACY_SLACK {
        return not_before;
    }
    not_before + window * fraction
}

/// A value read by many tasks and replaced wholesale; readers get a snapshot and never
/// block the writer for longer than a clone.
#[derive(Debug)]
pub struct Swap<T>(Arc<RwLock<T>>);

impl<T> Clone for Swap<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: Clone> Swap<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(RwLock::new(value)))
    }

    pub fn get(&self) -> T {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(&self, value: T) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = value;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum KeyAlgorithm {
    #[default]
    #[value(name = "ecdsa-p256")]
    EcdsaP256,
    #[value(name = "ml-dsa-65")]
    MlDsa65,
}

impl KeyAlgorithm {
    pub(crate) fn signature_algorithm(self) -> &'static rcgen::SignatureAlgorithm {
        match self {
            Self::EcdsaP256 => &rcgen::PKCS_ECDSA_P256_SHA256,
            Self::MlDsa65 => &rcgen::PKCS_ML_DSA_65,
        }
    }

    pub(crate) fn generate_key(self) -> anyhow::Result<PkiKey> {
        PkiKey::generate(self)
    }
}

const ID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const ML_DSA_65_OID: &str = "2.16.840.1.101.3.4.3.18";

/// A CA or leaf private key. rcgen can generate an ML-DSA key but cannot parse one back from
/// PKCS#8, so ML-DSA keys are held as aws-lc-rs key pairs and handed to rcgen through
/// `SigningKey`.
pub(crate) enum PkiKey {
    Rcgen(KeyPair),
    MlDsa65 {
        pair: aws_lc_rs::signature::PqdsaKeyPair,
        pkcs8: Vec<u8>,
        public: Vec<u8>,
    },
}

impl std::fmt::Debug for PkiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PkiKey(..)")
    }
}

impl PkiKey {
    pub(crate) fn generate(alg: KeyAlgorithm) -> anyhow::Result<Self> {
        match alg {
            KeyAlgorithm::EcdsaP256 => Ok(Self::Rcgen(KeyPair::generate_for(
                alg.signature_algorithm(),
            )?)),
            KeyAlgorithm::MlDsa65 => {
                let pair = aws_lc_rs::signature::PqdsaKeyPair::generate(
                    &aws_lc_rs::signature::ML_DSA_65_SIGNING,
                )
                .map_err(|_| anyhow::anyhow!("ML-DSA-65 key generation failed"))?;
                let pkcs8 = pair
                    .to_pkcs8v1()
                    .map_err(|_| anyhow::anyhow!("ML-DSA-65 key serialization failed"))?
                    .as_ref()
                    .to_vec();
                Ok(Self::from_ml_dsa(pair, pkcs8))
            }
        }
    }

    fn from_ml_dsa(pair: aws_lc_rs::signature::PqdsaKeyPair, pkcs8: Vec<u8>) -> Self {
        use aws_lc_rs::signature::KeyPair as _;
        let public = pair.public_key().as_ref().to_vec();
        Self::MlDsa65 {
            pair,
            pkcs8,
            public,
        }
    }

    /// Parse a PKCS#8 PEM private key, choosing the algorithm from the key's own OID. Only the
    /// algorithms u7s issues are accepted: any other OID is refused rather than guessed at.
    pub(crate) fn from_pem(pem: &str) -> anyhow::Result<Self> {
        use rustls::pki_types::{pem::PemObject as _, PrivatePkcs8KeyDer};
        let der = PrivatePkcs8KeyDer::from_pem_slice(pem.as_bytes())
            .map_err(|e| anyhow::anyhow!("not a PKCS#8 PEM private key: {e}"))?;
        let oid = pkcs8_algorithm_oid(der.secret_pkcs8_der())?;
        match oid.as_str() {
            ID_EC_PUBLIC_KEY => Ok(Self::Rcgen(KeyPair::from_pem(pem)?)),
            ML_DSA_65_OID => {
                let pkcs8 = der.secret_pkcs8_der().to_vec();
                let pair = aws_lc_rs::signature::PqdsaKeyPair::from_pkcs8(
                    &aws_lc_rs::signature::ML_DSA_65_SIGNING,
                    &pkcs8,
                )
                .map_err(|e| anyhow::anyhow!("invalid ML-DSA-65 private key: {e}"))?;
                Ok(Self::from_ml_dsa(pair, pkcs8))
            }
            other => anyhow::bail!("unsupported private key algorithm {other}"),
        }
    }

    pub(crate) fn serialize_der(&self) -> Vec<u8> {
        match self {
            Self::Rcgen(k) => k.serialize_der(),
            Self::MlDsa65 { pkcs8, .. } => pkcs8.clone(),
        }
    }

    pub(crate) fn serialize_pem(&self) -> String {
        use x509_cert::der::pem::{encode_string, LineEnding};
        encode_string("PRIVATE KEY", LineEnding::LF, &self.serialize_der())
            .expect("PEM-encoding a DER blob cannot fail")
    }

    pub(crate) fn public_key_raw(&self) -> &[u8] {
        match self {
            Self::Rcgen(k) => k.public_key_raw(),
            Self::MlDsa65 { public, .. } => public,
        }
    }
}

/// OID of the `AlgorithmIdentifier` in a PKCS#8 `PrivateKeyInfo`.
fn pkcs8_algorithm_oid(der: &[u8]) -> anyhow::Result<String> {
    use x509_cert::der::{asn1::Any, Decode as _, Reader as _, SliceReader};
    use x509_cert::spki::AlgorithmIdentifierOwned;
    let mut reader = SliceReader::new(der)?;
    let oid = reader.sequence(|r| {
        let _version = u8::decode(r)?;
        let alg = AlgorithmIdentifierOwned::decode(r)?;
        while !r.is_finished() {
            Any::decode(r)?;
        }
        Ok::<_, x509_cert::der::Error>(alg.oid)
    })?;
    Ok(oid.to_string())
}

impl rcgen::PublicKeyData for PkiKey {
    fn der_bytes(&self) -> &[u8] {
        self.public_key_raw()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        match self {
            Self::Rcgen(k) => rcgen::PublicKeyData::algorithm(k),
            Self::MlDsa65 { .. } => &rcgen::PKCS_ML_DSA_65,
        }
    }
}

impl rcgen::SigningKey for PkiKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        match self {
            Self::Rcgen(k) => rcgen::SigningKey::sign(k, msg),
            Self::MlDsa65 { pair, .. } => {
                let mut sig = vec![0; pair.algorithm().signature_len()];
                pair.sign(msg, &mut sig)
                    .map_err(|_| rcgen::Error::RemoteKeyError)?;
                Ok(sig)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CertRole {
    Leaf,
    Intermediate,
    Root,
}

pub(crate) struct CertSpec<'a> {
    /// Stable inventory key, e.g. "admin".
    pub name: &'static str,
    pub common_name: &'a str,
    pub organization: Option<&'a str>,
    pub role: CertRole,
    pub lifetime: Duration,
    /// Intended usages, for the inventory only; the certs carry no EKU extension.
    pub usages: &'static [&'static str],
    pub sans: Vec<SanType>,
}

#[derive(Clone, Debug)]
pub(crate) struct CertRecord {
    pub name: &'static str,
    pub subject: String,
    pub usages: &'static [&'static str],
    pub role: CertRole,
    pub not_before: OffsetDateTime,
    pub not_after: OffsetDateTime,
}

#[derive(Clone, Default)]
pub struct CertInventory {
    certs: Arc<RwLock<Vec<CertRecord>>>,
    /// Cert name -> why its last rotation (or the publication of the rotated cert) failed.
    failures: Arc<RwLock<BTreeMap<&'static str, String>>>,
}

impl CertInventory {
    fn record(&self, record: CertRecord) {
        let mut all = self.certs.write().unwrap_or_else(|e| e.into_inner());
        all.retain(|r| r.name != record.name);
        all.push(record);
    }

    pub(crate) fn snapshot(&self) -> Vec<CertRecord> {
        self.certs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Remember that `name` could not be rotated or published and count it, so an operator
    /// sees the stale cert instead of only a log line.
    pub(crate) fn record_failure(&self, name: &'static str, error: impl std::fmt::Display) {
        crate::metrics::CERT_ROTATION_FAILURES
            .with_label_values(&[name])
            .inc();
        self.failures
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name, error.to_string());
    }

    pub(crate) fn clear_failure(&self, name: &'static str) {
        self.failures
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
    }

    pub(crate) fn failures(&self) -> Vec<(&'static str, String)> {
        self.failures
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(n, e)| (*n, e.clone()))
            .collect()
    }
}

#[derive(Clone, Default)]
pub struct Pki {
    pub(crate) algorithm: KeyAlgorithm,
    pub(crate) inventory: CertInventory,
    pub(crate) clock: Clock,
}

pub(crate) struct Issued {
    pub key: PkiKey,
    pub cert: rcgen::Certificate,
}

/// The CA a leaf is signed by, with its `not_after` so a leaf never outlives it.
pub(crate) struct Signer<'a> {
    pub issuer: &'a Issuer<'a, PkiKey>,
    pub not_after: OffsetDateTime,
}

impl Pki {
    pub(crate) fn generate_key(&self) -> anyhow::Result<PkiKey> {
        self.algorithm.generate_key()
    }

    pub(crate) fn params(
        &self,
        spec: &CertSpec<'_>,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> CertificateParams {
        let mut params = CertificateParams::default();
        params.not_before = not_before;
        params.not_after = not_after;
        params.is_ca = match spec.role {
            CertRole::Leaf => IsCa::NoCa,
            // pathlen 0: an intermediate signs end-entity certs only, never another CA.
            CertRole::Intermediate => IsCa::Ca(BasicConstraints::Constrained(0)),
            CertRole::Root => IsCa::Ca(BasicConstraints::Unconstrained),
        };
        if !matches!(spec.role, CertRole::Leaf) {
            params.key_usages = vec![
                KeyUsagePurpose::KeyCertSign,
                KeyUsagePurpose::DigitalSignature,
                KeyUsagePurpose::KeyEncipherment,
            ];
        }
        params.subject_alt_names = spec.sans.clone();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, spec.common_name);
        if let Some(org) = spec.organization {
            params
                .distinguished_name
                .push(rcgen::DnType::OrganizationName, org);
        }
        params
    }

    /// Generate a key and issue a cert for it: self-signed when `signer` is None,
    /// otherwise signed by it with `not_after` clamped to the signer's.
    pub(crate) fn issue(
        &self,
        spec: &CertSpec<'_>,
        signer: Option<&Signer<'_>>,
    ) -> anyhow::Result<Issued> {
        let key = self.generate_key()?;
        let now = OffsetDateTime::from_unix_timestamp(self.clock.now().unix_timestamp())?;
        let not_before = now - BACKDATE.min(spec.lifetime / 12);
        let mut not_after = not_before + spec.lifetime;
        if let Some(s) = signer {
            not_after = not_after.min(s.not_after);
        }
        let params = self.params(spec, not_before, not_after);
        let cert = match signer {
            Some(s) => params.signed_by(&key, s.issuer)?,
            None => params.self_signed(&key)?,
        };
        self.record(spec, not_before, not_after);
        Ok(Issued { key, cert })
    }

    /// Record a cert loaded from disk with the validity it actually carries.
    pub(crate) fn record_loaded(&self, spec: &CertSpec<'_>, der: &[u8]) -> anyhow::Result<()> {
        let (not_before, not_after) = cert_validity(der)?;
        self.record(spec, not_before, not_after);
        Ok(())
    }

    fn record(&self, spec: &CertSpec<'_>, not_before: OffsetDateTime, not_after: OffsetDateTime) {
        self.inventory.record(CertRecord {
            name: spec.name,
            subject: spec.common_name.to_owned(),
            usages: spec.usages,
            role: spec.role,
            not_before,
            not_after,
        });
    }
}

/// Err unless `der` is a CA certificate: BasicConstraints CA:TRUE, and keyCertSign when a
/// KeyUsage extension is present. webpki does not check constraints on a trust anchor
/// itself, so a leaf accepted here would let its key holder mint accepted client certs.
pub(crate) fn ensure_ca_cert(der: &[u8]) -> anyhow::Result<()> {
    use x509_cert::der::Decode as _;
    use x509_cert::ext::pkix::{BasicConstraints as Bc, KeyUsage};
    let cert = x509_cert::Certificate::from_der(der)
        .map_err(|e| anyhow::anyhow!("cert is not valid DER X.509: {e}"))?;
    let tbs = cert.tbs_certificate();
    let is_ca = tbs
        .get_extension::<Bc>()
        .map_err(|e| anyhow::anyhow!("bad BasicConstraints: {e}"))?
        .is_some_and(|(_, bc)| bc.ca);
    anyhow::ensure!(is_ca, "cert is not a CA (BasicConstraints CA:TRUE missing)");
    if let Some((_, usage)) = tbs
        .get_extension::<KeyUsage>()
        .map_err(|e| anyhow::anyhow!("bad KeyUsage: {e}"))?
    {
        anyhow::ensure!(usage.key_cert_sign(), "CA cert KeyUsage lacks keyCertSign");
    }
    Ok(())
}

pub(crate) fn cert_validity(der: &[u8]) -> anyhow::Result<(OffsetDateTime, OffsetDateTime)> {
    use x509_cert::der::Decode as _;
    let cert = x509_cert::Certificate::from_der(der)
        .map_err(|e| anyhow::anyhow!("cert is not valid DER X.509: {e}"))?;
    let validity = cert.tbs_certificate().validity();
    let to_time = |t: x509_cert::time::Time| -> anyhow::Result<OffsetDateTime> {
        Ok(OffsetDateTime::from_unix_timestamp(
            t.to_unix_duration().as_secs() as i64,
        )?)
    };
    Ok((to_time(validity.not_before)?, to_time(validity.not_after)?))
}

/// Err unless `cert_der` names `issuer_der`'s subject as its issuer and carries a valid
/// valid signature by `issuer_der`'s key, verified with the algorithm the certificate's own
/// signature OID names (ECDSA P-256/SHA-256 or ML-DSA-65; anything else is refused). Webpki
/// refuses to validate a CA certificate as an end entity, so a persisted intermediate cannot
/// be checked through the handshake verifier.
pub(crate) fn ensure_signed_by(cert_der: &[u8], issuer_der: &[u8]) -> anyhow::Result<()> {
    use aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1, ML_DSA_65};
    use x509_cert::der::{Decode as _, Encode as _};
    const ECDSA_SHA256: &str = "1.2.840.10045.4.3.2";
    const ML_DSA_65_OID: &str = "2.16.840.1.101.3.4.3.18";
    let cert = x509_cert::Certificate::from_der(cert_der)
        .map_err(|e| anyhow::anyhow!("cert is not valid DER X.509: {e}"))?;
    let issuer = x509_cert::Certificate::from_der(issuer_der)
        .map_err(|e| anyhow::anyhow!("issuer is not valid DER X.509: {e}"))?;
    anyhow::ensure!(
        cert.tbs_certificate().issuer() == issuer.tbs_certificate().subject(),
        "issuer name does not match the issuing CA's subject"
    );
    let oid = cert.signature_algorithm().oid.to_string();
    let verify: &dyn aws_lc_rs::signature::VerificationAlgorithm = match oid.as_str() {
        ECDSA_SHA256 => &ECDSA_P256_SHA256_ASN1,
        ML_DSA_65_OID => &ML_DSA_65,
        _ => anyhow::bail!("unsupported signature algorithm {oid}"),
    };
    let tbs = cert.tbs_certificate().to_der()?;
    UnparsedPublicKey::new(
        verify,
        issuer
            .tbs_certificate()
            .subject_public_key_info()
            .subject_public_key
            .raw_bytes(),
    )
    .verify(&tbs, cert.signature().raw_bytes())
    .map_err(|_| anyhow::anyhow!("signature does not verify under the issuing CA's key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ca(alg: &'static rcgen::SignatureAlgorithm) -> (Issuer<'static, KeyPair>, Vec<u8>) {
        let key = KeyPair::generate_for(alg).unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "same-name-ca");
        let der = params.self_signed(&key).unwrap().der().to_vec();
        (Issuer::new(params, key), der)
    }

    fn leaf_by(issuer: &Issuer<'static, KeyPair>) -> Vec<u8> {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let params = CertificateParams::default();
        params.signed_by(&key, issuer).unwrap().der().to_vec()
    }

    #[test]
    fn ml_dsa_signed_cert_verifies_so_a_pq_intermediate_is_not_rejected_at_startup() {
        let (root, root_der) = ca(&rcgen::PKCS_ML_DSA_65);
        ensure_signed_by(&leaf_by(&root), &root_der).expect("ML-DSA signature must verify");
    }

    #[test]
    fn ecdsa_signed_cert_still_verifies_so_the_default_chain_is_not_rejected() {
        let (root, root_der) = ca(&rcgen::PKCS_ECDSA_P256_SHA256);
        ensure_signed_by(&leaf_by(&root), &root_der).expect("ECDSA signature must verify");
    }

    #[test]
    fn cert_claiming_one_algorithm_but_checked_against_a_key_of_another_is_rejected() {
        let (pq_root, pq_der) = ca(&rcgen::PKCS_ML_DSA_65);
        let (ec_root, ec_der) = ca(&rcgen::PKCS_ECDSA_P256_SHA256);
        assert!(
            ensure_signed_by(&leaf_by(&pq_root), &ec_der).is_err(),
            "ML-DSA-signed cert must not verify under an ECDSA issuer key of the same name"
        );
        assert!(
            ensure_signed_by(&leaf_by(&ec_root), &pq_der).is_err(),
            "ECDSA-signed cert must not verify under an ML-DSA issuer key of the same name"
        );
    }

    #[test]
    fn unknown_signature_oid_fails_closed_instead_of_being_waved_through() {
        let (root, root_der) = ca(&rcgen::PKCS_ED25519);
        let err = ensure_signed_by(&leaf_by(&root), &root_der)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported signature algorithm"), "{err}");
    }

    #[test]
    fn persisted_key_algorithm_is_detected_from_its_oid_for_every_issued_algorithm() {
        for alg in [KeyAlgorithm::EcdsaP256, KeyAlgorithm::MlDsa65] {
            let key = PkiKey::generate(alg).unwrap();
            let back = PkiKey::from_pem(&key.serialize_pem()).unwrap();
            assert_eq!(back.public_key_raw(), key.public_key_raw(), "{alg:?}");
            assert_eq!(
                rcgen::PublicKeyData::algorithm(&back),
                alg.signature_algorithm(),
                "{alg:?} reloaded as a different algorithm"
            );
        }
    }

    #[test]
    fn key_with_an_algorithm_u7s_never_issues_is_refused_not_guessed_at() {
        let pem = KeyPair::generate_for(&rcgen::PKCS_ED25519)
            .unwrap()
            .serialize_pem();
        let err = PkiKey::from_pem(&pem).unwrap_err().to_string();
        assert!(err.contains("unsupported private key algorithm"), "{err}");
    }

    #[test]
    fn default_issuance_is_ecdsa_p256_until_upstream_supports_ml_dsa_end_to_end() {
        assert_eq!(KeyAlgorithm::default(), KeyAlgorithm::EcdsaP256);
        assert_eq!(Pki::default().algorithm, KeyAlgorithm::EcdsaP256);
    }
}
