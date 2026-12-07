//! Black-box: the real `u7s-kcm` binary (CSR approving and signing) against a real u7s-apiserver.
//! A joining kubelet's client CSR is approved after a SubjectAccessReview and signed by the
//! cluster CA; nothing else is approved, and nothing unapproved is signed.

mod common;

use base64::Engine as _;
use common::*;
use hyper::Method;
use politeia::{BearerSource, HyperApiClient};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair};
use rustls::pki_types::{pem::PemObject as _, CertificateDer};
use serde_json::{json, Value};
use std::time::Duration;
use u7s_kcm::controllers::{csr_approving, csr_signing};
use x509_cert::{der::DecodePem as _, Certificate};

const WITHIN: Duration = Duration::from_secs(45);
const CSRS: &str = "/apis/certificates.k8s.io/v1/certificatesigningrequests";
const KUBELET_CLIENT: &str = "kubernetes.io/kube-apiserver-client-kubelet";
const API_CLIENT: &str = "kubernetes.io/kube-apiserver-client";

fn b64(s: impl AsRef<[u8]>) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

fn csr_pem(cn: &str, org: &str) -> String {
    let mut p = CertificateParams::default();
    p.distinguished_name = DistinguishedName::new();
    p.distinguished_name.push(DnType::CommonName, cn);
    p.distinguished_name.push(DnType::OrganizationName, org);
    p.serialize_request(&KeyPair::generate().unwrap())
        .unwrap()
        .pem()
        .unwrap()
}

async fn call(c: &HyperApiClient, m: Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let (st, b) = c
        .request(m, path, body.map(|b| b.to_string()))
        .await
        .unwrap();
    (st.as_u16(), serde_json::from_str(&b).unwrap_or(Value::Null))
}

async fn create_csr(c: &HyperApiClient, name: &str, signer: &str, usages: &[&str], pem: &str) {
    let (st, b) = call(
        c,
        Method::POST,
        CSRS,
        Some(json!({
            "apiVersion": "certificates.k8s.io/v1", "kind": "CertificateSigningRequest",
            "metadata": {"name": name},
            "spec": {"request": b64(pem), "signerName": signer, "usages": usages},
        })),
    )
    .await;
    assert!(st < 300, "create {name}: {st} {b}");
}

async fn get(admin: &Admin, name: &str) -> Value {
    call(&admin.0, Method::GET, &format!("{CSRS}/{name}"), None)
        .await
        .1
}

fn has_cond(csr: &Value, t: &str) -> bool {
    csr["status"]["conditions"]
        .as_array()
        .is_some_and(|c| c.iter().any(|c| c["type"] == t))
}

fn issued(csr: &Value) -> Option<Certificate> {
    let pem = b64_decode(
        csr["status"]["certificate"]
            .as_str()
            .filter(|c| !c.is_empty())?,
    );
    Some(Certificate::load_pem_chain(&pem).unwrap().remove(0))
}

fn b64_decode(s: &str) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode(s).unwrap()
}

/// A client that authenticates as the bootstrap token's user, the way a joining node does.
fn bootstrap_client(api: &Apiserver) -> HyperApiClient {
    let ca = CertificateDer::pem_file_iter(api.dir.join("ca-bundle.pem"))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let connector = politeia::build_ca_only_tls_connector(&ca).unwrap();
    HyperApiClient::new(
        format!("https://127.0.0.1:{}", api.port),
        connector.into(),
        Some(BearerSource::Static("abcdef.0123456789abcdef".into())),
    )
}

async fn create_bootstrap_token(admin: &Admin) {
    let (st, b) = call(
        &admin.0,
        Method::POST,
        "/api/v1/namespaces/kube-system/secrets",
        Some(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "bootstrap-token-abcdef", "namespace": "kube-system"},
            "type": "bootstrap.kubernetes.io/token",
            "data": {"token-id": b64("abcdef"), "token-secret": b64("0123456789abcdef"),
                "usage-bootstrap-authentication": b64("true")},
        })),
    )
    .await;
    assert!(st < 300, "{st} {b}");
}

async fn approve(admin: &Admin, name: &str) {
    let mut live = get(admin, name).await;
    live["status"]["conditions"] =
        json!([{"type": "Approved", "status": "True", "reason": "ByHand"}]);
    let (st, b) = call(
        &admin.0,
        Method::PUT,
        &format!("{CSRS}/{name}/approval"),
        Some(live),
    )
    .await;
    assert!(st < 300, "approve {name}: {st} {b}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn join_csr_is_approved_by_review_and_signed_by_the_cluster_ca() {
    let api = Apiserver::start("csr").await;
    let admin = api.admin();
    let ca = |f: &str| api.dir.join(f).to_string_lossy().into_owned();
    let (cert, key) = (ca("intermediate-cert.pem"), ca("intermediate.key"));
    let _kcm = Kcm::start_with(
        &api,
        &[csr_approving::NAME, csr_signing::NAME],
        &[
            "--cluster-signing-cert-file",
            &cert,
            "--cluster-signing-key-file",
            &key,
            "--cluster-signing-duration",
            "24h",
        ],
    );
    create_bootstrap_token(&admin).await;
    let joiner = bootstrap_client(&api);

    // Not a kubelet client request: the bootstrapper may create it, nobody approves it.
    create_csr(
        &joiner,
        "not-a-node",
        API_CLIENT,
        &["digital signature", "client auth"],
        &csr_pem("alice", "devs"),
    )
    .await;
    create_csr(
        &joiner,
        "join",
        KUBELET_CLIENT,
        &["digital signature", "client auth"],
        &csr_pem("system:node:joiner", "system:nodes"),
    )
    .await;

    let done = eventually(
        "the join CSR was never approved and signed; the node cannot get its client certificate",
        WITHIN,
        || get(&admin, "join"),
        |c| issued(c).is_some(),
    )
    .await;
    assert!(has_cond(&done, "Approved") && !has_cond(&done, "Denied"));
    let c = done["status"]["conditions"][0].clone();
    assert_eq!(c["reason"], "AutoApproved");
    let leaf = issued(&done).unwrap();
    let ca_cert = Certificate::from_pem(std::fs::read(&cert).unwrap()).unwrap();
    assert_eq!(
        x509_cert::der::Encode::to_der(leaf.tbs_certificate().issuer()).unwrap(),
        x509_cert::der::Encode::to_der(ca_cert.tbs_certificate().subject()).unwrap(),
        "the certificate must name the cluster CA as issuer"
    );

    let other = get(&admin, "not-a-node").await;
    assert!(
        !has_cond(&other, "Approved") && issued(&other).is_none(),
        "only kubelet client requests are auto-approved: {other}"
    );

    // An operator approves it by hand: the signer, not the approver, then issues it.
    approve(&admin, "not-a-node").await;
    let signed = eventually(
        "a manually approved kube-apiserver-client request was never signed",
        WITHIN,
        || get(&admin, "not-a-node"),
        |c| issued(c).is_some(),
    )
    .await;
    assert!(issued(&signed).is_some());

    // Approved with usages the signer's rules forbid: marked Failed, never signed.
    create_csr(
        &admin.0,
        "bad-usage",
        API_CLIENT,
        &["server auth"],
        &csr_pem("bob", "devs"),
    )
    .await;
    approve(&admin, "bad-usage").await;
    let failed = eventually(
        "a request breaking the signer's rules was neither signed nor marked Failed",
        WITHIN,
        || get(&admin, "bad-usage"),
        |c| has_cond(c, "Failed"),
    )
    .await;
    assert!(issued(&failed).is_none());

    // A signerName no built-in signer owns is left alone even when approved.
    create_csr(
        &admin.0,
        "foreign",
        "example.com/custom",
        &["client auth"],
        &csr_pem("carol", "devs"),
    )
    .await;
    approve(&admin, "foreign").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let foreign = get(&admin, "foreign").await;
    assert!(
        issued(&foreign).is_none(),
        "the cluster CA must not sign for a signer it does not own"
    );
}
