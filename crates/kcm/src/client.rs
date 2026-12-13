//! The API client every controller request goes through: a client-side token bucket and
//! `Retry-After` retry, as client-go's REST client applies to every request.

use crate::metrics;
use hyper::header::RETRY_AFTER;
use hyper::{HeaderMap, Method, StatusCode};
use politeia::{BearerSource, HyperApiClient, SwapConnector, ACCEPT_JSON};
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// `--kube-api-qps` and `--kube-api-burst` defaults of kube-controller-manager
/// (`pkg/controller/apis/config/v1alpha1/defaults.go`).
pub const DEFAULT_QPS: f64 = 20.0;
pub const DEFAULT_BURST: u32 = 30;

/// client-go `Request.maxRetries` default (`rest/request.go`): a throttled request is replayed
/// this many times before the 429 is returned.
const MAX_RETRIES: u32 = 10;

/// politeia's default request timeout, which its `request_response` takes explicitly.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct Bucket {
    qps: f64,
    burst: f64,
    state: Mutex<(f64, Instant)>,
}

impl Bucket {
    /// Takes a token, going into debt if none is left (as `rate.Limiter.Wait` reserves), and
    /// returns how long the caller must wait for it to be paid back.
    fn reserve(&self) -> Duration {
        let mut s = self.state.lock().unwrap();
        let now = Instant::now();
        let refilled = s.0 + now.duration_since(s.1).as_secs_f64() * self.qps;
        s.0 = refilled.min(self.burst) - 1.0;
        s.1 = now;
        if s.0 >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-s.0 / self.qps)
        }
    }
}

/// A [`HyperApiClient`] whose request methods are throttled to a token bucket and retry a 429
/// or 5xx that carries `Retry-After`. Watches are the one explicit exception: client-go's `Request.Watch`
/// takes no token ("We specifically don't want to rate limit watches"). Each retry takes a token again, as `withRetry.Before`
/// throttles retried requests.
pub struct ApiClient {
    inner: HyperApiClient,
    bucket: Option<Bucket>,
}

impl From<HyperApiClient> for ApiClient {
    fn from(inner: HyperApiClient) -> Self {
        Self::with_limit(inner, DEFAULT_QPS, DEFAULT_BURST)
    }
}

impl ApiClient {
    pub fn new(server: String, connector: SwapConnector, bearer: Option<BearerSource>) -> Self {
        HyperApiClient::new(server, connector, bearer).into()
    }

    /// A negative `qps` disables the limit, as in client-go.
    pub fn with_limit(inner: HyperApiClient, qps: f64, burst: u32) -> Self {
        let bucket = (qps >= 0.0).then(|| Bucket {
            qps,
            burst: f64::from(burst),
            state: Mutex::new((f64::from(burst), Instant::now())),
        });
        ApiClient { inner, bucket }
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> anyhow::Result<(StatusCode, String)> {
        self.request_with_content_type(method, path, body, "application/json")
            .await
    }

    pub async fn request_with_content_type(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        content_type: &str,
    ) -> anyhow::Result<(StatusCode, String)> {
        self.send(method, path, body, content_type, ACCEPT_JSON)
            .await
    }

    pub async fn request_accept(
        &self,
        method: Method,
        path: &str,
        accept: &str,
    ) -> anyhow::Result<(StatusCode, String)> {
        self.send(method, path, None, "application/json", accept)
            .await
    }

    pub(crate) async fn watch_stream_accept(
        &self,
        url: &str,
        accept: &str,
        on_event: impl FnMut(serde_json::Value),
    ) -> anyhow::Result<()> {
        self.inner.watch_stream_accept(url, accept, on_event).await
    }

    /// `rest_client_requests_total` and `rest_client_request_duration_seconds`, per attempt.
    fn observe(&self, method: &Method, status: Option<StatusCode>, started: Instant) {
        let host = self
            .inner
            .server
            .split_once("://")
            .map_or(self.inner.server.as_str(), |(_, h)| h);
        let code = status.map_or("<error>".to_owned(), |s| s.as_u16().to_string());
        metrics::REST_CLIENT_REQUESTS
            .with_label_values(&[&code, host, method.as_str()])
            .inc();
        metrics::REST_CLIENT_LATENCY
            .with_label_values(&[host, method.as_str()])
            .observe(started.elapsed().as_secs_f64());
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
        content_type: &str,
        accept: &str,
    ) -> anyhow::Result<(StatusCode, String)> {
        let mut retries = 0;
        loop {
            if let Some(b) = &self.bucket {
                tokio::time::sleep(b.reserve()).await;
            }
            let started = Instant::now();
            let result = self
                .inner
                .request_response(
                    method.clone(),
                    path,
                    body.clone(),
                    content_type,
                    accept,
                    REQUEST_TIMEOUT,
                )
                .await;
            self.observe(&method, result.as_ref().ok().map(|r| r.status), started);
            let r = result?;
            match retry_after(r.status, &r.headers) {
                Some(wait) if retries < MAX_RETRIES => {
                    retries += 1;
                    tokio::time::sleep(wait).await;
                }
                _ => return Ok((r.status, r.body)),
            }
        }
    }
}

/// The delay the server asks for, as client-go reads it (`checkWait`, `retryAfterSeconds`): only
/// the `Retry-After` header, as integer seconds, on a 429 or any 5xx. The Status body's
/// `details.retryAfterSeconds` never drives the wait. A 429 without the header (a
/// PodDisruptionBudget refusal) is final. client-go's default backoff is zero, so the delay is
/// the header value alone.
fn retry_after(status: StatusCode, headers: &HeaderMap) -> Option<Duration> {
    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
        return None;
    }
    let secs: i64 = headers.get(RETRY_AFTER)?.to_str().ok()?.parse().ok()?;
    Some(Duration::from_secs(secs.max(0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_bucket_admits_its_burst_at_once_then_one_request_per_interval() {
        let b = Bucket {
            qps: 20.0,
            burst: 30.0,
            state: Mutex::new((30.0, Instant::now())),
        };
        let waits: Vec<_> = (0..32).map(|_| b.reserve()).collect();
        assert!(
            waits[..30].iter().all(Duration::is_zero),
            "the burst must not wait; a controller starting up would stall on its first syncs"
        );
        assert_eq!(waits[30], Duration::from_millis(50));
        assert_eq!(
            waits[31],
            Duration::from_millis(100),
            "reservations queue: without a rate the apiserver sees the whole burst of a 2000-pod set"
        );
    }

    fn header(v: &'static str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(RETRY_AFTER, v.parse().unwrap());
        h
    }

    #[test]
    fn the_retry_after_header_is_read_as_integer_seconds_on_429_and_5xx_only() {
        let h = header("3");
        for s in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert_eq!(retry_after(s, &h), Some(Duration::from_secs(3)), "{s}");
        }
        assert_eq!(
            retry_after(StatusCode::CONFLICT, &h),
            None,
            "client-go replays only 429 and 5xx; a 409 must reach the caller"
        );
        for bad in ["soon", "1.5", "Wed, 21 Oct 2015 07:28:00 GMT"] {
            assert_eq!(
                retry_after(StatusCode::TOO_MANY_REQUESTS, &header(bad)),
                None,
                "client-go parses with Atoi and ignores anything else: {bad}"
            );
        }
        assert_eq!(
            retry_after(StatusCode::TOO_MANY_REQUESTS, &header("-4")),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn a_429_without_the_header_is_final_so_a_pdb_refusal_reaches_the_caller() {
        assert_eq!(
            retry_after(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new()),
            None,
            "an eviction refused by a PodDisruptionBudget is an answer, not overload"
        );
    }
}
