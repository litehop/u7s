//! TLS accept loop and the connection-level limits that keep an unauthenticated
//! flood from exhausting or killing the apiserver.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use http_body_util::BodyExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tower_service::Service as _;

use crate::auth::PeerCertificate;

/// Limits that apply outside of request processing. A request being served (watch,
/// exec, log streams) is never cut by the handshake, header or idle timeouts.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ServeLimits {
    /// Accepted connections in flight, including those still handshaking. Above this
    /// the loop stops calling `accept()` so the kernel backlog absorbs the burst.
    pub max_connections: usize,
    /// Connections one non-loopback source may hold (per IPv4 address, per IPv6 /64),
    /// so a single client or slowloris burst cannot take every slot. Loopback is
    /// exempt: the control-plane components and the VM port-forward all arrive from
    /// 127.0.0.1. Trade-off: nodes behind one NAT address (or in one IPv6 /64) share
    /// this budget; there is no override.
    pub max_connections_per_ip: usize,
    /// Connections one authenticated identity may hold; see `conn_identity`.
    pub max_connections_per_identity: usize,
    /// Upper bound on the TLS handshake (Go's net/http has no default; 10 s is
    /// generous for the slowest legitimate client).
    pub tls_handshake_timeout: Duration,
    /// Upper bound on receiving a request's headers (net/http ReadHeaderTimeout).
    /// For HTTP/1 hyper restarts this timer after every response, so a kept-alive
    /// connection that stays idle is also closed after this long (Go's net/http
    /// keeps it until IdleTimeout).
    pub header_read_timeout: Duration,
    /// An HTTP/2 connection with no request or open stream for this long is sent
    /// GOAWAY and closed. Matches kube-apiserver's `http2.Server.IdleTimeout` of 90 s.
    pub h2_idle_timeout: Duration,
}

impl Default for ServeLimits {
    fn default() -> Self {
        Self {
            max_connections: 128,
            max_connections_per_ip: 64,
            max_connections_per_identity: crate::conn_identity::MAX_CONNECTIONS_PER_IDENTITY,
            tls_handshake_timeout: Duration::from_secs(10),
            header_read_timeout: Duration::from_secs(10),
            h2_idle_timeout: Duration::from_secs(90),
        }
    }
}

/// Receive-side buffering a client can force before the handler reads. A request body is
/// pulled by the handler, so these bound what an upload parks in the server regardless of
/// its size (h2: one stream window per request in flight; h1: one read buffer per
/// connection); docs/apiserver-request-limits.md has the worst-case totals. Windows are
/// pinned (not left to hyper's 1 MiB defaults, not adaptive). h2 flow control is enforced
/// per connection too, and hyper returns stream and connection window together only as a
/// handler reads, so stalled streams hold connection window.
///
/// The connection window is a memory term: it bounds the DATA a connection parks before any
/// request-level admission, and h2 derives its small-DATA-frame overhead budget (what 1-byte
/// frames cost beyond their payload, unreachable through hyper's builder) as half of it.
/// Pre-admission memory per connection is therefore at most 1.5 x the window, 128
/// connections x 384 KiB = 48 MiB. The price: four stalled full-window uploads on one
/// connection leave its other body-carrying streams no credit until a handler reads or the
/// body deadline fires; requests without a body are unaffected.
pub(crate) const H1_MAX_BUF_BYTES: usize = 64 * 1024;
pub(crate) const H2_STREAM_WINDOW_BYTES: u32 = 64 * 1024;
pub(crate) const H2_MAX_CONCURRENT_STREAMS: u32 = 100;
pub(crate) const H2_CONNECTION_WINDOW_BYTES: u32 = 4 * H2_STREAM_WINDOW_BYTES;

pub(crate) trait AcceptTcp {
    fn accept_tcp(&self) -> impl Future<Output = std::io::Result<(TcpStream, SocketAddr)>> + Send;
}

impl AcceptTcp for TcpListener {
    async fn accept_tcp(&self) -> std::io::Result<(TcpStream, SocketAddr)> {
        self.accept().await
    }
}

/// Counts connections per source IP. Loopback is never counted.
#[derive(Clone)]
struct PerIpLimiter {
    max: usize,
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

struct IpSlot {
    ip: IpAddr,
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl PerIpLimiter {
    fn new(max: usize) -> Self {
        Self {
            max,
            counts: Arc::default(),
        }
    }

    /// `Ok(None)` for exempt (loopback) peers, `Err` when `ip` is at its cap.
    fn acquire(&self, ip: IpAddr) -> Result<Option<IpSlot>, ()> {
        let ip = ip.to_canonical();
        if ip.is_loopback() {
            return Ok(None);
        }
        // A single IPv6 host controls a whole /64, so per-address counting is no limit.
        let ip = match ip {
            IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & (u128::MAX << 64)).into()),
            v4 => v4,
        };
        let mut counts = self.counts.lock().unwrap();
        let n = counts.entry(ip).or_insert(0);
        if *n >= self.max {
            return Err(());
        }
        *n += 1;
        Ok(Some(IpSlot {
            ip,
            counts: Arc::clone(&self.counts),
        }))
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap();
        if let Some(n) = counts.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

/// Requests (and their response bodies) currently open on one connection.
struct InFlight(tokio::sync::watch::Sender<usize>);

struct InFlightGuard(Arc<InFlight>);

impl InFlight {
    fn start(self: &Arc<Self>) -> InFlightGuard {
        self.0.send_modify(|n| *n += 1);
        InFlightGuard(Arc::clone(self))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        (self.0).0.send_modify(|n| *n -= 1);
    }
}

/// Waits for a connection that was sent GOAWAY to finish. Streams that raced the idle
/// deadline run to completion (as in Go's http2); only a connection that has had
/// nothing in flight for `window` is abandoned, so an unresponsive peer cannot hold
/// the slot.
async fn drain_after_goaway(
    conn: impl Future + Unpin,
    in_flight: tokio::sync::watch::Receiver<usize>,
    window: Duration,
) {
    tokio::select! {
        _ = conn => {}
        () = idle_for(in_flight, window) => {}
    }
}

/// Resolves once nothing has been in flight for `window`.
async fn idle_for(mut in_flight: tokio::sync::watch::Receiver<usize>, window: Duration) {
    loop {
        while *in_flight.borrow_and_update() != 0 {
            if in_flight.changed().await.is_err() {
                return;
            }
        }
        tokio::select! {
            () = tokio::time::sleep(window) => return,
            r = in_flight.changed() => if r.is_err() { return },
        }
    }
}

/// How long to pause after a failed `accept()`. Descriptor/memory exhaustion leaves the
/// pending connection in the backlog, so retrying immediately would spin a core.
fn accept_error_backoff(e: &std::io::Error) -> Duration {
    match e.raw_os_error() {
        Some(c)
            if c == libc::EMFILE
                || c == libc::ENFILE
                || c == libc::ENOBUFS
                || c == libc::ENOMEM =>
        {
            Duration::from_millis(100)
        }
        _ => Duration::from_millis(10),
    }
}

pub(crate) async fn serve_tls_with<L: AcceptTcp>(
    listener: L,
    app: Router,
    server_config: crate::pki::Swap<Arc<rustls::ServerConfig>>,
    limits: ServeLimits,
) -> anyhow::Result<()> {
    // Auto-negotiating builder: dispatches each connection to HTTP/1.1 or HTTP/2 by
    // peeking at the first bytes for the HTTP/2 connection preface. Clients that
    // saw h2 win ALPN (rustls ServerConfig.alpn_protocols in tls.rs) send that
    // preface immediately, so in practice ALPN is what steers this — but the
    // dispatch itself works from the wire, independent of the ALPN result.
    let mut conn_builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    conn_builder
        .http1()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout)
        .max_buf_size(H1_MAX_BUF_BYTES);
    conn_builder
        .http2()
        .timer(hyper_util::rt::TokioTimer::new())
        .initial_stream_window_size(H2_STREAM_WINDOW_BYTES)
        .initial_connection_window_size(H2_CONNECTION_WINDOW_BYTES)
        .adaptive_window(false)
        .max_concurrent_streams(H2_MAX_CONCURRENT_STREAMS);

    crate::log_limit::spawn_flush();
    crate::conn_stats::spawn_sampler();
    let permits = Arc::new(Semaphore::new(limits.max_connections));
    let per_ip = PerIpLimiter::new(limits.max_connections_per_ip);
    let identity_conns = Arc::new(crate::conn_identity::IdentityConns::default());
    let mut last_error_log: Option<Instant> = None;
    let mut last_ip_log: Option<Instant> = None;

    loop {
        // Take the permit before accepting: at the cap, connections wait in the kernel
        // backlog instead of costing a descriptor and a task.
        let permit = Arc::clone(&permits)
            .acquire_owned()
            .await
            .expect("semaphore is never closed");
        let (tcp_stream, peer_addr) = match listener.accept_tcp().await {
            Ok(s) => s,
            Err(e) => {
                if last_error_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                    tracing::warn!("accept error (continuing): {e}");
                    last_error_log = Some(Instant::now());
                }
                tokio::time::sleep(accept_error_backoff(&e)).await;
                continue;
            }
        };
        let ip_slot = match per_ip.acquire(peer_addr.ip()) {
            Ok(slot) => slot,
            Err(()) => {
                if last_ip_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                    tracing::warn!(
                        "rejecting connection from {}: per-IP limit of {} reached",
                        peer_addr.ip(),
                        limits.max_connections_per_ip
                    );
                    last_ip_log = Some(Instant::now());
                }
                continue;
            }
        };
        crate::configure_accepted_socket(&tcp_stream);
        let acceptor = TlsAcceptor::from(server_config.get());
        let app = app.clone();
        let conn_builder = conn_builder.clone();
        let identity_conns = Arc::clone(&identity_conns);

        tokio::spawn(async move {
            let _permit = permit;
            let _ip_slot = ip_slot;
            let conn_handle = crate::conn_stats::global().open(peer_addr.ip());
            let tls_stream = match tokio::time::timeout(
                limits.tls_handshake_timeout,
                acceptor.accept(tcp_stream),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    if crate::log_limit::admit("tls_accept_error", Some(peer_addr.ip()), "") {
                        tracing::warn!(peer = %peer_addr, "TLS accept error: {e}");
                    }
                    return;
                }
                Err(_) => {
                    if crate::log_limit::admit("tls_handshake_timeout", Some(peer_addr.ip()), "") {
                        tracing::debug!(peer = %peer_addr, "TLS handshake timed out");
                    }
                    return;
                }
            };

            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    peer = %peer_addr,
                    kx_group = ?tls_stream
                        .get_ref()
                        .1
                        .negotiated_key_exchange_group()
                        .map(|g| g.name()),
                    "TLS handshake complete"
                );
            }

            // Extract the peer certificate once per connection, then share it
            // across all requests on this connection via an Arc.
            let peer_cert: Arc<Option<PeerCertificate>> = Arc::new(
                tls_stream
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|certs| certs.first())
                    .map(|c| PeerCertificate(c.as_ref().to_vec())),
            );

            let is_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
            let io = hyper_util::rt::TokioIo::new(tls_stream);
            let request_seen = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&request_seen);
            let (in_flight_tx, in_flight_rx) = tokio::sync::watch::channel(0usize);
            let in_flight = Arc::new(InFlight(in_flight_tx));
            let conn_identity = crate::conn_identity::ConnIdentity::new(
                identity_conns,
                limits.max_connections_per_identity,
            );
            let evict_handle = Arc::clone(&conn_identity);
            // The task, not the service, owns the handle: an upgraded (exec/attach) socket
            // outlives the service, and must keep counting until it closes.
            let svc_handle = Arc::clone(&conn_handle);
            let service = hyper::service::service_fn(move |mut req: axum::http::Request<_>| {
                seen.store(true, Ordering::Relaxed);
                let guard = in_flight.start();
                let peer_cert = Arc::clone(&peer_cert);
                let conn_identity = Arc::clone(&conn_identity);
                let conn_ext = crate::conn_stats::ConnExt(Arc::clone(&svc_handle));
                let mut app = app.clone();
                async move {
                    if let Some(cert) = peer_cert.as_ref().as_ref() {
                        req.extensions_mut().insert(cert.clone());
                    }
                    req.extensions_mut()
                        .insert(crate::auth::PeerAddr(peer_addr));
                    req.extensions_mut().insert(conn_identity);
                    req.extensions_mut().insert(conn_ext);
                    let (parts, body) = app.call(req).await.unwrap().into_parts();
                    // The guard lives as long as the response body, so a watch or log
                    // stream keeps the connection out of the idle window.
                    let body = body.map_frame(move |frame| {
                        let _ = &guard;
                        frame
                    });
                    Ok::<_, std::convert::Infallible>(axum::http::Response::from_parts(parts, body))
                }
            });
            // serve_connection_with_upgrades() preserves WebSocket-upgrade support for
            // connections that negotiate HTTP/1.1 (exec/attach/portforward use
            // `Connection: Upgrade`, which has no HTTP/2 equivalent wired up here).
            // Without it, hyper sends the 101 Switching Protocols response but never
            // hands the connection off to the upgrade handler — the on_upgrade callback
            // never runs, the splice never starts, and kubectl times out with
            // "unexpected output from server". Connections that negotiate HTTP/2
            // (kubelet's watch reflectors) skip this path entirely and get hyper's
            // native h2 stream multiplexing instead of one TCP connection per watch.
            let conn = conn_builder.serve_connection_with_upgrades(io, service);
            tokio::pin!(conn);
            // hyper's header_read_timeout only starts once it has chosen HTTP/1; a
            // client that completes TLS and then sends nothing would sit in protocol
            // detection forever. Bound the time to the first request only.
            let first_request_deadline = async {
                tokio::time::sleep(limits.header_read_timeout).await;
                if request_seen.load(Ordering::Relaxed) {
                    std::future::pending::<()>().await;
                }
            };
            let drain_rx = in_flight_rx.clone();
            // HTTP/1 idleness is already bounded by header_read_timeout.
            let idle_deadline = async {
                if is_h2 {
                    idle_for(in_flight_rx, limits.h2_idle_timeout).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                res = &mut conn => {
                    if let Err(e) = res {
                        tracing::debug!("connection error: {e}");
                    }
                }
                () = first_request_deadline => {
                    tracing::debug!("no request received within header read timeout");
                }
                () = evict_handle.evict.notified() => {
                    tracing::debug!("closing connection over its identity cap");
                    conn.as_mut().graceful_shutdown();
                    drain_after_goaway(&mut conn, drain_rx, limits.header_read_timeout).await;
                }
                () = idle_deadline => {
                    tracing::debug!("closing idle HTTP/2 connection");
                    conn.as_mut().graceful_shutdown();
                    drain_after_goaway(&mut conn, drain_rx, limits.header_read_timeout).await;
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SHORT: Duration = Duration::from_millis(200);

    pub(crate) fn test_limits() -> ServeLimits {
        ServeLimits {
            max_connections: 1024,
            max_connections_per_ip: 1024,
            max_connections_per_identity: 1024,
            tls_handshake_timeout: SHORT,
            header_read_timeout: SHORT,
            h2_idle_timeout: SHORT,
        }
    }

    pub(crate) struct TestTls {
        pub(crate) server: Arc<rustls::ServerConfig>,
        pub(crate) connector: tokio_rustls::TlsConnector,
        pub(crate) h2_connector: tokio_rustls::TlsConnector,
    }

    pub(crate) fn test_tls() -> TestTls {
        rustls_post_quantum::provider().install_default().ok();
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = key.cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.signing_key.serialize_der()),
        );
        let mut server = crate::test_tls::server_builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key_der)
            .unwrap();
        server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut client = crate::test_tls::client_builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client.alpn_protocols = vec![b"http/1.1".to_vec()];
        let mut h2_client = client.clone();
        h2_client.alpn_protocols = vec![b"h2".to_vec()];
        TestTls {
            server: Arc::new(server),
            connector: tokio_rustls::TlsConnector::from(Arc::new(client)),
            h2_connector: tokio_rustls::TlsConnector::from(Arc::new(h2_client)),
        }
    }

    type H2Sender = hyper::client::conn::http2::SendRequest<axum::body::Body>;

    /// Opens an h2 connection; the receiver resolves when the server side closes it.
    async fn h2_connect(
        tls: &TestTls,
        addr: SocketAddr,
    ) -> (H2Sender, tokio::sync::oneshot::Receiver<()>) {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let stream = tls.h2_connector.connect(name, tcp).await.unwrap();
        let (sender, conn) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(stream),
        )
        .await
        .unwrap();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = conn.await;
            let _ = closed_tx.send(());
        });
        (sender, closed_rx)
    }

    fn h2_get(path: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::get(format!("https://localhost{path}"))
            .body(axum::body::Body::empty())
            .unwrap()
    }

    async fn is_closed_within(
        rx: &mut tokio::sync::oneshot::Receiver<()>,
        within: Duration,
    ) -> bool {
        tokio::time::timeout(within, rx).await.is_ok()
    }

    /// Reports each accepted connection as coming from the next queued address
    /// (then `fallback`), so per-IP behaviour can be tested without extra local IPs.
    struct FakePeerListener {
        inner: TcpListener,
        peers: Mutex<std::collections::VecDeque<IpAddr>>,
        fallback: IpAddr,
    }

    impl AcceptTcp for FakePeerListener {
        async fn accept_tcp(&self) -> std::io::Result<(TcpStream, SocketAddr)> {
            let (s, real) = self.inner.accept().await?;
            let ip = self
                .peers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(self.fallback);
            Ok((s, SocketAddr::new(ip, real.port())))
        }
    }

    async fn start<L: AcceptTcp + Send + 'static>(
        listener: L,
        app: Router,
        tls: &TestTls,
        limits: ServeLimits,
    ) {
        tokio::spawn(serve_tls_with(
            listener,
            app,
            crate::pki::Swap::new(tls.server.clone()),
            limits,
        ));
    }

    async fn tls_connect(
        tls: &TestTls,
        addr: std::net::SocketAddr,
    ) -> tokio_rustls::client::TlsStream<TcpStream> {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        tls.connector.connect(name, tcp).await.unwrap()
    }

    fn ok_app() -> Router {
        Router::new().route("/", axum::routing::get(|| async { "ok" }))
    }

    /// True when the peer closes (EOF/reset) within `within`; false when it is still open.
    async fn closed_within<S: AsyncReadExt + Unpin>(s: &mut S, within: Duration) -> bool {
        let mut buf = [0u8; 256];
        match tokio::time::timeout(within, s.read(&mut buf)).await {
            Err(_) => false,
            Ok(Ok(0)) | Ok(Err(_)) => true,
            Ok(Ok(_)) => false,
        }
    }

    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";

    async fn get_ok(tls: &TestTls, addr: std::net::SocketAddr) -> bool {
        let mut s = tls_connect(tls, addr).await;
        s.write_all(GET).await.unwrap();
        s.flush().await.unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("HTTP/1.1 200")
    }

    async fn get_ok_on<S: AsyncReadExt + AsyncWriteExt + Unpin>(s: &mut S) -> bool {
        s.write_all(GET).await.unwrap();
        s.flush().await.unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        std::str::from_utf8(&buf[..n])
            .unwrap()
            .starts_with("HTTP/1.1 200")
    }

    struct FlakyListener {
        inner: TcpListener,
        remaining_errors: AtomicUsize,
    }

    impl AcceptTcp for FlakyListener {
        async fn accept_tcp(&self) -> std::io::Result<(TcpStream, SocketAddr)> {
            if self
                .remaining_errors
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(std::io::Error::from_raw_os_error(libc::EMFILE));
            }
            self.inner.accept_tcp().await
        }
    }

    #[test]
    fn descriptor_exhaustion_backs_off_longer_than_other_accept_errors() {
        let emfile = accept_error_backoff(&std::io::Error::from_raw_os_error(libc::EMFILE));
        let other = accept_error_backoff(&std::io::Error::from_raw_os_error(libc::ECONNABORTED));
        assert!(
            emfile > other && !other.is_zero(),
            "EMFILE leaves the connection queued so it needs the longer pause, and no accept \
             error may retry without any pause or the loop spins a core"
        );
    }

    #[tokio::test]
    async fn accept_errors_do_not_stop_the_listener() {
        let tls = test_tls();
        let inner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = inner.local_addr().unwrap();
        let listener = FlakyListener {
            inner,
            remaining_errors: AtomicUsize::new(3),
        };
        start(listener, ok_app(), &tls, test_limits()).await;

        assert!(
            get_ok(&tls, addr).await,
            "an EMFILE from accept() must not take the whole API down; the loop must keep serving"
        );
    }

    #[tokio::test]
    async fn stalled_tls_handshake_is_dropped() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        let mut tcp = TcpStream::connect(addr).await.unwrap();
        assert!(
            !closed_within(&mut tcp, SHORT / 4).await,
            "must still be open before the handshake deadline"
        );
        assert!(
            closed_within(&mut tcp, SHORT * 10).await,
            "a client that never finishes the TLS handshake must not hold a connection slot forever"
        );
    }

    /// The header limit is deliberately hyper's default (100 header lines) to bound
    /// pre-auth per-connection allocation; identities with more than ~100 groups via
    /// impersonation or request-header auth get 431. Raising it (upstream accepts 16384)
    /// widens the unauthenticated memory surface, so a revert must fail here.
    #[tokio::test]
    async fn header_limit_stays_at_hyper_default_to_bound_preauth_allocation() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        for (groups, expected) in [(90, "HTTP/1.1 200"), (150, "HTTP/1.1 431")] {
            let mut req = String::from("GET / HTTP/1.1\r\nHost: localhost\r\n");
            for i in 0..groups {
                req.push_str(&format!("X-Remote-Group: group-{i}\r\n"));
            }
            req.push_str("\r\n");
            let mut s = tls_connect(&tls, addr).await;
            s.write_all(req.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            let mut buf = [0u8; 512];
            let n = s.read(&mut buf).await.unwrap();
            let status_line = std::str::from_utf8(&buf[..n]).unwrap();
            assert!(
                status_line.starts_with(expected),
                "{groups} group headers must answer {expected}, got {status_line:?}"
            );
        }
    }

    /// hyper's h1 `max_buf_size` also bounds the request head. Pinning it to 64 KiB for the
    /// body-memory bound must not shrink the head below what real clients send (a 40 KiB
    /// block of ten 4 KiB headers, e.g. large impersonation or cookie values) or they would
    /// get 431 where they got 200 before.
    #[tokio::test]
    async fn h1_head_of_40_kib_is_accepted_under_the_pinned_buffer() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        let mut req = String::from("GET / HTTP/1.1\r\nHost: localhost\r\n");
        for i in 0..10 {
            req.push_str(&format!("X-Big-{i}: {}\r\n", "a".repeat(4096)));
        }
        req.push_str("\r\n");
        let mut s = tls_connect(&tls, addr).await;
        s.write_all(req.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let mut buf = [0u8; 512];
        let n = s.read(&mut buf).await.unwrap();
        let status_line = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(
            status_line.starts_with("HTTP/1.1 200"),
            "a 40 KiB h1 head must be served, got {status_line:?}"
        );
    }

    /// The documented h2 header-list limit (hyper default, 16 KiB) still applies: a
    /// header list under it passes, one over it never reaches the handler.
    #[tokio::test]
    async fn h2_header_list_limit_is_16_kib() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        let (mut sender, _closed) = h2_connect(&tls, addr).await;
        let with_headers = |n: usize| {
            let mut b = axum::http::Request::get("https://localhost/");
            for i in 0..n {
                b = b.header(format!("x-big-{i}"), "a".repeat(1000));
            }
            b.body(axum::body::Body::empty()).unwrap()
        };
        let ok = sender.send_request(with_headers(8)).await.unwrap();
        assert_eq!(ok.status(), 200, "an 8 KiB h2 header list must pass");
        let over = sender.send_request(with_headers(24)).await;
        assert!(
            over.map_or(true, |r| r.status() == 431),
            "a 24 KiB h2 header list must be rejected"
        );
    }

    #[tokio::test]
    async fn client_that_never_sends_a_request_is_dropped() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        let mut s = tls_connect(&tls, addr).await;
        assert!(
            closed_within(&mut s, SHORT * 10).await,
            "a client that completes TLS and then goes silent must be dropped (slowloris)"
        );
    }

    #[tokio::test]
    async fn stalled_headers_on_a_reused_connection_are_dropped() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        let mut s = tls_connect(&tls, addr).await;
        s.write_all(GET).await.unwrap();
        s.flush().await.unwrap();
        let mut buf = [0u8; 512];
        assert!(s.read(&mut buf).await.unwrap() > 0);
        // Second request on the keep-alive connection: headers never complete.
        s.write_all(b"GET / HTTP/1.1\r\nHost: loc").await.unwrap();
        s.flush().await.unwrap();
        assert!(
            closed_within(&mut s, SHORT * 10).await,
            "header_read_timeout must also bound headers of later requests on a kept-alive connection"
        );
    }

    #[tokio::test]
    async fn connections_above_the_cap_wait_for_a_free_slot() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let limits = ServeLimits {
            max_connections: 1,
            tls_handshake_timeout: Duration::from_secs(30),
            header_read_timeout: Duration::from_secs(30),
            ..test_limits()
        };
        start(listener, ok_app(), &tls, limits).await;

        let first = tls_connect(&tls, addr).await;

        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let second = tls.connector.connect(name, tcp);
        tokio::pin!(second);
        assert!(
            tokio::time::timeout(SHORT, &mut second).await.is_err(),
            "with the cap full the second connection must not be served (backpressure)"
        );

        drop(first);
        let mut second = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .expect("freeing a slot must let the waiting connection through")
            .unwrap();
        second.write_all(GET).await.unwrap();
        second.flush().await.unwrap();
        let mut buf = [0u8; 512];
        assert!(second.read(&mut buf).await.unwrap() > 0);
    }

    #[tokio::test]
    async fn streaming_response_outlives_handshake_and_header_timeouts() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/watch",
            axum::routing::get(|| async {
                let stream = futures_util::stream::unfold(0u32, |i| async move {
                    if i == 6 {
                        return None;
                    }
                    tokio::time::sleep(SHORT / 2).await;
                    Some((
                        Ok::<_, std::convert::Infallible>(format!("event{i}\n")),
                        i + 1,
                    ))
                });
                axum::body::Body::from_stream(stream)
            }),
        );
        start(listener, app, &tls, test_limits()).await;

        let mut s = tls_connect(&tls, addr).await;
        s.write_all(b"GET /watch HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        s.flush().await.unwrap();
        let started = Instant::now();
        let mut body = Vec::new();
        s.read_to_end(&mut body).await.unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(
            started.elapsed() > SHORT * 2,
            "stream must have lasted past the timeouts"
        );
        assert!(
            text.contains("event5"),
            "a watch/log stream must not be cut by handshake or header timeouts; got {text:?}"
        );
    }

    #[tokio::test]
    async fn idle_h2_connection_is_closed_so_it_cannot_pin_a_slot_forever() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        start(listener, ok_app(), &tls, test_limits()).await;

        let (mut sender, mut closed) = h2_connect(&tls, addr).await;
        let resp = sender.send_request(h2_get("/")).await.unwrap();
        assert_eq!(resp.status(), 200);
        resp.into_body().collect().await.unwrap();

        assert!(
            is_closed_within(&mut closed, SHORT * 10).await,
            "an h2 connection that served one request and went quiet must be closed after the \
             idle window, otherwise 1024 such clients lock every other client out"
        );
    }

    #[tokio::test]
    async fn h2_connection_with_open_stream_is_not_closed_by_idle_policy() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/watch",
            axum::routing::get(|| async {
                let stream = futures_util::stream::unfold(0u32, |i| async move {
                    if i == 8 {
                        return None;
                    }
                    tokio::time::sleep(SHORT / 2).await;
                    Some((
                        Ok::<_, std::convert::Infallible>(format!("event{i}\n")),
                        i + 1,
                    ))
                });
                axum::body::Body::from_stream(stream)
            }),
        );
        start(listener, app, &tls, test_limits()).await;

        let (mut sender, mut closed) = h2_connect(&tls, addr).await;
        let started = Instant::now();
        let resp = sender.send_request(h2_get("/watch")).await.unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(
            started.elapsed() > SHORT * 3,
            "stream must outlast several idle windows for this test to mean anything"
        );
        assert!(
            String::from_utf8_lossy(&body).contains("event7"),
            "a watch/exec/log stream on an otherwise quiet h2 connection must not be cut by the \
             idle policy; got {body:?}"
        );
        assert!(
            is_closed_within(&mut closed, SHORT * 10).await,
            "once the stream ends the connection is idle and must be closed"
        );
    }

    #[tokio::test]
    async fn one_ip_cannot_take_every_slot_but_other_ips_and_loopback_still_connect() {
        let tls = test_tls();
        let inner = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = inner.local_addr().unwrap();
        let abuser: IpAddr = "203.0.113.7".parse().unwrap();
        let kubelet: IpAddr = "198.51.100.9".parse().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let listener = FakePeerListener {
            inner,
            peers: Mutex::new(
                [
                    abuser, abuser, abuser, kubelet, loopback, loopback, loopback,
                ]
                .into(),
            ),
            fallback: abuser,
        };
        let limits = ServeLimits {
            max_connections_per_ip: 2,
            tls_handshake_timeout: Duration::from_secs(30),
            header_read_timeout: Duration::from_secs(30),
            ..test_limits()
        };
        start(listener, ok_app(), &tls, limits).await;

        let first = tls_connect(&tls, addr).await;
        let _second = tls_connect(&tls, addr).await;

        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        assert!(
            tls.connector.connect(name, tcp).await.is_err(),
            "the 3rd connection from one IP must be refused so one client cannot exhaust the cap"
        );

        let mut others = vec![tls_connect(&tls, addr).await];
        for _ in 0..3 {
            others.push(tls_connect(&tls, addr).await);
        }
        assert!(
            get_ok_on(others.last_mut().unwrap()).await,
            "loopback is exempt: control-plane components share 127.0.0.1 and must not be capped"
        );

        drop(first);
        let mut served = false;
        for _ in 0..50 {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
            if tls.connector.connect(name, tcp).await.is_ok() {
                served = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            served,
            "closing a connection must free its per-IP slot or the client is locked out for good"
        );
    }

    /// The global connection max is what bounds the h1 read buffers an attacker can fill
    /// (one per connection); raising it silently breaks the 128 MiB worst case documented
    /// in docs/apiserver-request-limits.md. Idle RSS and the 6 MiB body budget are the
    /// measured and fixed terms of that table.
    #[test]
    fn default_connection_max_keeps_the_adversarial_worst_case_within_128_mib() {
        const MIB: usize = 1024 * 1024;
        let limits = ServeLimits::default();
        let h1_buffers = limits.max_connections * H1_MAX_BUF_BYTES;
        let uploads = crate::body_budget::MAX_STREAMED_UPLOADS * 552 * 1024;
        let worst = 34 * MIB
            + uploads
            + 6 * MIB
            + crate::unread_budget::UNREAD_BODY_BUDGET_BYTES
            + h1_buffers;
        assert!(worst <= 128 * MIB, "worst case {} KiB", worst / 1024);
        assert!(limits.max_connections_per_ip <= limits.max_connections);
        assert!(limits.max_connections_per_identity <= limits.max_connections);
        const { assert!(crate::conn_identity::MAX_CONNECTIONS_PER_IDENTITY >= 38 * 3 / 2) };
    }

    #[test]
    fn ipv6_hosts_in_one_slash_64_share_a_cap_so_address_rotation_cannot_evade_it() {
        let limiter = PerIpLimiter::new(2);
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:ffff::9".parse().unwrap();
        let other_prefix: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        let _s1 = limiter.acquire(a).unwrap();
        let _s2 = limiter.acquire(b).unwrap();
        assert!(
            limiter
                .acquire("2001:db8:1:2::77".parse().unwrap())
                .is_err(),
            "a client with a /64 can rotate addresses; the cap must count the whole prefix"
        );
        assert!(
            limiter.acquire(other_prefix).is_ok(),
            "a different /64 is a different client"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stream_that_raced_the_idle_deadline_survives_goaway_drain() {
        let window = Duration::from_secs(10);
        let (tx, rx) = tokio::sync::watch::channel(1usize);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let mut drain = tokio::spawn(drain_after_goaway(done_rx, rx, window));

        tokio::time::sleep(window * 5).await;
        assert!(
            !drain.is_finished(),
            "a watch that raced the idle deadline must not be cut once GOAWAY is sent"
        );

        tx.send_modify(|n| *n = 0);
        tokio::time::sleep(window + Duration::from_millis(1)).await;
        assert!(
            drain.is_finished(),
            "once nothing is in flight an unresponsive peer must not hold the slot past the window"
        );
        let _ = (&mut drain).await;
        drop(done_tx);
    }

    #[tokio::test(start_paused = true)]
    async fn connection_closing_ends_the_drain_immediately() {
        let (_tx, rx) = tokio::sync::watch::channel(1usize);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let drain = tokio::spawn(drain_after_goaway(done_rx, rx, Duration::from_secs(10)));
        done_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_millis(1), drain)
            .await
            .expect("drain must end as soon as the connection does")
            .unwrap();
    }

    /// Client IO whose reads can be frozen, so the client neither sees the server's
    /// GOAWAY nor answers its ping while frozen.
    struct ReadGate<S> {
        inner: S,
        gate: Arc<Mutex<(bool, Option<std::task::Waker>)>>,
    }

    impl<S: AsyncReadExt + Unpin> tokio::io::AsyncRead for ReadGate<S> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            {
                let mut g = self.gate.lock().unwrap();
                if !g.0 {
                    g.1 = Some(cx.waker().clone());
                    return std::task::Poll::Pending;
                }
            }
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWriteExt + Unpin> tokio::io::AsyncWrite for ReadGate<S> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn stream_opened_after_idle_goaway_runs_to_completion_then_connection_closes() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let events = 8u32;
        let app = Router::new()
            .route("/", axum::routing::get(|| async { "ok" }))
            .route(
                "/watch",
                axum::routing::get(move || async move {
                    let stream = futures_util::stream::unfold(0u32, move |i| async move {
                        if i == events {
                            return None;
                        }
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        Some((
                            Ok::<_, std::convert::Infallible>(format!("event{i}\n")),
                            i + 1,
                        ))
                    });
                    axum::body::Body::from_stream(stream)
                }),
            );
        let limits = ServeLimits {
            h2_idle_timeout: Duration::from_millis(300),
            header_read_timeout: Duration::from_millis(600),
            ..test_limits()
        };
        start(listener, app, &tls, limits).await;

        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let stream = tls.h2_connector.connect(name, tcp).await.unwrap();
        let gate = Arc::new(Mutex::new((true, None::<std::task::Waker>)));
        let io = ReadGate {
            inner: stream,
            gate: Arc::clone(&gate),
        };
        let (mut sender, conn) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(io),
        )
        .await
        .unwrap();
        let (closed_tx, mut closed) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let _ = conn.await;
            let _ = closed_tx.send(());
        });

        let resp = sender.send_request(h2_get("/")).await.unwrap();
        resp.into_body().collect().await.unwrap();

        // Frozen client: it misses the idle GOAWAY (t=300ms) and never pongs, so the server
        // is still draining when this stream arrives (t=500ms).
        gate.lock().unwrap().0 = false;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let pending = sender.send_request(h2_get("/watch"));
        tokio::time::sleep(Duration::from_millis(100)).await;
        {
            let mut g = gate.lock().unwrap();
            g.0 = true;
            if let Some(w) = g.1.take() {
                w.wake();
            }
        }

        let started = Instant::now();
        let body = pending
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .map(|b| b.to_bytes());
        let body = body.expect("stream must not be reset by the post-GOAWAY drain");
        assert!(
            String::from_utf8_lossy(&body).contains(&format!("event{}", events - 1)),
            "a stream that raced the idle GOAWAY must run to completion even past \
             header_read_timeout, or watches are cut mid-stream; got {body:?}"
        );
        assert!(
            started.elapsed() > Duration::from_millis(600),
            "stream must outlast header_read_timeout for this test to mean anything"
        );
        assert!(
            is_closed_within(&mut closed, Duration::from_secs(3)).await,
            "once the drained stream ends the connection must close"
        );
    }

    #[test]
    fn v4_mapped_peer_shares_the_per_ip_cap_with_its_plain_ipv4_form() {
        let limiter = PerIpLimiter::new(1);
        let plain: IpAddr = "203.0.113.5".parse().unwrap();
        let mapped: IpAddr = "::ffff:203.0.113.5".parse().unwrap();
        let _held = limiter.acquire(plain).unwrap();
        assert!(
            limiter.acquire(mapped).is_err(),
            "a dual-stack listener reports IPv4 peers as v4-mapped; they must count against \
             the same cap or one client doubles its allowance"
        );
    }

    /// Handlers that never read their body (a stalled upstream, a slow disk) must not let a
    /// client park more than one stream window per request: h2 flow control, not the kernel,
    /// is what stops the sender. Counts bytes the client's body streams were asked for,
    /// which hyper does only when the server has granted window. At hyper's 1 MiB default
    /// windows each stream would take 1 MiB and this fails.
    #[tokio::test]
    async fn h2_stream_window_caps_what_an_unread_upload_can_park() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/up",
            axum::routing::post(|body: axum::body::Body| async move {
                let _held = body;
                std::future::pending::<()>().await;
            }),
        );
        let limits = ServeLimits {
            h2_idle_timeout: Duration::from_secs(30),
            header_read_timeout: Duration::from_secs(30),
            ..test_limits()
        };
        start(listener, app, &tls, limits).await;

        let (sender, _closed) = h2_connect(&tls, addr).await;
        const CHUNK: usize = 16 * 1024;
        let produced = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let streams = 4usize;
        for _ in 0..streams {
            let produced = Arc::clone(&produced);
            let body =
                axum::body::Body::from_stream(futures_util::stream::unfold(0usize, move |n| {
                    let produced = Arc::clone(&produced);
                    async move {
                        if n >= 64 {
                            return None;
                        }
                        produced.fetch_add(CHUNK as u64, Ordering::SeqCst);
                        Some((
                            Ok::<_, std::io::Error>(bytes::Bytes::from(vec![0u8; CHUNK])),
                            n + 1,
                        ))
                    }
                }));
            let req = axum::http::Request::post("https://localhost/up")
                .body(body)
                .unwrap();
            let mut sender = sender.clone();
            tokio::spawn(async move {
                let _ = sender.send_request(req).await;
            });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let parked = produced.load(Ordering::SeqCst);
        let limit = (streams * (H2_STREAM_WINDOW_BYTES as usize + CHUNK)) as u64;
        assert!(
            parked <= limit,
            "{streams} unread uploads took {parked} B, over the {limit} B the stream window \
             plus one in-hand chunk per stream allows: the h2 receive window is not what \
             limits a client"
        );
        assert!(parked > 0, "no upload started; the test measured nothing");
    }

    /// h2 enforces the connection window too and returns it only when a handler reads, so
    /// streams whose handlers never read (a stalled upstream, up to the 60 s body deadline)
    /// hold their share of it. The window is deliberately small (it bounds pre-admission
    /// memory), but with the other window-fillers stalled it must still leave a sibling its
    /// own stream window, or every body-carrying request on the connection would hang.
    #[tokio::test]
    async fn stalled_uploads_do_not_starve_a_sibling_stream_on_the_same_h2_connection() {
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/stall",
                axum::routing::post(|body: axum::body::Body| async move {
                    let _held = body;
                    std::future::pending::<()>().await;
                }),
            )
            .route(
                "/echo",
                axum::routing::post(|body: bytes::Bytes| async move { body.len().to_string() }),
            );
        let limits = ServeLimits {
            h2_idle_timeout: Duration::from_secs(30),
            header_read_timeout: Duration::from_secs(30),
            ..test_limits()
        };
        start(listener, app, &tls, limits).await;

        let (sender, _closed) = h2_connect(&tls, addr).await;
        for _ in 0..H2_CONNECTION_WINDOW_BYTES / H2_STREAM_WINDOW_BYTES - 1 {
            let body = axum::body::Body::from_stream(futures_util::stream::repeat_with(|| {
                Ok::<_, std::io::Error>(bytes::Bytes::from(vec![0u8; 16 * 1024]))
            }));
            let req = axum::http::Request::post("https://localhost/stall")
                .body(body)
                .unwrap();
            let mut sender = sender.clone();
            tokio::spawn(async move {
                let _ = sender.send_request(req).await;
            });
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        let req = axum::http::Request::post("https://localhost/echo")
            .body(axum::body::Body::from(vec![1u8; 4096]))
            .unwrap();
        let mut sender = sender.clone();
        let resp = tokio::time::timeout(Duration::from_secs(3), sender.send_request(req))
            .await
            .expect(
                "a sibling stream hung behind stalled uploads: the h2 connection window leaves \
                 no stream window for it",
            )
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"4096");
    }

    /// A flood of 1-byte DATA frames costs the server far more than their payload (one
    /// buffered event each) and flow control does not see it. h2 drops the connection with
    /// ENHANCE_YOUR_CALM once the overhead exceeds half the connection window, so the
    /// window must stay small: at the old 6.4 MiB window ~13k frames (3 MiB) were parked per
    /// connection before this fired, and 2000 frames pass unnoticed.
    #[tokio::test]
    async fn one_byte_data_frame_flood_gets_enhance_your_calm_at_the_small_window() {
        fn frame(ty: u8, flags: u8, sid: u32, payload: &[u8]) -> Vec<u8> {
            let n = payload.len();
            let mut f = vec![(n >> 16) as u8, (n >> 8) as u8, n as u8, ty, flags];
            f.extend_from_slice(&sid.to_be_bytes());
            f.extend_from_slice(payload);
            f
        }
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/up",
            axum::routing::post(|body: axum::body::Body| async move {
                let _held = body;
                std::future::pending::<()>().await;
            }),
        );
        start(listener, app, &tls, test_limits()).await;

        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let (mut r, mut w) = tokio::io::split(tls.h2_connector.connect(name, tcp).await.unwrap());
        let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        out.extend(frame(4, 0, 0, &[]));
        let mut headers = vec![0x83, 0x87, 0x04, 3];
        headers.extend_from_slice(b"/up");
        headers.extend_from_slice(&[0x01, 9]);
        headers.extend_from_slice(b"localhost");
        out.extend(frame(1, 4, 1, &headers));
        let one = frame(0, 0, 1, &[0]);
        for _ in 0..2000 {
            out.extend_from_slice(&one);
        }
        w.write_all(&out).await.unwrap();
        w.flush().await.unwrap();

        let code = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut h = [0u8; 9];
                r.read_exact(&mut h).await.expect("connection closed without GOAWAY");
                let n = (h[0] as usize) << 16 | (h[1] as usize) << 8 | h[2] as usize;
                let mut p = vec![0u8; n];
                r.read_exact(&mut p).await.unwrap();
                if h[3] == 7 {
                    return u32::from_be_bytes([p[4], p[5], p[6], p[7]]);
                }
            }
        })
        .await
        .expect("2000 one-byte frames were absorbed without GOAWAY: the connection window leaves too much small-frame overhead budget");
        assert_eq!(code, 11, "GOAWAY must be ENHANCE_YOUR_CALM");
    }

    /// The window bounds what 128 connections can park before admission; if it grows back
    /// toward one stream window per stream, the documented worst case no longer fits.
    #[test]
    fn h2_pre_admission_memory_fits_the_documented_bound() {
        let per_conn = H2_CONNECTION_WINDOW_BYTES as u64 * 3 / 2;
        assert!(
            128 * per_conn <= 48 * 1024 * 1024,
            "128 connections x 1.5 x connection window must stay within 48 MiB"
        );
        const { assert!(H2_CONNECTION_WINDOW_BYTES >= 2 * H2_STREAM_WINDOW_BYTES) };
    }

    /// A controller manager multiplexes every informer watch (~21 and growing) plus its
    /// requests over one h2 connection. If the stream cap sat at or below that count, the
    /// extra watches would queue forever and their controllers would never start.
    #[tokio::test]
    async fn one_h2_client_can_hold_more_long_lived_watches_than_a_controller_manager_opens() {
        use futures_util::StreamExt as _;
        const WATCHES: usize = 40;
        let tls = test_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/watch",
                axum::routing::get(|| async {
                    axum::body::Body::from_stream(
                        futures_util::stream::once(async {
                            Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"event\n"))
                        })
                        .chain(futures_util::stream::pending::<
                            Result<bytes::Bytes, std::io::Error>,
                        >()),
                    )
                }),
            )
            .route("/get", axum::routing::get(|| async { "ok" }));
        let limits = ServeLimits {
            h2_idle_timeout: Duration::from_secs(30),
            header_read_timeout: Duration::from_secs(30),
            ..test_limits()
        };
        start(listener, app, &tls, limits).await;

        let (sender, _closed) = h2_connect(&tls, addr).await;
        let mut open = Vec::new();
        for i in 0..WATCHES {
            let mut sender = sender.clone();
            let resp = tokio::time::timeout(
                Duration::from_secs(3),
                sender.send_request(h2_get("/watch")),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "watch {i} of {WATCHES} stalled: the stream cap is below what one \
                         controller-manager connection needs"
                )
            })
            .unwrap();
            assert_eq!(resp.status(), 200);
            open.push(resp);
        }
        let mut sender = sender.clone();
        let resp =
            tokio::time::timeout(Duration::from_secs(3), sender.send_request(h2_get("/get")))
                .await
                .expect("a plain request hung behind the open watches")
                .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[test]
    fn v4_mapped_loopback_is_exempt_from_the_per_ip_cap() {
        let limiter = PerIpLimiter::new(1);
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let held: Vec<_> = (0..3).map(|_| limiter.acquire(mapped).unwrap()).collect();
        assert!(
            held.iter().all(Option::is_none),
            "a dual-stack listener reports IPv4 loopback as ::ffff:127.0.0.1; it must stay exempt"
        );
    }
}
