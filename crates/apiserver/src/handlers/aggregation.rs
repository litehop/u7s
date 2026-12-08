/// API aggregation: proxy requests for an `APIService`-registered group/version to its
/// `spec.service` backend, and track backend health in `status.conditions[type=Available]`.
///
/// Real kube-apiserver's aggregation layer has two pieces:
///   1. A dynamic proxy handler for `/apis/{group}/{version}/*` that forwards to the
///      backend, presenting a dedicated proxy-client certificate (see `TlsMaterial::
///      proxy_client_cert_pem`'s doc) the backend trusts via `requestheader-client-ca-file`
///      (populated from the `kube-system/extension-apiserver-authentication` ConfigMap —
///      see `reconcile_extension_apiserver_authentication`, lib.rs), and asserting the
///      caller's ALREADY-resolved identity via `X-Remote-User`/`X-Remote-Group`/
///      `X-Remote-Extra-*` headers (`proxy_to_backend`, below) instead of forwarding the
///      caller's own credential — the backend never needs to re-authenticate the caller
///      itself. This is the standard Kubernetes front-proxy pattern (mirrors kube-apiserver's
///      `--proxy-client-cert-file`/`--requestheader-*` flags); a prior design forwarded the
///      caller's raw `Authorization` header instead and relied on the backend's delegated-
///      TokenReview fallback, which only worked for bearer-token callers — kubectl/KCM
///      authenticate to u7s via mTLS client cert only, so their requests carried no
///      `Authorization` header at all, and every such call to an aggregated backend was
///      silently treated as `system:anonymous` (confirmed live: `kubectl top nodes` failed
///      with "User \"system:anonymous\" cannot list resource \"nodes\""). Front-proxy headers
///      work uniformly regardless of how the caller authenticated to u7s.
///   2. An availability controller that periodically health-checks the backend and sets
///      `status.conditions[type=Available]`. u7s runs this as a fixed-interval sweep
///      (`reconcile_apiservice_availability`, spawned once in main.rs) rather than a full
///      informer/workqueue controller: this is a single-writer, pre-alpha apiserver with no
///      leader-election machinery to hook a real controller into, and conformance only
///      observes `status.conditions` well after the sweep interval has had time to run, so
///      the simpler polling loop is sufficient and easier to reason about.
///
/// Backend resolution reuses the exact "service DNS name + konnectivity proxy" pattern
/// already proven for admission webhooks (see `admission.rs`'s `webhook_url` /
/// `build_webhook_call_client`, PR #406): the URL targets `{svc}.{ns}.svc:{port}` and kube-proxy
/// running inside the VM NATs `ClusterIP:svcPort -> PodIP:targetPort`, so u7s never needs to
/// resolve a pod IP or target port itself — sidestepping the endpoint-slice controller's
/// existing target-port simplification (it copies the Service port verbatim; see
/// `endpoint_slice_controller.rs`), which would otherwise resolve to the wrong port whenever
/// `spec.service.port` differs from the backend's actual listening port (as it does here:
/// APIService port 7443 vs. the sample-apiserver's port 443).
use axum::{
    body::Body,
    extract::State,
    http::HeaderMap,
    middleware::Next,
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use serde::Deserialize;
use u7s_store::{ListOptions, Store};

use crate::auth::UserInfo;
use crate::keys::group_list_prefix;
use crate::service_resolver::ResolveError;
use crate::state::AppState;
use crate::status::Status;
use crate::types::Condition;

const APISERVICE_GROUP: &str = "apiregistration.k8s.io";
const APISERVICE_PLURAL: &str = "apiservices";
const REASON_FAILED_DISCOVERY_CHECK: &str = "FailedDiscoveryCheck";

// ---------------------------------------------------------------------------
// Path parsing
// ---------------------------------------------------------------------------

/// False when the raw (still percent-encoded) path tail contains a literal `\` or, once
/// decoded and split on `/` like upstream's handler_proxy, a `.`/`..` segment. The url crate
/// treats a literal `\` as `/` and collapses dot segments, which could land the request
/// outside `/apis/{group}/{version}` with the caller's asserted identity. The router has
/// already turned `%2F` into `/` (matching authz's view), so it reaches here as a separator;
/// an encoded `%5C` is forwarded still encoded and stays data inside one outbound segment.
fn tail_stays_under_prefix(tail: &str) -> bool {
    !tail.contains('\\')
        && percent_decode(tail)
            .split(|b| *b == b'/')
            .all(|seg| seg != b"." && seg != b"..")
}

fn outbound_url(base: &str, group: &str, version: &str, tail: &str, query: Option<&str>) -> String {
    let mut url = format!("{base}/apis/{group}/{version}");
    if !tail.is_empty() {
        url.push('/');
        url.push_str(tail);
    }
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(q);
    }
    url
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |k: usize| b.get(i + k).and_then(|c| (*c as char).to_digit(16));
        match (b[i], hex(1), hex(2)) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, _, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// Split `/apis/{group}/{version}[/tail]` into (group, version, tail).
///
/// Returns `None` for anything that isn't at least a group+version pair — this
/// excludes `/apis`, `/apis/`, and `/apis/{group}` (bare group discovery, which must be
/// synthesized locally from every matching `APIService` rather than proxied, because a
/// single group can span multiple versions backed by different services).
pub fn parse_apis_path(path: &str) -> Option<(&str, &str, &str)> {
    let rest = path.strip_prefix("/apis/")?;
    let mut parts = rest.splitn(3, '/');
    let group = parts.next().filter(|s| !s.is_empty())?;
    let version = parts.next().filter(|s| !s.is_empty())?;
    let tail = parts.next().unwrap_or("");
    Some((group, version, tail))
}

// ---------------------------------------------------------------------------
// APIService lookup
// ---------------------------------------------------------------------------

/// Look up the `APIService` named `{version}.{group}`, if any.
///
/// Reads `AppState::apiservice_cache` when warm, falling back to a direct store lookup only
/// when the cache is cold (first use, or a test that seeds the store directly without going
/// through the write handlers in `handlers/resource.rs`). This runs on every
/// `/apis/{group}/{version}/...` request via `proxy_middleware` — including every request for
/// a built-in or CRD-backed group, which never has a matching `APIService` — so avoiding the
/// store round-trip on that common case matters for all non-core apiserver traffic, not just
/// requests that actually hit an aggregated backend. See `ApiServiceCache` for the
/// write-through invalidation that keeps this cache correct.
pub async fn find_apiservice<S: Store>(
    state: &AppState<S>,
    group: &str,
    version: &str,
) -> Option<serde_json::Value> {
    let name = format!("{version}.{group}");
    let cached = {
        let guard = state.apiservice_cache.apiservices.read().unwrap();
        guard.as_ref().cloned()
    };
    if let Some(map) = cached {
        return map.get(&name).cloned();
    }
    let key = crate::keys::group_object_key(APISERVICE_GROUP, APISERVICE_PLURAL, None, &name);
    let stored = state.store.get(&key).await.ok().flatten()?;
    serde_json::from_slice(&stored.value).ok()
}

/// Build the backend base URL (`https://{svc}.{ns}.svc:{port}`) from `spec.service`.
///
/// Returns `Ok(None)` when `spec.service` is absent, null, or missing its `name`/`namespace`
/// keys — a "local" `APIService` (the shape real kube-apiserver uses for CRD- and
/// built-in-backed groups), or simply an incomplete one. u7s never creates these itself,
/// but a user could `PUT` one by hand; treating it as "nothing to proxy to" (rather than
/// erroring) lets the caller fall back to normal CRD/built-in routing instead of hijacking
/// a group it has no way to actually serve.
///
/// Returns `Err` when `name`/`namespace` are present but fail `validate_name` (e.g. contain
/// `/` or `..`). Without this check, a crafted `spec.service.namespace` such as
/// `"ns/evil.example.com"` would break the intended host out of the URL authority (built
/// via a bare `format!`), redirecting the connection — and the caller's identity, asserted
/// via the `X-Remote-User`/`-Group` headers `proxy_to_backend` sends — to an
/// attacker-controlled destination. Mirrors `admission.rs`'s `validate_service_reference`,
/// which guards the identical Service-DNS-URL construction for webhook `clientConfig.service`
/// references; registering an `APIService` requires the same cluster-admin-tier privilege as
/// webhook configs, so this is a defense against a privileged actor disclosing *other*
/// callers' identities to an attacker-controlled endpoint, not a low-privilege escalation.
fn backend_base_url(apiservice: &serde_json::Value) -> Result<Option<String>, String> {
    Ok(service_ref(apiservice)?
        .map(|(name, namespace, port)| format!("https://{name}.{namespace}.svc:{port}")))
}

/// `(name, namespace, port)` of `spec.service`; see `backend_base_url` for the `None`/`Err`
/// contract.
fn service_ref(apiservice: &serde_json::Value) -> Result<Option<(String, String, i32)>, String> {
    let spec: ApiServiceSpec = apiservice
        .get("spec")
        .and_then(|s| ApiServiceSpec::deserialize(s).ok())
        .unwrap_or_default();
    let Some(svc) = spec.service else {
        return Ok(None);
    };
    let Some(name) = svc.name else {
        return Ok(None);
    };
    let Some(namespace) = svc.namespace else {
        return Ok(None);
    };
    crate::handlers::generic::validate_name("spec.service.name", &name).map_err(|e| e.1.message)?;
    crate::handlers::generic::validate_name("spec.service.namespace", &namespace)
        .map_err(|e| e.1.message)?;
    let port = svc.port.unwrap_or(443);
    Ok(Some((name, namespace, port)))
}

/// The subset of upstream `APIServiceSpec` that `backend_base_url` reads: just
/// `spec.service`. `spec.caBundle`/`spec.insecureSkipTLSVerify` are read
/// elsewhere (`build_backend_client`) and `spec.group`/`spec.version` elsewhere
/// still (`health_check_backend`, `discovery_resources_for_apiservice`) — left
/// as `Value` there since neither is this function's concern.
#[derive(Debug, Default, Deserialize)]
struct ApiServiceSpec {
    #[serde(default)]
    service: Option<ApiServiceServiceRef>,
}

/// Upstream `ServiceReference` (`k8s.io/kube-aggregator/pkg/apis/apiregistration/v1`):
/// `namespace`, `name`, and `port` (`int32`, defaulting to 443 when absent).
#[derive(Debug, Deserialize)]
struct ApiServiceServiceRef {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    port: Option<i32>,
}

/// Build a `reqwest::Client` trusting `spec.caBundle` (or accepting any certificate when
/// `spec.insecureSkipTLSVerify` is set), routed through konnectivity when configured.
///
/// Mirrors `admission.rs`'s `build_webhook_call_client` for the identical problem: the
/// aggregated backend is reachable only from inside the VM's pod network. Two details
/// carried over from there, both load-bearing (confirmed by hand against a live backend —
/// omitting either makes every proxied call fail the *outer* TLS handshake to konnectivity,
/// before ever reaching the backend, which otherwise looks identical to the backend itself
/// being unreachable):
///   - `cluster_ca_der` must be trusted *alongside* `spec.caBundle`: konnectivity-server's
///     own serving certificate is signed by the cluster CA, not by the APIService's
///     backend-specific CA, and `tls_certs_only` replaces the trust store rather than
///     extending it.
///   - `proxy_client_identity_pem` (the dedicated proxy-client mTLS identity — see
///     `TlsMaterial::proxy_client_cert_pem`'s doc, NOT the admin cert `admission.rs`'s
///     webhook client presents) must be presented: konnectivity-server requires client-cert
///     authentication from callers, and the backend itself only trusts THIS identity (via
///     `requestheader-client-ca-file`) to assert `X-Remote-User`/`-Group` headers
///     (`proxy_to_backend`, below). konnectivity-server's own `--server-ca-cert` trust
///     bundle is provisioned to accept both this identity's CA and the main cluster CA
///     (see `scripts/u7s-start.sh`) — the two CAs gate different downstream trust
///     decisions, but neither gates access to konnectivity itself (only u7s holds either
///     private key).
async fn build_backend_client<S: Store>(
    state: &AppState<S>,
    apiservice: &serde_json::Value,
) -> Result<reqwest::Client, ResolveError> {
    let spec = apiservice.get("spec").unwrap_or(&serde_json::Value::Null);
    let (name, namespace, port) = match service_ref(apiservice) {
        Ok(Some(r)) => r,
        Ok(None) => {
            return Err(ResolveError {
                reason: crate::service_resolver::REASON_RESOLVE_FAILED,
                message: "spec.service missing".to_owned(),
            })
        }
        Err(message) => {
            return Err(ResolveError {
                reason: crate::service_resolver::REASON_RESOLVE_FAILED,
                message: format!("invalid spec.service: {message}"),
            })
        }
    };
    let dial =
        crate::service_resolver::resolve_service_addr(state, &namespace, &name, port).await?;

    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(5));

    let insecure = spec
        .get("insecureSkipTLSVerify")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if insecure {
        builder = builder.danger_accept_invalid_certs(true);
    } else {
        let mut certs = Vec::new();
        if let Some(ca_b64) = spec.get("caBundle").and_then(|v| v.as_str()) {
            if let Ok(pem) =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, ca_b64)
            {
                if let Ok(bundle) = reqwest::Certificate::from_pem_bundle(&pem) {
                    certs.extend(bundle);
                }
            }
        }
        for der in state.cluster_ca_ders.get().iter().flat_map(|b| b.iter()) {
            if let Ok(cluster_cert) = reqwest::Certificate::from_der(der) {
                certs.push(cluster_cert);
            }
        }
        if !certs.is_empty() {
            builder = builder.tls_certs_only(certs);
        }
    }

    if let Some(pem) = state.proxy_client_identity_pem.get().as_deref() {
        if let Ok(identity) = reqwest::Identity::from_pem(pem) {
            builder = builder.identity(identity);
        }
    }

    // Without konnectivity the host dials the resolved ClusterIP (kube-proxy NATs it) while the
    // URL host stays `<svc>.<ns>.svc` for TLS SNI/verification. A CONNECT proxy cannot split
    // the tunnel target from the TLS server name, so the konnectivity path dials the DNS name.
    if let Some(addr) = state.konnectivity_proxy_addr.as_deref() {
        if let Ok(proxy) = reqwest::Proxy::all(format!("https://{addr}")) {
            builder = builder.proxy(proxy);
        }
    } else {
        builder = builder.resolve(&format!("{name}.{namespace}.svc"), dial);
    }

    finish_backend_client(builder.build())
}

/// A bare `Client::new()` fallback would follow redirects and drop the pinned CA, the dial
/// override and the proxy, so a build failure is surfaced instead.
fn finish_backend_client(
    built: Result<reqwest::Client, reqwest::Error>,
) -> Result<reqwest::Client, ResolveError> {
    built.map_err(|e| ResolveError {
        reason: crate::service_resolver::REASON_RESOLVE_FAILED,
        message: format!("building backend client: {e}"),
    })
}

// ---------------------------------------------------------------------------
// Request proxying
// ---------------------------------------------------------------------------

/// Percent-encode a `UserInfo.extra` key for use in an `X-Remote-Extra-<key>` header name.
///
/// Mirrors client-go's `transport.headerKeyEscape` (`round_trippers.go`) byte-for-byte: HTTP
/// header field names may only contain RFC 7230 `tchar` bytes, which excludes `/` — and a
/// real extra key like `authentication.kubernetes.io/credential-id` (see `auth.rs`'s SA-JWT
/// `extra` doc) contains exactly that. Building `HeaderName::from_str` with the raw key
/// present would fail outright, silently dropping the extra field from every proxied
/// request. Percent-encoding every byte outside RFC 3986's "unreserved" set keeps this
/// decodable by any backend that unescapes header names the same way — every real
/// aggregated backend does, via `k8s.io/apiserver`'s own request-header authenticator.
fn header_key_escape(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for b in key.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Build the `X-Remote-User`/`-Group`/`-Extra-*` front-proxy identity assertion for `user`, the
/// caller's ALREADY-resolved identity (x509 client cert, static token file, or SA JWT — this
/// doesn't care which). Mirrors client-go's own `transport.NewAuthProxyRoundTripper`, which real
/// kube-apiserver's aggregator uses for this identical purpose. `.ok()` on each conversion below
/// skips a value that isn't valid header content (e.g. a username with a raw control byte)
/// rather than dropping the whole request — a "best-effort, never fatal" posture.
///
/// Shared by `proxy_backend_headers` (resource proxy) and `discovery_request_headers` (backend
/// discovery fetch) — both assert the identical identity; only the negotiation headers around it
/// differ (the resource proxy forwards the caller's own Accept/Content-Type, while the discovery
/// fetch always asks for `application/json` regardless of what the caller's own request asked
/// for, since it's fetching the backend's raw `APIResourceList`, not an aggregated-discovery
/// document).
fn identity_assertion_headers(
    user: &UserInfo,
) -> Vec<(axum::http::HeaderName, axum::http::HeaderValue)> {
    let mut out = Vec::new();
    if let Ok(value) = axum::http::HeaderValue::from_str(&user.username) {
        out.push((axum::http::HeaderName::from_static("x-remote-user"), value));
    }
    for group in &user.groups {
        if let Ok(value) = axum::http::HeaderValue::from_str(group) {
            out.push((axum::http::HeaderName::from_static("x-remote-group"), value));
        }
    }
    for (key, values) in &user.extra {
        let Ok(header_name) =
            axum::http::HeaderName::try_from(format!("x-remote-extra-{}", header_key_escape(key)))
        else {
            continue;
        };
        for value in values {
            if let Ok(value) = axum::http::HeaderValue::from_str(value) {
                out.push((header_name.clone(), value));
            }
        }
    }
    out
}

/// Headers `proxy_to_backend` attaches to the outbound backend request. Split out as a pure
/// function (mirrors `discovery_request_headers` below) so a regression test can assert the
/// front-proxy headers are exactly right without a live network call.
///
/// Never includes the caller's own `Authorization` header (see module doc for why) — only
/// `Accept`/`Content-Type` negotiation headers plus the identity assertion
/// (`X-Remote-User`/`-Group`/`-Extra-*`) built from `user`, the caller's ALREADY-resolved
/// identity.
fn proxy_backend_headers(
    headers: &HeaderMap,
    user: &UserInfo,
) -> Vec<(axum::http::HeaderName, axum::http::HeaderValue)> {
    let mut out = Vec::new();
    for name in [axum::http::header::ACCEPT, axum::http::header::CONTENT_TYPE] {
        if let Some(value) = headers.get(&name) {
            out.push((name, value.clone()));
        }
    }
    out.extend(identity_assertion_headers(user));
    out
}

/// Proxy one request to the `APIService`'s backend and return its response verbatim.
///
/// Connection failures (backend not yet reachable, DNS/TLS errors) map to 503 Service
/// Unavailable — never 502 — because the aggregator conformance test's readiness poll
/// (`aggregator.go`) only tolerates 403 and 503 while waiting for the backend to come up;
/// any other status aborts the poll immediately as a fatal error.
#[allow(clippy::too_many_arguments)]
pub async fn proxy_to_backend<S: Store>(
    state: &AppState<S>,
    apiservice: &serde_json::Value,
    group: &str,
    version: &str,
    tail: &str,
    query: Option<&str>,
    method: axum::http::Method,
    headers: &HeaderMap,
    body: Bytes,
    user: &UserInfo,
) -> Response {
    let base = match backend_base_url(apiservice) {
        Ok(Some(base)) => base,
        Ok(None) => {
            return Status::service_unavailable(format!(
                "apiservice \"{version}.{group}\" has no backing service"
            ))
            .into_response();
        }
        Err(e) => {
            return Status::internal_actionable(format!(
                "apiservice \"{version}.{group}\" has an invalid spec.service: {e}"
            ))
            .into_response();
        }
    };

    if !tail_stays_under_prefix(tail) {
        return Status::bad_request(format!(
            "invalid path \"{tail}\": dot segments and backslashes are not allowed"
        ))
        .into_response();
    }

    let url = outbound_url(&base, group, version, tail, query);

    let client = match build_backend_client(state, apiservice).await {
        Ok(c) => c,
        Err(e) => {
            return Status::service_unavailable(format!(
                "apiservice \"{version}.{group}\" backend: {e}"
            ))
            .into_response();
        }
    };
    let reqwest_method =
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);

    let mut outbound = client.request(reqwest_method, &url).body(body);
    for (name, value) in proxy_backend_headers(headers, user) {
        outbound = outbound.header(name, value);
    }

    match outbound.send().await {
        Ok(resp) => {
            let status = resp.status();
            let upstream_headers = resp.headers().clone();
            let response_body = Body::from_stream(resp.bytes_stream());
            super::proxy::proxied_response(status, &upstream_headers, response_body)
                .unwrap_or_else(IntoResponse::into_response)
        }
        Err(e) => Status::service_unavailable(format!("error trying to reach service: {e}"))
            .into_response(),
    }
}

/// Axum middleware: for any `/apis/{group}/{version}/*` request whose group+version matches
/// a registered `APIService` with a live backend, proxy it there instead of routing normally.
///
/// Runs as a layer inside `build_router`, so it sits *after* `AuthLayer` (authentication and
/// u7s's own RBAC check already happened) and *before* axum's route matching — the same
/// ordering every other route gets, just intercepted one step earlier so a single check
/// covers every verb and subpath uniformly (collection, named resource, status subresource,
/// ...) without touching the generic CR/built-in handlers at all. Running after `AuthLayer`
/// is also why this can read the caller's already-resolved `UserInfo` straight out of the
/// request extensions below — `AuthLayer` inserts it right before calling into this layer's
/// stack, for exactly this kind of downstream consumer (see auth.rs's `AuthService::call`).
///
/// Built-in and CRD-backed groups are unaffected: u7s never creates an `APIService` object
/// for them, so the lookup below simply misses and the request falls through to `next`.
pub async fn proxy_middleware<S: Store>(
    State(state): State<AppState<S>>,
    req: axum::http::Request<Body>,
    next: Next,
) -> Response {
    // Defensive fallback to anonymous (mirrors auth.rs's own no-credential fallback):
    // AuthLayer always inserts UserInfo before reaching this layer in production, but a
    // test that exercises build_router() directly (bypassing AuthLayer) must not panic.
    let user = req
        .extensions()
        .get::<UserInfo>()
        .cloned()
        .unwrap_or_else(|| UserInfo {
            username: "system:anonymous".to_owned(),
            uid: String::new(),
            groups: vec!["system:unauthenticated".to_owned()],
            extra: Default::default(),
        });

    let path = req.uri().path().to_owned();
    let Some((group, version, tail)) = parse_apis_path(&path) else {
        return next.run(req).await;
    };
    let group = group.to_owned();
    let version = version.to_owned();
    let tail = tail.to_owned();

    let Some(apiservice) = find_apiservice(&state, &group, &version).await else {
        return next.run(req).await;
    };
    match backend_base_url(&apiservice) {
        Ok(Some(_)) => {} // has a real backend -- proceed to proxy below
        Ok(None) => {
            // No spec.service (a "local" APIService u7s never creates itself) -- nothing to
            // proxy to; let CRD/built-in routing handle it as if this object didn't exist.
            return next.run(req).await;
        }
        Err(e) => {
            // spec.service is present but invalid (e.g. a crafted namespace/name breaking
            // out of the URL authority) -- reject outright, before reading the request body
            // or ever attempting to build/dial a URL from it.
            return Status::internal_actionable(format!(
                "apiservice \"{version}.{group}\" has an invalid spec.service: {e}"
            ))
            .into_response();
        }
    }

    let query = req.uri().query().map(str::to_owned);
    let method = req.method().clone();
    let headers = req.headers().clone();
    let body = match axum::body::to_bytes(req.into_body(), crate::MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            if std::error::Error::source(&e)
                .is_some_and(|s| s.is::<http_body_util::LengthLimitError>())
            {
                return crate::body_budget::too_large(crate::MAX_BODY_BYTES);
            }
            return Status::bad_request(format!("failed to read request body: {e}"))
                .into_response();
        }
    };

    proxy_to_backend(
        &state,
        &apiservice,
        &group,
        &version,
        &tail,
        query.as_deref(),
        method,
        &headers,
        body,
        &user,
    )
    .await
}

// ---------------------------------------------------------------------------
// Discovery integration
// ---------------------------------------------------------------------------

/// Fetch the backend's own `/apis/{group}/{version}` discovery document (its `APIResourceList`).
///
/// Used to populate the aggregated-discovery resource list for an `APIService`-backed group,
/// exactly like the classic `/apis/{group}/{version}` route would if it were reached — the
/// backend is the only source of truth for what resources it actually serves.
///
/// `user` is the caller's ALREADY-resolved identity, asserted via the same
/// `X-Remote-User`/`-Group`/`-Extra-*` front-proxy headers the resource-proxy path
/// (`proxy_to_backend`) uses — NOT the caller's raw `Authorization` header, which this fetch
/// never forwards. Before this, the caller's raw bearer token was forwarded unchanged and the
/// backend had to re-derive identity itself via its delegated-TokenReview fallback
/// authenticator, which only recognizes bearer tokens: a cert-only caller (e.g. kubectl/KCM,
/// which authenticate to u7s via mTLS only and send no `Authorization` header at all) got no
/// identity forwarded here whatsoever, the backend 401'd the discovery fetch, and this function
/// silently treated that as "no resources" — making the group invisible to dynamic-client
/// discovery even though the resource proxy itself worked fine for that same caller. Front-proxy
/// headers work uniformly regardless of how the caller authenticated to u7s.
pub async fn discovery_resources_for_apiservice<S: Store>(
    state: &AppState<S>,
    apiservice: &serde_json::Value,
    user: &UserInfo,
) -> BackendDiscovery {
    let Some(spec) = apiservice.get("spec") else {
        return BackendDiscovery::Local;
    };
    let (Some(group), Some(version)) = (
        spec.get("group").and_then(|g| g.as_str()),
        spec.get("version").and_then(|v| v.as_str()),
    ) else {
        return BackendDiscovery::Local;
    };
    // kube-aggregator fetches only APIServices with a spec.service; an invalid one is a
    // failed fetch (the resource proxy path surfaces the rejection explicitly).
    let base = match backend_base_url(apiservice) {
        Ok(Some(base)) => base,
        Ok(None) => return BackendDiscovery::Local,
        Err(_) => return BackendDiscovery::Failed,
    };
    let Ok(client) = build_backend_client(state, apiservice).await else {
        return BackendDiscovery::Failed;
    };
    let url = format!("{base}/apis/{group}/{version}");
    let mut req = client.get(&url);
    for (name, value) in discovery_request_headers(user) {
        req = req.header(name, value);
    }
    let Ok(resp) = req.send().await else {
        return BackendDiscovery::Failed;
    };
    if !resp.status().is_success() {
        return BackendDiscovery::Failed;
    }
    let Ok(bytes) = resp.bytes().await else {
        return BackendDiscovery::Failed;
    };
    match serde_json::from_slice(&bytes) {
        Ok(doc) => BackendDiscovery::Fetched(doc),
        Err(_) => BackendDiscovery::Failed,
    }
}

/// Outcome of the backend discovery fetch. `Local` (no `spec.service`) is not a failure:
/// upstream never fetches those and serves them from the local registry.
pub enum BackendDiscovery {
    Local,
    Fetched(serde_json::Value),
    Failed,
}

/// Headers attached to the backend discovery fetch. Split out as a pure function so a
/// regression test can assert the front-proxy identity assertion is exactly right without a
/// live network call -- see `discovery_resources_for_apiservice`'s doc for why asserting it
/// matters.
fn discovery_request_headers(
    user: &UserInfo,
) -> Vec<(axum::http::HeaderName, axum::http::HeaderValue)> {
    let mut headers = vec![(
        axum::http::header::ACCEPT,
        axum::http::HeaderValue::from_static("application/json"),
    )];
    headers.extend(identity_assertion_headers(user));
    headers
}

/// Accumulate one `APIService`'s `spec.group`/`spec.version` (plus priority fields) into
/// `by_group`. Shared by both branches of `list_apiservice_groups` (cache warm or cold) so the
/// two data sources — the cached objects and a fresh store list — are folded identically.
fn accumulate_apiservice_group_version(
    by_group: &mut std::collections::HashMap<String, Vec<(String, i64, i64)>>,
    svc: &serde_json::Value,
) {
    let (Some(group), Some(version)) = (
        svc["spec"]["group"].as_str().map(str::to_owned),
        svc["spec"]["version"].as_str().map(str::to_owned),
    ) else {
        return;
    };
    let group_priority_min = svc["spec"]["groupPriorityMinimum"].as_i64().unwrap_or(0);
    let version_priority = svc["spec"]["versionPriority"].as_i64().unwrap_or(0);
    by_group
        .entry(group)
        .or_default()
        .push((version, group_priority_min, version_priority));
}

/// List every distinct `spec.group` among registered `APIService` objects, with the
/// preferred version (highest `versionPriority`, ties broken by `groupPriorityMinimum`
/// then name) and the full set of served versions — mirroring how `/apis` (APIGroupList)
/// reports a CRD group's versions today.
///
/// Reads `AppState::apiservice_cache` when warm (see `find_apiservice`'s doc for why this
/// matters: this runs on every plain `GET /apis`), falling back to a store list only when the
/// cache is cold.
pub async fn list_apiservice_groups<S: Store>(
    state: &AppState<S>,
) -> Vec<(String, String, Vec<String>)> {
    let cached = {
        let guard = state.apiservice_cache.apiservices.read().unwrap();
        guard.as_ref().cloned()
    };

    let mut by_group: std::collections::HashMap<String, Vec<(String, i64, i64)>> =
        std::collections::HashMap::new();
    match cached {
        Some(map) => {
            for svc in map.values() {
                accumulate_apiservice_group_version(&mut by_group, svc);
            }
        }
        None => {
            let prefix = group_list_prefix(APISERVICE_GROUP, APISERVICE_PLURAL, None);
            let Ok(resp) = state.store.list(&prefix, ListOptions::default()).await else {
                return Vec::new();
            };
            for item in &resp.items {
                if let Ok(svc) = serde_json::from_slice::<serde_json::Value>(&item.value) {
                    accumulate_apiservice_group_version(&mut by_group, &svc);
                }
            }
        }
    }

    by_group
        .into_iter()
        .map(|(group, mut versions)| {
            versions.sort_by(|a, b| b.2.cmp(&a.2).then(b.1.cmp(&a.1)).then(a.0.cmp(&b.0)));
            let preferred = versions[0].0.clone();
            let served = versions.into_iter().map(|(v, _, _)| v).collect();
            (group, preferred, served)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Availability controller
// ---------------------------------------------------------------------------

/// Health-check every registered `APIService`'s backend and set
/// `status.conditions[type=Available]` accordingly.
///
/// Spawned once at startup on a fixed interval (see `main.rs`). This is a coarse safety
/// net that catches a backend going down (or coming back up) *after* its first check —
/// see `ensure_availability_checked` for the deterministic first-check path that the
/// conformance test's tight timing actually depends on. Best-effort: store errors and
/// unreachable backends are logged and left for the next sweep, never propagated.
pub async fn reconcile_apiservice_availability<S: Store>(state: &AppState<S>) {
    let prefix = group_list_prefix(APISERVICE_GROUP, APISERVICE_PLURAL, None);
    let Ok(resp) = state.store.list(&prefix, ListOptions::default()).await else {
        return;
    };

    for item in &resp.items {
        let Ok(apiservice) = serde_json::from_slice::<serde_json::Value>(&item.value) else {
            continue;
        };
        check_and_persist_availability(state, &item.key, item.revision, &apiservice).await;
    }
}

/// Run one health check against `apiservice`'s backend and persist the resulting
/// `Available` condition with optimistic concurrency, keyed off the revision the caller
/// already read. No-op when there is no backend to check, or the outcome is unchanged
/// from what is already stored (avoids churning `resourceVersion` on every sweep).
async fn check_and_persist_availability<S: Store>(
    state: &AppState<S>,
    key: &str,
    revision: u64,
    apiservice: &serde_json::Value,
) {
    if !matches!(backend_base_url(apiservice), Ok(Some(_))) {
        return; // local APIService, or an invalid spec.service -- nothing safe to health-check
    }

    let (status_str, reason, message) = match health_check_backend(state, apiservice).await {
        Ok(()) => ("True", "Passed", "all checks passed".to_owned()),
        Err((reason, message)) => ("False", reason, message),
    };

    let mut updated = apiservice.clone();
    let now = crate::util::utc_now_rfc3339();
    if !upsert_available_condition(&mut updated, status_str, reason, &message, &now) {
        return; // unchanged -- skip the write so resourceVersion doesn't churn
    }
    if let Err(e) = state
        .store
        .put(key, bytes::Bytes::from(updated.to_string()), Some(revision))
        .await
    {
        tracing::debug!("apiservice availability: put {key} failed: {e}");
    }
}

/// Block a `.../apiservices/{name}/status` read on one health check when the object has
/// never been checked yet, instead of relying solely on the periodic sweep above.
///
/// The aggregator conformance test reads status milliseconds after its own readiness poll
/// succeeds (`aggregator.go:762` then `:524`, ~70ms apart in practice) — far tighter than
/// any reasonable periodic interval can reliably win. A `status.conditions[0]` index into
/// an empty slice panics the test outright (not a soft assertion failure), so "eventually
/// consistent" is not good enough for the *first* check specifically; every later
/// read/refresh is covered by the periodic sweep, which is fine to lag.
pub async fn ensure_availability_checked<S: Store>(state: &AppState<S>, name: &str) {
    let key = crate::keys::group_object_key(APISERVICE_GROUP, APISERVICE_PLURAL, None, name);
    let Ok(Some(stored)) = state.store.get(&key).await else {
        return;
    };
    let Ok(apiservice) = serde_json::from_slice::<serde_json::Value>(&stored.value) else {
        return;
    };
    let already_checked = apiservice["status"]["conditions"]
        .as_array()
        .is_some_and(|conditions| conditions.iter().any(|c| c["type"] == "Available"));
    if already_checked {
        return;
    }
    check_and_persist_availability(state, &key, stored.revision, &apiservice).await;
}

/// GET the backend's own discovery endpoint; any HTTP response at all (regardless of status
/// code) counts as reachable — this only asks "is something speaking HTTPS back there", the
/// same low bar real kube-apiserver's `AvailableConditionController` uses.
async fn health_check_backend<S: Store>(
    state: &AppState<S>,
    apiservice: &serde_json::Value,
) -> Result<(), (&'static str, String)> {
    let fail = |m: &str| (REASON_FAILED_DISCOVERY_CHECK, m.to_owned());
    let spec = apiservice
        .get("spec")
        .ok_or_else(|| fail("apiservice has no spec"))?;
    let group = spec
        .get("group")
        .and_then(|v| v.as_str())
        .ok_or_else(|| fail("spec.group missing"))?;
    let version = spec
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or_else(|| fail("spec.version missing"))?;
    let base = match backend_base_url(apiservice) {
        Ok(Some(base)) => base,
        Ok(None) => return Err(fail("spec.service missing")),
        Err(e) => return Err(fail(&format!("invalid spec.service: {e}"))),
    };
    let client = build_backend_client(state, apiservice).await.map_err(|e| {
        let reason = match e.reason {
            crate::service_resolver::REASON_RESOLVE_FAILED => REASON_FAILED_DISCOVERY_CHECK,
            r => r,
        };
        (reason, e.message)
    })?;
    let url = format!("{base}/apis/{group}/{version}");
    client.get(&url).send().await.map(|_| ()).map_err(|e| {
        (
            REASON_FAILED_DISCOVERY_CHECK,
            format!("failing or missing response from {url}: {e}"),
        )
    })
}

/// Merge the `Available` condition into `status.conditions`, keeping it at index 0.
///
/// The aggregator conformance test asserts `status.conditions[0].message == "all checks
/// passed"` — later steps in the same test only ever *append* further conditions (via
/// `append(existing, newCondition)`), so keeping `Available` first here is what keeps it
/// first for the rest of the test.
///
/// Returns `false` (and leaves `apiservice` unmodified in substance) when the condition
/// already matches, so callers can skip the store write entirely — writing on every sweep
/// would churn `resourceVersion` and could race the test's own status updates later on.
fn upsert_available_condition(
    apiservice: &mut serde_json::Value,
    status_str: &str,
    reason: &str,
    message: &str,
    now: &str,
) -> bool {
    let mut conditions: Vec<Condition> = apiservice
        .get("status")
        .and_then(|s| s.get("conditions"))
        .and_then(|c| Vec::deserialize(c).ok())
        .unwrap_or_default();

    if let Some(existing) = conditions.iter_mut().find(|c| c.type_ == "Available") {
        let status_changed = existing.status != status_str;
        if !status_changed && existing.message.as_deref() == Some(message) {
            return false;
        }
        existing.status = status_str.to_owned();
        existing.reason = Some(reason.to_owned());
        existing.message = Some(message.to_owned());
        if status_changed {
            existing.last_transition_time = Some(now.to_owned());
        }
    } else {
        conditions.insert(
            0,
            Condition {
                type_: "Available".to_owned(),
                status: status_str.to_owned(),
                reason: Some(reason.to_owned()),
                message: Some(message.to_owned()),
                last_transition_time: Some(now.to_owned()),
                observed_generation: None,
            },
        );
    }

    // A non-object `status` can no longer reach the store on either CREATE or UPDATE of the
    // main APIService resource (see
    // `every_create_or_update_operation_webhook_call_clears_status_after_webhook`,
    // resource.rs) or via the `/status` subresource (APIService is registered in
    // `status_dispatch`, whose typed decode rejects a non-object shape outright) — so this
    // no longer needs to defensively coerce `status` back to an object before indexing it.
    apiservice["status"]["conditions"] =
        serde_json::to_value(&conditions).expect("Condition has no non-serializable fields");
    true
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use u7s_store::SqliteStore;

    use crate::handlers::test_support::make_state;

    // ---- parse_apis_path ---------------------------------------------------

    /// The exact shape the aggregator conformance test polls
    /// (`/apis/wardle.example.com/v1alpha1/namespaces/default/flunders`) must resolve to a
    /// group/version/tail split — if this regresses, the proxy never even attempts to look
    /// up the APIService and every aggregated request 404s from the CR fallback instead.
    #[test]
    fn parse_apis_path_splits_group_version_and_resource_tail() {
        let parsed =
            parse_apis_path("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders");
        assert_eq!(
            parsed,
            Some((
                "wardle.example.com",
                "v1alpha1",
                "namespaces/default/flunders"
            )),
            "must split into (group, version, tail) so the proxy can rebuild the backend path"
        );
    }

    /// Bare `/apis/{group}/{version}` (no resource) must still parse with an empty tail —
    /// this is the discovery request the dynamic client's GVR resolution depends on, and it
    /// must be proxied to the backend too, not treated as "no match".
    #[test]
    fn parse_apis_path_bare_group_version_has_empty_tail() {
        assert_eq!(
            parse_apis_path("/apis/wardle.example.com/v1alpha1"),
            Some(("wardle.example.com", "v1alpha1", ""))
        );
    }

    /// `/apis/{group}` (no version) must NOT match — group-only discovery spans every
    /// version of the group, potentially backed by different services, and must be
    /// synthesized by `list_apiservice_groups` rather than proxied to a single backend.
    #[test]
    fn parse_apis_path_group_only_does_not_match() {
        assert_eq!(parse_apis_path("/apis/wardle.example.com"), None);
    }

    /// `/apis` and `/apis/` (the group list) must not match — a false positive here would
    /// make every APIGroupList request try an APIService lookup keyed on a garbage name.
    #[test]
    fn parse_apis_path_bare_apis_does_not_match() {
        assert_eq!(parse_apis_path("/apis"), None);
        assert_eq!(parse_apis_path("/apis/"), None);
    }

    /// Non-`/apis` paths (e.g. the core `/api/v1/...` group) must never match — only
    /// `/apis/` prefixed paths use APIService-based aggregation in Kubernetes.
    #[test]
    fn parse_apis_path_core_group_does_not_match() {
        assert_eq!(parse_apis_path("/api/v1/namespaces/default/pods"), None);
    }

    // ---- backend_base_url ---------------------------------------------------

    /// spec.service must resolve to the Service's DNS name (not a raw pod/cluster IP) at the
    /// SERVICE port — matching admission.rs's proven webhook-service resolution: kube-proxy
    /// inside the VM NATs ClusterIP:svcPort -> PodIP:targetPort, and the sample-apiserver's
    /// self-signed cert is only valid for the DNS name, not any IP (see aggregator e2e
    /// `certs.go`), so connecting by IP would fail TLS hostname verification.
    #[test]
    fn backend_base_url_uses_service_dns_name_and_port() {
        let apiservice = serde_json::json!({
            "spec": { "service": { "namespace": "agg-1", "name": "sample-api", "port": 7443 } }
        });
        assert_eq!(
            backend_base_url(&apiservice),
            Ok(Some("https://sample-api.agg-1.svc:7443".to_string()))
        );
    }

    /// ServiceReference.Port defaults to 443 per the Kubernetes API when omitted.
    #[test]
    fn backend_base_url_defaults_port_to_443() {
        let apiservice = serde_json::json!({
            "spec": { "service": { "namespace": "ns", "name": "svc" } }
        });
        assert_eq!(
            backend_base_url(&apiservice),
            Ok(Some("https://svc.ns.svc:443".to_string()))
        );
    }

    /// A "local" APIService (spec.service absent) must resolve to None so the caller falls
    /// back to CRD/built-in routing instead of trying (and failing) to proxy anywhere —
    /// u7s never creates these itself, but must not break routing if one exists by hand.
    #[test]
    fn backend_base_url_returns_none_for_local_apiservice() {
        let apiservice = serde_json::json!({ "spec": { "group": "x", "version": "v1" } });
        assert_eq!(backend_base_url(&apiservice), Ok(None));
    }

    /// Regression test (security): a crafted `spec.service.namespace` containing `/` must be
    /// rejected, not silently built into a URL. `format!("https://{name}.{namespace}.svc:{port}")`
    /// has no escaping — a namespace of `"ns/evil.example.com"` would build
    /// `https://svc.ns/evil.example.com.svc:443`, breaking `evil.example.com` out of the
    /// intended host and redirecting the connection (and the caller's identity, asserted via
    /// the X-Remote-User/-Group headers `proxy_to_backend` sends) to an attacker-controlled
    /// destination. Revert the `validate_name` calls in `backend_base_url` and this fails again.
    #[test]
    fn backend_base_url_rejects_namespace_containing_slash() {
        let apiservice = serde_json::json!({
            "spec": { "service": { "namespace": "ns/evil.example.com", "name": "svc", "port": 443 } }
        });
        let result = backend_base_url(&apiservice);
        assert!(
            result.is_err(),
            "a namespace containing '/' must be rejected, not built into a URL: got {result:?}"
        );
    }

    /// Same attack surface via `spec.service.name` instead of `namespace`.
    #[test]
    fn backend_base_url_rejects_name_containing_slash() {
        let apiservice = serde_json::json!({
            "spec": { "service": { "namespace": "ns", "name": "svc/evil.example.com", "port": 443 } }
        });
        let result = backend_base_url(&apiservice);
        assert!(
            result.is_err(),
            "a service name containing '/' must be rejected, not built into a URL: got {result:?}"
        );
    }

    /// `..` is the other traversal/authority-escape vector `validate_name` rejects; confirm
    /// `backend_base_url` inherits that check rather than only checking for `/`.
    #[test]
    fn backend_base_url_rejects_namespace_containing_dot_dot() {
        let apiservice = serde_json::json!({
            "spec": { "service": { "namespace": "..", "name": "svc", "port": 443 } }
        });
        assert!(backend_base_url(&apiservice).is_err());
    }

    /// Round-trip regression for the `ApiServiceSpec`/`ApiServiceServiceRef` typed views: each
    /// of `name`/`namespace`/`port` must land in the SAME position of the resulting URL it came
    /// from in `spec.service`. This is the exact backend-routing decision every proxied request
    /// depends on — if the typed struct's field ever silently swaps or drops one of these (e.g.
    /// a field renamed without updating its wire name), a proxied request would be routed to
    /// the wrong Service (or none at all) instead of failing loudly, which in a real aggregated
    /// deployment risks sending a caller's request/credentials to an unintended backend.
    #[test]
    fn backend_base_url_round_trips_service_reference_fields() {
        let apiservice = serde_json::json!({
            "spec": { "service": { "name": "wardle-api", "namespace": "wardle-ns", "port": 8443 } }
        });
        assert_eq!(
            backend_base_url(&apiservice),
            Ok(Some("https://wardle-api.wardle-ns.svc:8443".to_string())),
            "name/namespace/port must decode into the identical positions in the backend URL"
        );
    }

    /// Regression test for the aggregation layer's actual protobuf ingestion path (codegen
    /// migration of `apiregistration_gen_adapter.rs`): client-go's aggregator
    /// clientset creates `APIService` objects via native protobuf (see
    /// `apiregistration_gen_adapter::decode_apiservice_proto_gen`'s own doc), and the resulting
    /// JSON is exactly what `reconcile_apiservice_availability`/`backend_base_url` read back out
    /// of the store on every sweep. No prior test exercised that full path end to end — every
    /// other `backend_base_url` test above starts from hand-typed JSON, never from
    /// `decode_apiservice_proto_gen`'s real output. If the codegen-generated decoder ever
    /// renamed or dropped `spec.service.namespace`/`name`/`port`, `backend_base_url` would
    /// silently resolve to `None` (routing to nowhere) instead of the real backend.
    #[test]
    fn decode_apiservice_proto_gen_output_is_readable_by_backend_base_url() {
        use prost::Message;
        use u7s_proto_generated::k8s::io::kube_aggregator::pkg::apis::apiregistration::v1 as apiregistration_v1;

        let svc = apiregistration_v1::ApiService {
            spec: Some(apiregistration_v1::ApiServiceSpec {
                service: Some(apiregistration_v1::ServiceReference {
                    namespace: Some("wardle".to_string()),
                    name: Some("sample-api".to_string()),
                    port: Some(7443),
                }),
                group: Some("wardle.example.com".to_string()),
                version: Some("v1alpha1".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut buf = Vec::new();
        svc.encode(&mut buf).expect("prost encode must succeed");

        let decoded = crate::apiregistration_gen_adapter::decode_apiservice_proto_gen(&buf)
            .expect("protobuf-encoded APIService must decode");

        assert_eq!(
            backend_base_url(&decoded),
            Ok(Some("https://sample-api.wardle.svc:7443".to_string())),
            "backend_base_url must be able to read spec.service straight out of \
             decode_apiservice_proto_gen's JSON output — a field-name mismatch here would \
             silently break health checks and proxy routing for every protobuf-registered \
             APIService"
        );
    }

    // ---- discovery_request_headers ---------------------------------------------------

    /// The core regression this bead fixes: before this fix, `discovery_request_headers`
    /// forwarded the caller's raw `Authorization` header unchanged and asserted no identity at
    /// all, so a cert-only caller (kubectl/KCM authenticate to u7s via mTLS only and send no
    /// `Authorization` header) had no identity forwarded whatsoever — the backend 401'd the
    /// discovery fetch and the APIService-backed group silently vanished from `/apis` discovery,
    /// even though the resource proxy itself worked fine for that same caller (confirmed live
    /// against a real sample-apiserver: the aggregator conformance test's dynamic-client GVR
    /// lookup failed with "could not find group version resource for dynamic client and
    /// wardle/flunders"). Must assert the caller's ALREADY-resolved identity via
    /// X-Remote-User/-Group instead, exactly like the resource-proxy path's
    /// `proxy_backend_headers`, and must NEVER forward a raw Authorization header. Revert to
    /// forwarding Authorization and this test fails both assertions.
    #[test]
    fn discovery_request_headers_asserts_identity_and_never_forwards_authorization() {
        let user = UserInfo {
            username: "alice".to_owned(),
            uid: String::new(),
            groups: vec!["system:masters".to_owned()],
            extra: Default::default(),
        };

        let headers = discovery_request_headers(&user);

        assert!(
            !headers
                .iter()
                .any(|(name, _)| *name == axum::http::header::AUTHORIZATION),
            "must never forward a raw Authorization header to the backend's discovery \
             endpoint — identity travels via X-Remote-User/-Group instead"
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "x-remote-user" && value == "alice"),
            "must assert the caller's username via X-Remote-User; got: {headers:?}"
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "x-remote-group" && value == "system:masters"),
            "must assert the caller's groups via X-Remote-Group; got: {headers:?}"
        );
        assert!(
            headers
                .iter()
                .any(|(name, value)| *name == axum::http::header::ACCEPT
                    && value == "application/json"),
            "must still request application/json from the backend's raw discovery endpoint"
        );
    }

    /// Anonymous identity (no credential at all) must still be asserted via the same X-Remote-*
    /// mechanism, not omitted — mirrors `proxy_backend_headers_asserts_anonymous_identity_when_unauthenticated`.
    #[test]
    fn discovery_request_headers_asserts_anonymous_identity_when_unauthenticated() {
        let user = UserInfo {
            username: "system:anonymous".to_owned(),
            uid: String::new(),
            groups: vec!["system:unauthenticated".to_owned()],
            extra: Default::default(),
        };

        let headers = discovery_request_headers(&user);

        assert!(headers
            .iter()
            .any(|(name, value)| name == "x-remote-user" && value == "system:anonymous"));
        assert!(headers
            .iter()
            .any(|(name, value)| name == "x-remote-group" && value == "system:unauthenticated"));
    }

    // ---- header_key_escape ---------------------------------------------------

    /// Alphanumerics and the RFC 3986 "unreserved" punctuation (`-_.~`) must pass through
    /// unescaped — over-escaping a benign key like an SA namespace/name would still be
    /// correct once round-tripped, but would make every X-Remote-Extra-* header needlessly
    /// unreadable in a raw capture, unlike client-go's own `headerKeyEscape` this mirrors.
    #[test]
    fn header_key_escape_passes_through_unreserved_bytes() {
        assert_eq!(header_key_escape("pod-name_v1.2~x"), "pod-name_v1.2~x");
    }

    /// Regression test: a real extra key from `auth.rs`'s SA-JWT `extra` map —
    /// `authentication.kubernetes.io/credential-id` — contains `/`, which is not a legal
    /// HTTP header-name byte at all. Without escaping, building the `X-Remote-Extra-<key>`
    /// header name from this key verbatim would fail outright (invalid `HeaderName`),
    /// silently dropping the credential-id extra field from every proxied request instead
    /// of asserting it to the backend. `/` must become `%2F`, matching client-go's
    /// `transport.headerKeyEscape` exactly so a real aggregated backend (which unescapes
    /// the same way) decodes the identical key back out.
    #[test]
    fn header_key_escape_percent_encodes_slash_in_credential_id_extra_key() {
        assert_eq!(
            header_key_escape("authentication.kubernetes.io/credential-id"),
            "authentication.kubernetes.io%2Fcredential-id",
            "a '/' in an extra key must be percent-encoded as %2F, or the resulting header \
             name is not constructible at all and the whole extra field silently vanishes"
        );
    }

    // ---- proxy_backend_headers ---------------------------------------------------

    /// The core regression this bead fixes: `proxy_backend_headers` must assert the
    /// caller's ALREADY-resolved identity via X-Remote-User/-Group, and must NEVER forward
    /// the caller's own Authorization header — a cert-only caller (kubectl/KCM authenticate
    /// to u7s via mTLS only) sends no Authorization header at all, so the OLD
    /// forward-Authorization-verbatim design left the backend treating every such request
    /// as `system:anonymous` (confirmed live: `kubectl top nodes` failed with "User
    /// \"system:anonymous\" cannot list resource \"nodes\""). Revert to forwarding
    /// Authorization and this test fails both assertions.
    #[test]
    fn proxy_backend_headers_asserts_identity_and_never_forwards_authorization() {
        let mut inbound = HeaderMap::new();
        inbound.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_static("Bearer caller-own-token"),
        );
        inbound.insert(
            axum::http::header::ACCEPT,
            axum::http::HeaderValue::from_static("application/json"),
        );
        let user = UserInfo {
            username: "admin".to_owned(),
            uid: String::new(),
            groups: vec![
                "system:masters".to_owned(),
                "system:authenticated".to_owned(),
            ],
            extra: Default::default(),
        };

        let out = proxy_backend_headers(&inbound, &user);

        assert!(
            !out.iter()
                .any(|(name, _)| *name == axum::http::header::AUTHORIZATION),
            "must never forward the caller's own Authorization header to the backend — \
             identity travels via X-Remote-User/-Group instead"
        );
        assert!(
            out.iter()
                .any(|(name, value)| name == "x-remote-user" && value == "admin"),
            "must assert the caller's username via X-Remote-User; got: {out:?}"
        );
        for expected_group in ["system:masters", "system:authenticated"] {
            assert!(
                out.iter()
                    .any(|(name, value)| name == "x-remote-group" && value == expected_group),
                "must assert group '{expected_group}' via a repeated X-Remote-Group header; \
                 got: {out:?}"
            );
        }
        assert!(
            out.iter()
                .any(|(name, value)| *name == axum::http::header::ACCEPT
                    && value == "application/json"),
            "must still forward negotiation headers like Accept"
        );
    }

    /// `UserInfo.extra` (e.g. a bound SA token's `authentication.kubernetes.io/credential-id`)
    /// must round-trip into an escaped `X-Remote-Extra-*` header, one header per value.
    #[test]
    fn proxy_backend_headers_asserts_extra_fields_with_escaped_key() {
        let mut extra = std::collections::HashMap::new();
        extra.insert(
            "authentication.kubernetes.io/credential-id".to_owned(),
            vec!["JTI=abc123".to_owned()],
        );
        let user = UserInfo {
            username: "system:serviceaccount:default:my-sa".to_owned(),
            uid: String::new(),
            groups: vec!["system:serviceaccounts".to_owned()],
            extra,
        };

        let out = proxy_backend_headers(&HeaderMap::new(), &user);

        assert!(
            out.iter().any(|(name, value)| name
                == "x-remote-extra-authentication.kubernetes.io%2Fcredential-id"
                && value == "JTI=abc123"),
            "must assert the extra field under its escaped X-Remote-Extra-* header name; \
             got: {out:?}"
        );
    }

    /// No caller credential (anonymous) must still assert `system:anonymous` /
    /// `system:unauthenticated` via the same X-Remote-* mechanism, not omit identity
    /// headers entirely — an aggregated backend with no other authenticator configured
    /// would otherwise have no way to apply its own anonymous-access RBAC consistently.
    #[test]
    fn proxy_backend_headers_asserts_anonymous_identity_when_unauthenticated() {
        let user = UserInfo {
            username: "system:anonymous".to_owned(),
            uid: String::new(),
            groups: vec!["system:unauthenticated".to_owned()],
            extra: Default::default(),
        };

        let out = proxy_backend_headers(&HeaderMap::new(), &user);

        assert!(out
            .iter()
            .any(|(name, value)| name == "x-remote-user" && value == "system:anonymous"));
        assert!(out
            .iter()
            .any(|(name, value)| name == "x-remote-group" && value == "system:unauthenticated"));
    }

    // ---- find_apiservice ---------------------------------------------------

    /// The store key for an APIService named "{version}.{group}" must round-trip through
    /// find_apiservice — this is the exact lookup the readiness poll depends on.
    #[tokio::test]
    async fn find_apiservice_locates_object_by_version_dot_group_name() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "metadata": { "name": "v1alpha1.wardle.example.com" },
            "spec": { "group": "wardle.example.com", "version": "v1alpha1" }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        let found = find_apiservice(&state, "wardle.example.com", "v1alpha1")
            .await
            .expect("must find the seeded APIService");
        assert_eq!(found["spec"]["group"], "wardle.example.com");
    }

    /// No matching APIService must return None (not an error) so the middleware can fall
    /// through to normal routing for every built-in/CRD group, which never has one.
    #[tokio::test]
    async fn find_apiservice_returns_none_when_absent() {
        let state = make_state();
        assert!(find_apiservice(&state, "wardle.example.com", "v1alpha1")
            .await
            .is_none());
    }

    // ---- list_apiservice_groups ---------------------------------------------------

    /// When multiple versions of the same group are registered, the preferred version must
    /// be the one with the highest versionPriority — matching upstream's own tie-breaking so
    /// `kubectl get flunders` (no explicit version) resolves to the version the backend
    /// itself considers current.
    #[tokio::test]
    async fn list_apiservice_groups_prefers_highest_version_priority() {
        let state = make_state();
        for (name, version, priority) in [
            ("v1alpha1.wardle.example.com", "v1alpha1", 100),
            ("v1beta1.wardle.example.com", "v1beta1", 200),
        ] {
            let key =
                crate::keys::group_object_key("apiregistration.k8s.io", "apiservices", None, name);
            let body = serde_json::json!({
                "spec": {
                    "group": "wardle.example.com",
                    "version": version,
                    "versionPriority": priority,
                    "service": { "namespace": "ns", "name": "svc" }
                }
            });
            state
                .store
                .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
                .await
                .expect("seed apiservice");
        }

        let groups = list_apiservice_groups(&state).await;
        assert_eq!(groups.len(), 1, "both objects share one group");
        let (group, preferred, mut served) = groups.into_iter().next().unwrap();
        assert_eq!(group, "wardle.example.com");
        assert_eq!(
            preferred, "v1beta1",
            "v1beta1 has the higher versionPriority (200 > 100) and must be preferred"
        );
        served.sort();
        assert_eq!(served, vec!["v1alpha1".to_string(), "v1beta1".to_string()]);
    }

    // ---- apiservice_cache: eliminates the per-request store round-trip ---------------

    /// A `Store` wrapper that panics on `get`/`list` once armed, delegating to a real
    /// in-memory `SqliteStore` otherwise. Proves `find_apiservice`/`list_apiservice_groups`
    /// answer entirely from `AppState::apiservice_cache` once it is warm -- zero store calls --
    /// which is the whole point of the cache: both functions run on every single
    /// `/apis/{group}/{version}/...` request (via `proxy_middleware`) and every plain `GET
    /// /apis`, respectively, so a store round-trip there was paid by all non-core apiserver
    /// traffic, not just requests that actually hit an aggregated backend.
    struct PanicsOnReadWhenArmedStore {
        inner: Arc<SqliteStore>,
        armed: std::sync::atomic::AtomicBool,
    }

    impl PanicsOnReadWhenArmedStore {
        fn new() -> Self {
            Self {
                inner: Arc::new(SqliteStore::new(":memory:").expect("open in-memory db")),
                armed: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// Arm the panic. Call only after seeding data and warming the cache -- both of
        /// which legitimately go through the store.
        fn arm(&self) {
            self.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl Store for PanicsOnReadWhenArmedStore {
        fn get(
            &self,
            key: impl Into<String> + Send,
        ) -> impl std::future::Future<Output = u7s_store::Result<Option<u7s_store::StoreObject>>> + Send
        {
            let armed = self.armed.load(std::sync::atomic::Ordering::SeqCst);
            let inner = self.inner.clone();
            let key: String = key.into();
            async move {
                assert!(
                    !armed,
                    "find_apiservice called store.get() while the apiservice cache was warm -- \
                     this is exactly the per-request store round-trip the cache exists to \
                     eliminate"
                );
                inner.get(&key).await
            }
        }

        fn list(
            &self,
            prefix: impl Into<String> + Send,
            opts: ListOptions,
        ) -> impl std::future::Future<Output = u7s_store::Result<u7s_store::ListResponse>> + Send
        {
            let armed = self.armed.load(std::sync::atomic::Ordering::SeqCst);
            let inner = self.inner.clone();
            let prefix: String = prefix.into();
            async move {
                assert!(
                    !armed,
                    "list_apiservice_groups called store.list() while the apiservice cache was \
                     warm -- this is exactly the per-request store round-trip the cache exists \
                     to eliminate"
                );
                inner.list(&prefix, opts).await
            }
        }

        fn put(
            &self,
            key: impl Into<String> + Send,
            value: Bytes,
            expected_revision: Option<u64>,
        ) -> impl std::future::Future<Output = u7s_store::Result<u64>> + Send {
            let inner = self.inner.clone();
            let key: String = key.into();
            async move { inner.put(&key, value, expected_revision).await }
        }

        fn delete(
            &self,
            key: impl Into<String> + Send,
            expected_revision: Option<u64>,
        ) -> impl std::future::Future<Output = u7s_store::Result<(u64, Bytes)>> + Send {
            let inner = self.inner.clone();
            let key: String = key.into();
            async move { inner.delete(&key, expected_revision).await }
        }

        fn watch(
            &self,
            _prefix: &str,
            _from_revision: u64,
        ) -> impl std::future::Future<
            Output = u7s_store::Result<
                impl futures_core::Stream<Item = u7s_store::WatchEvent> + Send + 'static,
            >,
        > + Send {
            std::future::ready(Ok(futures_util::stream::empty()))
        }

        fn list_namespace_objects(
            &self,
            namespace: &str,
        ) -> impl std::future::Future<Output = u7s_store::Result<Vec<u7s_store::StoreObject>>> + Send
        {
            let inner = self.inner.clone();
            let ns = namespace.to_string();
            async move { inner.list_namespace_objects(&ns).await }
        }

        fn delete_namespace_resources(
            &self,
            namespace: &str,
        ) -> impl std::future::Future<Output = u7s_store::Result<Vec<String>>> + Send {
            let inner = self.inner.clone();
            let ns = namespace.to_string();
            async move { inner.delete_namespace_resources(&ns).await }
        }

        fn compaction_horizon(&self) -> u64 {
            self.inner.compaction_horizon()
        }

        fn current_revision(&self) -> u64 {
            self.inner.current_revision()
        }

        fn watch_receiver_count(&self) -> usize {
            self.inner.watch_receiver_count()
        }
    }

    /// The common case this bead is about: with zero `APIService` objects ever registered
    /// (true for every u7s cluster that never installs an aggregated API), a request for an
    /// unrelated group (apps, batch, rbac, CRDs, ...) must resolve its "not aggregated" miss
    /// entirely from the (empty) warm cache. Before this cache existed, `find_apiservice` ran
    /// a real store lookup on every single `/apis/{group}/{version}/...` request regardless.
    #[tokio::test]
    async fn find_apiservice_with_none_registered_resolves_miss_without_store_round_trip() {
        let mock = Arc::new(PanicsOnReadWhenArmedStore::new());
        let state = AppState::new(
            mock.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        state.refresh_apiservice_cache().await; // warms to an empty cache -- nothing seeded
        mock.arm();

        assert!(
            find_apiservice(&state, "apps", "v1").await.is_none(),
            "a miss for an unrelated group must resolve from the warm (empty) cache, not a \
             fresh store round-trip"
        );
    }

    /// With an `APIService` registered, both a hit (the aggregated group itself) and a miss
    /// (any other group) must resolve from the warm cache -- proving the cache is consulted
    /// for the actual routing decision, not merely warmed and then bypassed.
    #[tokio::test]
    async fn find_apiservice_reads_warm_cache_for_hit_and_miss() {
        let mock = Arc::new(PanicsOnReadWhenArmedStore::new());
        let state = AppState::new(
            mock.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": { "group": "wardle.example.com", "version": "v1alpha1" }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        state.refresh_apiservice_cache().await;
        mock.arm(); // any further store.get/store.list is the bug this test catches

        let found = find_apiservice(&state, "wardle.example.com", "v1alpha1")
            .await
            .expect("must still find the seeded APIService from the warm cache");
        assert_eq!(found["spec"]["group"], "wardle.example.com");

        assert!(
            find_apiservice(&state, "apps", "v1").await.is_none(),
            "a miss for an unrelated group/version must also resolve from the warm cache"
        );
    }

    /// `list_apiservice_groups` (the extra call `api_group_list_inner` makes on every plain
    /// `GET /apis`) must likewise answer from the warm cache instead of a fresh store list.
    #[tokio::test]
    async fn list_apiservice_groups_reads_warm_cache() {
        let mock = Arc::new(PanicsOnReadWhenArmedStore::new());
        let state = AppState::new(
            mock.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": { "namespace": "ns", "name": "svc" }
            }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        state.refresh_apiservice_cache().await;
        mock.arm();

        let groups = list_apiservice_groups(&state).await;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "wardle.example.com");
    }

    /// Regression test for the write-through invalidation itself: a create followed by a
    /// delete (both via `refresh_apiservice_cache`, exactly as `handlers/resource.rs`'s write
    /// handlers call it) must leave the cache reflecting the delete, not a stale hit -- a
    /// cache that only ever grows would silently keep proxying to a backend the admin removed.
    ///
    /// Asserts on `apiservice_cache`'s own contents directly (not just `find_apiservice`'s
    /// output) -- a `refresh_apiservice_cache` that silently no-ops would leave the cache cold,
    /// and `find_apiservice` transparently falls back to the store when cold, which would mask
    /// a broken refresh behind seemingly-correct behavior.
    #[tokio::test]
    async fn refresh_apiservice_cache_reflects_a_deletion() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": { "group": "wardle.example.com", "version": "v1alpha1" }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");
        state.refresh_apiservice_cache().await;
        {
            let guard = state.apiservice_cache.apiservices.read().unwrap();
            let map = guard.as_ref().expect("cache must be warm after refresh");
            assert_eq!(
                map.len(),
                1,
                "the seeded apiservice must appear in the cache after refresh"
            );
        }

        state.store.delete(&key, None).await.expect("delete");
        state.refresh_apiservice_cache().await;

        let guard = state.apiservice_cache.apiservices.read().unwrap();
        let map = guard
            .as_ref()
            .expect("cache must still be warm after the second refresh");
        assert!(
            map.is_empty(),
            "a deleted APIService must disappear from the cache after refresh, or a request \
             for its group/version would keep proxying to a backend that no longer exists"
        );
    }

    // ---- upsert_available_condition ---------------------------------------------------

    /// A fresh APIService (no status.conditions yet) must get Available inserted as the
    /// FIRST condition — the conformance test reads `status.conditions[0]` specifically.
    #[test]
    fn upsert_available_condition_inserts_as_first_condition() {
        let mut apiservice = serde_json::json!({ "status": {} });
        let changed = upsert_available_condition(
            &mut apiservice,
            "True",
            "Passed",
            "all checks passed",
            "2024-01-01T00:00:00Z",
        );
        assert!(changed);
        let conditions = apiservice["status"]["conditions"].as_array().unwrap();
        assert_eq!(conditions.len(), 1);
        assert_eq!(conditions[0]["type"], "Available");
        assert_eq!(
            conditions[0]["message"], "all checks passed",
            "message must be exactly this string -- aggregator.go asserts on it verbatim"
        );
    }

    /// Re-running the reconcile sweep with the same outcome must report "unchanged" so the
    /// caller skips the store write — writing on every sweep would churn resourceVersion and
    /// could stomp a concurrent status update from elsewhere (e.g. the test's own PATCH).
    #[test]
    fn upsert_available_condition_reports_unchanged_when_nothing_differs() {
        let mut apiservice = serde_json::json!({
            "status": { "conditions": [
                { "type": "Available", "status": "True", "reason": "Passed", "message": "all checks passed", "lastTransitionTime": "2024-01-01T00:00:00Z" }
            ] }
        });
        let changed = upsert_available_condition(
            &mut apiservice,
            "True",
            "Passed",
            "all checks passed",
            "2024-01-02T00:00:00Z",
        );
        assert!(
            !changed,
            "identical status+message must not report a change, or every sweep would write"
        );
        assert_eq!(
            apiservice["status"]["conditions"][0]["lastTransitionTime"], "2024-01-01T00:00:00Z",
            "lastTransitionTime must not move when nothing actually changed"
        );
    }

    /// A later condition (e.g. the test's own "StatusUpdated" appended after Available) must
    /// be preserved by the upsert, not clobbered — only the Available entry is touched.
    #[test]
    fn upsert_available_condition_preserves_other_conditions() {
        let mut apiservice = serde_json::json!({
            "status": { "conditions": [
                { "type": "Available", "status": "False", "reason": "FailedDiscoveryCheck", "message": "not yet", "lastTransitionTime": "2024-01-01T00:00:00Z" },
                { "type": "StatusUpdated", "status": "True", "reason": "E2E", "message": "Set from e2e test" }
            ] }
        });
        upsert_available_condition(
            &mut apiservice,
            "True",
            "Passed",
            "all checks passed",
            "2024-01-02T00:00:00Z",
        );
        let conditions = apiservice["status"]["conditions"].as_array().unwrap();
        assert_eq!(conditions.len(), 2, "must not drop the other condition");
        assert_eq!(conditions[0]["type"], "Available");
        assert_eq!(conditions[0]["message"], "all checks passed");
        assert_eq!(
            conditions[1]["type"], "StatusUpdated",
            "unrelated condition must survive untouched"
        );
    }

    /// A status FLIP (False -> True) on an already-present `Available` condition must UPDATE
    /// that entry in place, not append a second one. `check_and_persist_availability` persists
    /// whatever this function leaves in `status.conditions` as the WHOLE APIService document
    /// (see its `state.store.put`) — the same document `list_apiservice_groups` later reads to
    /// compute `has_apiservice`, the signal `discovery.rs`'s cache-safety invariant depends on.
    /// An always-append bug would grow that document's `conditions` unbounded with duplicate,
    /// conflicting `Available` entries, and a caller polling `status.conditions[0]` (as the
    /// aggregator conformance test does) could observe a stale `False` entry even after the
    /// backend has come up.
    #[test]
    fn upsert_available_condition_replaces_not_appends_on_status_flip() {
        let mut apiservice = serde_json::json!({
            "status": { "conditions": [
                { "type": "Available", "status": "False", "reason": "FailedDiscoveryCheck", "message": "not yet", "lastTransitionTime": "2024-01-01T00:00:00Z" }
            ] }
        });
        let changed = upsert_available_condition(
            &mut apiservice,
            "True",
            "Passed",
            "all checks passed",
            "2024-01-02T00:00:00Z",
        );
        assert!(changed, "a status flip must be reported as a change");
        let conditions = apiservice["status"]["conditions"].as_array().unwrap();
        assert_eq!(
            conditions.len(),
            1,
            "must have exactly one Available condition after the flip, not one per sweep call"
        );
        assert_eq!(conditions[0]["status"], "True");
        assert_eq!(conditions[0]["lastTransitionTime"], "2024-01-02T00:00:00Z");
    }

    // ---- proxy_middleware (integration, via a real Router) ---------------------------

    use axum::{routing::get, Router};
    use tower::ServiceExt as _;

    async fn fallback_404() -> crate::status::StatusError {
        crate::status::Status::route_not_found()
    }

    fn make_router(state: AppState) -> Router {
        Router::new()
            .route("/apis/{group}/{version}/{*rest}", get(fallback_404))
            .fallback(fallback_404)
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                proxy_middleware::<SqliteStore>,
            ))
            .with_state(state)
    }

    /// With no APIService registered for the group, the request must fall through to normal
    /// routing (here, the stub 404) instead of the middleware swallowing it — otherwise every
    /// unregistered `/apis/{group}/{version}/...` request would break.
    #[tokio::test]
    async fn proxy_middleware_passes_through_when_no_apiservice_registered() {
        let state = make_state();
        let router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::NOT_FOUND,
            "must reach the downstream fallback handler, not a middleware-specific response"
        );
    }

    /// Once an APIService is registered, a request must be committed to the aggregation path
    /// even if the backend is unreachable -- and the failure MUST surface as 503, not 502 or
    /// a connection-level panic. The e2e readiness poll (aggregator.go:384-406) only tolerates
    /// 403/503 while waiting for the backend to come up; any other status (including 502)
    /// aborts the poll immediately as a fatal error instead of retrying for the full 60s.
    #[tokio::test]
    async fn proxy_middleware_returns_503_not_502_when_backend_unreachable() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": { "namespace": "agg-1", "name": "sample-api", "port": 7443 }
            }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        let router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "an unreachable aggregated backend must surface as 503 so the e2e readiness poll \
             keeps retrying instead of aborting"
        );
    }

    /// An APIService with no spec.service (a "local"-style object) must NOT hijack the
    /// group — the request must still reach normal routing, since u7s has no aggregation
    /// backend to send it to and CRD/built-in dispatch is the only way it could ever work.
    #[tokio::test]
    async fn proxy_middleware_passes_through_for_local_apiservice_with_no_service() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": { "group": "wardle.example.com", "version": "v1alpha1" }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        let router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders")
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
    }

    /// Regression test (security), end-to-end through the real middleware: a registered
    /// `APIService` with a crafted `spec.service.namespace` containing `/` must be rejected
    /// outright, not proxied. Without the `validate_name` check in `backend_base_url`, this
    /// would build `https://sample-api.agg-1/evil.example.com.svc:443` and attempt to dial
    /// it — asserting the caller's identity via X-Remote-User/-Group (see `proxy_to_backend`)
    /// to a host an attacker fully controls via the crafted namespace. Asserting a distinct
    /// status (not 503, which is what an *unreachable-but-well-formed* backend returns —
    /// see `proxy_middleware_returns_503_not_502_when_backend_unreachable`) proves the
    /// request was rejected before any connection attempt, not merely failed to connect.
    #[tokio::test]
    async fn proxy_middleware_rejects_apiservice_with_crafted_namespace() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": {
                    "namespace": "agg-1/evil.example.com",
                    "name": "sample-api",
                    "port": 7443
                }
            }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        let router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders")
            .header(
                axum::http::header::AUTHORIZATION,
                "Bearer super-secret-token",
            )
            .body(Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_ne!(
            resp.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "must be rejected as a bad configuration, not treated as merely 'unreachable' \
             (503) -- 503 would mean the code tried to dial the malformed host"
        );
        assert!(
            resp.status().is_client_error() || resp.status().is_server_error(),
            "a crafted spec.service.namespace must produce an error response, not a 2xx that \
             would mean the caller's identity was silently asserted to an attacker-controlled \
             destination"
        );
    }

    // ---- reconcile_apiservice_availability (integration) ---------------------------

    /// The reconciler must persist an Available=True condition once it runs, even though the
    /// backend is unreachable in this test -- wait, unreachable backends must be False. This
    /// test instead verifies the *shape* of the write: reconciling an apiservice with no
    /// reachable backend must still produce a well-formed status.conditions entry (Available
    /// = False here), proving the sweep actually persists its result rather than silently
    /// dropping it on any error.
    #[tokio::test]
    async fn reconcile_apiservice_availability_persists_false_when_backend_unreachable() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": { "namespace": "agg-1", "name": "sample-api", "port": 7443 }
            }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        reconcile_apiservice_availability(&state).await;

        let stored = state.store.get(&key).await.unwrap().unwrap();
        let updated: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        let conditions = updated["status"]["conditions"].as_array().expect(
            "reconcile must write status.conditions even when the backend is unreachable, \
             so kubectl/clients can see WHY aggregation isn't working yet",
        );
        assert_eq!(conditions[0]["type"], "Available");
        assert_eq!(conditions[0]["status"], "False");
    }

    // ---- ensure_availability_checked ---------------------------------------------------

    /// Regression test: the aggregator conformance test reads `.../status` roughly 70ms
    /// after its own readiness poll succeeds — the periodic sweep (every 5s in production)
    /// cannot reliably have run by then, and `status.conditions[0]` on an empty slice
    /// panics the test outright (`aggregator.go:534`, confirmed live: "index out of range
    /// [0] with length 0"). A status read must never observe an empty conditions array for
    /// an APIService that has a backend at all, regardless of sweep timing.
    #[tokio::test]
    async fn ensure_availability_checked_populates_conditions_before_first_status_read() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": { "namespace": "agg-1", "name": "sample-api", "port": 7443 }
            }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        // No periodic sweep has run -- simulates the race the fix closes.
        ensure_availability_checked(&state, "v1alpha1.wardle.example.com").await;

        let stored = state.store.get(&key).await.unwrap().unwrap();
        let updated: serde_json::Value = serde_json::from_slice(&stored.value).unwrap();
        let conditions = updated["status"]["conditions"].as_array().expect(
            "a status read must never see an absent conditions array — indexing \
             conditions[0] on an empty/missing array is exactly what panicked the \
             real conformance test",
        );
        assert!(
            !conditions.is_empty(),
            "conditions must be non-empty after the first status read, not just present-but-empty"
        );
        assert_eq!(conditions[0]["type"], "Available");
    }

    /// Once a condition already exists, a second call must not re-check the backend (and
    /// must not disturb the existing condition) — only the *first* read needs the
    /// deterministic block; subsequent reads rely on the periodic sweep like everything else.
    #[tokio::test]
    async fn ensure_availability_checked_is_a_noop_once_already_checked() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let body = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": { "namespace": "agg-1", "name": "sample-api", "port": 7443 }
            },
            "status": {
                "conditions": [{
                    "type": "Available",
                    "status": "True",
                    "reason": "Passed",
                    "message": "all checks passed",
                    "lastTransitionTime": "2024-01-01T00:00:00Z"
                }]
            }
        });
        let seeded_rv = state
            .store
            .put(&key, bytes::Bytes::from(body.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        ensure_availability_checked(&state, "v1alpha1.wardle.example.com").await;

        let stored = state.store.get(&key).await.unwrap().unwrap();
        assert_eq!(
            stored.revision, seeded_rv,
            "an already-checked apiservice must not be re-written — resourceVersion must \
             stay put, or every status read would churn it"
        );
    }

    fn wardle_apiservice(ca_bundle_b64: &str, port: u16) -> serde_json::Value {
        serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "caBundle": ca_bundle_b64,
                "service": {"namespace": "wardle-ns", "name": "api", "port": port}
            }
        })
    }

    #[test]
    fn backend_client_build_failure_fails_closed_instead_of_unpinned_client() {
        let err = reqwest::Client::builder()
            .use_preconfigured_tls(())
            .build()
            .unwrap_err();
        let got = finish_backend_client(Err(err)).unwrap_err();
        assert_eq!(got.reason, crate::service_resolver::REASON_RESOLVE_FAILED);
        assert!(got.message.contains("building backend client"));
    }

    /// Aggregated API traffic carries the caller's identity headers and full request bodies;
    /// a backend client that silently fell back to classical key exchange would expose both
    /// to harvest-now-decrypt-later.
    #[tokio::test]
    async fn build_backend_client_negotiates_x25519mlkem768() {
        use crate::service_resolver::test_support::put_loopback_service;

        crate::tls::install_pq_provider().unwrap();
        let server = crate::test_tls::pq_only_server("api.wardle-ns.svc").await;
        let ca_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            server.cert_pem.as_bytes(),
        );
        let state = make_state();
        put_loopback_service(&*state.store, "wardle-ns", "api", server.port).await;
        let client = build_backend_client(&state, &wardle_apiservice(&ca_b64, server.port))
            .await
            .unwrap();
        crate::test_tls::assert_pq_request(
            "apiserver -> aggregated API backend",
            &client,
            &format!("https://api.wardle-ns.svc:{}/", server.port),
            &server,
        )
        .await;
    }

    /// The CONNECT hop to konnectivity-server carries the proxy-client identity and the tunnel
    /// setup for every aggregated call; it must be hybrid-protected too, not just the
    /// end-to-end TLS inside the tunnel.
    #[tokio::test]
    async fn konnectivity_connect_hop_negotiates_x25519mlkem768() {
        use crate::service_resolver::test_support::put_loopback_service;

        crate::tls::install_pq_provider().unwrap();
        let proxy = crate::test_tls::pq_only_server("127.0.0.1").await;
        let ca_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            proxy.cert_pem.as_bytes(),
        );
        let mut state = make_state();
        state.konnectivity_proxy_addr = Some(format!("127.0.0.1:{}", proxy.port));
        put_loopback_service(&*state.store, "wardle-ns", "api", proxy.port).await;
        let client = build_backend_client(&state, &wardle_apiservice(&ca_b64, proxy.port))
            .await
            .unwrap();
        // The stub answers CONNECT with a bare 200 and no tunnel, so the inner request fails;
        // only the proxy hop's handshake is under test.
        let _ = client
            .get(format!("https://api.wardle-ns.svc:{}/", proxy.port))
            .send()
            .await;
        assert_eq!(
            proxy
                .pq_handshakes
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "apiserver -> konnectivity CONNECT hop must negotiate X25519MLKEM768"
        );
    }

    /// An authenticated user must not be able to make the aggregator buffer an unbounded
    /// request body: the proxy read bypassed `DefaultBodyLimit`, so one large POST to an
    /// aggregated group could exhaust a ~1 GiB host. Oversized bodies get 413 before any dial.
    #[tokio::test]
    async fn proxy_middleware_rejects_oversized_request_body_with_413_instead_of_buffering_it() {
        let state = make_state();
        let key = crate::keys::group_object_key(
            "apiregistration.k8s.io",
            "apiservices",
            None,
            "v1alpha1.wardle.example.com",
        );
        let svc = serde_json::json!({
            "spec": {
                "group": "wardle.example.com",
                "version": "v1alpha1",
                "service": { "namespace": "agg-1", "name": "sample-api", "port": 7443 }
            }
        });
        state
            .store
            .put(&key, bytes::Bytes::from(svc.to_string()), Some(0))
            .await
            .expect("seed apiservice");

        let router = make_router(state).layer(axum::middleware::from_fn(
            crate::status_negotiation::negotiate_errors,
        ));
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/apis/wardle.example.com/v1alpha1/namespaces/default/flunders")
            .header("accept", "application/vnd.kubernetes.protobuf")
            .body(Body::from(vec![b'x'; crate::MAX_BODY_BYTES + 1]))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        crate::status_negotiation::tests::assert_oversize_status_is_protobuf(resp).await;
    }

    #[test]
    fn tail_guard_rejects_dot_segments_and_encoded_variants_that_escape_the_group_prefix() {
        for tail in [
            "..",
            "../../api/v1/secrets",
            "namespaces/../../../api/v1/secrets",
            "%2e%2e/%2e%2e/x",
            "%2E%2e/x",
            ".%2e/x",
            "a/./b",
            "a/%2e/b",
            "a%2f..%2fb",
            "a%2F%2e%2e%2Fb",
            "a\\..\\b",
            "flunders/x\\..\\..\\..\\secret",
            "flunders/n%5Cx\\y",
            "flunders/n%2F..",
            "flunders/n%2f%2e%2e%2fsecret",
            "flunders/n%2F./",
        ] {
            assert!(
                !tail_stays_under_prefix(tail),
                "{tail:?} would let the backend resolve a path outside the APIService prefix \
                 under the caller's asserted identity"
            );
        }
    }

    /// The url crate treats a literal `\` as `/` for https and collapses dot segments, so
    /// `x\..\..\..\secret` would resolve to `/apis/g/secret`. Guard-passing tails must yield an
    /// outbound URL that stays under the APIService prefix; the escaping ones must be refused.
    #[test]
    fn outbound_url_never_escapes_apiservice_prefix_via_backslash_or_encoded_separators() {
        let base = "https://h:443";
        let prefix = "/apis/g/v";
        let escapes = |tail: &str| {
            let url = reqwest::Url::parse(&outbound_url(base, "g", "v", tail, None)).unwrap();
            let path = url.path();
            !(path == prefix || path.starts_with(&format!("{prefix}/")))
        };

        assert!(
            escapes("flunders/x\\..\\..\\..\\secret"),
            "precondition: the url crate collapses literal backslash dot segments"
        );

        for tail in [
            "flunders/x\\..\\..\\..\\secret",
            "a\\..\\b",
            "flunders/x%5c..%5c..%5c..%5csecret",
            "flunders/x%5C..%5C..%5C..%5Csecret",
            "flunders/x%2f..%2f..%2f..%2fsecret",
            "flunders/x%2F%2e%2e%2F%2E%2E%2Fsecret",
            "flunders/x/..\\..\\secret",
            "flunders/x\\%2e%2e\\secret",
            "flunders/a%2Fb",
            "flunders/a%5Cb",
        ] {
            assert!(
                !tail_stays_under_prefix(tail) || !escapes(tail),
                "{tail:?} passes the guard yet the outbound URL leaves the APIService prefix"
            );
        }

        for tail in [
            "",
            "namespaces/default/flunders/a.b",
            "flunders/%252e%252e",
            "flunders/a%2Fb",
            "flunders/a%2fb/c",
            "flunders/a%5Cb",
            "flunders/a%5cb",
            "flunders/a%5c..%5cb",
            "flunders/a%252Fb",
        ] {
            assert!(tail_stays_under_prefix(tail) && !escapes(tail), "{tail:?}");
        }
    }

    /// `%2F`/`%5C` are data in upstream's handler (decoded path forwarded, no traversal), so
    /// they must be proxied; dot segments (encoded or not) and a literal backslash must not,
    /// in any path position, and nothing guard-passing may leave the APIService prefix.
    #[test]
    fn tail_guard_matrix_encoded_separators_allowed_dot_segments_and_backslash_rejected() {
        let cases: [(&str, bool); 10] = [
            ("a%2Fb", true),
            ("a%2fb", true),
            ("a%5Cb", true),
            ("a%5cb", true),
            ("%2E%2E", false),
            ("%2e", false),
            ("./", false),
            ("../", false),
            ("a\\b", false),
            ("a%252Fb", true),
        ];
        let positions: [fn(&str) -> String; 3] = [
            |p| format!("namespaces/{p}/flunders/n"),
            |p| format!("namespaces/ns/flunders/{p}"),
            |p| format!("namespaces/ns/flunders/n/{p}"),
        ];
        let mut sites = 0;
        for (payload, allowed) in cases {
            for position in positions {
                let tail = position(payload);
                assert_eq!(tail_stays_under_prefix(&tail), allowed, "{tail:?}");
                if allowed {
                    let url =
                        reqwest::Url::parse(&outbound_url("https://h:443", "g", "v", &tail, None))
                            .unwrap();
                    assert!(url.path().starts_with("/apis/g/v/"), "{tail:?} -> {url}");
                }
                sites += 1;
            }
        }
        assert_eq!(sites, 30);
    }

    #[test]
    fn tail_guard_accepts_ordinary_resource_paths() {
        for tail in [
            "",
            "namespaces/default/flunders/a.b",
            "flunders/..foo",
            "flunders/foo..",
            "flunders/a%2eb",
            "flunders/%252e%252e",
            "flunders/100%",
            "flunders/%zz",
        ] {
            assert!(
                tail_stays_under_prefix(tail),
                "{tail:?} is a legitimate name and must keep working"
            );
        }
    }

    /// A traversal tail must be refused before any backend connection; a normal tail must
    /// still reach the backend.
    #[tokio::test]
    async fn proxy_to_backend_refuses_traversal_tail_but_forwards_normal_tail() {
        use crate::service_resolver::test_support::{put_loopback_service, tls_json_backend};

        let backend = tls_json_backend(
            "api.wardle-ns.svc",
            serde_json::json!({"kind": "FlunderList", "items": []}),
        )
        .await;
        let state = make_state();
        put_loopback_service(&*state.store, "wardle-ns", "api", backend.port).await;
        let apiservice = wardle_apiservice(&backend.ca_bundle_b64, backend.port);
        let user = UserInfo {
            username: "u".to_owned(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        };
        let call = |tail: &'static str| {
            let state = &state;
            let apiservice = &apiservice;
            let user = &user;
            async move {
                proxy_to_backend(
                    state,
                    apiservice,
                    "wardle.example.com",
                    "v1alpha1",
                    tail,
                    None,
                    axum::http::Method::GET,
                    &HeaderMap::new(),
                    Bytes::new(),
                    user,
                )
                .await
            }
        };

        for tail in [
            "../../api/v1/secrets",
            "%2e%2e/%2e%2e/x",
            "a%2f..%2f..%2fx",
            "flunders/x\\..\\..\\secret",
        ] {
            let resp = call(tail).await;
            assert_eq!(
                resp.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{tail:?} must be refused"
            );
        }
        assert_eq!(
            backend.hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a refused traversal must never reach the backend"
        );

        let resp = call("namespaces/default/flunders").await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert_eq!(backend.hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Authz decodes `n%2Fstatus` to flunders/n/status exactly as the backend does, so
        // upstream-parity forwarding of the encoded separator is safe.
        let resp = call("flunders/n%2Fstatus").await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert_eq!(backend.hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// An aggregated API backed by a Service must be reached through the Service's ClusterIP
    /// for both the availability check and request proxying, with the `<svc>.<ns>.svc`
    /// certificate name verified. On an install without konnectivity nothing resolves `*.svc`
    /// on the host, so a path that dials by DNS leaves every APIService Available=False and
    /// every aggregated request a 503.
    #[tokio::test]
    async fn aggregated_backend_is_reached_via_service_clusterip() {
        use crate::service_resolver::test_support::{put_loopback_service, tls_json_backend};

        let backend = tls_json_backend(
            "api.wardle-ns.svc",
            serde_json::json!({"kind": "APIResourceList", "resources": []}),
        )
        .await;
        let state = make_state();
        put_loopback_service(&*state.store, "wardle-ns", "api", backend.port).await;
        let apiservice = wardle_apiservice(&backend.ca_bundle_b64, backend.port);

        health_check_backend(&state, &apiservice)
            .await
            .expect("availability check must reach the backend via ClusterIP");

        let user = UserInfo {
            username: "u".to_owned(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        };
        let resp = proxy_to_backend(
            &state,
            &apiservice,
            "wardle.example.com",
            "v1alpha1",
            "",
            None,
            axum::http::Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
            &user,
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        assert!(
            matches!(
                discovery_resources_for_apiservice(&state, &apiservice, &user).await,
                BackendDiscovery::Fetched(_)
            ),
            "discovery fetch must reach the backend via ClusterIP"
        );
        assert_eq!(backend.hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// A compromised or misbehaving aggregated backend could answer with a redirect to an
    /// internal address (IMDS, loopback services); following it would make the apiserver
    /// issue that request from its own network position.
    #[tokio::test]
    async fn backend_redirect_to_internal_address_is_not_followed() {
        use crate::service_resolver::test_support::{put_loopback_service, tls_redirect_backend};

        let internal = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let internal_port = internal.local_addr().unwrap().port();
        let internal_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits = internal_hits.clone();
        tokio::spawn(async move {
            while internal.accept().await.is_ok() {
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });

        let backend = tls_redirect_backend(
            "api.wardle-ns.svc",
            &format!("http://127.0.0.1:{internal_port}/latest/meta-data/"),
        )
        .await;
        let state = make_state();
        put_loopback_service(&*state.store, "wardle-ns", "api", backend.port).await;
        let apiservice = wardle_apiservice(&backend.ca_bundle_b64, backend.port);
        let client = build_backend_client(&state, &apiservice).await.unwrap();

        let resp = client
            .get(format!("https://api.wardle-ns.svc:{}/", backend.port))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            302,
            "the redirect must reach the caller as-is"
        );
        assert_eq!(
            internal_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "apiserver must not follow a backend redirect to an internal address"
        );
    }

    /// A multi-cert `spec.caBundle` (old and new backend CA during rotation) must verify a
    /// backend signed by any entry, not only the first.
    #[tokio::test]
    async fn multi_cert_ca_bundle_verifies_backend_matching_a_later_entry() {
        use crate::service_resolver::test_support::{
            multi_cert_bundle_b64, put_loopback_service, tls_json_backend,
        };

        let backend = tls_json_backend(
            "api.wardle-ns.svc",
            serde_json::json!({"kind": "APIResourceList", "resources": []}),
        )
        .await;
        let state = make_state();
        put_loopback_service(&*state.store, "wardle-ns", "api", backend.port).await;
        let apiservice =
            wardle_apiservice(&multi_cert_bundle_b64(&backend.ca_bundle_b64), backend.port);

        health_check_backend(&state, &apiservice)
            .await
            .expect("a backend CA listed second in caBundle must still be trusted");
    }

    /// Upstream's availability controller reports `ServiceNotFound` / `ServicePortError`
    /// distinctly from a failed discovery call, so operators can tell a dangling
    /// `spec.service` from an unhealthy backend.
    #[tokio::test]
    async fn availability_reasons_distinguish_missing_service_from_wrong_port() {
        use crate::service_resolver::test_support::put_loopback_service;

        let state = make_state();
        let apiservice = wardle_apiservice("", 7443);

        let err = health_check_backend(&state, &apiservice).await.unwrap_err();
        assert_eq!(err.0, "ServiceNotFound", "{err:?}");

        put_loopback_service(&*state.store, "wardle-ns", "api", 9999).await;
        let err = health_check_backend(&state, &apiservice).await.unwrap_err();
        assert_eq!(err.0, "ServicePortError", "{err:?}");
    }

    /// An unresolvable Service surfaces as 503 from the proxy, matching upstream's behaviour
    /// when the aggregator cannot resolve a backend.
    #[tokio::test]
    async fn proxy_to_backend_returns_503_when_service_is_missing() {
        let state = make_state();
        let user = UserInfo {
            username: "u".to_owned(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        };
        let resp = proxy_to_backend(
            &state,
            &wardle_apiservice("", 7443),
            "wardle.example.com",
            "v1alpha1",
            "",
            None,
            axum::http::Method::GET,
            &HeaderMap::new(),
            Bytes::new(),
            &user,
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
    }
}
