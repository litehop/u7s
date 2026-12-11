//! Publishes the cluster CA as the ClusterTrustBundle of signer
//! `kubernetes.io/kube-apiserver-serving`, named after the bundle's hash so a CA change creates
//! a new bundle and removes the old one. Pods that project this signer's bundle cannot start
//! without it.
//!
//! Matches upstream's `clustertrustbundlepublisher` (GA API only; the other versions are not
//! served): create the bundle when missing, restore its content on drift by updating the
//! cached copy, then delete every other bundle of the signer. The CA is `--root-ca-file`, read
//! once; a rotation restarts the process as for `root-ca-certificate-publisher-controller`.

use super::Ctx;
use crate::{
    client::ApiClient,
    informer::{Config, Object},
    workqueue,
};
use hyper::{Method, StatusCode};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::future::Future;
use x509_cert::Certificate;

pub const NAME: &str = "kube-apiserver-serving-clustertrustbundle-publisher-controller";
/// Upstream runs one worker.
const WORKERS: usize = 1;
const SIGNER: &str = "kubernetes.io/kube-apiserver-serving";
const PATH: &str = "/apis/certificates.k8s.io/v1/clustertrustbundles";

/// The whole cached bundle: an update is a PUT of the full object.
#[derive(Clone, Debug)]
pub struct CachedCtb(pub Value);

impl<'de> Deserialize<'de> for CachedCtb {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Value::deserialize(d).map(CachedCtb)
    }
}

impl Object for CachedCtb {
    fn namespace(&self) -> &str {
        ""
    }
    fn name(&self) -> &str {
        self.0["metadata"]["name"].as_str().unwrap_or("")
    }
}

/// The signer with `/` as `:`, then `:` and the first 12 bytes of the bundle's SHA-256 in hex.
pub fn bundle_name(ca: &str) -> String {
    let hash = Sha256::digest(ca.as_bytes());
    let hex: String = hash[..12].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}:{hex}", SIGNER.replace('/', ":"))
}

/// One apiserver round trip, so the sync runs against a fake in tests.
pub trait Api {
    fn send(
        &self,
        method: Method,
        path: String,
        body: Option<String>,
    ) -> impl Future<Output = Result<(StatusCode, String), String>>;
}

impl Api for ApiClient {
    async fn send(
        &self,
        method: Method,
        path: String,
        body: Option<String>,
    ) -> Result<(StatusCode, String), String> {
        self.request(method.clone(), &path, body)
            .await
            .map_err(|e| format!("{method} {path}: {e:#}"))
    }
}

async fn write(api: &impl Api, method: Method, path: String, body: Value) -> Result<(), String> {
    let (st, resp) = api.send(method.clone(), path.clone(), Some(body.to_string())).await?;
    if st.is_success() {
        Ok(())
    } else {
        Err(format!("{method} {path}: HTTP {st}: {resp}"))
    }
}

/// Reconciles against the cached bundles. Only bundles of this signer are considered even
/// though the informer selects on it, because a server ignoring the selector would otherwise
/// have every foreign bundle deleted.
///
/// A failed create or update returns before any delete, so the old bundle is never removed
/// while its replacement is missing. A failed delete does not stop the others and is returned
/// at the end so the sync is retried.
pub async fn sync(api: &impl Api, ca: &str, cached: &[CachedCtb]) -> Result<(), String> {
    let name = bundle_name(ca);
    let ours: Vec<&Value> = cached
        .iter()
        .map(|c| &c.0)
        .filter(|b| b["spec"]["signerName"] == SIGNER)
        .collect();
    match ours.iter().find(|b| b["metadata"]["name"] == name.as_str()) {
        None => {
            let bundle = json!({
                "apiVersion": "certificates.k8s.io/v1", "kind": "ClusterTrustBundle",
                "metadata": {"name": name},
                "spec": {"signerName": SIGNER, "trustBundle": ca},
            });
            write(api, Method::POST, PATH.into(), bundle).await?;
        }
        Some(b) if b["spec"]["trustBundle"] != ca => {
            let mut next = (*b).clone();
            next["spec"]["trustBundle"] = json!(ca);
            write(api, Method::PUT, format!("{PATH}/{name}"), next).await?;
        }
        Some(_) => {}
    }
    let mut failed = None;
    for b in ours {
        let Some(stale) = b["metadata"]["name"].as_str().filter(|n| *n != name) else {
            continue;
        };
        let path = format!("{PATH}/{stale}");
        match api.send(Method::DELETE, path.clone(), None).await {
            Ok((st, _)) if st.is_success() || st == StatusCode::NOT_FOUND => {}
            Ok((st, resp)) => failed = Some(format!("DELETE {path}: HTTP {st}: {resp}")),
            Err(e) => failed = Some(e),
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Upstream `readCA`: the file must parse as PEM certificates and hold at least one; the API
/// server rejects a bundle that does not, so publishing it would only fail forever.
fn check_ca(ca: &str) -> Result<(), String> {
    match Certificate::load_pem_chain(ca.as_bytes()) {
        Ok(certs) if !certs.is_empty() => Ok(()),
        Ok(_) => Err("holds no certificate".into()),
        Err(e) => Err(format!("not a certificate bundle: {e}")),
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let ca = std::fs::read_to_string(&ctx.root_ca_file)
        .map_err(|e| format!("reading root CA {}: {e}", ctx.root_ca_file))?;
    check_ca(&ca).map_err(|e| format!("root CA {}: {e}", ctx.root_ca_file))?;

    let q = workqueue::queue();
    let mut cfg = Config::new(PATH);
    cfg.field_selector = Some(format!("spec.signerName={SIGNER}"));
    let bundles = ctx.informers.informer::<CachedCtb>(cfg);
    let q_ev = q.clone();
    bundles.subscribe(move |_| q_ev.add(""));
    bundles.wait_synced().await?;
    q.add("");
    let (client, ca, bundles) = (&ctx.client, &ca, &bundles);
    workqueue::serve(NAME, q, WORKERS, workqueue::RETRY, |_| async move {
        let cached: Vec<CachedCtb> = bundles.with(|s| s.iter().cloned().collect());
        sync(&**client, ca, &cached).await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const CA: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    const NEW_CA: &str = "-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n";

    /// Records `METHOD path` and answers with the status queued for that call, 200 otherwise.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<(String, Option<Value>)>>,
        status: Mutex<Vec<(String, u16)>>,
    }

    impl Fake {
        fn failing(call: &str, code: u16) -> Self {
            let f = Fake::default();
            f.status.lock().unwrap().push((call.into(), code));
            f
        }
        fn log(&self) -> Vec<String> {
            self.calls.lock().unwrap().iter().map(|(c, _)| c.clone()).collect()
        }
        fn body(&self, i: usize) -> Value {
            self.calls.lock().unwrap()[i].1.clone().unwrap()
        }
    }

    impl Api for Fake {
        async fn send(
            &self,
            method: Method,
            path: String,
            body: Option<String>,
        ) -> Result<(StatusCode, String), String> {
            let call = format!("{method} {path}");
            let body = body.map(|b| serde_json::from_str(&b).unwrap());
            self.calls.lock().unwrap().push((call.clone(), body));
            let code = self
                .status
                .lock()
                .unwrap()
                .iter()
                .find(|(c, _)| *c == call)
                .map_or(200, |(_, s)| *s);
            Ok((StatusCode::from_u16(code).unwrap(), String::new()))
        }
    }

    fn cached(name: &str, signer: &str, bundle: &str) -> CachedCtb {
        CachedCtb(json!({"metadata": {"name": name, "resourceVersion": "7", "labels": {"k": "v"}},
            "spec": {"signerName": signer, "trustBundle": bundle}}))
    }

    #[test]
    fn ca_must_parse_as_certificates_like_upstream_read_ca() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let real = rcgen::CertificateParams::new(vec![]).unwrap().self_signed(&key).unwrap().pem();
        check_ca(&real).expect("a real certificate is accepted");
        assert!(
            check_ca(CA).is_err(),
            "a CERTIFICATE block with garbage DER would be published and rejected by the apiserver forever"
        );
        assert!(check_ca("").is_err(), "an empty file holds no certificate");
        assert!(check_ca("not pem").is_err(), "no PEM block holds no certificate");
    }

    fn path(name: &str) -> String {
        format!("{PATH}/{name}")
    }

    #[test]
    fn bundle_name_is_signer_with_colons_and_first_12_hash_bytes() {
        // sha256("") = e3b0c44298fc1c149afbf4c8996fb924...: pins the algorithm and the 12-byte cut.
        assert_eq!(
            bundle_name(""),
            "kubernetes.io:kube-apiserver-serving:e3b0c44298fc1c149afbf4c8"
        );
        assert_ne!(
            bundle_name(CA),
            bundle_name(NEW_CA),
            "a CA change must yield a new name or rotation would overwrite in place"
        );
    }

    #[tokio::test]
    async fn missing_bundle_is_created_with_signer_and_ca() {
        let api = Fake::default();
        sync(&api, CA, &[]).await.unwrap();
        assert_eq!(api.log(), [format!("POST {PATH}")]);
        let b = api.body(0);
        assert_eq!(b["metadata"]["name"], bundle_name(CA));
        assert_eq!(
            b["spec"],
            json!({"signerName": SIGNER, "trustBundle": CA}),
            "pods project the bundle by signer, so both fields must be set"
        );
    }

    #[tokio::test]
    async fn current_bundle_is_left_alone() {
        let api = Fake::default();
        sync(&api, CA, &[cached(&bundle_name(CA), SIGNER, CA)]).await.unwrap();
        assert!(api.log().is_empty(), "steady state must not write: {:?}", api.log());
    }

    #[tokio::test]
    async fn drifted_content_is_restored_on_the_cached_copy() {
        let api = Fake::default();
        let name = bundle_name(CA);
        sync(&api, CA, &[cached(&name, SIGNER, "tampered")]).await.unwrap();
        assert_eq!(api.log(), [format!("PUT {}", path(&name))]);
        let b = api.body(0);
        assert_eq!(b["spec"]["trustBundle"], CA, "pods trust this content");
        assert_eq!(
            b["metadata"]["resourceVersion"], "7",
            "the cached resourceVersion makes a concurrent writer fail the PUT with 409"
        );
        assert_eq!(b["metadata"]["labels"], json!({"k": "v"}), "a PUT replaces the object");
    }

    #[tokio::test]
    async fn rotation_creates_new_bundle_then_deletes_the_old() {
        let api = Fake::default();
        let old = bundle_name(CA);
        sync(&api, NEW_CA, &[cached(&old, SIGNER, CA)]).await.unwrap();
        assert_eq!(
            api.log(),
            [format!("POST {PATH}"), format!("DELETE {}", path(&old))],
            "create first so pods never see the signer without a bundle"
        );
        assert_eq!(api.body(0)["metadata"]["name"], bundle_name(NEW_CA));
    }

    #[tokio::test]
    async fn foreign_bundles_of_the_signer_are_deleted() {
        let api = Fake::default();
        let ours = bundle_name(CA);
        let cache = [
            cached(&ours, SIGNER, CA),
            cached("kubernetes.io:kube-apiserver-serving:manual", SIGNER, "x"),
        ];
        sync(&api, CA, &cache).await.unwrap();
        assert_eq!(
            api.log(),
            [format!("DELETE {}", path("kubernetes.io:kube-apiserver-serving:manual"))],
            "upstream keeps exactly one bundle for the signer"
        );
    }

    #[tokio::test]
    async fn other_signers_bundles_are_never_touched() {
        let api = Fake::default();
        let cache = [
            cached(&bundle_name(CA), SIGNER, CA),
            cached("example.com:foo:v1", "example.com/foo", CA),
            CachedCtb(json!({"metadata": {"name": "unsigned"}, "spec": {"trustBundle": CA}})),
        ];
        sync(&api, CA, &cache).await.unwrap();
        assert!(
            api.log().is_empty(),
            "deleting another signer's bundle would break its pods: {:?}",
            api.log()
        );
    }

    #[tokio::test]
    async fn failed_create_keeps_the_old_bundle() {
        let api = Fake::failing(&format!("POST {PATH}"), 500);
        let old = bundle_name(CA);
        let err = sync(&api, NEW_CA, &[cached(&old, SIGNER, CA)]).await.unwrap_err();
        assert!(err.contains("500"), "{err}");
        assert_eq!(api.log(), [format!("POST {PATH}")], "no delete before the replacement exists");
    }

    #[tokio::test]
    async fn failed_delete_still_deletes_the_rest_and_retries() {
        let (a, b) = ("kubernetes.io:kube-apiserver-serving:a", "kubernetes.io:kube-apiserver-serving:b");
        let api = Fake::failing(&format!("DELETE {}", path(a)), 500);
        let cache = [
            cached(&bundle_name(CA), SIGNER, CA),
            cached(a, SIGNER, "x"),
            cached(b, SIGNER, "y"),
        ];
        assert!(sync(&api, CA, &cache).await.is_err(), "an error requeues the sync");
        assert_eq!(api.log(), [format!("DELETE {}", path(a)), format!("DELETE {}", path(b))]);
    }

    #[tokio::test]
    async fn delete_of_an_already_gone_bundle_is_success() {
        let a = "kubernetes.io:kube-apiserver-serving:a";
        let api = Fake::failing(&format!("DELETE {}", path(a)), 404);
        let cache = [cached(&bundle_name(CA), SIGNER, CA), cached(a, SIGNER, "x")];
        sync(&api, CA, &cache).await.unwrap();
    }
}
