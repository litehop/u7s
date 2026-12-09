//! The API client every controller request goes through: a client-side token bucket and
//! 429 retry, as client-go's REST client applies to every request.

use hyper::{Method, StatusCode};
use politeia::{BearerSource, HyperApiClient, SwapConnector};
use std::future::Future;
use std::ops::Deref;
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
/// that names a delay. `Deref` exposes the rest (watches): client-go's `Request.Watch`
/// deliberately takes no token ("We specifically don't want to rate limit watches"), so
/// they do not pass through here. Each retry takes a token again, as `withRetry.Before`
/// throttles retried requests.
pub struct ApiClient {
    inner: HyperApiClient,
    bucket: Option<Bucket>,
}

impl Deref for ApiClient {
    type Target = HyperApiClient;
    fn deref(&self) -> &HyperApiClient {
        &self.inner
    }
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
        self.throttled(|| {
            self.inner
                .request_with_content_type(method.clone(), path, body.clone(), content_type)
        })
        .await
    }

    pub async fn request_accept(
        &self,
        method: Method,
        path: &str,
        accept: &str,
    ) -> anyhow::Result<(StatusCode, String)> {
        self.throttled(|| self.inner.request_accept(method.clone(), path, accept))
            .await
    }

    async fn throttled<F, Fut>(&self, call: F) -> anyhow::Result<(StatusCode, String)>
    where
        F: Fn() -> Fut,
        Fut: Future<Output = anyhow::Result<(StatusCode, String)>>,
    {
        let mut retries = 0;
        loop {
            if let Some(b) = &self.bucket {
                tokio::time::sleep(b.reserve()).await;
            }
            let (status, body) = call().await?;
            match retry_after(status, &body) {
                Some(wait) if retries < MAX_RETRIES => {
                    retries += 1;
                    tokio::time::sleep(wait).await;
                }
                _ => return Ok((status, body)),
            }
        }
    }
}

/// The delay a 429 asks for. politeia returns no response headers, so it is read from the
/// Status body's `details.retryAfterSeconds`, which the apiserver sets alongside `Retry-After`.
/// A 429 that names none (a PodDisruptionBudget refusal) is final, as in client-go.
fn retry_after(status: StatusCode, body: &str) -> Option<Duration> {
    if status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v["details"]["retryAfterSeconds"]
        .as_u64()
        .map(Duration::from_secs)
}

/// Exists only until persistentvolume_binder moves to [`ApiClient`].
///
/// What `api::update_live` needs of a client, so a caller still holding a bare
/// [`HyperApiClient`] compiles beside throttled [`ApiClient`]s.
pub(crate) trait Transport {
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> impl Future<Output = anyhow::Result<(StatusCode, String)>> + Send;
}

impl Transport for HyperApiClient {
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> impl Future<Output = anyhow::Result<(StatusCode, String)>> + Send {
        HyperApiClient::request(self, method, path, body)
    }
}

impl Transport for ApiClient {
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> impl Future<Output = anyhow::Result<(StatusCode, String)>> + Send {
        ApiClient::request(self, method, path, body)
    }
}

impl<T: Transport> Transport for std::sync::Arc<T> {
    fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<String>,
    ) -> impl Future<Output = anyhow::Result<(StatusCode, String)>> + Send {
        T::request(self, method, path, body)
    }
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

    #[test]
    fn only_a_429_that_names_a_delay_is_retried() {
        let named = r#"{"kind":"Status","details":{"retryAfterSeconds":3}}"#;
        assert_eq!(
            retry_after(StatusCode::TOO_MANY_REQUESTS, named),
            Some(Duration::from_secs(3))
        );
        assert_eq!(retry_after(StatusCode::CONFLICT, named), None);
        assert_eq!(
            retry_after(
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"details":{"causes":[]}}"#
            ),
            None,
            "an eviction refused by a PodDisruptionBudget is an answer, not overload"
        );
    }
}
