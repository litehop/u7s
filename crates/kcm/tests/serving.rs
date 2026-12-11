//! The secure port against a real u7s-apiserver: the delegated TokenReview and
//! SubjectAccessReview paths, the client-CA lookup in the extension-apiserver-authentication
//! ConfigMap, and the endpoints' status codes and bodies.

mod common;

use common::{eventually_true, Admin, Apiserver, Kcm};
use hyper::Method;
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug)]
struct AnyServer;

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            m,
            c,
            d,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Clone)]
enum Creds {
    None,
    Token(String),
    Cert { cert: PathBuf, key: PathBuf },
}

struct Reply {
    status: u16,
    content_type: String,
    body: String,
}

async fn get(port: u16, path: &str, creds: &Creds) -> Result<Reply, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let b = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer));
    let config = match creds {
        Creds::Cert { cert, key } => b
            .with_client_auth_cert(
                CertificateDer::pem_file_iter(cert)
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap(),
                PrivateKeyDer::from_pem_file(key).unwrap(),
            )
            .unwrap(),
        _ => b.with_no_client_auth(),
    };
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .map_err(|e| e.to_string())?;
    let auth = match creds {
        Creds::Token(t) => format!("Authorization: Bearer {t}\r\n"),
        _ => String::new(),
    };
    tls.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n")
            .as_bytes(),
    )
    .await
    .map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let _ = tls.read_to_end(&mut raw).await;
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .ok_or(format!("no response: {raw:?}"))?;
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let content_type = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-type: ")
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(body)
    } else {
        body.to_owned()
    };
    Ok(Reply {
        status,
        content_type,
        body,
    })
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((len, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(len.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        out.push_str(&rest[..n]);
        s = &rest[n + 2..];
    }
    out
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Serving {
    api: Apiserver,
    kcm: Kcm,
    port: u16,
    admin: Admin,
}

impl Serving {
    async fn start(name: &str, extra: &[&str]) -> Serving {
        let api = Apiserver::start(name).await;
        let port = free_port();
        let kubeconfig = api.dir.join("kcm-kubeconfig");
        let (p, k) = (port.to_string(), kubeconfig.to_string_lossy().into_owned());
        let mut args = vec![
            "--bind-address=127.0.0.1",
            "--secure-port",
            &p,
            "--authentication-kubeconfig",
            &k,
            "--authorization-kubeconfig",
            &k,
        ];
        args.extend_from_slice(extra);
        let admin = api.admin();
        // Kcm::spawn writes kcm-kubeconfig, so the flags can name it before the process starts.
        let kcm = Kcm::start_logged_with(
            &api,
            &[
                "root-ca-certificate-publisher-controller",
                "horizontal-pod-autoscaler-controller",
            ],
            &args,
        );
        let mut s = Serving {
            api,
            kcm,
            port,
            admin,
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !matches!(get(port, "/healthz", &Creds::None).await, Ok(r) if r.status == 200) {
            assert!(
                !s.kcm.exited() && std::time::Instant::now() < deadline,
                "the secure port never answered /healthz; u7s-kcm log:\n{}",
                s.kcm.log()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        s
    }

    fn admin_cert(&self) -> Creds {
        let kc = std::fs::read_to_string(self.api.dir.join("kubeconfig")).unwrap();
        let field = |name: &str| {
            let v = kc
                .lines()
                .find_map(|l| l.trim().strip_prefix(&format!("{name}: ")))
                .unwrap_or_else(|| panic!("{name} in kubeconfig:\n{kc}"));
            PathBuf::from(v)
        };
        Creds::Cert {
            cert: field("client-certificate"),
            key: field("client-key"),
        }
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (st, b) = self
            .admin
            .0
            .request(Method::POST, path, Some(body.to_string()))
            .await
            .unwrap();
        assert!(st.is_success(), "{path}: {st} {b}");
        serde_json::from_str(&b).unwrap()
    }

    /// A ServiceAccount token, bound to `system:monitoring` if `monitoring`.
    async fn sa_token(&self, name: &str, monitoring: bool) -> String {
        self.post(
            "/api/v1/namespaces/default/serviceaccounts",
            json!({"apiVersion": "v1", "kind": "ServiceAccount", "metadata": {"name": name}}),
        )
        .await;
        if monitoring {
            self.post(
                "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings",
                json!({"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRoleBinding",
                    "metadata": {"name": format!("{name}-monitoring")},
                    "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole",
                        "name": "system:monitoring"},
                    "subjects": [{"kind": "ServiceAccount", "name": name, "namespace": "default"}]}),
            )
            .await;
        }
        let t = self
            .post(
                &format!("/api/v1/namespaces/default/serviceaccounts/{name}/token"),
                json!({"apiVersion": "authentication.k8s.io/v1", "kind": "TokenRequest",
                    "spec": {"expirationSeconds": 3600}}),
            )
            .await;
        t["status"]["token"].as_str().unwrap().to_owned()
    }

    /// POSTs u7s-kcm has sent: its only POSTs while idle are the delegated TokenReviews and
    /// SubjectAccessReviews.
    async fn review_posts(&self) -> u64 {
        let body = get(self.port, "/metrics", &self.admin_cert())
            .await
            .unwrap()
            .body;
        body.lines()
            .filter(|l| {
                l.starts_with("rest_client_requests_total{") && l.contains("method=\"POST\"")
            })
            .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }
}

#[tokio::test]
async fn health_endpoints_match_upstream_without_credentials() {
    let s = Serving::start("serving-health", &[]).await;

    let ok = get(s.port, "/healthz", &Creds::None).await.unwrap();
    assert_eq!(
        (ok.status, ok.body.as_str(), ok.content_type.as_str()),
        (200, "ok", "text/plain; charset=utf-8"),
        "kubelet probes and load balancers send no credentials to /healthz"
    );

    let verbose = get(s.port, "/healthz?verbose", &Creds::None).await.unwrap();
    assert_eq!(
        verbose.body,
        "[+]root-ca-certificate-publisher-controller ok\n[+]horizontal-pod-autoscaler-controller ok\nhealthz check passed\n",
        "one check per started controller, as upstream names them"
    );

    for path in ["/readyz", "/livez"] {
        let r = get(s.port, path, &Creds::None).await.unwrap();
        assert_eq!(
            (r.status, r.body.as_str()),
            (404, "404 page not found\n"),
            "{path} is always-allowed but unrouted in the Go kube-controller-manager"
        );
    }

    let sub = get(
        s.port,
        "/healthz/horizontal-pod-autoscaler-controller",
        &Creds::None,
    )
    .await
    .unwrap();
    assert_eq!(
        sub.status, 403,
        "only the exact health paths skip authorization"
    );
}

#[tokio::test]
async fn metrics_requires_a_credential_the_apiserver_grants_get_on_metrics() {
    let s = Serving::start("serving-auth", &[]).await;
    let forbidden = |user: &str| {
        format!(
            "{{\"kind\":\"Status\",\"apiVersion\":\"v1\",\"metadata\":{{}},\"status\":\"Failure\",\"message\":\"forbidden: User \\\"{user}\\\" cannot get path \\\"/metrics\\\"\",\"reason\":\"Forbidden\",\"details\":{{}},\"code\":403}}"
        )
    };

    let anon = get(s.port, "/metrics", &Creds::None).await.unwrap();
    assert_eq!(
        (anon.status, anon.body),
        (403, forbidden("system:anonymous")),
        "no credential is anonymous, and anonymous has no RBAC on /metrics"
    );

    let bad = get(s.port, "/metrics", &Creds::Token("not-a-token".into()))
        .await
        .unwrap();
    assert_eq!(
        (bad.status, bad.body.as_str()),
        (
            401,
            "{\"kind\":\"Status\",\"apiVersion\":\"v1\",\"metadata\":{},\"status\":\"Failure\",\"message\":\"Unauthorized\",\"reason\":\"Unauthorized\",\"code\":401}"
        ),
        "a token the apiserver rejects must not fall back to anonymous"
    );

    let plain = s.sa_token("plain", false).await;
    let no_rbac = get(s.port, "/metrics", &Creds::Token(plain)).await.unwrap();
    assert_eq!(
        (no_rbac.status, no_rbac.body),
        (403, forbidden("system:serviceaccount:default:plain")),
        "an authenticated user without RBAC is forbidden, not unauthorized"
    );

    let monitor = s.sa_token("scraper", true).await;
    let ok = get(s.port, "/metrics", &Creds::Token(monitor))
        .await
        .unwrap();
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert!(
        ok.content_type.starts_with("text/plain; version=0.0.4"),
        "{}",
        ok.content_type
    );
    for want in [
        "# TYPE kubernetes_build_info gauge",
        "# TYPE running_managed_controllers gauge",
        "# TYPE rest_client_requests_total counter",
        "# TYPE workqueue_depth gauge",
        "# TYPE workqueue_unfinished_work_seconds gauge",
        "# TYPE workqueue_longest_running_processor_seconds gauge",
    ] {
        assert!(ok.body.contains(want), "missing {want}");
    }

    let cert = get(s.port, "/metrics", &s.admin_cert()).await.unwrap();
    assert_eq!(
        cert.status, 200,
        "a client certificate from the cluster CA (read from the extension-apiserver-authentication ConfigMap) in system:masters is always authorized: {}",
        cert.body
    );
}

#[tokio::test]
async fn a_token_verdict_is_cached_for_the_ttl_so_scrapes_do_not_hit_the_apiserver() {
    let s = Serving::start("serving-cache", &[]).await;
    let token = s.sa_token("cached", true).await;
    let creds = Creds::Token(token);
    let before = s.review_posts().await;

    for _ in 0..5 {
        assert_eq!(get(s.port, "/metrics", &creds).await.unwrap().status, 200);
    }

    assert_eq!(
        s.review_posts().await - before,
        2,
        "five scrapes within the 10 s TTL cost one TokenReview and one SubjectAccessReview"
    );
}

#[tokio::test]
async fn a_zero_ttl_asks_the_apiserver_on_every_request() {
    let s = Serving::start(
        "serving-nocache",
        &[
            "--authentication-token-webhook-cache-ttl=0s",
            "--authorization-webhook-cache-authorized-ttl=0s",
        ],
    )
    .await;
    let creds = Creds::Token(s.sa_token("uncached", true).await);
    let before = s.review_posts().await;

    for _ in 0..3 {
        assert_eq!(get(s.port, "/metrics", &creds).await.unwrap().status, 200);
    }

    assert_eq!(
        s.review_posts().await - before,
        6,
        "the TTL flag is what bounds how long a revoked token keeps working"
    );
}

#[tokio::test]
async fn hpa_metrics_follow_the_hpas_in_the_cluster() {
    let s = Serving::start("serving-hpa", &[]).await;
    let scrape = async || get(s.port, "/metrics", &s.admin_cert()).await.unwrap().body;
    let hpa = |name: &str, api_version: &str| {
        json!({"apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": name, "namespace": "default"},
            "spec": {"scaleTargetRef": {"apiVersion": api_version, "kind": "Deployment", "name": "gone"},
                "minReplicas": 1, "maxReplicas": 3,
                "metrics": [{"type": "Resource", "resource": {"name": "cpu",
                    "target": {"type": "Utilization", "averageUtilization": 50}}}]}})
    };

    s.post(
        "/apis/autoscaling/v2/namespaces/default/horizontalpodautoscalers",
        hpa("bad-version", "a/b/c"),
    )
    .await;

    eventually_true("a spec error is counted", Duration::from_secs(30), async || {
        scrape().await.contains(
            "horizontal_pod_autoscaler_controller_reconciliations_total{action=\"none\",error=\"spec\"}",
        )
    })
    .await;
    let body = scrape().await;
    for want in [
        "horizontal_pod_autoscaler_controller_num_horizontal_pod_autoscalers 1\n",
        "# TYPE horizontal_pod_autoscaler_controller_reconciliation_duration_seconds histogram",
    ] {
        assert!(body.contains(want), "missing {want} in:\n{body}");
    }
}

#[tokio::test]
async fn the_secure_port_speaks_tls_1_3_only_like_the_apiserver() {
    let s = Serving::start("serving-tls", &[]).await;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer))
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", s.port))
        .await
        .unwrap();
    let r = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await;
    assert!(
        r.is_err(),
        "u7s drops TLS 1.2 on every port it serves; a 1.2 floor here would be the one weak listener"
    );
}
