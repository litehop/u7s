//! The shared client's rate limit and 429 retry, against a stub apiserver that records when each
//! request arrives.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hyper::Method;
use rustls::pki_types::PrivateKeyDer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use u7s_kcm::client::ApiClient;

struct Stub {
    arrivals: Arc<Mutex<Vec<Instant>>>,
    heads: Arc<Mutex<Vec<String>>>,
    inner: Option<politeia::HyperApiClient>,
    _dir: std::path::PathBuf,
}

/// Serves `answer(n)` (status, body) to the n-th request (0-based).
async fn stub(answer: impl Fn(usize) -> (u16, String) + Send + Sync + 'static) -> Stub {
    stub_with_headers(move |n| {
        let (status, body) = answer(n);
        (status, body, String::new())
    })
    .await
}

/// As [`stub`], with raw extra response header lines (each ending `\r\n`) as the third element.
async fn stub_with_headers(
    answer: impl Fn(usize) -> (u16, String, String) + Send + Sync + 'static,
) -> Stub {
    let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![pair.cert.der().clone()],
        PrivateKeyDer::Pkcs8(pair.signing_key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let arrivals = Arc::new(Mutex::new(Vec::new()));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let answer = Arc::new(answer);
    let seen = arrivals.clone();
    let seen_heads = heads.clone();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let (acceptor, answer, seen, seen_heads) = (
                acceptor.clone(),
                answer.clone(),
                seen.clone(),
                seen_heads.clone(),
            );
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut buf = Vec::new();
                loop {
                    let mut chunk = [0u8; 4096];
                    match tls.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                    while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        seen_heads
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&buf[..end]).into_owned());
                        buf.drain(..end + 4);
                        let n = {
                            let mut s = seen.lock().unwrap();
                            s.push(Instant::now());
                            s.len() - 1
                        };
                        let (status, body, extra) = answer(n);
                        let resp = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra}\
                             Content-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if tls.write_all(resp.as_bytes()).await.is_err()
                            || tls.flush().await.is_err()
                        {
                            return;
                        }
                    }
                }
            });
        }
    });
    let dir = std::env::temp_dir().join(format!("u7s-throttle-{}-{port}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.display();
    std::fs::write(dir.join("cert.pem"), pair.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), pair.signing_key.serialize_pem()).unwrap();
    std::fs::write(
        dir.join("kubeconfig"),
        format!(
            "server: https://127.0.0.1:{port}\ncertificate-authority: {d}/cert.pem\n\
             client-certificate: {d}/cert.pem\nclient-key: {d}/key.pem\n"
        ),
    )
    .unwrap();
    let inner = politeia::kubeconfig_client(dir.join("kubeconfig").to_str().unwrap()).unwrap();
    Stub {
        arrivals,
        heads,
        inner: Some(inner),
        _dir: dir,
    }
}

impl Stub {
    fn limited(&mut self, qps: f64, burst: u32) -> Arc<ApiClient> {
        Arc::new(ApiClient::with_limit(
            self.inner.take().unwrap(),
            qps,
            burst,
        ))
    }

    fn requests(&self) -> usize {
        self.arrivals.lock().unwrap().len()
    }
}

#[tokio::test]
async fn a_burst_of_requests_reaches_the_apiserver_no_faster_than_the_configured_rate() {
    let mut s = stub(|_| (200, "{}".into())).await;
    let client = s.limited(50.0, 5);
    let start = Instant::now();
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..15 {
        let c = client.clone();
        calls.spawn(async move { c.request(Method::GET, "/x", None).await.unwrap().0 });
    }
    while let Some(st) = calls.join_next().await {
        assert_eq!(st.unwrap(), 200);
    }
    let last = *s.arrivals.lock().unwrap().iter().max().unwrap();
    assert!(
        last.duration_since(start) >= Duration::from_millis(150),
        "15 requests at 50 qps with burst 5 take at least 200ms to arrive; {:?} means the \
         client sends controllers' bursts unthrottled, which is what the apiserver answered \
         with 429 and replayed",
        last.duration_since(start)
    );
}

const RETRY_AFTER_0: &str = "Retry-After: 0\r\n";

#[tokio::test]
async fn a_429_with_retry_after_is_replayed_until_it_succeeds() {
    let mut s = stub_with_headers(|n| {
        if n < 3 {
            (429, "{}".into(), RETRY_AFTER_0.into())
        } else {
            (200, "{}".into(), String::new())
        }
    })
    .await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(
        st, 200,
        "a throttled write must be replayed, not surfaced as an error that aborts the sync"
    );
    assert_eq!(s.requests(), 4);
}

#[tokio::test]
async fn a_429_carrying_only_the_retry_after_header_waits_that_long() {
    let mut s = stub_with_headers(|n| {
        if n == 0 {
            (429, "{}".into(), "Retry-After: 1\r\n".into())
        } else {
            (200, "{}".into(), String::new())
        }
    })
    .await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(st, 200);
    let a = s.arrivals.lock().unwrap().clone();
    assert_eq!(a.len(), 2, "the header alone must trigger the replay");
    assert!(
        a[1].duration_since(a[0]) >= Duration::from_secs(1),
        "replaying sooner than the proxy or limiter asked defeats its backpressure: {:?}",
        a[1].duration_since(a[0])
    );
}

#[tokio::test]
async fn a_429_naming_a_delay_only_in_the_status_body_is_not_replayed() {
    let mut s = stub(|_| (429, r#"{"details":{"retryAfterSeconds":1}}"#.into())).await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(st, 429);
    assert_eq!(
        s.requests(),
        1,
        "client-go waits on the header alone; replaying on body details would retry what client-go surfaces"
    );
}

#[tokio::test]
async fn a_5xx_with_retry_after_is_replayed_and_without_it_is_final() {
    let mut s = stub_with_headers(|n| {
        if n == 0 {
            (503, "{}".into(), RETRY_AFTER_0.into())
        } else {
            (200, "{}".into(), String::new())
        }
    })
    .await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(
        st, 200,
        "client-go replays any 5xx that carries Retry-After"
    );

    let mut s = stub(|_| (503, "{}".into())).await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(st, 503);
    assert_eq!(s.requests(), 1, "a 5xx with no Retry-After is not replayed");
}

#[tokio::test]
async fn a_429_is_replayed_ten_times_then_returned() {
    let mut s = stub_with_headers(|_| (429, "{}".into(), RETRY_AFTER_0.into())).await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(st, 429);
    assert_eq!(s.requests(), 11, "client-go's default is 10 retries");
}

#[tokio::test]
async fn a_429_without_a_delay_is_final() {
    let mut s = stub(|_| {
        (
            429,
            r#"{"details":{"causes":[{"reason":"DisruptionBudget"}]}}"#.into(),
        )
    })
    .await;
    let client = s.limited(-1.0, 0);
    let (st, _) = client.request(Method::GET, "/x", None).await.unwrap();
    assert_eq!(st, 429);
    assert_eq!(
        s.requests(),
        1,
        "an eviction refused by a PodDisruptionBudget must reach the caller"
    );
}

#[tokio::test]
async fn the_initial_list_sets_the_last_synced_resource_version_so_a_quiet_cache_is_not_read_as_stale(
) {
    use u7s_kcm::informer::{Config, Informer, WatchClient};
    use u7s_kcm::narrow::NarrowPod;
    let mut s = stub(|_| {
        (
            200,
            r#"{"metadata":{"resourceVersion":"42"},"items":[]}"#.into(),
        )
    })
    .await;
    let client = s.limited(-1.0, 0);
    let inf = Informer::<NarrowPod>::spawn(WatchClient::new(client), Config::new("/api/v1/pods"));
    inf.wait_synced().await.unwrap();
    assert_eq!(
        inf.last_sync_resource_version(),
        "42",
        "with no events yet the list's own version is the only proof of how fresh the cache is"
    );
}

#[tokio::test]
async fn the_hpa_scale_put_declares_json_so_the_apiserver_does_not_reject_it_as_415() {
    use u7s_kcm::controllers::hpa::clients::Http;
    let mut s = stub(|_| (200, "{}".into())).await;
    let client = s.limited(-1.0, 0);
    let path = "/apis/apps/v1/namespaces/ns/deployments/web/scale";
    let (st, _) = Http::put(&*client, path, "{}".into()).await.unwrap();
    assert_eq!(st, 200);
    let head = s.heads.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.starts_with(&format!("put {path}")), "{head}");
    assert!(
        head.contains("content-type: application/json"),
        "the scale body is JSON; got head {head}"
    );
}
