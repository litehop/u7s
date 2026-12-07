//! The signing CA: issues an X.509 certificate for a CSR the way upstream's
//! `PermissiveSigningPolicy` does. The subject, public key and DNS/email/IP/URI SANs come from the
//! request; every other requested extension is dropped, BasicConstraints is `CA:false`, and key
//! usages come from the CSR's `usages`, never from the request's own extensions.

use crate::csr::{check_signature, Parsed};
use aws_lc_rs::{
    rand::{self, SystemRandom},
    signature::{
        EcdsaKeyPair, KeyPair as _, UnparsedPublicKey, ECDSA_P256_SHA256_ASN1,
        ECDSA_P256_SHA256_ASN1_SIGNING,
    },
};
use std::time::{Duration, SystemTime};
use x509_cert::{
    der::{
        asn1::{BitString, Ia5String, ObjectIdentifier, OctetString},
        flagset::FlagSet,
        pem::LineEnding,
        oid::AssociatedOid, Decode as _, Encode, Sequence,
    },
    ext::{
        pkix::{
            name::GeneralName, AuthorityKeyIdentifier, BasicConstraints, ExtendedKeyUsage,
            KeyUsage, KeyUsages, SubjectAltName, SubjectKeyIdentifier,
        },
        Extension,
    },
    name::Name,
    serial_number::SerialNumber,
    spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned},
    time::Time,
    Certificate,
};

/// 5 minutes of backdating, which must stay below the minimum requested TTL.
const BACKDATE: Duration = Duration::from_secs(5 * 60);
/// Below this a certificate is "short": its end is not backdated.
const SHORT: Duration = Duration::from_secs(8 * 3600);
const MIN_TTL: Duration = Duration::from_secs(10 * 60);
const ECDSA_WITH_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");

#[derive(Sequence)]
struct Validity {
    not_before: Time,
    not_after: Time,
}

#[derive(Sequence)]
struct Tbs {
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT")]
    version: u8,
    serial: SerialNumber,
    signature: AlgorithmIdentifierOwned,
    issuer: Name,
    validity: Validity,
    subject: Name,
    spki: SubjectPublicKeyInfoOwned,
    #[asn1(context_specific = "3", tag_mode = "EXPLICIT")]
    extensions: Vec<Extension>,
}

#[derive(Sequence)]
struct Cert {
    tbs: Tbs,
    algorithm: AlgorithmIdentifierOwned,
    signature: BitString,
}

pub struct Authority {
    cert: Certificate,
    key: EcdsaKeyPair,
    not_after: SystemTime,
}

fn one_pem_cert(pem: &[u8]) -> Result<Certificate, String> {
    let mut pem = pem.trim_ascii().to_vec();
    pem.push(b'\n');
    let blocks = pem.windows(11).filter(|w| *w == b"-----BEGIN ").count();
    if blocks != 1 {
        return Err(format!("expected 1 certificate, found {blocks}"));
    }
    let (label, der) = x509_cert::der::pem::decode_vec(&pem).map_err(|e| format!("not a PEM certificate: {e}"))?;
    if label != "CERTIFICATE" {
        return Err(format!("expected a CERTIFICATE block, found {label}"));
    }
    Certificate::from_der(&der).map_err(|e| format!("not a certificate: {e}"))
}

impl Authority {
    /// Reads both files afresh: the apiserver rotates the intermediate in place, and a signer
    /// that cached the old pair would issue certificates its own trust chain no longer holds.
    /// Only ECDSA P-256 keys are accepted (what u7s issues); the key must belong to the cert.
    pub fn load(cert_file: &str, key_file: &str) -> Result<Self, String> {
        let cert_pem =
            std::fs::read(cert_file).map_err(|e| format!("reading CA cert {cert_file}: {e}"))?;
        let key_pem =
            std::fs::read(key_file).map_err(|e| format!("reading CA key {key_file}: {e}"))?;
        let cert = one_pem_cert(&cert_pem).map_err(|e| format!("CA cert {cert_file}: {e}"))?;
        let (label, der) = x509_cert::der::pem::decode_vec(&key_pem)
            .map_err(|e| format!("CA key {key_file}: not PEM: {e}"))?;
        if label != "PRIVATE KEY" {
            return Err(format!(
                "CA key {key_file}: expected a PKCS#8 PRIVATE KEY, found {label}"
            ));
        }
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &der)
            .map_err(|e| format!("CA key {key_file}: not an ECDSA P-256 PKCS#8 key: {e}"))?;
        let cert_pub = cert
            .tbs_certificate()
            .subject_public_key_info()
            .subject_public_key
            .as_bytes();
        if cert_pub != Some(key.public_key().as_ref()) {
            return Err(format!(
                "CA key {key_file} does not match CA cert {cert_file} (a rotation in progress?)"
            ));
        }
        let not_after = cert
            .tbs_certificate()
            .validity()
            .not_after
            .to_system_time();
        Ok(Authority {
            cert,
            key,
            not_after,
        })
    }

    /// The PEM certificate for `parsed` with `usages`, valid for `ttl` from `now` (capped at the
    /// CA's own expiry).
    pub fn sign(
        &self,
        parsed: &Parsed,
        usages: &[String],
        ttl: Duration,
        now: SystemTime,
    ) -> Result<String, String> {
        check_signature(&parsed.req)
            .map_err(|e| format!("unable to verify certificate request signature: {e}"))?;
        let (key_usage, ext_usages) = key_usages(usages)?;
        let not_before = now - BACKDATE;
        let mut not_after = if ttl < SHORT {
            now + ttl
        } else {
            now + ttl - BACKDATE
        };
        if not_after >= self.not_after {
            not_after = self.not_after;
        }
        if not_before >= self.not_after {
            return Err(format!("the signer has expired: NotAfter={:?}", self.not_after));
        }
        if now >= self.not_after {
            return Err("refusing to sign a certificate that expired in the past".into());
        }

        let mut serial = [0u8; 16];
        rand::fill(&mut serial).map_err(|_| "unable to generate a serial number".to_string())?;
        serial[0] &= 0x7f;

        let ca = self.cert.tbs_certificate();
        let mut extensions = vec![ext(
            &BasicConstraints {
                ca: false,
                path_len_constraint: None,
            },
            true,
        )?];
        if let Some(ku) = key_usage {
            extensions.push(ext(&KeyUsage(ku), true)?);
        }
        if !ext_usages.is_empty() {
            extensions.push(ext(&ExtendedKeyUsage(ext_usages), false)?);
        }
        let subject = parsed.req.info.subject.clone();
        let sans = alt_names(parsed)?;
        if !sans.is_empty() {
            let e = ext(&SubjectAltName(sans), subject.is_empty())?;
            extensions.push(e);
        }
        if let Some(ski) = ca.get_extension::<SubjectKeyIdentifier>().ok().flatten() {
            let aki = AuthorityKeyIdentifier {
                key_identifier: Some(ski.1.0),
                authority_cert_issuer: None,
                authority_cert_serial_number: None,
            };
            extensions.push(ext(&aki, false)?);
        }

        let algorithm = AlgorithmIdentifierOwned {
            oid: ECDSA_WITH_SHA256,
            parameters: None,
        };
        let tbs = Tbs {
            version: 2,
            serial: SerialNumber::new(&serial).map_err(|e| e.to_string())?,
            signature: algorithm.clone(),
            issuer: ca.subject().clone(),
            validity: Validity {
                not_before: Time::try_from(not_before).map_err(|e| e.to_string())?,
                not_after: Time::try_from(not_after).map_err(|e| e.to_string())?,
            },
            subject,
            spki: parsed.req.info.public_key.clone(),
            extensions,
        };
        let tbs_der = tbs.to_der().map_err(|e| e.to_string())?;
        let signature = self
            .key
            .sign(&SystemRandom::new(), &tbs_der)
            .map_err(|_| "failed to sign certificate".to_string())?;
        let ca_pub = ca
            .subject_public_key_info()
            .subject_public_key
            .as_bytes()
            .unwrap_or_default();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, ca_pub)
            .verify(&tbs_der, signature.as_ref())
            .map_err(|_| "issued certificate does not verify under the CA key".to_string())?;
        let der = Cert {
            tbs,
            algorithm,
            signature: BitString::from_bytes(signature.as_ref()).map_err(|e| e.to_string())?,
        }
        .to_der()
        .map_err(|e| e.to_string())?;
        x509_cert::der::pem::encode_string("CERTIFICATE", LineEnding::LF, &der)
            .map_err(|e| e.to_string())
    }
}

fn ext<T: AssociatedOid + Encode>(v: &T, critical: bool) -> Result<Extension, String> {
    Ok(Extension {
        extn_id: T::OID,
        critical,
        extn_value: OctetString::new(v.to_der().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?,
    })
}

/// Go's `x509.CreateCertificate` order: DNS names, emails, IPs, URIs.
fn alt_names(p: &Parsed) -> Result<Vec<GeneralName>, String> {
    let ia5 = |s: &String| Ia5String::new(s).map_err(|e| format!("SAN {s:?}: {e}"));
    let mut out = Vec::new();
    for d in &p.dns_names {
        out.push(GeneralName::DnsName(ia5(d)?));
    }
    for e in &p.emails {
        out.push(GeneralName::Rfc822Name(ia5(e)?));
    }
    for ip in &p.ips {
        let octets = match ip {
            std::net::IpAddr::V4(a) => a.octets().to_vec(),
            std::net::IpAddr::V6(a) => a.octets().to_vec(),
        };
        out.push(GeneralName::IpAddress(
            OctetString::new(octets).map_err(|e| e.to_string())?,
        ));
    }
    for u in &p.uris {
        out.push(GeneralName::UniformResourceIdentifier(ia5(u)?));
    }
    Ok(out)
}

/// Upstream's `keyUsagesFromStrings`: key-usage bits, and extended usages in Go's enum order.
/// An unrecognised usage is an error, not silently dropped.
fn key_usages(
    usages: &[String],
) -> Result<(Option<FlagSet<KeyUsages>>, Vec<ObjectIdentifier>), String> {
    let mut bits: Option<FlagSet<KeyUsages>> = None;
    let mut ext_usages: Vec<(u8, &str)> = Vec::new();
    let mut unrecognized = Vec::new();
    for u in usages {
        let bit = match u.as_str() {
            "signing" | "digital signature" => Some(KeyUsages::DigitalSignature),
            "content commitment" => Some(KeyUsages::NonRepudiation),
            "key encipherment" => Some(KeyUsages::KeyEncipherment),
            "key agreement" => Some(KeyUsages::KeyAgreement),
            "data encipherment" => Some(KeyUsages::DataEncipherment),
            "cert sign" => Some(KeyUsages::KeyCertSign),
            "crl sign" => Some(KeyUsages::CRLSign),
            "encipher only" => Some(KeyUsages::EncipherOnly),
            "decipher only" => Some(KeyUsages::DecipherOnly),
            _ => None,
        };
        if let Some(b) = bit {
            bits = Some(bits.map_or(b.into(), |f| f | b));
            continue;
        }
        let e = match u.as_str() {
            "any" => (0, "2.5.29.37.0"),
            "server auth" => (1, "1.3.6.1.5.5.7.3.1"),
            "client auth" => (2, "1.3.6.1.5.5.7.3.2"),
            "code signing" => (3, "1.3.6.1.5.5.7.3.3"),
            "email protection" | "s/mime" => (4, "1.3.6.1.5.5.7.3.4"),
            "ipsec end system" => (5, "1.3.6.1.5.5.7.3.5"),
            "ipsec tunnel" => (6, "1.3.6.1.5.5.7.3.6"),
            "ipsec user" => (7, "1.3.6.1.5.5.7.3.7"),
            "timestamping" => (8, "1.3.6.1.5.5.7.3.8"),
            "ocsp signing" => (9, "1.3.6.1.5.5.7.3.9"),
            "microsoft sgc" => (10, "1.3.6.1.4.1.311.10.3.3"),
            "netscape sgc" => (11, "2.16.840.1.113730.4.1"),
            _ => {
                unrecognized.push(u.as_str());
                continue;
            }
        };
        ext_usages.push(e);
    }
    if !unrecognized.is_empty() {
        return Err(format!("unrecognized usage values: {unrecognized:?}"));
    }
    ext_usages.sort_unstable();
    ext_usages.dedup();
    Ok((
        bits,
        ext_usages
            .into_iter()
            .map(|(_, oid)| ObjectIdentifier::new_unwrap(oid))
            .collect(),
    ))
}

/// Upstream's `duration`: the request may shorten the signer's TTL but never extend it, and a
/// sanity floor of 10 minutes (twice the backdate).
pub fn duration(ttl: Duration, expiration_seconds: Option<i32>) -> Duration {
    let Some(secs) = expiration_seconds else {
        return ttl;
    };
    let requested = Duration::from_secs(secs.max(0) as u64);
    if requested > ttl {
        ttl
    } else if requested < MIN_TTL {
        MIN_TTL
    } else {
        requested
    }
}
