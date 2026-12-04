// conn_identity.rs — caps the open connections one authenticated identity may hold.
//
// The accept loop only knows a peer's address, and identity is known only after
// authentication, so a connection is counted against the identity of its latest
// request. A request that would take an identity over its cap is answered 429 and
// the connection is told to shut down, so a tenant cannot pin the global connection
// slots (and the per-connection h1/h2 buffers behind them) with one credential.
// The admin (system:masters) is exempt, like in the inflight pools.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response};
use tokio::sync::Notify;
use tower::Layer;
use tower_service::Service;

use crate::inflight::Caller;

/// Open connections one identity may hold. The measured conformance peak for the
/// busiest identity (the e2e service account, 16 ginkgo processes) is 38; system
/// identities hold at most 2 each.
pub(crate) const MAX_CONNECTIONS_PER_IDENTITY: usize = 64;

#[derive(Default)]
pub(crate) struct IdentityConns {
    counts: Mutex<HashMap<String, usize>>,
}

struct Slot {
    registry: Arc<IdentityConns>,
    identity: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut counts = self.registry.counts.lock().unwrap();
        if let Some(n) = counts.get_mut(&self.identity) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.identity);
            }
        }
    }
}

/// Per-connection handle, shared with every request on the connection through its
/// extensions. Dropping the last reference returns the connection's slot.
pub(crate) struct ConnIdentity {
    registry: Arc<IdentityConns>,
    max: usize,
    slot: Mutex<Option<Slot>>,
    /// Notified when the connection was refused and should close after its response.
    pub(crate) evict: Notify,
}

impl ConnIdentity {
    pub(crate) fn new(registry: Arc<IdentityConns>, max: usize) -> Arc<Self> {
        Arc::new(ConnIdentity {
            registry,
            max,
            slot: Mutex::new(None),
            evict: Notify::new(),
        })
    }

    /// Counts this connection against `identity`; false when it is already at its cap.
    fn admit(&self, identity: &str) -> bool {
        let mut slot = self.slot.lock().unwrap();
        if slot.as_ref().is_some_and(|s| s.identity == identity) {
            return true;
        }
        // Cleared before the cap check: after a refused switch, streams already in
        // flight on this connection run uncounted until the bounded drain closes it.
        *slot = None;
        let mut counts = self.registry.counts.lock().unwrap();
        let n = counts.entry(identity.to_owned()).or_insert(0);
        if *n >= self.max {
            return false;
        }
        *n += 1;
        drop(counts);
        *slot = Some(Slot {
            registry: Arc::clone(&self.registry),
            identity: identity.to_owned(),
        });
        true
    }
}

#[derive(Clone, Default)]
pub struct ConnIdentityLayer;

impl<S> Layer<S> for ConnIdentityLayer {
    type Service = ConnIdentityService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ConnIdentityService { inner }
    }
}

#[derive(Clone)]
pub struct ConnIdentityService<S> {
    inner: S,
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl<S> Service<Request<Body>> for ConnIdentityService<S>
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
        let conn = req.extensions().get::<Arc<ConnIdentity>>().cloned();
        let admitted = match (&conn, Caller::of(&req)) {
            (Some(conn), Caller::Reserved(name, _) | Caller::Other(name)) => conn.admit(&name),
            _ => true,
        };
        if !admitted {
            if let Some(conn) = conn {
                conn.evict.notify_one();
            }
            let resp = crate::inflight::too_many_requests_response(&req, "identity_connections");
            return Box::pin(async move { Ok(resp) });
        }
        Box::pin(async move { inner.call(req).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt as _;

    fn app() -> Router {
        Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(ConnIdentityLayer)
    }

    fn request(conn: &Arc<ConnIdentity>, user: &str) -> Request<Body> {
        let mut req = Request::get("/").body(Body::empty()).unwrap();
        req.extensions_mut().insert(crate::auth::UserInfo {
            username: user.to_owned(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        });
        req.extensions_mut().insert(Arc::clone(conn));
        req
    }

    async fn status(conn: &Arc<ConnIdentity>, user: &str) -> StatusCode {
        app().oneshot(request(conn, user)).await.unwrap().status()
    }

    /// One credential opening connections past its cap must be refused while another
    /// identity still gets in: otherwise one tenant pins every global slot and locks
    /// out kubelets and operators.
    #[tokio::test]
    async fn identity_at_its_cap_is_429_while_another_identity_still_connects() {
        let registry = Arc::new(IdentityConns::default());
        let held: Vec<_> = (0..2)
            .map(|_| ConnIdentity::new(Arc::clone(&registry), 2))
            .collect();
        for c in &held {
            assert_eq!(status(c, "tenant").await, StatusCode::OK);
        }
        let over = ConnIdentity::new(Arc::clone(&registry), 2);
        assert_eq!(status(&over, "tenant").await, StatusCode::TOO_MANY_REQUESTS);
        over.evict.notified().await;

        let other = ConnIdentity::new(Arc::clone(&registry), 2);
        assert_eq!(
            status(&other, "system:node:n1").await,
            StatusCode::OK,
            "one identity's cap must not reduce another identity's connections"
        );
    }

    /// Slots must come back when a connection closes, or a long-lived client that
    /// reconnects would exhaust its own cap and be locked out for good.
    #[tokio::test]
    async fn closing_a_connection_returns_its_slot() {
        let registry = Arc::new(IdentityConns::default());
        let first = ConnIdentity::new(Arc::clone(&registry), 1);
        assert_eq!(status(&first, "tenant").await, StatusCode::OK);
        drop(first);
        let second = ConnIdentity::new(Arc::clone(&registry), 1);
        assert_eq!(status(&second, "tenant").await, StatusCode::OK);
        assert_eq!(registry.counts.lock().unwrap().len(), 1);
    }

    /// Many requests on one connection are one connection; counting per request would
    /// 429 a busy h2 client against its own multiplexed streams.
    #[tokio::test]
    async fn requests_on_one_connection_count_once() {
        let registry = Arc::new(IdentityConns::default());
        let conn = ConnIdentity::new(registry, 1);
        for _ in 0..5 {
            assert_eq!(status(&conn, "tenant").await, StatusCode::OK);
        }
    }

    /// The admin is exempt so recovery commands still work when tenants hold every slot.
    #[tokio::test]
    async fn admin_connections_are_never_capped() {
        let registry = Arc::new(IdentityConns::default());
        let held: Vec<_> = (0..3)
            .map(|_| ConnIdentity::new(Arc::clone(&registry), 1))
            .collect();
        for c in &held {
            assert_eq!(status(c, "admin").await, StatusCode::OK);
        }
    }
}
