//! PKCS#10 parsing and the kubelet subject and usage rules that CSR approving and signing share,
//! plus the shape both cache. Mirrors upstream's `pkg/apis/certificates` helpers.

use crate::informer::Object;
use aws_lc_rs::signature::{self as sig, VerificationAlgorithm};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};
use x509_cert::{
    der::{
        asn1::ObjectIdentifier, oid::AssociatedOid as _, Any, Decode as _, Encode as _, Tag,
        Tagged as _,
    },
    ext::{
        pkix::{name::GeneralName, SubjectAltName},
        Extension,
    },
    request::{CertReq, ExtensionReq},
};

pub const KUBELET_SERVING: &str = "kubernetes.io/kubelet-serving";
pub const KUBELET_CLIENT: &str = "kubernetes.io/kube-apiserver-client-kubelet";
pub const API_SERVER_CLIENT: &str = "kubernetes.io/kube-apiserver-client";
pub const LEGACY_UNKNOWN: &str = "kubernetes.io/legacy-unknown";
pub const CSR_PATH: &str = "/apis/certificates.k8s.io/v1/certificatesigningrequests";

#[derive(Clone, Debug, Deserialize)]
pub struct CsrMeta {
    pub name: String,
    #[serde(default)]
    pub uid: String,
    /// Epoch seconds; `None` when absent or unparseable.
    #[serde(default, rename = "creationTimestamp", deserialize_with = "opt_time")]
    pub creation_timestamp: Option<i64>,
}

fn opt_time<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let s: Option<String> = Deserialize::deserialize(d)?;
    Ok(s.as_deref().and_then(crate::time::parse_time))
}

/// True when `live` is the very object (by UID) that was judged, not a same-named recreation.
pub fn is_same_object(live: &serde_json::Value, uid: &str) -> bool {
    !uid.is_empty() && live["metadata"]["uid"].as_str() == Some(uid)
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CsrSpec {
    /// Base64 of the PEM PKCS#10 request, as on the wire.
    #[serde(default)]
    pub request: String,
    #[serde(default)]
    pub signer_name: String,
    #[serde(default)]
    pub usages: Vec<String>,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub extra: BTreeMap<String, Vec<String>>,
    pub expiration_seconds: Option<i32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CsrCondition {
    #[serde(rename = "type")]
    pub type_: String,
    #[serde(default)]
    pub status: String,
    /// Epoch seconds; `None` when absent or unparseable.
    #[serde(default, rename = "lastUpdateTime", deserialize_with = "opt_time")]
    pub last_update_time: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CsrStatus {
    #[serde(default)]
    pub certificate: String,
    #[serde(default)]
    pub conditions: Vec<CsrCondition>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NarrowCsr {
    pub metadata: CsrMeta,
    #[serde(default)]
    pub spec: CsrSpec,
    #[serde(default)]
    pub status: CsrStatus,
}

impl Object for NarrowCsr {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        &self.metadata.name
    }
}

impl NarrowCsr {
    pub fn has_condition(&self, type_: &str) -> bool {
        self.status.conditions.iter().any(|c| c.type_ == type_)
    }

    /// Upstream's `IsCertificateRequestApproved`: approved and not denied.
    pub fn is_approved(&self) -> bool {
        self.has_condition("Approved") && !self.has_condition("Denied")
    }

    pub fn has_true_condition(&self, type_: &str) -> bool {
        self.status
            .conditions
            .iter()
            .any(|c| c.type_ == type_ && c.status == "True")
    }

    pub fn usages(&self) -> BTreeSet<&str> {
        self.spec.usages.iter().map(String::as_str).collect()
    }
}

/// What upstream reads from a parsed `x509.CertificateRequest`.
#[derive(Debug)]
pub struct Parsed {
    pub req: CertReq,
    pub organizations: Vec<String>,
    /// The last CN, as Go's `pkix.Name` keeps it.
    pub common_name: String,
    pub dns_names: Vec<String>,
    pub emails: Vec<String>,
    pub ips: Vec<IpAddr>,
    pub uris: Vec<String>,
}

/// The single parser for `spec.request`: exactly one `CERTIFICATE REQUEST` PEM block, no PEM
/// headers, nothing but whitespace around it, strict DER. Go's parser takes the first block and
/// ignores the rest, so a reader that took another block or tolerated other bytes could judge a
/// subject different from the one it signs.
pub fn parse_csr_pem(pem: &[u8]) -> Result<Parsed, String> {
    const BEGIN: &[u8] = b"-----BEGIN ";
    let pem = pem.trim_ascii();
    if pem.windows(BEGIN.len()).filter(|w| *w == BEGIN).count() != 1 {
        return Err("request must contain exactly one PEM block".into());
    }
    if !pem.starts_with(b"-----BEGIN CERTIFICATE REQUEST-----")
        || !pem.ends_with(b"-----END CERTIFICATE REQUEST-----")
    {
        return Err(
            "request must be a single CERTIFICATE REQUEST PEM block with no surrounding data"
                .into(),
        );
    }
    let (_, der) = x509_cert::der::pem::decode_vec(pem).map_err(|e| format!("invalid PEM: {e}"))?;
    let req = CertReq::from_der(&der).map_err(|e| format!("invalid DER PKCS#10: {e}"))?;
    parsed(req)
}

/// `spec.request` as stored: base64 of the PEM.
pub fn parse_spec_request(request: &str) -> Result<Parsed, String> {
    let pem = STANDARD
        .decode(request)
        .map_err(|e| format!("request is not base64: {e}"))?;
    parse_csr_pem(&pem)
}

pub(crate) fn atv_string(value: &Any) -> Option<String> {
    use x509_cert::der::asn1::{Ia5StringRef, PrintableStringRef, Utf8StringRef};
    match value.tag() {
        Tag::Utf8String => value
            .decode_as::<Utf8StringRef<'_>>()
            .ok()
            .map(|s| s.as_str().to_owned()),
        Tag::PrintableString => value
            .decode_as::<PrintableStringRef<'_>>()
            .ok()
            .map(|s| s.as_str().to_owned()),
        Tag::Ia5String => value
            .decode_as::<Ia5StringRef<'_>>()
            .ok()
            .map(|s| s.as_str().to_owned()),
        _ => None,
    }
}

pub(crate) const OID_CN: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");
pub(crate) const OID_ORG: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.10");

/// Fails closed on a CN or O in a string type this parser cannot read: it decides identity, so
/// skipping it could hide an organization the signer later copies verbatim.
fn parsed(req: CertReq) -> Result<Parsed, String> {
    let (mut organizations, mut common_name) = (Vec::new(), String::new());
    for atv in req.info.subject.iter() {
        if atv.oid != OID_CN && atv.oid != OID_ORG {
            continue;
        }
        let v = atv_string(&atv.value)
            .ok_or_else(|| "subject CN or O has an undecodable string type".to_string())?;
        if atv.oid == OID_CN {
            common_name = v;
        } else {
            organizations.push(v);
        }
    }
    let (mut dns_names, mut emails, mut ips, mut uris) = (vec![], vec![], vec![], vec![]);
    for name in subject_alt_names(&req)? {
        match name {
            GeneralName::DnsName(d) => dns_names.push(d.as_str().to_owned()),
            GeneralName::Rfc822Name(e) => emails.push(e.as_str().to_owned()),
            GeneralName::UniformResourceIdentifier(u) => uris.push(u.as_str().to_owned()),
            GeneralName::IpAddress(raw) => ips.push(match raw.as_bytes() {
                b if b.len() == 4 => IpAddr::from(<[u8; 4]>::try_from(b).unwrap()),
                b if b.len() == 16 => IpAddr::from(<[u8; 16]>::try_from(b).unwrap()),
                _ => return Err("IP SAN is not 4 or 16 bytes".into()),
            }),
            _ => {}
        }
    }
    Ok(Parsed {
        req,
        organizations,
        common_name,
        dns_names,
        emails,
        ips,
        uris,
    })
}

fn subject_alt_names(req: &CertReq) -> Result<Vec<GeneralName>, String> {
    let mut out = Vec::new();
    for attr in req.info.attributes.iter() {
        if attr.oid != ExtensionReq::OID {
            continue;
        }
        for value in attr.values.iter() {
            let exts: Vec<Extension> = value
                .decode_as()
                .map_err(|e| format!("undecodable extensionRequest: {e}"))?;
            for ext in exts.iter().filter(|e| e.extn_id == SubjectAltName::OID) {
                let san = SubjectAltName::from_der(ext.extn_value.as_bytes())
                    .map_err(|e| format!("undecodable SAN extension: {e}"))?;
                out.extend(san.0);
            }
        }
    }
    Ok(out)
}

const UNIMPLEMENTED: &str = "x509: cannot verify signature: algorithm unimplemented";

/// Go's `CertificateRequest.CheckSignature` for the algorithms kubelets and kubectl produce:
/// ECDSA (P-256/384/521), Ed25519 and RSA PKCS#1 v1.5 from 2048 bits. Anything else, SHA-1 and
/// MD5 included, is refused rather than signed unverified.
pub fn check_signature(req: &CertReq) -> Result<(), String> {
    const RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
    const EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
    const ED25519: &str = "1.3.101.112";
    const VERIFY: &str = "x509: signature verification failure";

    let sig_oid = req.algorithm.oid.to_string();
    let spki = &req.info.public_key;
    let key_oid = spki.algorithm.oid.to_string();
    let alg: &'static dyn VerificationAlgorithm = match (key_oid.as_str(), sig_oid.as_str()) {
        (RSA_ENCRYPTION, "1.2.840.113549.1.1.11") => &sig::RSA_PKCS1_2048_8192_SHA256,
        (RSA_ENCRYPTION, "1.2.840.113549.1.1.12") => &sig::RSA_PKCS1_2048_8192_SHA384,
        (RSA_ENCRYPTION, "1.2.840.113549.1.1.13") => &sig::RSA_PKCS1_2048_8192_SHA512,
        (
            EC_PUBLIC_KEY,
            ecdsa @ ("1.2.840.10045.4.3.2" | "1.2.840.10045.4.3.3" | "1.2.840.10045.4.3.4"),
        ) => {
            let curve = spki
                .algorithm
                .parameters
                .as_ref()
                .and_then(|p| p.decode_as::<ObjectIdentifier>().ok())
                .map(|o| o.to_string())
                .unwrap_or_default();
            match (curve.as_str(), ecdsa) {
                ("1.2.840.10045.3.1.7", "1.2.840.10045.4.3.2") => &sig::ECDSA_P256_SHA256_ASN1,
                ("1.2.840.10045.3.1.7", "1.2.840.10045.4.3.3") => &sig::ECDSA_P256_SHA384_ASN1,
                ("1.2.840.10045.3.1.7", _) => &sig::ECDSA_P256_SHA512_ASN1,
                ("1.3.132.0.34", "1.2.840.10045.4.3.2") => &sig::ECDSA_P384_SHA256_ASN1,
                ("1.3.132.0.34", "1.2.840.10045.4.3.3") => &sig::ECDSA_P384_SHA384_ASN1,
                ("1.3.132.0.34", _) => &sig::ECDSA_P384_SHA512_ASN1,
                ("1.3.132.0.35", "1.2.840.10045.4.3.2") => &sig::ECDSA_P521_SHA256_ASN1,
                ("1.3.132.0.35", "1.2.840.10045.4.3.3") => &sig::ECDSA_P521_SHA384_ASN1,
                ("1.3.132.0.35", _) => &sig::ECDSA_P521_SHA512_ASN1,
                _ => return Err(UNIMPLEMENTED.into()),
            }
        }
        (ED25519, ED25519) => &sig::ED25519,
        (RSA_ENCRYPTION, "1.2.840.113549.1.1.5" | "1.2.840.113549.1.1.4")
        | (EC_PUBLIC_KEY, "1.2.840.10045.4.1") => {
            return Err("x509: cannot verify signature: insecure algorithm".into())
        }
        _ => return Err(UNIMPLEMENTED.into()),
    };
    let message = req.info.to_der().map_err(|e| e.to_string())?;
    let (Some(key), Some(signature)) =
        (spki.subject_public_key.as_bytes(), req.signature.as_bytes())
    else {
        return Err(VERIFY.into());
    };
    sig::UnparsedPublicKey::new(alg, key)
        .verify(&message, signature)
        .map_err(|_| VERIFY.into())
}

const NODES: &str = "system:nodes";
const NODE_PREFIX: &str = "system:node:";
const CLIENT_USAGES: [&str; 3] = ["digital signature", "key encipherment", "client auth"];
const CLIENT_USAGES_NO_RSA: [&str; 2] = ["digital signature", "client auth"];
const SERVING_USAGES: [&str; 3] = ["digital signature", "key encipherment", "server auth"];
const SERVING_USAGES_NO_RSA: [&str; 2] = ["digital signature", "server auth"];

fn usages_equal(usages: &BTreeSet<&str>, want: &[&str]) -> bool {
    usages.len() == want.len() && want.iter().all(|w| usages.contains(w))
}

fn nodes_only(p: &Parsed) -> Result<(), String> {
    if p.organizations != [NODES] {
        return Err("subject organization is not system:nodes".into());
    }
    Ok(())
}

/// Upstream `ValidateKubeletClientCSR`.
pub fn validate_kubelet_client(p: &Parsed, usages: &BTreeSet<&str>) -> Result<(), String> {
    nodes_only(p)?;
    if !p.dns_names.is_empty() {
        return Err("DNS subjectAltNames are not allowed".into());
    }
    if !p.emails.is_empty() {
        return Err("Email subjectAltNames are not allowed".into());
    }
    if !p.ips.is_empty() {
        return Err("IP subjectAltNames are not allowed".into());
    }
    if !p.uris.is_empty() {
        return Err("URI subjectAltNames are not allowed".into());
    }
    if !p.common_name.starts_with(NODE_PREFIX) {
        return Err("subject common name does not begin with system:node:".into());
    }
    if !usages_equal(usages, &CLIENT_USAGES) && !usages_equal(usages, &CLIENT_USAGES_NO_RSA) {
        return Err(format!("usages did not match {CLIENT_USAGES:?}"));
    }
    Ok(())
}

/// Upstream `ValidateKubeletServingCSR`.
pub fn validate_kubelet_serving(p: &Parsed, usages: &BTreeSet<&str>) -> Result<(), String> {
    nodes_only(p)?;
    if p.dns_names.is_empty() && p.ips.is_empty() {
        return Err("DNS or IP subjectAltName is required".into());
    }
    if !p.emails.is_empty() {
        return Err("Email subjectAltNames are not allowed".into());
    }
    if !p.uris.is_empty() {
        return Err("URI subjectAltNames are not allowed".into());
    }
    if !usages_equal(usages, &SERVING_USAGES) && !usages_equal(usages, &SERVING_USAGES_NO_RSA) {
        return Err(format!("usages did not match {SERVING_USAGES:?}"));
    }
    if !p.common_name.starts_with(NODE_PREFIX) {
        return Err("subject common name does not begin with system:node:".into());
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};

    /// A signed PKCS#10 request (PEM) with `cn`, the given organizations and SANs.
    pub fn csr_pem(cn: &str, orgs: &[&str], dns: &[&str], ips: &[IpAddr]) -> String {
        let key = KeyPair::generate().unwrap();
        csr_pem_with_key(&key, cn, orgs, dns, ips)
    }

    pub fn csr_pem_with_key(
        key: &KeyPair,
        cn: &str,
        orgs: &[&str],
        dns: &[&str],
        ips: &[IpAddr],
    ) -> String {
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, cn);
        for o in orgs {
            params.distinguished_name.push(DnType::OrganizationName, *o);
        }
        for d in dns {
            params
                .subject_alt_names
                .push(SanType::DnsName((*d).try_into().unwrap()));
        }
        for ip in ips {
            params.subject_alt_names.push(SanType::IpAddress(*ip));
        }
        params.serialize_request(key).unwrap().pem().unwrap()
    }

    pub fn usages(u: &[&'static str]) -> BTreeSet<&'static str> {
        u.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    fn parse(pem: &str) -> Parsed {
        parse_csr_pem(pem.as_bytes()).unwrap()
    }

    #[test]
    fn kubelet_client_requires_the_nodes_identity_and_exact_usages() {
        let ok = parse(&csr_pem("system:node:n1", &["system:nodes"], &[], &[]));
        let u = usages(&["digital signature", "client auth"]);
        assert!(validate_kubelet_client(&ok, &u).is_ok());
        assert!(
            validate_kubelet_client(
                &ok,
                &usages(&["digital signature", "client auth", "server auth"])
            )
            .is_err(),
            "a client cert that also asks for server auth would be a serving cert for any node name"
        );
        assert!(validate_kubelet_client(&ok, &usages(&["client auth"])).is_err());
        let wrong_org = parse(&csr_pem("system:node:n1", &["system:masters"], &[], &[]));
        assert!(
            validate_kubelet_client(&wrong_org, &u).is_err(),
            "O=system:masters would be cluster-admin"
        );
        let two_orgs = parse(&csr_pem(
            "system:node:n1",
            &["system:nodes", "system:masters"],
            &[],
            &[],
        ));
        assert!(
            validate_kubelet_client(&two_orgs, &u).is_err(),
            "every organization counts, not just the first"
        );
        let not_node = parse(&csr_pem("alice", &["system:nodes"], &[], &[]));
        assert!(validate_kubelet_client(&not_node, &u).is_err());
        let with_san = parse(&csr_pem(
            "system:node:n1",
            &["system:nodes"],
            &["n1.example"],
            &[],
        ));
        assert!(validate_kubelet_client(&with_san, &u).is_err());
    }

    #[test]
    fn kubelet_serving_needs_a_san_and_serving_usages() {
        let u = usages(&["digital signature", "server auth"]);
        let ok = parse(&csr_pem(
            "system:node:n1",
            &["system:nodes"],
            &["n1.example"],
            &["10.0.0.5".parse().unwrap()],
        ));
        assert!(validate_kubelet_serving(&ok, &u).is_ok());
        let no_san = parse(&csr_pem("system:node:n1", &["system:nodes"], &[], &[]));
        assert!(validate_kubelet_serving(&no_san, &u).is_err());
        assert!(
            validate_kubelet_serving(&ok, &usages(&["digital signature", "client auth"])).is_err(),
            "a serving signer must not issue client-auth certificates"
        );
    }

    #[test]
    fn signature_of_a_tampered_request_is_rejected() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        let good = parse(&pem);
        assert!(check_signature(&good.req).is_ok());
        let mut bad = good.req.clone();
        bad.info.subject = parse(&csr_pem("system:node:other", &["system:nodes"], &[], &[]))
            .req
            .info
            .subject;
        assert!(
            check_signature(&bad).is_err(),
            "a request whose subject was swapped after signing proves no key possession"
        );
    }

    #[test]
    fn only_one_clean_pem_block_is_parsed() {
        let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
        assert!(parse_csr_pem(format!("{pem}{pem}").as_bytes()).is_err());
        assert!(parse_csr_pem(format!("junk\n{pem}").as_bytes()).is_err());
        assert!(parse_csr_pem(
            pem.replace("CERTIFICATE REQUEST", "NEW CERTIFICATE REQUEST")
                .as_bytes()
        )
        .is_err());
    }

    #[test]
    fn ip_sans_are_read_as_addresses() {
        let p = parse(&csr_pem(
            "system:node:n1",
            &["system:nodes"],
            &[],
            &["10.0.0.5".parse().unwrap(), "fd00::1".parse().unwrap()],
        ));
        assert_eq!(p.ips.len(), 2);
    }
}
