// unread_budget.rs — admission layer bounding request-body bytes the server holds unread.
//
// h2 flow control returns window to a client only as a handler reads the body, and hyper
// offers no way to return connection window separately from stream window, so a small
// connection window would starve sibling streams behind stalled ones. The connection
// window is therefore sized for 100 full streams and this layer bounds what stalled
// bodies can park instead: every body-carrying request is charged min(Content-Length,
// CHARGE_CAP) bytes (CHARGE_CAP when the length is unknown or chunked) from a
// budget split like the inflight pools (admin exempt, control-plane identities a
// reserved part, everyone else the shared part) before it reaches them, so requests
// queued there with unread bodies are covered too. Every body-carrying entry path
// (proxy subresources, exec/attach/portforward/log) passes this one layer.
// Each identity may also hold at most MAX_CHARGED_REQUESTS_PER_IDENTITY charges across
// the pools, so one tenant (or one node) cannot fill a pool alone.
// The charge returns when the body ends, errors, or is dropped.
// Over budget the request is answered 429 + Retry-After like an inflight rejection.
// Requests without a body (GET, watch, bodyless DELETE) are never charged.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response};
use bytes::Bytes;
use hyper::body::{Body as _, Frame, SizeHint};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tower::Layer;
use tower_service::Service;

use crate::body_budget::declared_length;
use crate::inflight::{Caller, MAX_INFLIGHT, MAX_MUTATING_QUEUE_DEPTH};

/// Most one request is charged: one h2 stream window / h1 read buffer, which is all a
/// client can park per request before the handler reads.
pub(crate) const CHARGE_CAP: usize = 64 * 1024;

/// Requests that may each park a full charge: the mutating queue, the inflight seats
/// (which include the mutating seats), and the streamed proxy upload slots, which sit
/// outside the inflight pools.
const BUDGET_REQUESTS: usize =
    MAX_MUTATING_QUEUE_DEPTH + MAX_INFLIGHT + crate::body_budget::MAX_STREAMED_UPLOADS;

/// Unread request-body bytes admitted across the server: 728 x 64 KiB = 45.5 MiB.
pub(crate) const UNREAD_BODY_BUDGET_BYTES: usize = BUDGET_REQUESTS * CHARGE_CAP;

/// Part of the budget only control-plane identities may charge: the same 1/5 the inflight
/// pools reserve, so a tenant that fills the shared part cannot stall kubelet, KCM or
/// scheduler writes. The admin (system:masters) is exempt and never charged.
const RESERVED_BODY_BYTES: usize = UNREAD_BODY_BUDGET_BYTES / 5 / CHARGE_CAP * CHARGE_CAP;
const SHARED_BODY_BYTES: usize = UNREAD_BODY_BUDGET_BYTES - RESERVED_BODY_BYTES;

/// Charged requests one identity may hold unread at once, in either pool: 64 x 64 KiB =
/// 4 MiB. One tenant then needs 10 identities to fill the shared part, and 3 nodes to fill
/// the reserved part.
const MAX_CHARGED_REQUESTS_PER_IDENTITY: usize = 64;

#[derive(Clone)]
struct Pools {
    shared: Arc<Semaphore>,
    reserved: Arc<Semaphore>,
    per_identity: usize,
    identities: Arc<Mutex<HashMap<String, usize>>>,
}

/// Bytes one identity has charged; returned on drop.
struct IdentityCharge {
    identities: Arc<Mutex<HashMap<String, usize>>>,
    identity: String,
    bytes: usize,
}

impl Drop for IdentityCharge {
    fn drop(&mut self) {
        crate::metrics::UNREAD_BODY_BYTES.sub(self.bytes as i64);
        let mut m = self.identities.lock().unwrap();
        if let Some(n) = m.get_mut(&self.identity) {
            *n -= self.bytes;
            if *n == 0 {
                m.remove(&self.identity);
            }
        }
    }
}

impl Pools {
    fn charge_identity(&self, identity: &str, bytes: usize) -> Option<IdentityCharge> {
        let mut m = self.identities.lock().unwrap();
        let n = m.entry(identity.to_owned()).or_insert(0);
        if *n + bytes > self.per_identity {
            if *n == 0 {
                m.remove(identity);
            }
            return None;
        }
        *n += bytes;
        crate::metrics::UNREAD_BODY_BYTES.add(bytes as i64);
        Some(IdentityCharge {
            identities: Arc::clone(&self.identities),
            identity: identity.to_owned(),
            bytes,
        })
    }
}

#[derive(Clone)]
pub struct UnreadBudgetLayer {
    pools: Pools,
}

impl UnreadBudgetLayer {
    pub fn new() -> Self {
        Self::with_limits(
            SHARED_BODY_BYTES,
            RESERVED_BODY_BYTES,
            MAX_CHARGED_REQUESTS_PER_IDENTITY * CHARGE_CAP,
        )
    }

    fn with_limits(shared: usize, reserved: usize, per_identity: usize) -> Self {
        UnreadBudgetLayer {
            pools: Pools {
                shared: Arc::new(Semaphore::new(shared)),
                reserved: Arc::new(Semaphore::new(reserved)),
                per_identity,
                identities: Arc::default(),
            },
        }
    }

    #[cfg(test)]
    fn with_budget(shared: usize, reserved: usize) -> Self {
        Self::with_limits(shared, reserved, usize::MAX)
    }
}

impl<S> Layer<S> for UnreadBudgetLayer {
    type Service = UnreadBudgetService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        UnreadBudgetService {
            inner,
            pools: self.pools.clone(),
        }
    }
}

#[derive(Clone)]
pub struct UnreadBudgetService<S> {
    inner: S,
    pools: Pools,
}

/// Holds the charge until the body ends, errors, or this value is dropped, whichever is
/// first, so no path (handler drop, client reset, timeout) can leak it.
struct Charged {
    inner: Body,
    charge: Option<(OwnedSemaphorePermit, IdentityCharge)>,
}

impl hyper::body::Body for Charged {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if matches!(polled, Poll::Ready(None) | Poll::Ready(Some(Err(_))))
            || self.inner.is_end_stream()
        {
            self.charge = None;
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl<S> Service<Request<Body>> for UnreadBudgetService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = BoxFuture<Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let mut inner = self.inner.clone();
        if req.body().is_end_stream() {
            return Box::pin(async move { inner.call(req).await });
        }
        let (pool, identity) = match Caller::of(&req) {
            Caller::Exempt => return Box::pin(async move { inner.call(req).await }),
            Caller::Reserved(name, _) => (&self.pools.reserved, name),
            Caller::Other(name) => (&self.pools.shared, name),
        };
        let bytes = declared_length(&req).map_or(CHARGE_CAP, |n| n.min(CHARGE_CAP));
        let charge = self.pools.charge_identity(&identity, bytes).and_then(|id| {
            Arc::clone(pool)
                .try_acquire_many_owned(bytes as u32)
                .ok()
                .map(|permit| (permit, id))
        });
        let Some(charge) = charge else {
            let resp = crate::inflight::too_many_requests_response(&req, "unread_body_bytes");
            return Box::pin(async move { Ok(resp) });
        };
        let req = req.map(|inner| {
            Body::new(Charged {
                inner,
                charge: Some(charge),
            })
        });
        Box::pin(async move { inner.call(req).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::RETRY_AFTER;
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use axum::Router;
    use futures_util::StreamExt as _;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tower::ServiceExt as _;

    const CM: &str = "/api/v1/namespaces/default/configmaps";

    fn charged(layer: &UnreadBudgetLayer, budget: usize) -> usize {
        budget - layer.pools.shared.available_permits()
    }

    async fn settle_until(layer: &UnreadBudgetLayer, budget: usize, want: usize) {
        for _ in 0..200 {
            if charged(layer, budget) == want {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(charged(layer, budget), want, "charge did not settle");
    }

    /// A handler that holds its body and never reads it.
    fn stalled_app(layer: &UnreadBudgetLayer) -> Router {
        Router::new()
            .route(
                CM,
                post(|body: Body| async move {
                    let _held = body;
                    std::future::pending::<()>().await;
                }),
            )
            .route("/api/v1/pods", get(|| async { "ok" }))
            .layer(layer.clone())
    }

    fn post_with(body: Body, content_length: Option<usize>) -> Request<Body> {
        let mut b = Request::post(CM);
        if let Some(n) = content_length {
            b = b.header("content-length", n);
        }
        b.body(body).unwrap()
    }

    fn open_stream_body() -> Body {
        Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>())
    }

    /// Charging the 64 KiB cap for every body would reject a burst of small writes
    /// that the budget has room for; charging the declared length would let a chunked
    /// body park unbounded bytes uncharged.
    #[tokio::test]
    async fn charge_is_declared_length_capped_and_full_cap_when_unknown() {
        let budget = 10 * CHARGE_CAP;
        let layer = UnreadBudgetLayer::with_budget(budget, 0);
        let app = stalled_app(&layer);
        for (declared, want) in [
            (Some(1024), 1024),
            (Some(10 * CHARGE_CAP), CHARGE_CAP),
            (None, CHARGE_CAP),
        ] {
            let req = post_with(open_stream_body(), declared);
            let task = tokio::spawn(app.clone().oneshot(req));
            settle_until(&layer, budget, want).await;
            task.abort();
            let _ = task.await;
            settle_until(&layer, budget, 0).await;
        }
    }

    /// The charge must return when the body ends even though the handler keeps running
    /// (a proxy waiting on a slow upstream): otherwise finished uploads would hold budget
    /// for the whole response and starve later writers.
    #[tokio::test]
    async fn charge_returns_when_the_body_ends_not_when_the_handler_finishes() {
        let budget = 10 * CHARGE_CAP;
        let layer = UnreadBudgetLayer::with_budget(budget, 0);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let done_tx = Arc::new(std::sync::Mutex::new(Some(done_tx)));
        let app = Router::new()
            .route(
                CM,
                post(move |body: Body| async move {
                    let mut s = body.into_data_stream();
                    while s.next().await.is_some() {}
                    let _held = s;
                    let _ = done_tx.lock().unwrap().take().unwrap().send(());
                    std::future::pending::<()>().await;
                }),
            )
            .layer(layer.clone());
        let req = post_with(Body::from(vec![0u8; 4096]), Some(4096));
        let task = tokio::spawn(app.oneshot(req));
        done_rx.await.unwrap();
        assert_eq!(
            charged(&layer, budget),
            0,
            "a fully read body kept its charge while the handler was still running"
        );
        assert!(!task.is_finished(), "the handler should still be running");
        task.abort();
    }

    /// Bodyless requests are never charged, so a read or a watch still completes while
    /// the budget is exhausted; a body-carrying request is the only thing refused.
    #[tokio::test]
    async fn bodyless_requests_pass_when_the_budget_is_exhausted() {
        let layer = UnreadBudgetLayer::with_budget(CHARGE_CAP, 0);
        let app = stalled_app(&layer);
        let held = tokio::spawn(app.clone().oneshot(post_with(open_stream_body(), None)));
        settle_until(&layer, CHARGE_CAP, CHARGE_CAP).await;

        for uri in ["/api/v1/pods", "/api/v1/pods?watch=true"] {
            let resp = app
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri} must not be charged");
        }
        let refused = app
            .oneshot(post_with(open_stream_body(), None))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        held.abort();
    }

    async fn open_partial_body(addr: std::net::SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(
            format!("POST {CM} HTTP/1.1\r\nhost: x\r\ncontent-length: 1000000\r\n\r\nabcdefgh")
                .as_bytes(),
        )
        .await
        .unwrap();
        s
    }

    /// More connections than the budget admits, each with a body the handler never reads:
    /// charged bytes stay at the budget, the excess is answered 429 + Retry-After, and
    /// dropping the connections mid-body returns every byte.
    #[tokio::test]
    async fn saturating_connections_get_429_and_dropped_bodies_release_the_charge() {
        let slots = 8;
        let budget = slots * CHARGE_CAP;
        let layer = UnreadBudgetLayer::with_budget(budget, 0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Waits for the client's body, which never completes: a client reset surfaces as a
        // body error here, the path real handlers see.
        let app = Router::new()
            .route(
                CM,
                post(|body: Body| async move {
                    let _ = axum::body::to_bytes(body, usize::MAX).await;
                }),
            )
            .layer(layer.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut admitted = Vec::new();
        for _ in 0..slots {
            admitted.push(open_partial_body(addr).await);
        }
        settle_until(&layer, budget, budget).await;

        for _ in 0..4 {
            let mut over = open_partial_body(addr).await;
            let mut buf = vec![0u8; 1024];
            let n = tokio::time::timeout(Duration::from_secs(5), over.read(&mut buf))
                .await
                .expect("over-budget request got no answer")
                .unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(head.starts_with("http/1.1 429"), "got {head}");
            assert!(
                head.contains(&format!("{}: 1", RETRY_AFTER.as_str())),
                "429 must carry Retry-After so clients back off: {head}"
            );
            assert!(
                charged(&layer, budget) <= budget,
                "charged bytes exceeded the budget"
            );
        }
        assert_eq!(charged(&layer, budget), budget);

        drop(admitted);
        settle_until(&layer, budget, 0).await;
    }

    fn as_user(mut req: Request<Body>, name: &str) -> Request<Body> {
        req.extensions_mut().insert(crate::auth::UserInfo {
            username: name.to_owned(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        });
        req
    }

    /// A tenant that exhausts the shared part must not 429 the kubelet, and the admin
    /// is never charged: otherwise bulk bodies would stall node status writes and the
    /// operator's own recovery commands, which the inflight pools already protect.
    #[tokio::test]
    async fn tenants_cannot_starve_reserved_identities_or_the_admin() {
        let layer = UnreadBudgetLayer::with_budget(CHARGE_CAP, 2 * CHARGE_CAP);
        let app = stalled_app(&layer);
        let held = tokio::spawn(
            app.clone()
                .oneshot(as_user(post_with(open_stream_body(), None), "tenant")),
        );
        settle_until(&layer, CHARGE_CAP, CHARGE_CAP).await;

        let refused = app
            .clone()
            .oneshot(as_user(post_with(open_stream_body(), None), "tenant"))
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);

        let mut parked = Vec::new();
        for name in ["system:node:n1", "system:kube-controller-manager"] {
            let req = as_user(post_with(open_stream_body(), None), name);
            parked.push(tokio::spawn(app.clone().oneshot(req)));
        }
        for _ in 0..200 {
            if layer.pools.reserved.available_permits() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            layer.pools.reserved.available_permits(),
            0,
            "control-plane writes must draw from the reserved part while the shared part is full"
        );
        assert_eq!(layer.pools.shared.available_permits(), 0);

        let admin = tokio::spawn(
            app.clone()
                .oneshot(as_user(post_with(open_stream_body(), None), "admin")),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !admin.is_finished(),
            "the admin request must reach the handler, not a 429"
        );
        assert_eq!(layer.pools.reserved.available_permits(), 0);
        held.abort();
        admin.abort();
        parked.into_iter().for_each(|t| t.abort());
    }

    /// Every proxied-body entry path crosses the one layer: the proxy subresources and
    /// exec/attach/portforward/log with a body must each be charged, or a stalled body
    /// on the uncharged path would park a stream window outside the budget.
    #[tokio::test]
    async fn every_body_carrying_subresource_is_charged() {
        let budget = 4 * CHARGE_CAP;
        let layer = UnreadBudgetLayer::with_budget(budget, 0);
        let app = Router::new()
            .fallback(|body: Body| async move {
                let _held = body;
                std::future::pending::<()>().await;
            })
            .layer(layer.clone());
        let paths = [
            "/api/v1/namespaces/d/pods/p/proxy/x",
            "/api/v1/namespaces/d/services/s/proxy/x",
            "/api/v1/nodes/n/proxy/x",
            "/api/v1/namespaces/d/pods/p/exec?command=ls",
            "/api/v1/namespaces/d/pods/p/attach",
            "/api/v1/namespaces/d/pods/p/portforward",
            "/api/v1/namespaces/d/pods/p/log",
        ];
        for path in paths {
            let req = Request::post(path).body(open_stream_body()).unwrap();
            let task = tokio::spawn(app.clone().oneshot(req));
            settle_until(&layer, budget, CHARGE_CAP).await;
            task.abort();
            let _ = task.await;
            settle_until(&layer, budget, 0).await;
        }
    }

    /// One credential parking bodies must hit its own cap before it can fill the pool:
    /// otherwise a single tenant 429s every other tenant, and one node the other nodes.
    #[tokio::test]
    async fn identity_at_its_cap_gets_429_while_another_identity_still_succeeds() {
        let budget = 10 * CHARGE_CAP;
        let layer = UnreadBudgetLayer::with_limits(budget, budget, 2 * CHARGE_CAP);
        let app = stalled_app(&layer);
        let mut held = Vec::new();
        for _ in 0..2 {
            let req = as_user(post_with(open_stream_body(), None), "tenant-a");
            held.push(tokio::spawn(app.clone().oneshot(req)));
        }
        settle_until(&layer, budget, 2 * CHARGE_CAP).await;

        let refused = tokio::time::timeout(
            Duration::from_secs(2),
            app.clone()
                .oneshot(as_user(post_with(open_stream_body(), None), "tenant-a")),
        )
        .await
        .expect("a capped identity must be answered, not admitted to the handler")
        .unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            layer.pools.shared.available_permits() > 0,
            "the pool still has room, so the 429 must come from the per-identity cap"
        );

        let other = tokio::spawn(
            app.clone()
                .oneshot(as_user(post_with(open_stream_body(), None), "tenant-b")),
        );
        settle_until(&layer, budget, 3 * CHARGE_CAP).await;
        assert!(
            !other.is_finished(),
            "another identity must reach the handler while tenant-a is capped"
        );

        held.into_iter().for_each(|t| t.abort());
        other.abort();
        settle_until(&layer, budget, 0).await;
        let again =
            tokio::spawn(app.oneshot(as_user(post_with(open_stream_body(), None), "tenant-a")));
        settle_until(&layer, budget, CHARGE_CAP).await;
        again.abort();
    }

    /// An upgrade-style request (exec/attach/portforward over h1, websocket log) has no
    /// request body: it must not be charged, or every idle interactive session would hold
    /// pool bytes for its whole lifetime and 429 other users.
    #[tokio::test]
    async fn bodyless_upgrade_request_is_not_charged() {
        let budget = CHARGE_CAP;
        let layer = UnreadBudgetLayer::with_budget(budget, 0);
        let app = Router::new()
            .fallback(|body: Body| async move {
                let _held = body;
                std::future::pending::<()>().await;
            })
            .layer(layer.clone());
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let req = Request::post("/api/v1/namespaces/d/pods/p/exec?command=sh")
                .header("connection", "Upgrade")
                .header("upgrade", "SPDY/3.1")
                .body(Body::empty())
                .unwrap();
            tasks.push(tokio::spawn(app.clone().oneshot(req)));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(charged(&layer, budget), 0);
        assert!(
            tasks.iter().all(|t| !t.is_finished()),
            "all four must reach the handler"
        );
        tasks.into_iter().for_each(|t| t.abort());
    }

    /// A tenant needs several identities to fill the shared part: the per-identity cap
    /// must be well under the pool, or it bounds nothing.
    #[test]
    fn per_identity_cap_is_a_small_fraction_of_each_pool() {
        const { assert!(MAX_CHARGED_REQUESTS_PER_IDENTITY * 8 <= SHARED_BODY_BYTES / CHARGE_CAP) };
        const { assert!(MAX_CHARGED_REQUESTS_PER_IDENTITY * 2 <= RESERVED_BODY_BYTES / CHARGE_CAP) };
    }

    #[test]
    fn reserved_part_mirrors_the_inflight_fifth_without_changing_the_total() {
        assert_eq!(RESERVED_BODY_BYTES / CHARGE_CAP, BUDGET_REQUESTS / 5);
        assert_eq!(
            RESERVED_BODY_BYTES + SHARED_BODY_BYTES,
            UNREAD_BODY_BUDGET_BYTES
        );
    }

    /// Operators size the h2 pre-admission terms against this gauge; a held charge that
    /// does not show up makes the unread-body budget invisible. The gauge is process-wide
    /// and tests run in parallel, so only the held lower bound is asserted.
    #[test]
    fn held_charge_is_visible_in_the_unread_body_gauge() {
        let layer = UnreadBudgetLayer::with_budget(1 << 20, 1 << 20);
        let bytes = 1 << 19;
        let held = layer.pools.charge_identity("gauge-test", bytes).unwrap();
        assert!(
            crate::metrics::UNREAD_BODY_BYTES.get() >= bytes as i64,
            "charged bytes must be exported in u7s_unread_body_bytes"
        );
        drop(held);
    }

    #[test]
    fn budget_sits_just_above_the_queue_limits() {
        assert_eq!(BUDGET_REQUESTS, 728);
        assert_eq!(UNREAD_BODY_BUDGET_BYTES, 728 * 64 * 1024);
        const { assert!(BUDGET_REQUESTS > MAX_MUTATING_QUEUE_DEPTH + MAX_INFLIGHT) };
    }
}
