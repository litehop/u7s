use super::authority::{duration, Authority};
use super::*;
use crate::csr::testing::csr_pem;
use aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
use rcgen::{
    date_time_ymd, BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair,
};
use std::path::PathBuf;
use x509_cert::{
    der::{DecodePem as _, Encode as _},
    ext::pkix::{BasicConstraints as Bc, ExtendedKeyUsage, KeyUsage, SubjectAltName},
    Certificate,
};

struct Ca {
    dir: PathBuf,
}

impl Ca {
    fn new(tag: &str, not_after_year: i32) -> Ca {
        let dir = std::env::temp_dir().join(format!("u7s-kcm-ca-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut p = CertificateParams::default();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.distinguished_name = DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, "u7s-test-ca");
        p.not_before = date_time_ymd(2020, 1, 1);
        p.not_after = date_time_ymd(not_after_year, 1, 1);
        let cert = p.self_signed(&key).unwrap();
        std::fs::write(dir.join("ca.crt"), cert.pem()).unwrap();
        std::fs::write(dir.join("ca.key"), key.serialize_pem()).unwrap();
        Ca { dir }
    }

    fn load(&self) -> Result<Authority, String> {
        Authority::load(
            self.dir.join("ca.crt").to_str().unwrap(),
            self.dir.join("ca.key").to_str().unwrap(),
        )
    }

    fn cert(&self) -> Certificate {
        Certificate::from_pem(std::fs::read(self.dir.join("ca.crt")).unwrap()).unwrap()
    }
}

impl Drop for Ca {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn now() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

fn usages(u: &[&str]) -> Vec<String> {
    u.iter().map(|s| s.to_string()).collect()
}

fn issue(ca: &Ca, pem: &str, u: &[&str], ttl: Duration) -> Result<Certificate, String> {
    let parsed = crate::csr::parse_csr_pem(pem.as_bytes()).unwrap();
    let out = ca.load()?.sign(&parsed, &usages(u), ttl, now())?;
    Ok(Certificate::from_pem(out.as_bytes()).unwrap())
}

const HOUR: Duration = Duration::from_secs(3600);

#[test]
fn issued_certificate_chains_to_the_ca_and_keeps_the_exact_requested_subject() {
    let ca = Ca::new("chain", 2100);
    let pem = csr_pem(
        "system:node:n1",
        &["system:nodes", "extra-group"],
        &["n1.example"],
        &["10.0.0.5".parse().unwrap()],
    );
    let cert = issue(&ca, &pem, &["digital signature", "server auth"], 24 * HOUR).unwrap();
    let csr = crate::csr::parse_csr_pem(pem.as_bytes()).unwrap().req;
    let tbs = cert.tbs_certificate();
    assert_eq!(
        tbs.subject().to_der().unwrap(),
        csr.info.subject.to_der().unwrap(),
        "every organization must survive: groups are authorization"
    );
    assert_eq!(
        tbs.issuer().to_der().unwrap(),
        ca.cert().tbs_certificate().subject().to_der().unwrap(),
        "a different issuer encoding breaks chain building at the verifier"
    );
    assert_eq!(
        tbs.subject_public_key_info().to_der().unwrap(),
        csr.info.public_key.to_der().unwrap()
    );
    let ca_key = ca
        .cert()
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .unwrap()
        .to_vec();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, ca_key)
        .verify(
            &cert.tbs_certificate().to_der().unwrap(),
            cert.signature().as_bytes().unwrap(),
        )
        .expect("the signature must verify under the CA key");
    let (_, sans) = tbs.get_extension::<SubjectAltName>().unwrap().unwrap();
    assert_eq!(sans.0.len(), 2, "DNS and IP SANs are carried over");
}

#[test]
fn requested_extensions_never_reach_the_certificate() {
    let ca = Ca::new("ext", 2100);
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::default();
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p.distinguished_name = DistinguishedName::new();
    p.distinguished_name.push(DnType::CommonName, "mallory");
    p.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let pem = p.serialize_request(&key).unwrap().pem().unwrap();
    let cert = issue(&ca, &pem, &["digital signature", "client auth"], 24 * HOUR).unwrap();
    let tbs = cert.tbs_certificate();
    let (critical, bc) = tbs.get_extension::<Bc>().unwrap().unwrap();
    assert!(
        !bc.ca && critical,
        "a requester must not be able to mint a sub-CA by asking for CA:true"
    );
    let (_, ku) = tbs.get_extension::<KeyUsage>().unwrap().unwrap();
    assert!(
        ku.digital_signature() && !ku.key_cert_sign(),
        "usages come from spec.usages, not the request's own key-usage extension"
    );
    let (_, eku) = tbs.get_extension::<ExtendedKeyUsage>().unwrap().unwrap();
    assert_eq!(eku.0.len(), 1);
}

#[test]
fn validity_is_backdated_and_ttl_bound_and_never_outlives_the_ca() {
    let ca = Ca::new("valid", 2100);
    let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
    let secs = |t: &x509_cert::time::Time| t.to_unix_duration().as_secs();
    let now_s = 1_800_000_000;
    let long = issue(&ca, &pem, &["client auth"], 24 * HOUR).unwrap();
    let v = long.tbs_certificate().validity();
    assert_eq!(secs(&v.not_before), now_s - 300);
    assert_eq!(secs(&v.not_after), now_s + 24 * 3600 - 300);
    let short = issue(&ca, &pem, &["client auth"], HOUR).unwrap();
    assert_eq!(
        secs(&short.tbs_certificate().validity().not_after),
        now_s + 3600,
        "a short-lived certificate is not backdated at its end"
    );
    let near = Ca::new("near", 2028);
    let capped = issue(&near, &pem, &["client auth"], HOUR * 24 * 365 * 5).unwrap();
    assert_eq!(
        secs(&capped.tbs_certificate().validity().not_after),
        secs(&near.cert().tbs_certificate().validity().not_after),
        "a leaf valid past its issuer cannot be verified"
    );
}

#[test]
fn expired_ca_refuses_to_sign() {
    let ca = Ca::new("expired", 2021);
    let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
    assert!(issue(&ca, &pem, &["client auth"], HOUR).is_err());
}

#[test]
fn serials_are_unique_per_issuance() {
    let ca = Ca::new("serial", 2100);
    let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
    let a = issue(&ca, &pem, &["client auth"], HOUR).unwrap();
    let b = issue(&ca, &pem, &["client auth"], HOUR).unwrap();
    assert_ne!(
        a.tbs_certificate().serial_number().as_bytes(),
        b.tbs_certificate().serial_number().as_bytes(),
        "two certificates from one issuer must never share a serial"
    );
}

#[test]
fn unknown_usage_and_unverifiable_request_are_refused() {
    let ca = Ca::new("refuse", 2100);
    let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
    assert!(issue(&ca, &pem, &["telepathy"], HOUR).is_err());
    let mut parsed = crate::csr::parse_csr_pem(pem.as_bytes()).unwrap();
    parsed.req.info.subject = crate::csr::parse_csr_pem(
        csr_pem("system:node:other", &["system:nodes"], &[], &[]).as_bytes(),
    )
    .unwrap()
    .req
    .info
    .subject;
    assert!(
        ca.load()
            .unwrap()
            .sign(&parsed, &usages(&["client auth"]), HOUR, now())
            .is_err(),
        "a request whose subject was altered after signing must not be certified"
    );
}

#[test]
fn key_that_does_not_belong_to_the_cert_is_refused() {
    let ca = Ca::new("mismatch", 2100);
    std::fs::write(
        ca.dir.join("ca.key"),
        KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .unwrap()
            .serialize_pem(),
    )
    .unwrap();
    assert!(
        ca.load().is_err(),
        "during a rotation the two files can disagree; signing with the wrong key issues certificates nobody trusts"
    );
}

#[test]
fn requested_expiration_only_shortens_the_ttl() {
    let ttl = 24 * HOUR;
    assert_eq!(duration(ttl, None), ttl);
    assert_eq!(duration(ttl, Some(7 * 24 * 3600)), ttl, "a requester cannot extend the signer's TTL");
    assert_eq!(duration(ttl, Some(60)), Duration::from_secs(600));
    assert_eq!(duration(ttl, Some(2 * 3600)), 2 * HOUR);
}

fn csr(signer: &str, usages: &[&str], pem: &str, conds: &[(&str, &str)]) -> NarrowCsr {
    let conds: Vec<_> = conds
        .iter()
        .map(|(t, s)| json!({"type": t, "status": s}))
        .collect();
    serde_json::from_value(json!({
        "metadata": {"name": "c"},
        "spec": {"request": STANDARD.encode(pem), "signerName": signer, "usages": usages},
        "status": {"conditions": conds},
    }))
    .unwrap()
}

const APPROVED: &[(&str, &str)] = &[("Approved", "True")];
const CLIENT: [&str; 2] = ["digital signature", "client auth"];

#[test]
fn only_approved_unfailed_requests_for_builtin_signers_are_signed() {
    let pem = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
    let sign = |c: NarrowCsr| matches!(plan(&c).unwrap(), Plan::Sign(_));
    assert!(sign(csr(csr::KUBELET_CLIENT, &CLIENT, &pem, APPROVED)));
    assert!(
        !sign(csr(csr::KUBELET_CLIENT, &CLIENT, &pem, &[])),
        "an unapproved request must stay unsigned: approval is the authorization"
    );
    assert!(!sign(csr(
        csr::KUBELET_CLIENT,
        &CLIENT,
        &pem,
        &[("Approved", "True"), ("Denied", "True")]
    )));
    assert!(!sign(csr(
        csr::KUBELET_CLIENT,
        &CLIENT,
        &pem,
        &[("Approved", "True"), ("Failed", "True")]
    )));
    assert!(
        matches!(
            plan(&csr("example.com/custom", &CLIENT, &pem, APPROVED)).unwrap(),
            Plan::Skip
        ),
        "a signerName this controller does not own belongs to its own signer"
    );
    assert!(matches!(
        plan(&csr("kubernetes.io/made-up", &CLIENT, &pem, APPROVED)).unwrap(),
        Plan::Skip
    ));
}

#[test]
fn requests_that_break_the_signers_rules_fail_instead_of_being_signed() {
    let node = csr_pem("system:node:n1", &["system:nodes"], &[], &[]);
    let fail = |c: NarrowCsr| matches!(plan(&c).unwrap(), Plan::Fail(_));
    assert!(
        fail(csr(
            csr::KUBELET_CLIENT,
            &["digital signature", "client auth", "server auth"],
            &node,
            APPROVED
        )),
        "approved with usages the kubelet-client signer does not allow"
    );
    let admin = csr_pem("system:node:n1", &["system:masters"], &[], &[]);
    assert!(
        fail(csr(csr::KUBELET_CLIENT, &CLIENT, &admin, APPROVED)),
        "even a manually approved system:masters request must not get a kubelet-client cert"
    );
    assert!(fail(csr(csr::KUBELET_SERVING, &["digital signature", "server auth"], &node, APPROVED)));
    assert!(fail(csr(csr::API_SERVER_CLIENT, &["server auth"], &node, APPROVED)));
    assert!(fail(csr(csr::API_SERVER_CLIENT, &["digital signature"], &node, APPROVED)));
    assert!(!fail(csr(csr::API_SERVER_CLIENT, &CLIENT, &node, APPROVED)));
    assert!(
        !fail(csr(csr::LEGACY_UNKNOWN, &["anything"], &node, APPROVED)),
        "legacy-unknown has no restrictions upstream"
    );
}

#[test]
fn an_unparseable_request_is_retried_not_failed() {
    let c = csr(csr::KUBELET_CLIENT, &CLIENT, "not a csr", APPROVED);
    assert!(plan(&c).is_err());
}

#[test]
fn outcome_is_applied_only_to_a_live_approved_unsigned_request() {
    let mut live = json!({"metadata": {"uid": "u1"}, "status": {"conditions": [{"type": "Approved", "status": "True"}]}});
    assert!(apply_outcome(&mut live, "u1", &json!({"certificate": "Zm9v"})));
    assert_eq!(live["status"]["certificate"], "Zm9v");
    assert!(!apply_outcome(&mut live, "u1", &json!({"certificate": "YmFy"})), "never replace an issued certificate");
    let mut failed = json!({"metadata": {"uid": "u1"}, "status": {"conditions": [{"type": "Approved", "status": "True"}]}});
    assert!(apply_outcome(&mut failed, "u1", &json!({"fail": "bad usage"})));
    let c = &failed["status"]["conditions"][1];
    assert_eq!((c["type"].as_str(), c["reason"].as_str()), (Some("Failed"), Some("SignerValidationFailure")));
    let mut unapproved = json!({"metadata": {"uid": "u1"}, "status": {}});
    assert!(!apply_outcome(&mut unapproved, "u1", &json!({"certificate": "Zm9v"})), "the cache may lag a denial");
    let mut denied = json!({"metadata": {"uid": "u1"}, "status": {"conditions": [{"type": "Approved"}, {"type": "Denied"}]}});
    assert!(!apply_outcome(&mut denied, "u1", &json!({"certificate": "Zm9v"})));
}

#[test]
fn a_recreated_request_with_the_same_name_never_gets_the_certificate_judged_for_another() {
    let mut recreated = json!({"metadata": {"uid": "new"}, "status": {"conditions": [{"type": "Approved", "status": "True"}]}});
    assert!(
        !apply_outcome(&mut recreated, "old", &json!({"certificate": "Zm9v"})),
        "a certificate for the old request's key must not be attached to its replacement"
    );
    assert!(recreated["status"]["certificate"].is_null());
}

#[tokio::test]
async fn a_csr_recreated_between_get_and_put_conflicts_and_gets_no_certificate() {
    let approved = |uid: &str, rv: &str| {
        json!({"metadata": {"uid": uid, "resourceVersion": rv},
            "status": {"conditions": [{"type": "Approved", "status": "True"}]}})
    };
    let old = approved("old", "1");
    let store = std::cell::RefCell::new(old.clone());
    let recreated = approved("new", "2");
    let outcome = json!({"certificate": "Zm9v"});
    let res = write_status_live(
        "old",
        &outcome,
        "/status",
        async { Ok(Some(old)) },
        |body| {
            *store.borrow_mut() = recreated.clone();
            let sent: Value = serde_json::from_str(&body).unwrap();
            let mut stored = store.borrow_mut();
            let rv = &sent["metadata"]["resourceVersion"];
            if !rv.is_null() && rv != &stored["metadata"]["resourceVersion"] {
                return std::future::ready(Ok((StatusCode::CONFLICT, "conflict".into())));
            }
            *stored = sent;
            std::future::ready(Ok((StatusCode::OK, String::new())))
        },
    )
    .await;
    assert!(res.is_err(), "a 409 must requeue so the CSR is judged again: {res:?}");
    assert_eq!(*store.borrow(), recreated, "the recreated CSR must not receive the old one's certificate");
}

