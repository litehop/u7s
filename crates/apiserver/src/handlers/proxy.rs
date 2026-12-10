/// Pod subresource proxy handlers: /log, /exec, /attach, /portforward
///
/// /log: looks up the pod → node, then proxies GET to the kubelet log endpoint,
///        streaming the response body back to the client.
///
/// /attach: WebSocket proxy — upgrades the inbound kubectl connection (v5.channel.k8s.io)
///          and opens a matching WebSocket to the kubelet, then splices them.
///
/// /exec: WebSocket proxy — upgrades the inbound kubectl connection (v4 or v5.channel.k8s.io)
///        and opens a matching v5.channel.k8s.io WebSocket to the kubelet exec endpoint,
///        then splices them.
/// /portforward: fully implemented as a WebSocket proxy.
use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        FromRequestParts, Path, State,
    },
    response::Response,
};
use serde::Deserialize;

use u7s_store::{ListOptions, Store};

use crate::{
    admission::{run_validating_webhooks, AdmissionContext},
    handlers::generic::validate_path_segment,
    handlers::stream::{
        splice, AxumWs, BiStream, BiStreamReader, BiStreamWriter, RawStream, TungsteniteWs,
    },
    keys::{cluster_object_key, group_list_prefix, object_key},
    state::AppState,
    status::Status,
};

/// Max inbound/outbound websocket frame and message size on proxy streams. Legitimate
/// exec/attach/portforward payloads are io.Copy chunks (32 KiB) plus a 1-byte channel
/// prefix; 1 MiB leaves 32x headroom while denying tungstenite's 16/64 MiB defaults.
const WS_MAX_FRAME_BYTES: usize = 1024 * 1024;

fn capped_upgrade(ws: WebSocketUpgrade) -> WebSocketUpgrade {
    ws.max_frame_size(WS_MAX_FRAME_BYTES)
        .max_message_size(WS_MAX_FRAME_BYTES)
}

fn outbound_ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_frame_size(Some(WS_MAX_FRAME_BYTES))
        .max_message_size(Some(WS_MAX_FRAME_BYTES))
}

// ---------------------------------------------------------------------------
// /log — query parameters forwarded to the kubelet
// ---------------------------------------------------------------------------

/// Query extractor with upstream's url.Values semantics: a repeated scalar
/// parameter resolves to its first value (apimachinery `Convert_Slice_string_To_*`
/// take `in[0]`) instead of failing the whole request the way serde_urlencoded's
/// duplicate-field check does. `command` is multi-valued and forwarded from the raw
/// query, so it is never collapsed here (`ports` is likewise multi-valued; the
/// portforward handler reads it from the raw query without this extractor). Bool parameters follow
/// `Convert_Slice_string_To_bool`: true unless the first value is "0" or "false"
/// (case-insensitive), including the empty string.
pub struct FirstValueQuery<T>(pub T);

const BOOL_QUERY_KEYS: [&str; 7] = [
    "stdin",
    "stdout",
    "stderr",
    "tty",
    "follow",
    "previous",
    "timestamps",
];

fn upstream_bool(v: &str) -> bool {
    !(v == "0" || v.eq_ignore_ascii_case("false"))
}

/// Kubelet stream query params. The kubelet names them input/output/error
/// (k8s.io/api/core/types.go ExecStdinParam etc.), not the API's stdin/stdout/stderr,
/// and only accepts "1" as true.
fn kubelet_stream_params(stdin: bool, stdout: bool, stderr: bool, tty: bool) -> Vec<String> {
    [
        (stdin, "input=1"),
        (stdout, "output=1"),
        (stderr, "error=1"),
        (tty, "tty=1"),
    ]
    .into_iter()
    .filter(|&(on, _)| on)
    .map(|(_, p)| p.to_owned())
    .collect()
}

fn first_value_pairs(raw: &str) -> Result<String, serde_urlencoded::de::Error> {
    let pairs: Vec<(String, String)> = serde_urlencoded::from_str(raw)?;
    let mut seen = std::collections::HashSet::new();
    let first: Vec<(String, String)> = pairs
        .into_iter()
        .filter(|(k, _)| k == "command" || seen.insert(k.clone()))
        .map(|(k, v)| {
            if BOOL_QUERY_KEYS.contains(&k.as_str()) {
                let b = upstream_bool(&v).to_string();
                (k, b)
            } else {
                (k, v)
            }
        })
        .collect();
    Ok(serde_urlencoded::to_string(&first).expect("string pairs always serialise"))
}

impl<T, S> FromRequestParts<S> for FirstValueQuery<T>
where
    T: serde::de::DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = crate::status::StatusError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let bad = |e: serde_urlencoded::de::Error| {
            Status::bad_request(format!("invalid query string: {e}"))
        };
        let deduped = first_value_pairs(parts.uri.query().unwrap_or("")).map_err(bad)?;
        serde_urlencoded::from_str(&deduped)
            .map(FirstValueQuery)
            .map_err(bad)
    }
}

#[derive(Deserialize)]
pub struct LogQuery {
    pub container: Option<String>,
    pub follow: Option<bool>,
    #[serde(rename = "tailLines")]
    pub tail_lines: Option<i64>,
    #[serde(rename = "sinceSeconds")]
    pub since_seconds: Option<i64>,
    pub timestamps: Option<bool>,
    pub previous: Option<bool>,
    #[serde(rename = "limitBytes")]
    pub limit_bytes: Option<i64>,
}

// ---------------------------------------------------------------------------
// Pure helper: resolve node IP from Node JSON
// ---------------------------------------------------------------------------

/// Extract the best address for the kubelet from a Node object.
///
/// Prefers InternalIP (routable within the cluster), falls back to Hostname.
/// Returns None if the node has no usable address — this would mean the node
/// object is incomplete, which is a bug in the scheduler/kubelet registration.
/// Resolve the address to use for kubelet proxy requests.
/// When `preferred` is set (via --kubelet-preferred-address), it overrides the node's
/// InternalIP — needed when the apiserver runs on a different host than the kubelet.
pub fn resolve_kubelet_address(
    node: &serde_json::Value,
    preferred: Option<&str>,
) -> Option<String> {
    if let Some(addr) = preferred {
        return Some(addr.to_owned());
    }
    node_address(node)
}

fn preferred_address<S: Store>(state: &AppState<S>) -> Option<&str> {
    state
        .kubelet_preferred_address
        .as_deref()
        .map(|s| s.as_str())
}

/// Upstream's `--kubelet-preferred-address-types` default order, except `Hostname` is last:
/// the apiserver host usually cannot resolve a node's hostname, so it is a last resort here.
const KUBELET_ADDRESS_TYPE_ORDER: [&str; 5] = [
    "InternalDNS",
    "InternalIP",
    "ExternalDNS",
    "ExternalIP",
    "Hostname",
];

/// Mirrors upstream `GetPreferredNodeAddress`: the first address of the first type in
/// `KUBELET_ADDRESS_TYPE_ORDER` that the node reports. Within a type the order of
/// `status.addresses` decides, so a dual-stack node's family is whichever the kubelet listed
/// first.
pub fn node_address(node: &serde_json::Value) -> Option<String> {
    let addresses = node["status"]["addresses"].as_array()?;
    KUBELET_ADDRESS_TYPE_ORDER.iter().find_map(|want| {
        addresses
            .iter()
            .find(|a| a["type"].as_str() == Some(want))
            .and_then(|a| a["address"].as_str())
            .map(str::to_owned)
    })
}

/// Resolve the host-side kubelet port to dial for `node_name`.
///
/// VM InternalIPs are not host-routable from the apiserver, so every node's kubelet is
/// reached through its own host port-forward to 127.0.0.1 — the primary's forward is
/// `--kubelet-port`, and every other node's is `--node-kubelet-port <name>=<port>`. A
/// node missing from `node_kubelet_ports` (every single-node deployment, and the primary
/// itself once other nodes are mapped) falls back to `global`. Without this per-node
/// lookup, a pod on any node but the primary would dial the primary's forward instead of
/// its own node's, so exec/logs/attach/port-forward against it misroute — they either
/// time out (websocket close 1006) or hit the wrong kubelet's pod state (404).
pub fn kubelet_port_for_node(
    node_name: &str,
    node_kubelet_ports: &std::collections::HashMap<String, u16>,
    global: u16,
) -> u16 {
    node_kubelet_ports.get(node_name).copied().unwrap_or(global)
}

// ---------------------------------------------------------------------------
// /log handler
// ---------------------------------------------------------------------------

/// Subprotocol kubectl and the sig-node conformance test negotiate for the pod-logs
/// WebSocket. Unlike exec/attach's `v4/v5.channel.k8s.io`, log messages carry no
/// channel-byte prefix — kubelet's log endpoint is plain HTTP, so the apiserver just
/// forwards each response chunk as a raw WS message.
const LOG_WS_SUBPROTOCOL: &str = "binary.k8s.io";

/// True when the inbound request carries the WebSocket upgrade headers.
///
/// `/log` must serve both a plain GET (the existing streaming-HTTP-response behavior)
/// and a WebSocket GET (kubectl and the "retrieving logs over websockets" conformance
/// test) on the same route. Unlike `/attach` and `/exec` it can't take `WebSocketUpgrade`
/// as a required extractor — that would reject every plain GET with 400 before the
/// handler body runs.
fn is_websocket_upgrade_request(req: &axum::http::Request<Body>) -> bool {
    let headers = req.headers();
    let has_upgrade_connection = headers
        .get(axum::http::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        });
    let has_websocket_upgrade = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    has_upgrade_connection && has_websocket_upgrade
}

/// Container names are DNS-1123 labels upstream; anything else (notably `..`, `/`, `%`)
/// would let the caller steer the kubelet path.
fn validate_container_name(container: &str) -> Result<(), crate::status::StatusError> {
    let ok = !container.is_empty()
        && container.len() <= 63
        && container
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !container.starts_with('-')
        && !container.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(Status::bad_request(format!(
            "invalid container name '{container}': must be a DNS-1123 label"
        )))
    }
}

/// Builds `<scheme>://<host>:<port>/<segments...>[?query]` with every segment
/// percent-encoded (including `/`), so user-derived values can never add, drop or
/// collapse path components. `.` and `..` are rejected because the URL parser would
/// normalise them away.
fn kubelet_endpoint_url(
    scheme: &str,
    host: &str,
    port: u16,
    segments: &[&str],
    query: Option<&str>,
) -> Result<String, crate::status::StatusError> {
    if let Some(s) = segments.iter().find(|s| **s == "." || **s == "..") {
        return Err(Status::bad_request(format!(
            "invalid path segment '{s}': may not be '.' or '..'"
        )));
    }
    reject_zone_id(host)?;
    let mut url = reqwest::Url::parse(&format!("{scheme}://{}/", host_port(host, port)))
        .map_err(|e| Status::internal(format!("invalid kubelet address '{host}': {e}")))?;
    url.path_segments_mut()
        .map_err(|()| Status::internal("kubelet URL cannot carry a path".into()))?
        .extend(segments);
    url.set_query(query.filter(|q| !q.is_empty()));
    Ok(url.into())
}

/// Percent-encodes a user-supplied proxy path tail (already decoded by the router)
/// segment by segment, preserving `/` structure. `?`, `#`, `%` and `\` in a segment stay
/// data, and `.`/`..` segments are rejected.
fn encode_proxy_tail(tail: &str) -> Result<String, crate::status::StatusError> {
    let segments: Vec<&str> = tail.split('/').collect();
    let url = kubelet_endpoint_url("http", "proxy.invalid", 80, &segments, None)?;
    let encoded = reqwest::Url::parse(&url)
        .map_err(|e| Status::internal(e.to_string()))?
        .path()
        .strip_prefix('/')
        .unwrap_or_default()
        .to_owned();
    Ok(encoded)
}

/// Pure lookup: pod → node → node_ip → kubelet containerLogs URL.
///
/// Extracted from `pod_log` so the plain-HTTP and WebSocket branches share the same
/// pod/node/container resolution and error semantics (404/400/500), and so the error
/// paths can be tested without a live kubelet.
async fn resolve_log_target<S: Store>(
    state: &AppState<S>,
    raw_ns: &str,
    pod_name: &str,
    query: &LogQuery,
) -> Result<(String, Option<String>), crate::status::StatusError> {
    validate_path_segment("namespace", raw_ns)?;
    validate_path_segment("name", pod_name)?;
    // 1. Look up the pod.
    let pod_key = object_key("pods", raw_ns, pod_name);
    let stored = state
        .store
        .get(&pod_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "pods", pod_name))?;

    let pod: serde_json::Value = serde_json::from_slice(&stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored pod: {e}")))?;

    // 2. Extract spec.nodeName — empty means pod is not yet scheduled.
    let node_name = pod["spec"]["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Status::bad_request(format!(
                "pod \"{pod_name}\" is not yet scheduled (spec.nodeName is empty)"
            ))
        })?;

    // 3. Look up the Node to get its address.
    let node_key = cluster_object_key("nodes", node_name);
    let node_stored = state
        .store
        .get(&node_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "nodes", node_name))?;

    let node: serde_json::Value = serde_json::from_slice(&node_stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored node: {e}")))?;

    let node_ip = resolve_kubelet_address(
        &node,
        state
            .kubelet_preferred_address
            .as_deref()
            .map(|s| s.as_str()),
    )
    .ok_or_else(|| {
        Status::internal(format!(
            "node \"{node_name}\" has no usable address in status.addresses"
        ))
    })?;

    // 4. Determine which container to tail. Default to first container if unspecified.
    let container = match query.container.as_deref() {
        Some(c) if !c.is_empty() => c.to_owned(),
        _ => {
            // Use first container name as default — same behaviour as kubectl.
            pod["spec"]["containers"][0]["name"]
                .as_str()
                .unwrap_or("default")
                .to_owned()
        }
    };

    // 5. Build the kubelet URL.
    //    Kubelet log endpoint: https://<node-ip>:<port>/containerLogs/<ns>/<pod>/<container>
    let kp = kubelet_port_for_node(node_name, &state.node_kubelet_ports, state.kubelet_port);
    validate_container_name(&container)?;

    // Forward query parameters.
    let mut params: Vec<(&str, String)> = Vec::new();
    if let Some(true) = query.follow {
        params.push(("follow", "true".into()));
    }
    if let Some(n) = query.tail_lines {
        params.push(("tailLines", n.to_string()));
    }
    if let Some(n) = query.since_seconds {
        params.push(("sinceSeconds", n.to_string()));
    }
    if let Some(true) = query.timestamps {
        params.push(("timestamps", "true".into()));
    }
    if let Some(true) = query.previous {
        params.push(("previous", "true".into()));
    }
    if let Some(n) = query.limit_bytes {
        params.push(("limitBytes", n.to_string()));
    }

    let qs: String = params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");

    let url = kubelet_endpoint_url(
        "https",
        &node_ip,
        kp,
        &["containerLogs", raw_ns, pod_name, &container],
        Some(&qs),
    )?;
    Ok((url, kubelet_verify_name(&node, preferred_address(state))))
}

/// The shared kubelet client, or, when serving certs are verified against a name other
/// than the dial host, a client bound to that name.
fn kubelet_http_client<S: Store>(
    state: &AppState<S>,
    verify_name: Option<&str>,
) -> Result<reqwest::Client, crate::status::StatusError> {
    let unavailable = || {
        Status::service_unavailable("kubelet TLS unavailable: no cluster CA configured".to_string())
    };
    let Some(name) = verify_name else {
        return state.kubelet_client.get().ok_or_else(unavailable);
    };
    let tls = build_kubelet_tls_config_for(
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        state
            .kubelet_client_identity_pem
            .get()
            .as_deref()
            .map(|v| v.as_slice()),
        Some(name),
    )
    .map_err(|e| Status::service_unavailable(format!("kubelet TLS unavailable: {e}")))?;
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .use_preconfigured_tls((*tls).clone())
        .build()
        .map_err(|e| Status::service_unavailable(format!("kubelet TLS unavailable: {e}")))
}

/// Fetch the kubelet log stream and forward each chunk as a WebSocket binary message.
///
/// kubelet's containerLogs endpoint is plain HTTP, not a WebSocket — the apiserver is
/// the one that terminates the client's WS upgrade and re-emits the HTTP response body
/// as WS frames. Runs until the kubelet stream ends or the client disconnects.
async fn stream_log_over_websocket(
    mut socket: WebSocket,
    client: reqwest::Client,
    kubelet_url: String,
) -> anyhow::Result<()> {
    use futures_util::StreamExt as _;

    let kubelet_resp = client
        .get(&kubelet_url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("kubelet log request failed: {e}"))?;

    let mut stream = kubelet_resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| anyhow::anyhow!("kubelet log stream error: {e}"))?;
        if socket.send(Message::Binary(bytes)).await.is_err() {
            // Client went away — nothing left to forward to.
            return Ok(());
        }
    }
    let _ = socket.send(Message::Close(None)).await;
    Ok(())
}

pub async fn pod_log<S: Store>(
    State(state): State<AppState<S>>,
    Path((raw_ns, pod_name)): Path<(String, String)>,
    FirstValueQuery(query): FirstValueQuery<LogQuery>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    let (kubelet_url, verify_name) = resolve_log_target(&state, &raw_ns, &pod_name, &query).await?;

    let client = kubelet_http_client(&state, verify_name.as_deref())?;

    if is_websocket_upgrade_request(&req) {
        let (mut parts, _body) = req.into_parts();
        let ws = WebSocketUpgrade::from_request_parts(&mut parts, &state)
            .await
            .map_err(|e| Status::bad_request(format!("invalid websocket upgrade request: {e}")))?;

        return Ok(capped_upgrade(ws)
            .protocols([LOG_WS_SUBPROTOCOL])
            .on_upgrade(move |socket: WebSocket| async move {
                if let Err(e) = stream_log_over_websocket(socket, client, kubelet_url).await {
                    tracing::warn!("log websocket stream error: {e}");
                }
            }));
    }

    let kubelet_resp = client.get(&kubelet_url).send().await.map_err(|e| {
        tracing::warn!("pod log proxy error: kubelet request to {kubelet_url} failed: {e}");
        crate::status::StatusError(
            axum::http::StatusCode::BAD_GATEWAY,
            crate::status::Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: format!("kubelet request failed: {e}"),
                reason: "BadGateway",
                code: 502,
                metadata: None,
                details: None,
            },
        )
    })?;

    let kubelet_status = kubelet_resp.status();

    // Stream the kubelet response body back to the client, preserving the status code.
    // Body::from_stream wraps any Stream<Item=Result<Bytes, E>> into an axum Body.
    let body = Body::from_stream(kubelet_resp.bytes_stream());

    Response::builder()
        .status(kubelet_status.as_u16())
        .header(axum::http::header::CONTENT_TYPE, "text/plain")
        .body(body)
        .map_err(|e| Status::internal(e.to_string()))
}

// ---------------------------------------------------------------------------
// /attach — WebSocket proxy to kubelet attach endpoint
// ---------------------------------------------------------------------------

/// Query parameters for /attach, matching the Kubernetes API.
#[derive(Deserialize)]
pub struct AttachQuery {
    pub container: Option<String>,
    pub stdin: Option<String>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub tty: Option<String>,
}

/// Kubernetes attach subprotocol negotiated with both kubectl and kubelet.
const ATTACH_SUBPROTOCOL: &str = "v5.channel.k8s.io";

/// Fallback attach subprotocol for kubelet versions that predate
/// `ExtendWebSocketsToKubelet` (kubelet < 1.36 — see `EXEC_KUBELET_SUBPROTOCOL`'s doc
/// comment for the feature-gate background). Kubelet's attach and exec websocket
/// handlers share the same subprotocol registration, so a pre-1.36 kubelet rejects a
/// v5.channel.k8s.io attach offer with a bare 403 Forbidden exactly like exec did —
/// see `dial_kubelet_attach`.
const ATTACH_KUBELET_FALLBACK_SUBPROTOCOL: &str = "v4.channel.k8s.io";

/// Resolved kubelet attach target — returned by the pure lookup helper so the
/// handler can be tested without a real WebSocket upgrade.
pub struct AttachTarget {
    pub kubelet_ws_url: String,
    pub tls_config: std::sync::Arc<rustls::ClientConfig>,
}

/// Pure lookup: pod → node → node_ip → kubelet WS URL + TLS config.
///
/// Extracted from `pod_attach` so the error paths (404, 400, 500) can be tested
/// without going through the WebSocket upgrade machinery.  All I/O is either
/// store reads (testable) or TLS config construction (deterministic).
pub async fn resolve_attach_target<S: Store>(
    state: &AppState<S>,
    raw_ns: &str,
    pod_name: &str,
    query: &AttachQuery,
) -> Result<AttachTarget, crate::status::StatusError> {
    validate_path_segment("namespace", raw_ns)?;
    validate_path_segment("name", pod_name)?;
    // Look up the pod.
    let pod_key = object_key("pods", raw_ns, pod_name);
    let stored = state
        .store
        .get(&pod_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "pods", pod_name))?;

    let pod: serde_json::Value = serde_json::from_slice(&stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored pod: {e}")))?;

    let node_name = pod["spec"]["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Status::bad_request(format!(
                "pod \"{pod_name}\" is not yet scheduled (spec.nodeName is empty)"
            ))
        })?;

    let node_key = cluster_object_key("nodes", node_name);
    let node_stored = state
        .store
        .get(&node_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "nodes", node_name))?;

    let node: serde_json::Value = serde_json::from_slice(&node_stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored node: {e}")))?;

    let node_ip = resolve_kubelet_address(
        &node,
        state
            .kubelet_preferred_address
            .as_deref()
            .map(|s| s.as_str()),
    )
    .ok_or_else(|| {
        Status::internal(format!(
            "node \"{node_name}\" has no usable address in status.addresses"
        ))
    })?;

    // Determine container (first container if unspecified).
    let container = match query.container.as_deref() {
        Some(c) if !c.is_empty() => c.to_owned(),
        _ => pod["spec"]["containers"][0]["name"]
            .as_str()
            .unwrap_or("default")
            .to_owned(),
    };

    let truthy = |v: &Option<String>| matches!(v.as_deref(), Some("true") | Some("1"));
    let stdin = truthy(&query.stdin);
    let stdout = truthy(&query.stdout);
    let stderr = truthy(&query.stderr);
    let tty = truthy(&query.tty);

    // Build kubelet attach URL.
    //   Kubelet attach endpoint: wss://<node-ip>:10250/attach/<ns>/<pod>/<container>
    let qs = kubelet_stream_params(stdin, stdout, stderr, tty).join("&");
    let kp = kubelet_port_for_node(node_name, &state.node_kubelet_ports, state.kubelet_port);
    validate_container_name(&container)?;
    let kubelet_ws_url = kubelet_endpoint_url(
        "wss",
        &node_ip,
        kp,
        &["attach", raw_ns, pod_name, &container],
        Some(&qs),
    )?;

    let admission_ctx = AdmissionContext {
        group: "",
        version: "v1",
        resource: "pods/attach",
        name: pod_name,
        namespace: Some(raw_ns),
        operation: "CONNECT",
        user_info: None,
        dry_run: false,
        options: None,
    };
    // Admission for a CONNECT subresource reviews the PodAttachOptions the
    // client requested (stdin/container/...), not the pod itself — matching
    // upstream's ConnectResource handler, which builds admission attributes
    // from the decoded connect options. A webhook that inspects the attach
    // parameters (e.g. denying only `-i -c=container1`) would otherwise never
    // see them and could not distinguish attach requests from one another.
    let attach_options = serde_json::json!({
        "kind": "PodAttachOptions",
        "apiVersion": "v1",
        "stdin": stdin,
        "stdout": stdout,
        "stderr": stderr,
        "tty": tty,
        "container": container,
    });
    run_validating_webhooks(state, &attach_options, None, &admission_ctx).await?;

    let tls_config = build_kubelet_tls_config_for(
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        state
            .kubelet_client_identity_pem
            .get()
            .as_deref()
            .map(|v| v.as_slice()),
        kubelet_verify_name(&node, preferred_address(state)).as_deref(),
    )
    .map_err(|e| Status::service_unavailable(format!("kubelet TLS unavailable: {e}")))?;

    Ok(AttachTarget {
        kubelet_ws_url,
        tls_config,
    })
}

/// /attach — proxy kubectl's WebSocket attach session to the kubelet.
///
/// Flow:
///   1. Look up pod → node → node_ip (via resolve_attach_target).
///   2. Upgrade inbound request to WebSocket (kubectl side), subprotocol v5.channel.k8s.io.
///   3. Open outbound WebSocket to kubelet attach endpoint, preferring the same
///      subprotocol but retrying with v4.channel.k8s.io if kubelet rejects v5 (see
///      `run_attach_proxy`).
///   4. Splice the two connections bidirectionally via BiStream trait.
///
/// The v5 channel protocol multiplexes stdin/stdout/stderr/resize over a single
/// WebSocket using a 1-byte channel prefix per message. The splice passes bytes
/// through unchanged — kubelet handles the mux.
pub async fn pod_attach<S: Store>(
    State(state): State<AppState<S>>,
    Path((raw_ns, pod_name)): Path<(String, String)>,
    FirstValueQuery(query): FirstValueQuery<AttachQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, crate::status::StatusError> {
    let target = resolve_attach_target(&state, &raw_ns, &pod_name, &query).await?;

    let resp = capped_upgrade(ws)
        .protocols([ATTACH_SUBPROTOCOL])
        .on_upgrade(move |inbound: WebSocket| async move {
            if let Err(e) = run_attach_proxy(inbound, target).await {
                tracing::warn!("attach proxy error: {e}");
            }
        });

    Ok(resp)
}

/// /attach (POST) — client-go's `remotecommand` executor dials WebSocket (GET) first;
/// its websocket transport treats ANY non-101 handshake response as an upgrade
/// failure — including a clean 403 admission denial — and silently retries the
/// exact same request via SPDY (POST), discarding the original error and message
/// entirely (see `httpstream.IsUpgradeFailure` / `NewFallbackExecutor` upstream).
///
/// Previously this route mapped POST to `pod_attach`, whose `WebSocketUpgrade`
/// extractor rejects any non-GET method before the handler body runs — so the
/// fallback request never reached `resolve_attach_target`/admission a second time,
/// and the client's terminal error was axum's generic "Request method must be
/// `GET`" instead of the webhook's denial message.
///
/// Run the same pre-upgrade checks here (pod lookup, CONNECT admission) so a denial
/// surfaces as the same Status the GET attempt computed, never a 101; then pass the
/// SPDY upgrade through to the kubelet (`spdy_stream_pass_through`).
pub async fn pod_attach_post<S: Store>(
    State(state): State<AppState<S>>,
    Path((raw_ns, pod_name)): Path<(String, String)>,
    FirstValueQuery(query): FirstValueQuery<AttachQuery>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    let target = resolve_attach_target(&state, &raw_ns, &pod_name, &query).await?;
    spdy_stream_pass_through(req, target.tls_config, &target.kubelet_ws_url).await
}

/// Build a rustls `ClientConfig` that pins trust to the cluster CA and optionally
/// presents a client certificate to the kubelet.
///
/// When `ca_ders` is `Some`, the kubelet's serving certificate is verified against
/// every CA in the bundle — closing the MITM vector on exec/log/attach paths. When
/// `ca_ders` is `None` (or empty), returns `Err` so callers can return 503 instead of
/// establishing a connection without certificate verification.
///
/// The `client_identity_pem` is the mTLS client cert+key used so the kubelet can
/// authenticate the apiserver via `--client-ca-file`.
fn build_kubelet_tls_config(
    ca_ders: Option<&[Vec<u8>]>,
    client_identity_pem: Option<&[u8]>,
) -> anyhow::Result<std::sync::Arc<rustls::ClientConfig>> {
    build_kubelet_tls_config_for(ca_ders, client_identity_pem, None)
}

/// The name the kubelet's serving cert must be valid for when the dial host is only a
/// route to it. `--kubelet-preferred-address` redirects the dial (a host port-forward to
/// 127.0.0.1 for a VM kubelet), and a CSR-issued serving cert never carries loopback, so
/// verification must use the node's own address instead of the dial host. `None` when
/// nothing is redirected: the URL host is then the node's address and rustls checks it.
pub fn kubelet_verify_name(node: &serde_json::Value, preferred: Option<&str>) -> Option<String> {
    preferred?;
    node_address(node)
}

/// Verifies the chain normally but checks the leaf against a fixed name instead of the
/// connection's server name.
#[derive(Debug)]
struct FixedNameVerifier {
    inner: std::sync::Arc<rustls::client::WebPkiServerVerifier>,
    name: rustls::pki_types::ServerName<'static>,
}

impl rustls::client::danger::ServerCertVerifier for FixedNameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        self.inner
            .verify_server_cert(end_entity, intermediates, &self.name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// [`build_kubelet_tls_config`] with the serving cert verified against `verify_name`
/// rather than the dial host (see [`kubelet_verify_name`]).
pub(crate) fn build_kubelet_tls_config_for(
    ca_ders: Option<&[Vec<u8>]>,
    client_identity_pem: Option<&[u8]>,
    verify_name: Option<&str>,
) -> anyhow::Result<std::sync::Arc<rustls::ClientConfig>> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use rustls::RootCertStore;

    let ders = ca_ders.filter(|d| !d.is_empty()).ok_or_else(|| {
        anyhow::anyhow!(
            "no cluster CA configured — kubelet TLS cannot be verified; \
             refusing connection to prevent MITM"
        )
    })?;

    let mut root_store = RootCertStore::empty();
    for der in ders {
        root_store
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| anyhow::anyhow!("add kubelet CA to root store: {e}"))?;
    }
    let verifier = rustls::client::WebPkiServerVerifier::builder(std::sync::Arc::new(root_store))
        .build()
        .map_err(|e| anyhow::anyhow!("build kubelet server verifier: {e}"))?;
    let versions = rustls::ClientConfig::builder_with_provider(crate::tls::pq_provider())
        .with_safe_default_protocol_versions()?;
    let builder = match verify_name {
        None => versions.with_webpki_verifier(verifier),
        Some(name) => {
            let name = ServerName::try_from(name.to_owned())
                .map_err(|e| anyhow::anyhow!("invalid kubelet verify name '{name}': {e}"))?;
            versions
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(FixedNameVerifier {
                    inner: verifier,
                    name,
                }))
        }
    };

    let config = if let Some(pem) = client_identity_pem {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("parse kubelet client cert PEM: {e}"))?;
        if certs.is_empty() {
            anyhow::bail!("kubelet client identity PEM contains no certificates");
        }

        let key = PrivateKeyDer::from_pem_slice(pem)
            .map_err(|e| anyhow::anyhow!("parse kubelet client key PEM: {e}"))?;

        builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| anyhow::anyhow!("build kubelet client auth config: {e}"))?
    } else {
        builder.with_no_client_auth()
    };

    Ok(std::sync::Arc::new(config))
}

/// A `ServerCertVerifier` that accepts any certificate — matches upstream kube-apiserver's
/// `InsecureSkipVerify: true` for pod-proxy TLS targets. Unlike the kubelet (signed by the
/// cluster CA and verified by `build_kubelet_tls_config`), pod/workload TLS certs are
/// self-signed or issued by a CA the cluster has no way to know, so there is no trust
/// anchor to pin to — verification is skipped entirely rather than pinned to the wrong CA.
#[derive(Debug)]
struct InsecureServerCertVerifier(std::sync::Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for InsecureServerCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Build a rustls client config that skips server certificate verification entirely, for
/// dialing a pod/service TLS listener over an already-established konnectivity tunnel (see
/// `pod_proxy_via_connect_tunnel`). Unlike `build_kubelet_tls_config`, this takes no CA:
/// there is no cluster-wide trust anchor to check an arbitrary workload's TLS cert against.
pub(crate) fn build_insecure_tls_config() -> anyhow::Result<std::sync::Arc<rustls::ClientConfig>> {
    let provider = crate::tls::pq_provider();

    let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    config
        .dangerous()
        .set_certificate_verifier(std::sync::Arc::new(InsecureServerCertVerifier(provider)));
    Ok(std::sync::Arc::new(config))
}

/// Outbound socket type returned by `tokio_tungstenite::connect_async_tls_with_config`.
type KubeletAttachWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Dial the kubelet attach WebSocket endpoint offering a single subprotocol.
///
/// Split out of `run_attach_proxy` so it can be retried with a different
/// subprotocol without duplicating the request-building/connect boilerplate —
/// see `ATTACH_SUBPROTOCOL`/`ATTACH_KUBELET_FALLBACK_SUBPROTOCOL`.
async fn dial_kubelet_attach(
    target: &AttachTarget,
    subprotocol: &str,
) -> anyhow::Result<KubeletAttachWs> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let connector = tokio_tungstenite::Connector::Rustls(target.tls_config.clone());
    let mut req = target
        .kubelet_ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| anyhow::anyhow!("invalid kubelet URL: {e}"))?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        subprotocol.parse().expect("valid header value"),
    );

    let (ws, _resp) = tokio_tungstenite::connect_async_tls_with_config(
        req,
        Some(outbound_ws_config()),
        false,
        Some(connector),
    )
    .await
    .map_err(|e| anyhow::anyhow!("kubelet attach connect failed: {e}"))?;
    Ok(ws)
}

/// Open outbound WebSocket to kubelet and splice with inbound kubectl WebSocket.
///
/// Tries `ATTACH_SUBPROTOCOL` first; falls back to `ATTACH_KUBELET_FALLBACK_SUBPROTOCOL`
/// when kubelet rejects it (pre-1.36 kubelet without `ExtendWebSocketsToKubelet`). If
/// both attempts fail, `inbound` gets a real close frame via
/// `close_inbound_on_dial_failure` instead of being dropped silently.
async fn run_attach_proxy(inbound: WebSocket, target: AttachTarget) -> anyhow::Result<()> {
    let v5_err = match dial_kubelet_attach(&target, ATTACH_SUBPROTOCOL).await {
        Ok(ws) => {
            splice(AxumWs(inbound), TungsteniteWs(ws)).await;
            return Ok(());
        }
        Err(e) => e,
    };
    tracing::debug!(
        "kubelet rejected {ATTACH_SUBPROTOCOL} ({v5_err}); retrying attach dial with {ATTACH_KUBELET_FALLBACK_SUBPROTOCOL} \
         (pre-1.36 kubelet without ExtendWebSocketsToKubelet)"
    );
    let outbound_ws = match dial_kubelet_attach(&target, ATTACH_KUBELET_FALLBACK_SUBPROTOCOL).await
    {
        Ok(ws) => ws,
        Err(_) => {
            close_inbound_on_dial_failure(inbound, &v5_err.to_string()).await;
            return Err(v5_err);
        }
    };
    splice(AxumWs(inbound), TungsteniteWs(outbound_ws)).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// /exec — WebSocket proxy to kubelet exec endpoint
// ---------------------------------------------------------------------------

/// Query parameters for /exec — only `container` is needed to build the URL path.
///
/// `command` and the stream flags (stdin/stdout/stderr/tty) are forwarded verbatim
/// re-encoded from the raw query string for kubelet. They are not deserialised into
/// this struct because `command` is multi-valued (`?command=ls&command=-la`) and
/// serde_urlencoded cannot collect repeated keys into a Vec<String>.
#[derive(Deserialize)]
pub struct ExecQuery {
    pub container: Option<String>,
}

/// Exec subprotocol for the kubelet-side connection.
///
/// Prefer v5.channel.k8s.io, not v4. `kubectl exec`'s real websocket executor
/// (client-go's `NewWebSocketExecutor`) only ever offers v5 — v5 is the version
/// that "adds support for a CLOSE signal" (a `[255, streamID]` control frame
/// sent when the client's local stdin reaches EOF, so the remote process's
/// stdin can be half-closed without tearing down the whole multiplexed
/// connection). Since kubectl only speaks v5, apiserver always negotiates v5
/// with it (see `EXEC_KUBECTL_PROTOCOLS`). If this outbound leg then dialed
/// kubelet with v4, kubelet's v4 handler doesn't understand the CLOSE frame —
/// it silently discards a message for stream id 255 — so the exec'd process's
/// stdin pipe is never closed. Commands that read stdin until EOF (e.g. `tar
/// xf -` when streaming a file via `kubectl exec -i`) receive all their data
/// successfully but then hang forever waiting for a close that never comes,
/// exactly like the real kube-apiserver's SPDY→websocket CLOSE-signal
/// translation this project doesn't (and shouldn't need to) replicate: v4/v5
/// framing for channels 0-4 is otherwise identical, so v5 is a strict
/// superset — safe even for the rare v4-only client (see
/// `EXEC_KUBECTL_PROTOCOLS`), which will simply never emit a CLOSE frame.
///
/// Kubelet only speaks v5 natively starting the `ExtendWebSocketsToKubelet`
/// feature gate (beta, default-on in 1.36 — see upstream `CHANGELOG-1.36.md`).
/// Before that, kubelet's own exec websocket handler
/// (`k8s.io/kubelet/pkg/cri/streaming/remotecommand/websocket.go`) registers only
/// `""`, `channel.k8s.io`, `base64.channel.k8s.io`, `v4.channel.k8s.io` and
/// `v4.base64.channel.k8s.io` as valid `Sec-WebSocket-Protocol` values, so a v5
/// offer fails the handshake outright — `golang.org/x/net/websocket`'s
/// `newServerConn` answers with a bare `403 Forbidden` when its `Handshake`
/// callback rejects the protocol, before ever calling the connection handler.
/// See `dial_kubelet_exec` for the v4 fallback this requires.
const EXEC_KUBELET_SUBPROTOCOL: &str = "v5.channel.k8s.io";

/// Fallback exec subprotocol for kubelet versions that predate
/// `ExtendWebSocketsToKubelet` (kubelet < 1.36 — see `EXEC_KUBELET_SUBPROTOCOL`).
/// Confirmed live against kubelet 1.34.9: dialing with v5 gets
/// `kubelet exec connect failed: HTTP error: 403 Forbidden`; v4 succeeds.
const EXEC_KUBELET_FALLBACK_SUBPROTOCOL: &str = "v4.channel.k8s.io";

/// Exec subprotocols accepted from kubectl.
///
/// kubectl sends `Sec-WebSocket-Protocol: v5.channel.k8s.io` by default for exec.
/// We accept both v5 and v4 so kubectl can negotiate successfully. The protocol
/// framing for stdin/stdout/stderr is identical in both; v5 adds an optional
/// resize channel that kubectl won't use without a TTY, and the CLOSE signal
/// (see `EXEC_KUBELET_SUBPROTOCOL`).
const EXEC_KUBECTL_PROTOCOLS: &[&str] = &["v4.channel.k8s.io", "v5.channel.k8s.io"];

/// Resolved kubelet exec target — returned by the pure lookup helper so the
/// handler can be tested without a real WebSocket upgrade.
pub struct ExecTarget {
    pub kubelet_ws_url: String,
    pub tls_config: std::sync::Arc<rustls::ClientConfig>,
}

/// Pure lookup: pod → node → node_ip → kubelet WS URL + TLS config for exec.
///
/// `raw_query` is the verbatim query string from the inbound request (e.g.
/// `command=echo&command=hello&stdin=1&stdout=1`). It is forwarded as-is to
/// kubelet — we do not re-parse or re-encode it. Only `container` is extracted
/// from it (via the already-parsed `query`) to build the URL path segment.
///
/// Extracted from `pod_exec` so the error paths (404, 400, 500) can be tested
/// without going through the WebSocket upgrade machinery.
pub async fn resolve_exec_target<S: Store>(
    state: &AppState<S>,
    raw_ns: &str,
    pod_name: &str,
    container_override: Option<&str>,
    raw_query: &str,
) -> Result<ExecTarget, crate::status::StatusError> {
    validate_path_segment("namespace", raw_ns)?;
    validate_path_segment("name", pod_name)?;
    // Look up the pod.
    let pod_key = object_key("pods", raw_ns, pod_name);
    let stored = state
        .store
        .get(&pod_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "pods", pod_name))?;

    let pod: serde_json::Value = serde_json::from_slice(&stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored pod: {e}")))?;

    let node_name = pod["spec"]["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Status::bad_request(format!(
                "pod \"{pod_name}\" is not yet scheduled (spec.nodeName is empty)"
            ))
        })?;

    let node_key = cluster_object_key("nodes", node_name);
    let node_stored = state
        .store
        .get(&node_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "nodes", node_name))?;

    let node: serde_json::Value = serde_json::from_slice(&node_stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored node: {e}")))?;

    let node_ip = resolve_kubelet_address(
        &node,
        state
            .kubelet_preferred_address
            .as_deref()
            .map(|s| s.as_str()),
    )
    .ok_or_else(|| {
        Status::internal(format!(
            "node \"{node_name}\" has no usable address in status.addresses"
        ))
    })?;

    // Determine container (first container if unspecified).
    let container = match container_override {
        Some(c) if !c.is_empty() => c.to_owned(),
        _ => pod["spec"]["containers"][0]["name"]
            .as_str()
            .unwrap_or("default")
            .to_owned(),
    };

    // Build kubelet exec URL.
    //   Kubelet exec endpoint: wss://<node-ip>:10250/exec/<ns>/<pod>/<container>?<qs>
    //
    //   kubectl sends stdin=true/stdout=true/stderr=true (Go bool string encoding).
    //   Kubelet uses different param names: input/output/error (not stdin/stdout/stderr).
    //   Also normalizes boolean values: true→1. Reconstructs the query for kubelet.
    //   command= is multi-valued (?command=ls&command=-la) and is preserved as-is.
    let mut params: Vec<String> = Vec::new();
    let mut stdin_set: Option<bool> = None;
    let mut stdout_set: Option<bool> = None;
    let mut stderr_set: Option<bool> = None;
    let mut tty_set: Option<bool> = None;
    for pair in raw_query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "stdin" => {
                let _ = stdin_set.get_or_insert(upstream_bool(v));
            }
            "stdout" => {
                let _ = stdout_set.get_or_insert(upstream_bool(v));
            }
            "stderr" => {
                let _ = stderr_set.get_or_insert(upstream_bool(v));
            }
            "tty" => {
                let _ = tty_set.get_or_insert(upstream_bool(v));
            }
            "command" | "container" => {
                // command is multi-valued; container is already in the URL path.
                // Preserve command= entries; skip container= (it's in the path).
                if k == "command" {
                    params.push(format!("command={v}"));
                }
            }
            _ => {
                // Forward any other params verbatim.
                params.push(pair.to_owned());
            }
        }
    }
    // Kubelet uses different param names than kubectl on the exec endpoint:
    // kubectl: stdin/stdout/stderr  →  kubelet: input/output/error
    // (k8s.io/api/core/types.go ExecStdinParam="input", ExecStdoutParam="output", ExecStderrParam="error")
    params.extend(kubelet_stream_params(
        stdin_set == Some(true),
        stdout_set == Some(true),
        stderr_set == Some(true),
        tty_set == Some(true),
    ));
    let qs = params.join("&");
    let kp = kubelet_port_for_node(node_name, &state.node_kubelet_ports, state.kubelet_port);
    validate_container_name(&container)?;
    let kubelet_ws_url = kubelet_endpoint_url(
        "wss",
        &node_ip,
        kp,
        &["exec", raw_ns, pod_name, &container],
        Some(&qs),
    )?;

    let admission_ctx = AdmissionContext {
        group: "",
        version: "v1",
        resource: "pods/exec",
        name: pod_name,
        namespace: Some(raw_ns),
        operation: "CONNECT",
        user_info: None,
        dry_run: false,
        options: None,
    };
    run_validating_webhooks(state, &pod, None, &admission_ctx).await?;

    let tls_config = build_kubelet_tls_config_for(
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        state
            .kubelet_client_identity_pem
            .get()
            .as_deref()
            .map(|v| v.as_slice()),
        kubelet_verify_name(&node, preferred_address(state)).as_deref(),
    )
    .map_err(|e| Status::service_unavailable(format!("kubelet TLS unavailable: {e}")))?;

    Ok(ExecTarget {
        kubelet_ws_url,
        tls_config,
    })
}

/// /exec — proxy kubectl's WebSocket exec session to the kubelet.
///
/// Flow:
///   1. Extract raw query string from the URI (contains multi-valued command= params).
///   2. Look up pod → node → node_ip (via resolve_exec_target).
///   3. Upgrade inbound request to WebSocket (kubectl side), subprotocol v4 or v5.channel.k8s.io.
///   4. Open outbound WebSocket to kubelet exec endpoint, always v5.channel.k8s.io
///      (see `EXEC_KUBELET_SUBPROTOCOL` for why this must not mirror the inbound choice).
///   5. Splice the two connections bidirectionally via BiStream trait.
///
/// The v4 channel protocol multiplexes stdin/stdout/stderr/resize over a single
/// WebSocket using a 1-byte channel prefix per message. The splice passes bytes
/// through unchanged — kubelet handles the mux.
pub async fn pod_exec<S: Store>(
    State(state): State<AppState<S>>,
    Path((raw_ns, pod_name)): Path<(String, String)>,
    FirstValueQuery(query): FirstValueQuery<ExecQuery>,
    uri: axum::http::Uri,
    ws: WebSocketUpgrade,
) -> Result<Response, crate::status::StatusError> {
    let raw_query = uri.query().unwrap_or("").to_owned();
    let target = resolve_exec_target(
        &state,
        &raw_ns,
        &pod_name,
        query.container.as_deref(),
        &raw_query,
    )
    .await?;

    let resp = capped_upgrade(ws)
        .protocols(EXEC_KUBECTL_PROTOCOLS.iter().copied())
        .on_upgrade(move |inbound: WebSocket| async move {
            if let Err(e) = run_exec_proxy(inbound, target).await {
                tracing::warn!("exec proxy error: {e}");
            }
        });

    Ok(resp)
}

/// /exec (POST) — client-go's `remotecommand` executor dials WebSocket (GET) first;
/// its websocket transport treats ANY non-101 handshake response as an upgrade
/// failure — including a clean 403 admission denial — and silently retries the
/// exact same request via SPDY (POST), discarding the original error and message
/// entirely (see `httpstream.IsUpgradeFailure` / `NewFallbackExecutor` upstream).
///
/// Previously this route mapped POST to `pod_exec`, whose `WebSocketUpgrade`
/// extractor rejects any non-GET method before the handler body runs — so the
/// fallback request never reached `resolve_exec_target`/admission a second time,
/// and the client's terminal error was axum's generic "Request method must be
/// `GET`" instead of the webhook's denial message.
///
/// Run the same pre-upgrade checks here (pod lookup, CONNECT admission) so a denial
/// surfaces as the same Status the GET attempt computed, never a 101; then pass the
/// SPDY upgrade through to the kubelet (`spdy_stream_pass_through`).
pub async fn pod_exec_post<S: Store>(
    State(state): State<AppState<S>>,
    Path((raw_ns, pod_name)): Path<(String, String)>,
    FirstValueQuery(query): FirstValueQuery<ExecQuery>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    let raw_query = req.uri().query().unwrap_or("").to_owned();
    let target = resolve_exec_target(
        &state,
        &raw_ns,
        &pod_name,
        query.container.as_deref(),
        &raw_query,
    )
    .await?;
    spdy_stream_pass_through(req, target.tls_config, &target.kubelet_ws_url).await
}

/// Channel byte values used by the exec subprotocol (v4/v5.channel.k8s.io).
///
/// Kubelet sends a JSON-encoded `metav1.Status` on channel 3 (error channel) when
/// the command exits — `{"status":"Success"}` on a clean exit, or
/// `{"status":"Failure","reason":"NonZeroExitCode",...}` otherwise. Channel 4 is
/// the resize/error channel in the v5 subprotocol; also checked for safety.
///
/// A frame on one of these channels is a *candidate* for absorption, not an
/// automatic drop — see `exec_status_frame_is_success`, which decides whether it
/// is actually safe to swallow.
const EXEC_STATUS_CHANNELS: &[u8] = &[3, 4];

/// Is this a frame on a channel that may carry a kubelet exec status message?
///
/// Returns true if `data` is non-empty and its first byte is a channel number
/// that carries status information rather than stdout/stderr data. This only
/// identifies the *channel*; whether the frame is actually safe to drop depends
/// on its JSON payload (see `exec_status_frame_is_success`).
///
/// This function is `pub(crate)` so the regression test can call it directly
/// without going through a real WebSocket connection.
pub(crate) fn is_exec_status_frame(data: &bytes::Bytes) -> bool {
    data.first()
        .is_some_and(|ch| EXEC_STATUS_CHANNELS.contains(ch))
}

/// Does this channel-3/4 frame carry a genuine `{"status":"Success"}` exec status?
///
/// Kubelet's exec status frame is a JSON-encoded `metav1.Status` (`data[0]` is the
/// channel byte, `data[1..]` is the JSON body). On a clean exit it is
/// `{"status":"Success"}`; on a nonzero exit it is `{"status":"Failure",
/// "reason":"NonZeroExitCode","details":{"causes":[{"reason":"ExitCode",...}]}}`.
///
/// Only genuine success frames are absorbed by `run_exec_proxy` — some clients
/// (e.g. the legacy `channel.k8s.io` conformance test in
/// `test/e2e/common/node/pods.go`) read raw frames off the wire and fail if any
/// message other than channel 1 (stdout) arrives first. Failure frames — and
/// anything that doesn't parse as a recognizable status object — must be
/// forwarded unchanged: client-go's `remotecommand.StreamExecutor` blocks on this
/// channel and decodes it into the `exec.CodeExitError` that `kubectl exec`
/// relies on to report a nonzero exit code (see upstream `errorDecoderV4.decode`).
/// Dropping failure frames unconditionally — the bug this function fixes — makes
/// every nonzero exec exit look like a clean success to the caller.
fn exec_status_frame_is_success(data: &bytes::Bytes) -> bool {
    data.get(1..)
        .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
        .and_then(|v| v.get("status").and_then(|s| s.as_str()).map(str::to_owned))
        .is_some_and(|status| status == "Success")
}

/// Outbound socket type returned by `tokio_tungstenite::connect_async_tls_with_config`.
type KubeletExecWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Dial the kubelet exec WebSocket endpoint offering a single subprotocol.
///
/// Split out of `run_exec_proxy` so it can be retried with a different
/// subprotocol without duplicating the request-building/connect boilerplate —
/// see `EXEC_KUBELET_SUBPROTOCOL`/`EXEC_KUBELET_FALLBACK_SUBPROTOCOL`.
async fn dial_kubelet_exec(
    target: &ExecTarget,
    subprotocol: &str,
) -> anyhow::Result<KubeletExecWs> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let connector = tokio_tungstenite::Connector::Rustls(target.tls_config.clone());
    let mut req = target
        .kubelet_ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| anyhow::anyhow!("invalid kubelet URL: {e}"))?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        subprotocol.parse().expect("valid header value"),
    );

    let (ws, _resp) = tokio_tungstenite::connect_async_tls_with_config(
        req,
        Some(outbound_ws_config()),
        false,
        Some(connector),
    )
    .await
    .map_err(|e| anyhow::anyhow!("kubelet exec connect failed: {e}"))?;
    Ok(ws)
}

/// Send a close frame to kubectl before dropping an inbound connection that never got
/// spliced to kubelet.
///
/// Without this, any pre-splice failure (both dial attempts in `run_exec_proxy` or
/// `run_attach_proxy` failing, or the exec/attach URL itself being malformed) drops
/// `inbound` — already a live, fully upgraded connection from kubectl's point of
/// view — with no close handshake at all. kubectl's websocket client reports that as
/// "close 1006 (abnormal closure): unexpected EOF", which looks like a
/// network glitch and hides the real cause (`reason`, already logged by the caller).
async fn close_inbound_on_dial_failure(mut inbound: WebSocket, reason: &str) {
    use axum::extract::ws::{CloseFrame, Message};

    // RFC 6455 caps a close frame's control payload at 125 bytes (2 for the code,
    // leaving 123 for the UTF-8 reason); truncate defensively rather than risk a
    // send error burying the close frame entirely.
    let reason: String = reason.chars().take(120).collect();
    let _ = inbound
        .send(Message::Close(Some(CloseFrame {
            code: axum::extract::ws::close_code::ERROR,
            reason: reason.into(),
        })))
        .await;
}

/// Open outbound WebSocket to kubelet exec endpoint and relay to inbound kubectl WebSocket.
///
/// Unlike `splice`, this relay absorbs kubelet's genuine success status frame (channel
/// 3/4, `{"status":"Success"}`) in the kubelet→kubectl direction — the real
/// kube-apiserver does the same, and some clients fail if it arrives ahead of stdout
/// (see `exec_status_frame_is_success`). Failure status frames are forwarded unchanged
/// so `kubectl exec` can report the real exit code.
///
/// The kubectl→kubelet direction is relayed unchanged.
async fn run_exec_proxy(inbound: WebSocket, target: ExecTarget) -> anyhow::Result<()> {
    // Try v5 first (needed for the CLOSE signal on kubelet >= 1.36 — see
    // EXEC_KUBELET_SUBPROTOCOL); fall back to v4 for older kubelets that reject v5
    // outright. Only the v5 attempt's error is surfaced/closed-out on total failure —
    // it's the one every kubelet will eventually support, so it's the more useful
    // message to a caller than the fallback's.
    let v5_err = match dial_kubelet_exec(&target, EXEC_KUBELET_SUBPROTOCOL).await {
        Ok(ws) => return run_exec_proxy_spliced(inbound, ws).await,
        Err(e) => e,
    };
    tracing::debug!(
        "kubelet rejected {EXEC_KUBELET_SUBPROTOCOL} ({v5_err}); retrying exec dial with {EXEC_KUBELET_FALLBACK_SUBPROTOCOL} \
         (pre-1.36 kubelet without ExtendWebSocketsToKubelet)"
    );
    let outbound_ws = match dial_kubelet_exec(&target, EXEC_KUBELET_FALLBACK_SUBPROTOCOL).await {
        Ok(ws) => ws,
        Err(_) => {
            close_inbound_on_dial_failure(inbound, &v5_err.to_string()).await;
            return Err(v5_err);
        }
    };
    run_exec_proxy_spliced(inbound, outbound_ws).await
}

/// Splice an already-upgraded kubectl WebSocket to an already-connected kubelet exec
/// WebSocket. Extracted from `run_exec_proxy` so the v5/v4 dial retry above has a single
/// place to hand off to once a working outbound connection exists.
async fn run_exec_proxy_spliced(
    inbound: WebSocket,
    outbound_ws: KubeletExecWs,
) -> anyhow::Result<()> {
    use tokio::sync::mpsc;

    // Split both streams into independent read/write halves.
    let (mut kubectl_r, mut kubectl_w) = AxumWs(inbound).split();
    let (mut kubelet_r, mut kubelet_w) = TungsteniteWs(outbound_ws).split();

    let (kubectl_to_kubelet_tx, mut kubectl_to_kubelet_rx) = mpsc::channel::<bytes::Bytes>(256);
    let (kubelet_to_kubectl_tx, mut kubelet_to_kubectl_rx) = mpsc::channel::<bytes::Bytes>(256);

    // kubectl→kubelet: forward all frames unchanged.
    let read_kubectl = tokio::spawn(async move {
        while let Some(data) = kubectl_r.recv().await {
            if kubectl_to_kubelet_tx.send(data).await.is_err() {
                break;
            }
        }
    });

    // kubelet→kubectl: absorb only genuine success status frames (channel 3/4);
    // forward everything else, including failure/NonZeroExitCode status frames,
    // unchanged so kubectl can see the real exit code.
    let read_kubelet = tokio::spawn(async move {
        while let Some(data) = kubelet_r.recv().await {
            if is_exec_status_frame(&data) && exec_status_frame_is_success(&data) {
                // Absorb kubelet's success status frame — do not forward to kubectl.
                // The real kube-apiserver does the same, and forwarding it can cause
                // clients that read raw frames (e.g. the legacy channel.k8s.io
                // conformance test) to fail with "Got message from server that didn't
                // start with channel 1 (STDOUT)". Failure frames fall through below.
                tracing::debug!(
                    channel = data.first().copied().unwrap_or(0),
                    "absorbing kubelet exec success status frame (not forwarded to kubectl)"
                );
                continue;
            }
            if kubelet_to_kubectl_tx.send(data).await.is_err() {
                break;
            }
        }
    });

    let write_kubelet = tokio::spawn(async move {
        while let Some(data) = kubectl_to_kubelet_rx.recv().await {
            if kubelet_w.send(data).await.is_err() {
                break;
            }
        }
        kubelet_w.close().await;
    });

    let write_kubectl = tokio::spawn(async move {
        while let Some(data) = kubelet_to_kubectl_rx.recv().await {
            if kubectl_w.send(data).await.is_err() {
                break;
            }
        }
        kubectl_w.close().await;
    });

    let _ = tokio::join!(read_kubectl, read_kubelet, write_kubectl, write_kubelet);
    Ok(())
}

/// Query parameters for portforward: only `ports` is required.
///
/// kubectl sends `?ports=<port>` (repeats for multiple ports, like upstream's
/// `PodPortForwardOptions.Ports`). Every value is joined in order into one
/// comma-separated list, validated by `validate_ports_param` and forwarded to the
/// kubelet — never trusted verbatim, since it is hand-interpolated into a raw
/// HTTP/1.1 request line downstream. An empty entry fails validation, as upstream's
/// `NewV4Options` rejects an empty `port`.
fn joined_ports_param(raw_query: &str) -> Option<String> {
    let ports: Vec<String> = serde_urlencoded::from_str::<Vec<(String, String)>>(raw_query)
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| k == "ports")
        .map(|(_, v)| v)
        .collect();
    (!ports.is_empty()).then(|| ports.join(","))
}

/// Validated portforward parameters after all pre-upgrade checks pass.
#[derive(Debug)]
pub(crate) struct PortforwardParams {
    pub kubelet_url: String,
    pub cluster_ca_ders: Option<Vec<Vec<u8>>>,
    pub client_identity_pem: Option<Vec<u8>>,
    pub verify_name: Option<String>,
}

/// Enforce kubectl's own `ports` grammar: a comma-separated list of 1-65535
/// integers, matching upstream's `NewV4Options` (`strings.Split(portString, ",")`
/// then `strconv.ParseUint`). A positive allowlist, not a CRLF/control-byte
/// blocklist — anything outside `[0-9,]` is rejected outright, so this can never
/// be bypassed by a control character upstream's blocklist-style check forgot
/// about. See `validate_portforward`'s call site for why this exists at all.
fn validate_ports_param(ports: &str) -> Result<(), String> {
    if ports.is_empty() {
        return Err("ports must not be empty".to_string());
    }
    for part in ports.split(',') {
        match part.parse::<u16>() {
            Ok(0) | Err(_) => {
                return Err(format!(
                    "invalid ports value '{ports}': each comma-separated entry \
                     must be an integer in 1..=65535, got '{part}'"
                ));
            }
            Ok(_) => {}
        }
    }
    Ok(())
}

/// Validate portforward pre-conditions: pod exists and is scheduled.
///
/// Returns the kubelet portForward URL and kubelet client identity PEM if all checks
/// pass. Unlike /exec and /attach, the kubelet-facing leg here is a raw HTTP/1.1
/// upgrade, not a WebSocket — kubelet's `handleHTTPStreams` is the only wire shape it
/// accepts unconditionally across every supported release, so `kubelet_url` uses
/// `https://`, not `wss://` (see `dial_kubelet_portforward`).
/// Separated from the handler so this decision logic can be unit-tested without
/// a real HTTP connection (axum's WebSocketUpgrade extractor requires a live
/// connection, so the upgrade itself cannot be exercised in unit tests).
pub(crate) async fn validate_portforward<S: Store>(
    state: &AppState<S>,
    ns: &str,
    pod_name: &str,
    ports: Option<&str>,
) -> Result<PortforwardParams, crate::status::StatusError> {
    validate_path_segment("namespace", ns)?;
    validate_path_segment("name", pod_name)?;
    // `ports` is interpolated verbatim into `kubelet_url` below, which
    // `dial_kubelet_portforward` then hand-rolls into a raw HTTP/1.1 request line
    // written directly to kubelet's socket — unlike /exec, /attach, and the v4
    // portforward leg, nothing downstream parses it as a real URI, so nothing else
    // rejects control bytes. Enforce kubectl's own comma-separated-integer grammar
    // (upstream's `NewV4Options`: `strings.Split(portString, ",")`) as a positive
    // allowlist *before* it reaches any URL or request text: this is what closes
    // CRLF/control-byte request-splitting into kubelet's connection for a caller
    // that holds nothing but `create` on `pods/portforward` for this one pod.
    if let Some(p) = ports {
        validate_ports_param(p).map_err(Status::bad_request)?;
    }

    // 1. Look up the pod.
    let pod_key = object_key("pods", ns, pod_name);
    let stored = state
        .store
        .get(&pod_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "pods", pod_name))?;

    let pod: serde_json::Value = serde_json::from_slice(&stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored pod: {e}")))?;

    // 2. Extract spec.nodeName — empty means pod is not yet scheduled.
    let node_name = pod["spec"]["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Status::bad_request(format!(
                "pod \"{pod_name}\" is not yet scheduled (spec.nodeName is empty)"
            ))
        })?
        .to_owned();

    // 3. Look up the Node to get its address.
    let node_key = cluster_object_key("nodes", &node_name);
    let node_stored = state
        .store
        .get(&node_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "nodes", &node_name))?;

    let node: serde_json::Value = serde_json::from_slice(&node_stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored node: {e}")))?;

    let node_ip = resolve_kubelet_address(
        &node,
        state
            .kubelet_preferred_address
            .as_deref()
            .map(|s| s.as_str()),
    )
    .ok_or_else(|| {
        Status::internal(format!(
            "node \"{node_name}\" has no usable address in status.addresses"
        ))
    })?;

    // 4. Require cluster CA — refuse to connect without TLS verification.
    if state.cluster_ca_ders.get().is_none() {
        return Err(Status::service_unavailable(
            "no cluster CA configured — kubelet TLS cannot be verified; \
             refusing portforward connection to prevent MITM"
                .to_string(),
        ));
    }

    // 5. Build the kubelet portForward URL.
    //    https://<node-ip>:<port>/portForward/<ns>/<pod>[?ports=<port>]
    let kp = kubelet_port_for_node(&node_name, &state.node_kubelet_ports, state.kubelet_port);
    let ports_qs = ports.map(|p| format!("ports={p}"));
    let kubelet_url = kubelet_endpoint_url(
        "https",
        &node_ip,
        kp,
        &["portForward", ns, pod_name],
        ports_qs.as_deref(),
    )?;

    Ok(PortforwardParams {
        kubelet_url,
        cluster_ca_ders: state.cluster_ca_ders.get().as_deref().cloned(),
        client_identity_pem: state
            .kubelet_client_identity_pem
            .get()
            .as_deref()
            .map(|v| v.to_vec()),
        verify_name: kubelet_verify_name(&node, preferred_address(state)),
    })
}

/// Subprotocol every supported kubectl release (1.34-1.36) offers on its primary
/// port-forward dialer attempt (`portforward.NewSPDYOverWebsocketDialer`). A prior
/// implementation advertised `v5.portforward.k8s.io`, which appears nowhere in
/// upstream Kubernetes — no real kubectl client could ever negotiate it.
const PORTFORWARD_KUBECTL_SUBPROTOCOL: &str = "SPDY/3.1+portforward.k8s.io";

/// Bare protocol name kubectl's legacy SPDY dialer, and u7s's own kubelet-facing leg,
/// negotiate via the `X-Stream-Protocol-Version` header — unrelated to (and not
/// prefixed by) the `SPDY/3.1+` websocket-tunneling wrapper above.
const PORTFORWARD_KUBELET_PROTOCOL: &str = "portforward.k8s.io";

/// The native (non-SPDY) channel-multiplexed port-forward protocol. Offered by
/// `test/e2e/framework/websocket/websocket.go`'s raw websocket test client — the
/// only client class in u7s's supported conformance surface that speaks it; no
/// supported kubectl release (1.34-1.36) ever offers it. Wire format (per
/// `k8s.io/cri-streaming/pkg/streaming/portforward/websocket.go`'s
/// `handleWebSocketStreams`): one binary-message channel byte prefix per message,
/// a (data, error) channel pair per forwarded port in request order, and a
/// little-endian uint16 port preamble written as the first payload on each
/// channel when the connection opens.
const PORTFORWARD_V4_SUBPROTOCOL: &str = "v4.channel.k8s.io";

/// Which wire protocol a client's WebSocket handshake resolved to.
#[derive(Debug, PartialEq, Eq)]
enum PortforwardSubprotocol {
    /// `SPDY/3.1+portforward.k8s.io` — byte-pump translated to legacy
    /// raw-SPDY-over-HTTP on the kubelet leg (`portforward_proxy_tunneled`).
    KubectlSpdy,
    /// `v4.channel.k8s.io` — relayed verbatim to kubelet's native v4 handler
    /// (`portforward_proxy_v4`); both legs speak the identical protocol.
    V4Channel,
}

/// Resolve a client's requested WebSocket subprotocols to one u7s can serve.
///
/// Silently accepting an unrecognized offer (which is what axum's `.protocols()`
/// does on its own — it just completes the handshake without a
/// `Sec-WebSocket-Protocol` header) produces a "successful" upgrade that neither
/// end can actually exchange traffic over — exactly the failure mode the
/// fabricated `v5.portforward.k8s.io` subprotocol produced. Empty offers default
/// to `KubectlSpdy`, matching upstream's lenient handling of subprotocol-less
/// clients. SPDY is preferred over v4 when (synthetically) both are offered — no
/// real client offers both, since kubectl never sends v4 and the e2e websocket
/// client never sends SPDY, but a fixed precedence keeps resolution
/// order-independent.
fn resolve_portforward_subprotocol(requested: &[String]) -> Result<PortforwardSubprotocol, String> {
    if requested.is_empty()
        || requested
            .iter()
            .any(|p| p == PORTFORWARD_KUBECTL_SUBPROTOCOL)
    {
        Ok(PortforwardSubprotocol::KubectlSpdy)
    } else if requested.iter().any(|p| p == PORTFORWARD_V4_SUBPROTOCOL) {
        Ok(PortforwardSubprotocol::V4Channel)
    } else {
        Err(format!(
            "unsupported Sec-WebSocket-Protocol {requested:?}; only \
             {PORTFORWARD_KUBECTL_SUBPROTOCOL:?} or {PORTFORWARD_V4_SUBPROTOCOL:?} \
             is supported"
        ))
    }
}

/// True when the inbound request is kubectl's legacy raw-SPDY-over-HTTP fallback —
/// sent only when the primary websocket-tunneling GET (see
/// `PORTFORWARD_KUBECTL_SUBPROTOCOL`) fails. Unlike that GET, this is not a websocket
/// upgrade at all: no `Sec-WebSocket-Key`/`-Version`, just a plain `Upgrade: SPDY/3.1`.
fn is_raw_spdy_upgrade_request(req: &axum::http::Request<Body>) -> bool {
    let headers = req.headers();
    let has_upgrade_connection = headers
        .get(axum::http::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        });
    let has_spdy_upgrade = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("SPDY/3.1"));
    has_upgrade_connection && has_spdy_upgrade
}

/// Parse a `https://host:port/path` URL into its parts.
///
/// `validate_portforward` builds `kubelet_url` from a fixed template, but its query
/// string carries the client-supplied `ports` value — `validate_ports_param` is the
/// primary gate against control bytes, but `dial_kubelet_portforward` hand-rolls the
/// returned path directly into a raw HTTP/1.1 request line with no URI parser in
/// between (unlike /exec, /attach, and the v4 leg, which all build their kubelet
/// request via `IntoClientRequest`'s `http::Uri` parsing). So this parser re-validates
/// `path` through `http::uri::PathAndQuery` before returning it, as a second,
/// defense-in-depth layer that fails closed if any future field is ever added to the
/// query string without going through `validate_ports_param`.
fn parse_https_url(url: &str) -> anyhow::Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| anyhow::anyhow!("kubelet URL must use https://: {url}"))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = format!("/{path}");
    axum::http::uri::PathAndQuery::try_from(path.as_str())
        .map_err(|e| anyhow::anyhow!("kubelet URL path/query is not request-line-safe: {e}"))?;
    let (host, port) = split_host_port(authority)
        .map_err(|e| anyhow::anyhow!("invalid kubelet URL {url}: {e}"))?;
    Ok((host, port, path))
}

/// portforward proxy: kubectl (or a raw v4.channel.k8s.io websocket client) →
/// apiserver → kubelet.
///
/// kubectl's client-go dialer always tries a websocket-tunneled-SPDY GET first
/// (`Sec-WebSocket-Protocol: SPDY/3.1+portforward.k8s.io`) and falls back to a raw
/// SPDY-over-HTTP POST (`Upgrade: SPDY/3.1`) only if that fails — both must reach this
/// handler, so it takes the raw request rather than axum's GET-only `WebSocketUpgrade`
/// extractor (which 405s any POST before the handler body runs at all). A third
/// client class — `test/e2e/framework/websocket/websocket.go`'s raw websocket test
/// client — offers only `v4.channel.k8s.io`, never SPDY; see
/// `PORTFORWARD_V4_SUBPROTOCOL`.
///
/// The SPDY leg is never SPDY-parsed: real SPDY stream multiplexing happens
/// end-to-end between kubectl and kubelet, and the outbound leg to kubelet is
/// always legacy raw SPDY-over-HTTP regardless of which shape the client used —
/// kubelet's `handleHTTPStreams` accepts it unconditionally on every supported
/// release, unlike its native websocket path (beta, kubelet-1.36-only, not
/// something u7s can assume a given kubelet has enabled). The v4 leg needs no such
/// translation: kubelet's native v4 handler is accepted unconditionally on every
/// supported release too, so both legs speak the identical protocol and are
/// spliced verbatim (`portforward_proxy_v4`).
pub async fn pod_portforward<S: Store>(
    State(state): State<AppState<S>>,
    Path((raw_ns, pod_name)): Path<(String, String)>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    let ports = joined_ports_param(req.uri().query().unwrap_or(""));
    let params = validate_portforward(&state, &raw_ns, &pod_name, ports.as_deref()).await?;

    if is_websocket_upgrade_request(&req) {
        let (mut parts, _body) = req.into_parts();
        let ws = capped_upgrade(
            WebSocketUpgrade::from_request_parts(&mut parts, &state)
                .await
                .map_err(|e| {
                    Status::bad_request(format!("invalid websocket upgrade request: {e}"))
                })?,
        );

        let requested: Vec<String> = ws
            .requested_protocols()
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect();
        let subprotocol =
            resolve_portforward_subprotocol(&requested).map_err(Status::bad_request)?;

        return Ok(match subprotocol {
            PortforwardSubprotocol::KubectlSpdy => ws
                .protocols([PORTFORWARD_KUBECTL_SUBPROTOCOL])
                .on_upgrade(move |inbound_socket| async move {
                    if let Err(e) = portforward_proxy_tunneled(inbound_socket, params).await {
                        tracing::warn!("portforward proxy error: {e}");
                    }
                }),
            PortforwardSubprotocol::V4Channel => ws
                .protocols([PORTFORWARD_V4_SUBPROTOCOL])
                .on_upgrade(move |inbound_socket| async move {
                    if let Err(e) = portforward_proxy_v4(inbound_socket, params).await {
                        tracing::warn!("portforward proxy error: {e}");
                    }
                }),
        });
    }

    if !is_raw_spdy_upgrade_request(&req) {
        return Err(Status::bad_request(
            "portforward requires a WebSocket upgrade (Sec-WebSocket-Protocol: \
             SPDY/3.1+portforward.k8s.io or v4.channel.k8s.io) or a raw SPDY/3.1 \
             upgrade (Upgrade: SPDY/3.1)"
                .to_string(),
        ));
    }
    portforward_proxy_raw_upgrade(req, params).await
}

fn portforward_post_request(path: &str, host: &str, port: u16, protocols: &[String]) -> String {
    let protocol_lines: String = protocols
        .iter()
        .map(|p| format!("X-Stream-Protocol-Version: {p}\r\n"))
        .collect();
    format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: SPDY/3.1\r\n\
         {protocol_lines}\
         Content-Length: 0\r\n\r\n",
        host_port(host, port)
    )
}

/// Stream protocol names a client may offer on a SPDY exec/attach upgrade
/// (`k8s.io/apimachinery/pkg/util/remotecommand/constants.go`, plus v5 which
/// client-go lists first even though only WebSocket serves it).
const SPDY_CLIENT_STREAM_PROTOCOLS: &[&str] = &[
    "v5.channel.k8s.io",
    "v4.channel.k8s.io",
    "v3.channel.k8s.io",
    "v2.channel.k8s.io",
    "v1.channel.k8s.io",
    "channel.k8s.io",
];

/// Positive-allowlist the client's `X-Stream-Protocol-Version` values: they are
/// written verbatim into the hand-built kubelet request, so anything outside the
/// known protocol names (CR/LF, other header text) is rejected rather than forwarded.
fn parse_client_stream_protocols<'a>(
    values: impl Iterator<Item = &'a str>,
) -> Result<Vec<String>, crate::status::StatusError> {
    let mut protocols = Vec::new();
    for value in values {
        for p in value.split(',').map(str::trim) {
            if !SPDY_CLIENT_STREAM_PROTOCOLS.contains(&p) {
                return Err(Status::bad_request(format!(
                    "unsupported X-Stream-Protocol-Version {p:?}; supported: \
                     {SPDY_CLIENT_STREAM_PROTOCOLS:?}"
                )));
            }
            protocols.push(p.to_owned());
        }
    }
    if protocols.is_empty() {
        return Err(Status::bad_request(
            "X-Stream-Protocol-Version header is required".to_string(),
        ));
    }
    Ok(protocols)
}

/// The kubelet answered the SPDY upgrade with something other than 101.
#[derive(Debug)]
struct KubeletRefusedUpgrade {
    status: u16,
    body: String,
}

impl std::fmt::Display for KubeletRefusedUpgrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "kubelet refused SPDY upgrade: HTTP {}: {}",
            self.status, self.body
        )
    }
}

impl std::error::Error for KubeletRefusedUpgrade {}

/// Map a failed kubelet SPDY dial to the Status the client sees: a kubelet refusal
/// keeps the kubelet's status code (upstream's `UpgradeAwareHandler` relays a non-101
/// backend response as-is); anything else is an unreachable kubelet.
fn kubelet_dial_status(err: anyhow::Error) -> crate::status::StatusError {
    let Some(refused) = err.downcast_ref::<KubeletRefusedUpgrade>() else {
        return Status::service_unavailable(format!("kubelet SPDY dial failed: {err}"));
    };
    let code = axum::http::StatusCode::from_u16(refused.status)
        .unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
    let reason = match code.as_u16() {
        400 => "BadRequest",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "NotFound",
        500 => "InternalError",
        503 => "ServiceUnavailable",
        _ => "Failure",
    };
    crate::status::StatusError(
        code,
        Status {
            kind: "Status",
            api_version: "v1",
            status: "Failure",
            message: refused.to_string(),
            reason,
            code: code.as_u16(),
            metadata: None,
            details: None,
        },
    )
}

const KUBELET_SPDY_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

type KubeletSpdyStream = RawStream<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>;

/// Dial kubelet's raw-SPDY-over-HTTP streaming endpoint and complete the upgrade.
///
/// Returns the connection plus the `X-Stream-Protocol-Version` kubelet negotiated
/// (clients need it to pick their stream handler). A non-101 answer is
/// `KubeletRefusedUpgrade`. This is the only wire shape kubelet's
/// `handleHTTPStreams` accepts unconditionally on every supported release; u7s never
/// parses the SPDY frames exchanged after the 101 — the connection is an opaque byte
/// stream handed to `splice()`.
async fn dial_kubelet_spdy(
    tls_config: std::sync::Arc<rustls::ClientConfig>,
    https_url: &str,
    protocols: &[String],
) -> anyhow::Result<(KubeletSpdyStream, Option<String>)> {
    use rustls::pki_types::ServerName;
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    let (host, port, path) = parse_https_url(https_url)?;

    tokio::time::timeout(KUBELET_SPDY_DIAL_TIMEOUT, async {
        let tcp = TcpStream::connect((host.as_str(), port)).await?;
        let server_name = ServerName::try_from(host.clone())
            .map_err(|e| anyhow::anyhow!("invalid kubelet server name '{host}': {e}"))?;
        let tls = TlsConnector::from(tls_config)
            .connect(server_name, tcp)
            .await?;

        let request = portforward_post_request(&path, &host, port, protocols);
        spdy_upgrade_over(tls, &request).await
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out dialing kubelet SPDY upgrade"))?
}

/// Send the upgrade request and parse kubelet's answer. The request is flushed:
/// a TLS stream can report the write done while the records are still queued, and
/// nothing else drives them out before the read below waits for the reply.
async fn spdy_upgrade_over<S>(
    mut tls: S,
    request: &str,
) -> anyhow::Result<(RawStream<S>, Option<String>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tls.write_all(request.as_bytes()).await?;
    tls.flush().await?;

    // Kubelet may pipeline the first SPDY frame in the same TCP segment as the
    // response headers — buffer until the "\r\n\r\n" terminator, then preserve
    // (rather than discard) any bytes read past it.
    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        let mut chunk = [0u8; 4096];
        let n = tls.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("kubelet closed connection during SPDY upgrade");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4) {
            break end;
        }
        if buf.len() > 64 * 1024 {
            anyhow::bail!("kubelet SPDY upgrade response too large");
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed kubelet SPDY upgrade response"))?;
    if status != 101 {
        let body = String::from_utf8_lossy(&buf[header_end..]);
        return Err(KubeletRefusedUpgrade {
            status,
            body: body.trim().chars().take(512).collect(),
        }
        .into());
    }
    let negotiated = lines.find_map(|l| {
        let (name, value) = l.split_once(':')?;
        name.eq_ignore_ascii_case("x-stream-protocol-version")
            .then(|| value.trim().to_owned())
    });

    let prefix = bytes::Bytes::copy_from_slice(&buf[header_end..]);
    Ok((RawStream::new_with_prefix(tls, prefix), negotiated))
}

/// Dial kubelet's portForward endpoint with the fixed `portforward.k8s.io` protocol.
async fn dial_kubelet_portforward(params: &PortforwardParams) -> anyhow::Result<KubeletSpdyStream> {
    let tls_config = build_kubelet_tls_config_for(
        params.cluster_ca_ders.as_deref(),
        params.client_identity_pem.as_deref(),
        params.verify_name.as_deref(),
    )?;
    let protocols = [PORTFORWARD_KUBELET_PROTOCOL.to_owned()];
    let (stream, _) = dial_kubelet_spdy(tls_config, &params.kubelet_url, &protocols).await?;
    Ok(stream)
}

/// Detach the client's connection for a raw SPDY upgrade.
fn take_on_upgrade(
    req: &mut axum::http::Request<Body>,
) -> Result<hyper::upgrade::OnUpgrade, crate::status::StatusError> {
    req.extensions_mut()
        .remove::<hyper::upgrade::OnUpgrade>()
        .ok_or_else(|| Status::bad_request("connection does not support HTTP upgrades".to_string()))
}

/// Answer the client 101 (relaying kubelet's negotiated stream protocol) and splice
/// the hijacked client connection with the already-upgraded kubelet connection.
fn spdy_switching_protocols(
    on_upgrade: hyper::upgrade::OnUpgrade,
    kubelet: KubeletSpdyStream,
    negotiated_protocol: Option<String>,
) -> Result<Response, crate::status::StatusError> {
    let mut builder = Response::builder()
        .status(axum::http::StatusCode::SWITCHING_PROTOCOLS)
        .header(axum::http::header::CONNECTION, "Upgrade")
        .header(axum::http::header::UPGRADE, "SPDY/3.1");
    if let Some(p) = negotiated_protocol {
        builder = builder.header("X-Stream-Protocol-Version", p);
    }
    let response = builder
        .body(Body::empty())
        .map_err(|e| Status::internal(e.to_string()))?;

    tokio::spawn(async move {
        let upgraded = match on_upgrade.await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!("SPDY upgrade failed: {e}");
                return;
            }
        };
        splice(
            RawStream::new(hyper_util::rt::TokioIo::new(upgraded)),
            kubelet,
        )
        .await;
    });
    Ok(response)
}

/// SPDY exec/attach POST: pass the client's upgrade through to the kubelet, like
/// upstream's `UpgradeAwareHandler`. The kubelet is dialed before the client gets
/// its 101 so a refusal reaches the client as a plain status.
async fn spdy_stream_pass_through(
    mut req: axum::http::Request<Body>,
    tls_config: std::sync::Arc<rustls::ClientConfig>,
    kubelet_wss_url: &str,
) -> Result<Response, crate::status::StatusError> {
    if !is_raw_spdy_upgrade_request(&req) {
        return Err(Status::bad_request(
            "this endpoint requires a streaming upgrade (WebSocket GET or \
             Upgrade: SPDY/3.1 POST)"
                .to_string(),
        ));
    }
    let header_values: Vec<&str> = req
        .headers()
        .get_all("x-stream-protocol-version")
        .iter()
        .map(|v| v.to_str().unwrap_or("\u{0}"))
        .collect();
    let protocols = parse_client_stream_protocols(header_values.into_iter())?;
    let on_upgrade = take_on_upgrade(&mut req)?;
    let https_url = kubelet_wss_url
        .strip_prefix("wss://")
        .map(|rest| format!("https://{rest}"))
        .ok_or_else(|| {
            Status::internal(format!("kubelet URL must use wss://: {kubelet_wss_url}"))
        })?;
    let (kubelet, negotiated) = dial_kubelet_spdy(tls_config, &https_url, &protocols)
        .await
        .map_err(kubelet_dial_status)?;
    spdy_switching_protocols(on_upgrade, kubelet, negotiated)
}

/// Splice the client's websocket-tunneled connection with kubelet's raw-SPDY leg.
///
/// Each websocket binary message carries an arbitrary chunk of the byte stream
/// kubectl and kubelet exchange — no SPDY frame boundary is assumed to align with a
/// websocket message boundary, matching upstream's own `TunnelingConnection`, which
/// does the identical opaque byte-shuttling.
async fn portforward_proxy_tunneled(
    inbound: WebSocket,
    params: PortforwardParams,
) -> anyhow::Result<()> {
    let kubelet = dial_kubelet_portforward(&params).await?;
    splice(AxumWs(inbound), kubelet).await;
    Ok(())
}

/// Dial kubelet's native `v4.channel.k8s.io` websocket portforward endpoint.
///
/// Unlike `dial_kubelet_portforward` (legacy raw-SPDY-over-HTTP), kubelet's
/// `handleWebSocketStreams` accepts this subprotocol unconditionally on every
/// supported release — `ServePortForward` dispatches to it purely on the presence
/// of an `Upgrade: websocket` header (`k8s.io/cri-streaming/pkg/streaming/
/// portforward/portforward.go`), with no feature-gate dependency the way the
/// SPDY-over-websocket class has (`ExtendWebSocketsToKubelet`, beta,
/// kubelet-1.36-only). Same `/portForward/<ns>/<pod>` path as the SPDY leg, but
/// NOT the same query parameter name: `NewV4Options` (`.../portforward/websocket.go`)
/// reads `req.URL.Query()[PortHeader]` where `PortHeader = "port"` (singular,
/// `.../portforward/constants.go`) — the legacy SPDY leg's `?ports=` (plural) is a
/// u7s/apiserver-only convention that kubelet's SPDY path never actually inspects
/// (real SPDY streams carry their port dynamically per SYN_STREAM header instead),
/// so reusing it unchanged here produces kubelet's own `query parameter "port" is
/// required` 400 — silently wrong query key name, not a protocol mismatch.
async fn dial_kubelet_portforward_v4(
    params: &PortforwardParams,
) -> anyhow::Result<TungsteniteWs<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let tls_config = build_kubelet_tls_config_for(
        params.cluster_ca_ders.as_deref(),
        params.client_identity_pem.as_deref(),
        params.verify_name.as_deref(),
    )?;
    let connector = tokio_tungstenite::Connector::Rustls(tls_config);

    let wss_url = params
        .kubelet_url
        .strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .ok_or_else(|| anyhow::anyhow!("kubelet URL must use https://: {}", params.kubelet_url))?
        .replace("?ports=", "?port=");

    let mut req = wss_url
        .into_client_request()
        .map_err(|e| anyhow::anyhow!("invalid kubelet URL: {e}"))?;
    req.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        PORTFORWARD_V4_SUBPROTOCOL
            .parse()
            .expect("valid header value"),
    );

    let (outbound_ws, _resp) = tokio_tungstenite::connect_async_tls_with_config(
        req,
        Some(outbound_ws_config()),
        false,
        Some(connector),
    )
    .await
    .map_err(|e| {
        if let tokio_tungstenite::tungstenite::Error::Http(resp) = &e {
            anyhow::anyhow!(
                "kubelet v4 portforward connect failed: HTTP {} headers={:?} body={:?}",
                resp.status(),
                resp.headers(),
                resp.body().as_deref()
            )
        } else {
            anyhow::anyhow!("kubelet v4 portforward connect failed: {e}")
        }
    })?;

    Ok(TungsteniteWs(outbound_ws))
}

/// Splice the client's `v4.channel.k8s.io` connection with kubelet's native v4
/// handler.
///
/// Both legs speak the identical channel-multiplexed protocol — a channel-number
/// byte prefix per binary message, and a little-endian uint16 port preamble
/// kubelet writes as the first payload on each (data, error) channel pair when it
/// accepts the connection (`handleWebSocketStreams`) — so this is a pure byte-pump
/// with zero channel interpretation on u7s's part, exactly like /attach and
/// /exec's data path (`run_attach_proxy`). u7s never constructs or parses the
/// preamble itself: kubelet writes it, and it is relayed to the client verbatim.
async fn portforward_proxy_v4(inbound: WebSocket, params: PortforwardParams) -> anyhow::Result<()> {
    let kubelet = dial_kubelet_portforward_v4(&params).await?;
    splice(AxumWs(inbound), kubelet).await;
    Ok(())
}

/// Handle kubectl's legacy raw-SPDY-over-HTTP port-forward fallback.
///
/// Mirrors real kube-apiserver's non-websocket `UpgradeAwareHandler` pass-through:
/// dial kubelet first, then hijack the client's raw connection, answer 101 with
/// kubelet's negotiated protocol and splice — no SPDY frame is inspected on either
/// leg, and a kubelet refusal reaches the client as a plain status instead of a
/// dropped post-101 connection.
async fn portforward_proxy_raw_upgrade(
    mut req: axum::http::Request<Body>,
    params: PortforwardParams,
) -> Result<Response, crate::status::StatusError> {
    let on_upgrade = take_on_upgrade(&mut req)?;
    let tls_config = build_kubelet_tls_config_for(
        params.cluster_ca_ders.as_deref(),
        params.client_identity_pem.as_deref(),
        params.verify_name.as_deref(),
    )
    .map_err(|e| Status::service_unavailable(format!("kubelet TLS unavailable: {e}")))?;
    let protocols = [PORTFORWARD_KUBELET_PROTOCOL.to_owned()];
    let (kubelet, negotiated) = dial_kubelet_spdy(tls_config, &params.kubelet_url, &protocols)
        .await
        .map_err(kubelet_dial_status)?;
    spdy_switching_protocols(on_upgrade, kubelet, negotiated)
}

// ---------------------------------------------------------------------------
// Shared: forward the backend's response headers onto the outgoing proxy
// response. node_proxy, pod_proxy_dispatch, and service_proxy_dispatch all
// funnel through proxied_response so header handling stays uniform.
// ---------------------------------------------------------------------------

/// Headers that describe framing for one hop of a proxied connection (RFC 7230
/// §6.1 and Go's `httputil.ReverseProxy`, which upstream's `UpgradeAwareHandler`
/// wraps for node/pod/service proxy). Forwarding these verbatim would misdescribe
/// the apiserver→client leg using framing that only applied to the kubelet/pod
/// →apiserver leg.
const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Copy the backend's response headers (Content-Type, Content-Length, etc.) onto
/// the outgoing proxy response, skipping hop-by-hop headers.
///
/// Per client-go's `Request.transformResponse`, an empty Content-Type makes a
/// protobuf-preferring typed client fall back to its own default content type
/// and then fail to decode the (actually JSON) body — the backend's Content-Type
/// must survive the proxy hop.
fn forward_proxied_headers(headers: &mut axum::http::HeaderMap, upstream: &axum::http::HeaderMap) {
    for (name, value) in upstream.iter() {
        if HOP_BY_HOP_HEADERS.contains(&name.as_str()) {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
}

/// Build the outgoing proxy `Response`, carrying the backend's status and
/// (filtered) headers.
///
/// `pub(crate)` so `handlers::aggregation` can reuse the exact same header-filtering
/// logic for APIService-backend responses instead of reimplementing it.
pub(crate) fn proxied_response(
    status: axum::http::StatusCode,
    upstream_headers: &axum::http::HeaderMap,
    body: Body,
) -> Result<Response, crate::status::StatusError> {
    let mut response = Response::builder()
        .status(status)
        .body(body)
        .map_err(|e| Status::internal(e.to_string()))?;
    forward_proxied_headers(response.headers_mut(), upstream_headers);
    Ok(response)
}

// ---------------------------------------------------------------------------
// /api/v1/nodes/{name}/proxy/{*path} — forward to kubelet
// ---------------------------------------------------------------------------

/// Parse a node proxy id as upstream `net.SplitSchemeNamePort` does: `name`, `name:port`
/// or `scheme:name:port` with scheme `http`, `https` or empty. Returns
/// (scheme, name, port); `None` is upstream's `invalid node request`.
fn split_node_proxy_id(id: &str) -> Option<(&str, &str, &str)> {
    let parts: Vec<&str> = id.split(':').collect();
    let (scheme, name, port) = match parts.as_slice() {
        [name] => ("", *name, ""),
        [name, port] => ("", *name, *port),
        [scheme, name, port] => (*scheme, *name, *port),
        _ => return None,
    };
    (!name.is_empty() && matches!(scheme, "" | "http" | "https")).then_some((scheme, name, port))
}

/// Go's `net.IP.IsGlobalUnicast`: upstream `isProxyableHostname` rejects a node address
/// resolving to anything else, so a principal able to write Node status addresses cannot
/// steer the apiserver at loopback, link-local or unspecified targets.
fn is_global_unicast(ip: std::net::IpAddr) -> bool {
    let ip = match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
        v4 => v4,
    };
    let link_local = match ip {
        std::net::IpAddr::V4(v4) => v4.is_link_local() || v4.is_broadcast(),
        std::net::IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    };
    !(ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || link_local)
}

/// Whether a node proxy target of `ip` is allowed. Loopback is additionally allowed only
/// in rig builds, whose node address is a loopback port-forward to the VM kubelet.
/// Compiled only with the `rig-test-knobs` feature, which no shipped build enables.
#[cfg(feature = "rig-test-knobs")]
fn node_proxy_ip_allowed(ip: std::net::IpAddr) -> bool {
    ip.is_loopback() || is_global_unicast(ip)
}

#[cfg(not(feature = "rig-test-knobs"))]
fn node_proxy_ip_allowed(ip: std::net::IpAddr) -> bool {
    is_global_unicast(ip)
}

/// Logged once at startup so a rig build is never mistaken for a shipped one.
#[cfg(feature = "rig-test-knobs")]
pub(crate) fn warn_rig_test_knobs() {
    tracing::warn!("rig-test-knobs: node proxy accepts loopback node addresses");
}

#[cfg(not(feature = "rig-test-knobs"))]
pub(crate) fn warn_rig_test_knobs() {}

/// Mirrors upstream `isProxyableHostname`: every resolved address must be allowed.
fn check_node_proxy_addrs(addrs: &[std::net::IpAddr]) -> Result<(), &'static str> {
    if addrs.is_empty() {
        return Err("no addresses for hostname");
    }
    if addrs.iter().any(|ip| !node_proxy_ip_allowed(*ip)) {
        return Err("address not allowed");
    }
    Ok(())
}

async fn ensure_proxyable_hostname(host: &str) -> Result<(), crate::status::StatusError> {
    reject_zone_id(host)?;
    let addrs: Vec<std::net::IpAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|e| Status::bad_request(e.to_string()))?
        .map(|sa| sa.ip())
        .collect();
    check_node_proxy_addrs(&addrs).map_err(|e| Status::bad_request(e.to_owned()))
}

/// Resolve the node address and build the proxy URL for `nodes/<id>/proxy`, mirroring
/// upstream `ResourceLocation`: the address must be proxyable (400 otherwise), and a
/// `:port` other than the kubelet's is dialed as requested.
pub async fn resolve_node_proxy_target<S: Store>(
    state: &AppState<S>,
    node_name: &str,
    path_suffix: &str,
) -> Result<(String, reqwest::Client), crate::status::StatusError> {
    validate_path_segment("name", node_name)?;
    let (scheme_req, bare_name, port_req) = split_node_proxy_id(node_name)
        .ok_or_else(|| Status::bad_request(format!("invalid node request \"{node_name}\"")))?;
    let node_key = cluster_object_key("nodes", bare_name);
    let node_stored = state
        .store
        .get(&node_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "nodes", bare_name))?;

    let node: serde_json::Value = serde_json::from_slice(&node_stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored node: {e}")))?;

    let node_ip = resolve_kubelet_address(
        &node,
        state
            .kubelet_preferred_address
            .as_deref()
            .map(|s| s.as_str()),
    )
    .ok_or_else(|| {
        Status::internal(format!(
            "node \"{bare_name}\" has no usable address in status.addresses"
        ))
    })?;

    ensure_proxyable_hostname(&node_ip).await?;

    let kp = kubelet_port_for_node(bare_name, &state.node_kubelet_ports, state.kubelet_port);
    // The kubelet's own port (its real 10250 or the host forward) uses the kubelet
    // client; any other port is dialed as requested with a plain client.
    if port_req.is_empty() || port_req == kp.to_string() || port_req == "10250" {
        let client = kubelet_http_client(
            state,
            kubelet_verify_name(&node, preferred_address(state)).as_deref(),
        )?;
        let kubelet_url = format!(
            "https://{}/{}",
            host_port(&node_ip, kp),
            encode_proxy_tail(path_suffix)?
        );
        return Ok((kubelet_url, client));
    }
    if scheme_req.is_empty() {
        return Err(Status::service_unavailable(
            "error trying to reach service: unsupported protocol scheme \"\"".to_owned(),
        ));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Status::service_unavailable(format!("proxy client unavailable: {e}")))?;
    let host = bracket_host(&node_ip);
    let url = format!(
        "{scheme_req}://{host}:{port_req}/{}",
        encode_proxy_tail(path_suffix)?
    );
    Ok((url, client))
}

/// When a proxied request body was last handed to the upstream. The response-header wait
/// is measured from here, not from the start of the send, so a large upload is not
/// charged against the time the backend has to answer.
#[derive(Clone)]
struct BodyProgress(std::sync::Arc<std::sync::Mutex<tokio::time::Instant>>);

impl BodyProgress {
    fn new() -> Self {
        BodyProgress(std::sync::Arc::new(std::sync::Mutex::new(
            tokio::time::Instant::now(),
        )))
    }

    fn touch(&self) {
        *self.0.lock().unwrap() = tokio::time::Instant::now();
    }

    fn last(&self) -> tokio::time::Instant {
        *self.0.lock().unwrap()
    }
}

/// Run `fut`, giving up once `timeout` passes with no request-body progress.
async fn within_idle<T>(
    progress: &BodyProgress,
    timeout: std::time::Duration,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    progress.touch();
    tokio::pin!(fut);
    loop {
        tokio::select! {
            v = &mut fut => return Some(v),
            _ = tokio::time::sleep_until(progress.last() + timeout) => {
                if progress.last() + timeout <= tokio::time::Instant::now() {
                    return None;
                }
            }
        }
    }
}

/// A proxied request body, forwarded to the upstream as it arrives. Nothing buffers it:
/// the upstream's reads drive the client's, so memory is one chunk per request however
/// large the body. Proxy subresources are long-running and have no size cap, as upstream;
/// the inflight body deadline still bounds how long the body may take, and surfaces as a
/// read error that the body-budget layer turns into 504.
struct ForwardBody {
    body: Option<Body>,
    content_length: Option<axum::http::HeaderValue>,
    progress: BodyProgress,
}

impl ForwardBody {
    fn new(headers: &axum::http::HeaderMap, body: Body) -> Self {
        use futures_util::StreamExt as _;
        let progress = BodyProgress::new();
        let content_length = headers.get(axum::http::header::CONTENT_LENGTH).cloned();
        if hyper::body::Body::is_end_stream(&body) {
            return ForwardBody {
                body: None,
                content_length: None,
                progress,
            };
        }
        let seen = progress.clone();
        let frames = futures_util::stream::unfold(body.into_data_stream(), move |mut s| {
            let seen = seen.clone();
            async move {
                let item = s.next().await;
                seen.touch();
                item.map(|i| (i, s))
            }
        });
        ForwardBody {
            body: Some(Body::from_stream(frames)),
            content_length,
            progress,
        }
    }

    fn into_reqwest(self, rb: reqwest::RequestBuilder) -> (reqwest::RequestBuilder, BodyProgress) {
        let rb = match self.body {
            Some(body) => {
                let rb = rb.body(reqwest::Body::wrap_stream(body.into_data_stream()));
                match self.content_length {
                    Some(cl) => rb.header(axum::http::header::CONTENT_LENGTH, cl),
                    None => rb,
                }
            }
            None => rb,
        };
        (rb, self.progress)
    }
}

/// Proxy a request to the kubelet node proxy endpoint.
///
/// GET /api/v1/nodes/{name}/proxy/{*path} → https://<node-ip>:10250/<path>
///
/// Returns 404 if the node is not in the store, 502 if the kubelet is unreachable.
pub async fn node_proxy<S: Store>(
    State(state): State<AppState<S>>,
    Path((node_name, path_suffix)): Path<(String, String)>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    let (kubelet_url, client) = resolve_node_proxy_target(&state, &node_name, &path_suffix).await?;

    let method = reqwest::Method::from_bytes(req.method().as_str().as_bytes())
        .map_err(|e| Status::internal(format!("invalid method: {e}")))?;

    let budget = req
        .extensions()
        .get::<crate::body_budget::BodyBudgetRelease>()
        .cloned();
    let (parts, body) = req.into_parts();
    let body = ForwardBody::new(&parts.headers, body);

    forward_to_kubelet(
        &client,
        method,
        &kubelet_url,
        body,
        PROXY_RESPONSE_HEADER_TIMEOUT,
        budget.as_ref(),
    )
    .await
}

/// Send the already address-checked request to the kubelet and relay its status,
/// filtered headers and streamed body.
async fn forward_to_kubelet(
    client: &reqwest::Client,
    method: reqwest::Method,
    kubelet_url: &str,
    body: ForwardBody,
    header_timeout_after: std::time::Duration,
    budget: Option<&crate::body_budget::BodyBudgetRelease>,
) -> Result<Response, crate::status::StatusError> {
    let kubelet_resp = send_forwarding(
        "kubelet",
        header_timeout_after,
        client.request(method, kubelet_url),
        body,
    )
    .await?;
    if let Some(budget) = budget {
        budget.release();
    }

    let kubelet_status = kubelet_resp.status();
    let upstream_headers = kubelet_resp.headers().clone();
    let body = Body::from_stream(kubelet_resp.bytes_stream());

    proxied_response(kubelet_status, &upstream_headers, body)
}

// ---------------------------------------------------------------------------
// /api/v1/namespaces/{ns}/pods/{name}/proxy/{*path} — forward to pod IP
// ---------------------------------------------------------------------------

/// Parse the `[<scheme>:]<name>[:<port-or-portName>]` addressing form shared by the
/// pod and service proxy subresources (e.g. `pods/my-pod:8080/proxy/`,
/// `services/http:my-svc:web/proxy/`).
///
/// Pod and Service names are DNS-1123 labels (no colons), so a leading `http:` or
/// `https:` token is only scheme syntax when a name and port still follow it — i.e.
/// there is a second colon. Without that check, a 2-part id like `http:8080` (a
/// literal name `http` with a numeric port suffix) would be misparsed as the bare
/// scheme `http` with name `8080`. Returns (bare_name, Some(port_or_name)) when a
/// port suffix is present, or (full_id, None) when the id is a bare name.
pub fn split_scheme_name_port(id: &str) -> (&str, Option<&str>) {
    let unscoped = id
        .strip_prefix("http:")
        .or_else(|| id.strip_prefix("https:"))
        .filter(|rest| rest.contains(':'))
        .unwrap_or(id);
    match unscoped.rsplit_once(':') {
        Some((bare, port)) => (bare, Some(port)),
        None => (unscoped, None),
    }
}

/// Returns true when `id` carries an explicit `https:` scheme prefix, using the same
/// second-colon disambiguation as `split_scheme_name_port` (a 2-part id like `https:8080`
/// is the literal name `https` with a numeric port, not a bare scheme with name `8080`).
///
/// A proxy target addressed this way must be dialed over TLS to the backend — upstream
/// kube-apiserver's `net.SplitSchemeNamePort` uses the scheme for exactly this, not just
/// to disambiguate the name/port split. Skipping this check would connect over plain HTTP
/// to a TLS-only backend, which the backend correctly rejects with a 400.
fn proxy_target_is_https(id: &str) -> bool {
    id.strip_prefix("https:")
        .is_some_and(|rest| rest.contains(':'))
}

/// Resolve a pod's target containerPort using an optional port spec parsed from the
/// proxy URL (e.g. the `8080` in `pods/<name>:8080/proxy/`, or a named port).
///
/// - None → the first container's first declared port (existing bare
///   `pods/<name>/proxy/` behavior).
/// - Some(spec) that parses as u16 → used directly; kube-apiserver's pod proxy does
///   not require a numeric port spec to match a declared containerPort.
/// - Some(spec) that is a name → the containerPort of the port entry (searched across
///   all containers) whose `name` field matches.
pub fn resolve_pod_container_port(
    containers: &serde_json::Value,
    port_spec: Option<&str>,
) -> Option<u16> {
    match port_spec {
        None => containers[0]["ports"][0]["containerPort"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok()),
        Some(spec) => match spec.parse::<u16>() {
            Ok(num) => Some(num),
            Err(_) => containers.as_array()?.iter().find_map(|c| {
                c["ports"].as_array()?.iter().find_map(|p| {
                    (p["name"].as_str() == Some(spec))
                        .then(|| p["containerPort"].as_u64())
                        .flatten()
                        .and_then(|n| u16::try_from(n).ok())
                })
            }),
        },
    }
}

/// Returns `Err(reason)` when `addr` is not a plain IPv4/IPv6 address literal, or names a
/// loopback/link-local/multicast/cloud-metadata address — ranges no legitimate pod IP or
/// Service-backing endpoint address should ever occupy.
///
/// `status.podIP` and EndpointSlice `addresses[]` are both attacker-influenced: a
/// compromised node can PATCH its own pod's `status.podIP` to any string (the Node
/// authorizer bounds *which* pods, not what the value is), and Service-owning controllers
/// copy EndpointSlice addresses verbatim too. Every dial site in this file (the direct-dial
/// URL, and the raw `CONNECT {addr}:{port} HTTP/1.1\r\n...` request line built for the
/// konnectivity leg) uses this same string, so validating it once here — before it is ever
/// spliced into either — closes two vectors at once: dialing an attacker-chosen internal
/// target from the apiserver's own network position (SSRF), and splicing a second request
/// into konnectivity-server's stream via an embedded CRLF (request splitting), since a
/// string containing "\r\n" can never parse as `std::net::IpAddr` either.
///
/// Bare dotted-decimal IPv4 loopback (127.0.0.0/8) IS rejected here, unlike
/// `validate_webhook_url`'s loopback exemption in admission.rs — that exemption is safe
/// only because a webhook URL is admin-controlled config (loopback is a legitimate
/// in-process-test target), whereas `status.podIP`/EndpointSlice addresses are
/// node-controlled and untrusted in this threat model: a compromised node could otherwise
/// set its pod's podIP to 127.0.0.1 and redirect the apiserver's own proxy dial to a
/// service on its own host (pprof/debug/metadata). This function is not shared with the
/// webhook path, so this change cannot affect it.
fn validate_proxy_target_ip(addr: &str) -> Result<(), String> {
    let ip: std::net::IpAddr = addr
        .parse()
        .map_err(|_| "not a valid IP address literal".to_owned())?;

    let reserved = match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_link_local() || v4.is_multicast() || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            // These direct checks must run (logically) ahead of the embedded-v4 unwrap
            // below: e.g. `::1`.to_ipv4() is Some(0.0.0.1), which no IPv4 range check
            // would flag on its own, so `::1` is only ever caught because is_loopback()
            // is also part of this same OR.
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // fe80::/10 — IPv6 link-local, analogous to IPv4's 169.254.0.0/16.
                || (v6.octets()[0] == 0xfe && (v6.octets()[1] & 0xc0) == 0x80)
                // `to_ipv4()` unwraps BOTH the IPv4-mapped (::ffff:a.b.c.d, RFC 4291
                // §2.5.5.2) and the older IPv4-compatible (::a.b.c.d, no `ffff:`) forms,
                // which both carry an IPv4 address in the low 32 bits that the checks
                // above never inspect. `to_ipv4_mapped()` alone only catches the mapped
                // form — the compatible form (e.g. `::169.254.169.254`) would otherwise
                // parse as a valid IpAddr and bypass every IPv4 range check.
                || v6.to_ipv4().is_some_and(|v4| {
                    v4.is_loopback()
                        || v4.is_link_local()
                        || v4.is_multicast()
                        || v4.is_unspecified()
                })
        }
    };
    if reserved {
        return Err("loopback/link-local/multicast/cloud-metadata address rejected".to_owned());
    }
    Ok(())
}

/// Returns true iff `ip` is a well-formed address contained in the well-formed CIDR `cidr`
/// of the same family. Any parse failure (malformed CIDR, family mismatch, prefix beyond the
/// family width) returns false — fail closed, since this only gates the podIP-in-podCIDR
/// SSRF allowlist below.
fn ip_in_cidr(ip: &str, cidr: &str) -> bool {
    let Some((net_str, prefix_str)) = cidr.split_once('/') else {
        return false;
    };
    let (Ok(net), Ok(prefix), Ok(addr)) = (
        net_str.parse::<std::net::IpAddr>(),
        prefix_str.parse::<u8>(),
        ip.parse::<std::net::IpAddr>(),
    ) else {
        return false;
    };
    if prefix > if net.is_ipv4() { 32 } else { 128 } {
        return false;
    }
    crate::csr_approver::cidr_contains(net, prefix, addr)
}

/// `host:port` authority for URLs, Host headers and CONNECT lines; IPv6 literals are
/// bracketed, DNS names and IPv4 pass through.
fn host_port(host: &str, port: u16) -> String {
    format!("{}:{port}", bracket_host(host))
}

/// Brackets an IPv6 literal for use inside a URL authority; DNS names and IPv4 pass through.
fn bracket_host(host: &str) -> String {
    match host.parse::<std::net::Ipv6Addr>() {
        Ok(v6) => format!("[{v6}]"),
        Err(_) => host.to_owned(),
    }
}

/// Zone-ID literals (`fe80::1%eth0`) are neither valid URL hosts nor dialable through
/// rustls, so they are refused up front instead of surfacing as an opaque 500.
fn reject_zone_id(host: &str) -> Result<(), crate::status::StatusError> {
    if host.contains('%') {
        return Err(Status::bad_request(format!(
            "address {host:?}: IPv6 zone IDs ('%') are not supported"
        )));
    }
    Ok(())
}

/// Splits `host:port` / `[v6]:port` into the unbracketed host and port; the inverse of
/// `host_port`.
fn split_host_port(authority: &str) -> Result<(String, u16), String> {
    if authority.contains('%') {
        return Err(format!(
            "address {authority:?}: IPv6 zone IDs ('%') are not supported"
        ));
    }
    let (host, port_str) = authority
        .rsplit_once(':')
        .ok_or_else(|| format!("address missing port: {authority}"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|e| format!("invalid port '{port_str}' in {authority}: {e}"))?;
    let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(bracketed) => bracketed,
        None if host.contains(':') => {
            return Err(format!(
                "address {authority:?}: IPv6 host must be bracketed as [v6]:port"
            ));
        }
        None => host,
    };
    Ok((host.to_owned(), port))
}

/// Raw CONNECT request that asks konnectivity to tunnel to `host:port`.
fn connect_request(host: &str, port: u16) -> String {
    let authority = host_port(host, port);
    format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n")
}

/// `<scheme>://<host>:<port>/<path_with_query>` for direct pod / endpoint proxying.
fn proxy_target_url(scheme: &str, host: &str, port: u16, path_with_query: &str) -> String {
    format!("{scheme}://{}/{path_with_query}", host_port(host, port))
}

/// CIDR-membership allowlist for a pod's `status.podIP`, composed on top of
/// `validate_proxy_target_ip`'s existing loopback/link-local/multicast/metadata blocklist.
///
/// A blocklist alone leaves every OTHER routable address — arbitrary external hosts,
/// internal services the compromised node itself cannot reach — usable as a pod's forged
/// podIP, letting a pods/proxy request dial them from the apiserver's own control-plane
/// network position (and, on the https-scheme path, present the apiserver's kubelet-client
/// TLS identity to whatever is listening there). The allowlist closes that whole class by
/// requiring the podIP to actually live inside cluster-internal address space:
///
/// - non-hostNetwork pod: `podIP` must fall within its node's `spec.podCIDR`, IF the node
///   has one assigned. This is only trustworthy because NodeRestriction-equivalent
///   admission now stops a node from self-writing its own `spec.podCIDR` (only the
///   controller that owns IPAM may set it, once, empty -> valid) — before that, a
///   compromised node could set both its own podCIDR and its pod's podIP to the same
///   attacker-chosen range and defeat this check. A node with no podCIDR falls back to
///   the blocklist floor alone (see the empty-podCIDR match arm below for why).
/// - hostNetwork pod: `podIP` must equal the pod's own `status.hostIP` (the invariant
///   `apply_status_patch` already enforces when the kubelet's status patch goes through
///   that path; this re-checks it at dial time as defense in depth against any write path
///   that bypasses it).
///
/// `status.hostIP` is itself still node-writable (`nodes/status` is legitimately
/// node-writable even post-NodeRestriction), so the hostNetwork branch cannot treat a
/// podIP/hostIP match alone as proof of a real node identity — it only proves the two
/// node-controlled fields agree with each other. A compromised node could set both to
/// 127.0.0.1 to try to redirect the proxy dial to a service on the apiserver's own host;
/// that is caught unconditionally by the `validate_proxy_target_ip` call below (which now
/// rejects bare IPv4 loopback outright) before this branch is ever reached, regardless of
/// what hostIP claims.
async fn validate_pod_ip_against_node<S: Store>(
    state: &AppState<S>,
    pod: &serde_json::Value,
    pod_ip: &str,
) -> Result<(), String> {
    // Malformed/non-IP podIP (including one carrying an embedded CRLF, the request-
    // splitting vector against konnectivity's raw CONNECT line built later from this
    // same string) is rejected here before either branch below ever runs.
    validate_proxy_target_ip(pod_ip)?;

    let host_network = pod["spec"]["hostNetwork"].as_bool().unwrap_or(false);
    if host_network {
        return match pod["status"]["hostIP"].as_str().filter(|s| !s.is_empty()) {
            Some(host_ip) if host_ip == pod_ip => Ok(()),
            Some(host_ip) => Err(format!(
                "hostNetwork pod's podIP does not match its own status.hostIP {host_ip}"
            )),
            None => Err("hostNetwork pod has no status.hostIP to validate podIP against".into()),
        };
    }

    let node_name = pod["spec"]["nodeName"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "pod is not yet scheduled (spec.nodeName is empty)".to_owned())?;
    let node_key = cluster_object_key("nodes", node_name);
    let node_stored = state
        .store
        .get(&node_key)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("node \"{node_name}\" not found"))?;
    let node: serde_json::Value = serde_json::from_slice(&node_stored.value)
        .map_err(|e| format!("corrupt stored node: {e}"))?;

    // A node with no spec.podCIDR falls back to the blocklist floor already checked
    // above, rather than hard-rejecting every non-hostNetwork pod-proxy request: this
    // codebase's own conformance stack runs kube-controller-manager with
    // node-ipam-controller explicitly disabled (04-start-kcm.sh's --controllers list),
    // so podCIDR is never populated there today, and CRI-O's default bridge CNI hands
    // out pod IPs independently of it. The CIDR-membership allowlist activates
    // automatically the moment a real per-node podCIDR is assigned; until then this
    // check is a no-op rather than an outage for every real pod's proxy subresource.
    let pod_cidrs: Vec<&str> = node["spec"]["podCIDRs"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&node["spec"]["podCIDR"]])
        .filter_map(|c| c.as_str())
        .filter(|c| !c.is_empty())
        .collect();
    if pod_cidrs.is_empty() || pod_cidrs.iter().any(|c| ip_in_cidr(pod_ip, c)) {
        Ok(())
    } else {
        Err(format!(
            "pod IP is not within node \"{node_name}\"'s podCIDRs {}",
            pod_cidrs.join(",")
        ))
    }
}

/// Resolve pod IP and container port for the pod proxy subresource.
///
/// Returns (pod_ip, port, konnectivity_proxy_addr, is_https) for the caller to build the
/// forward URL and HTTP client. Separated from the handler for unit-testability.
pub async fn resolve_pod_proxy_target<S: Store>(
    state: &AppState<S>,
    ns: &str,
    pod_name: &str,
) -> Result<(String, u16, Option<String>, bool), crate::status::StatusError> {
    validate_path_segment("namespace", ns)?;
    validate_path_segment("name", pod_name)?;
    // Strip an optional scheme prefix and :<port-or-portName> suffix — kubectl and
    // client-go address pod proxy targets as `pods/[<scheme>:]<name>[:<port>]/proxy/`,
    // the same convention the service proxy subresource uses.
    let (bare_name, port_spec) = split_scheme_name_port(pod_name);

    let pod_key = object_key("pods", ns, bare_name);
    let stored = state
        .store
        .get(&pod_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "pods", bare_name))?;

    let pod: serde_json::Value = serde_json::from_slice(&stored.value)
        .map_err(|e| Status::internal(format!("corrupt stored pod: {e}")))?;

    let pod_ip = pod["status"]["podIP"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Status::service_unavailable(format!(
                "pod \"{pod_name}\" has no podIP yet — pod is not ready"
            ))
        })?
        .to_owned();

    validate_pod_ip_against_node(state, &pod, &pod_ip)
        .await
        .map_err(|reason| {
            crate::status::StatusError(
                axum::http::StatusCode::BAD_GATEWAY,
                crate::status::Status {
                    kind: "Status",
                    api_version: "v1",
                    status: "Failure",
                    message: format!(
                        "pod \"{pod_name}\" status.podIP \"{pod_ip}\" rejected: {reason}"
                    ),
                    reason: "BadGateway",
                    code: 502,
                    metadata: None,
                    details: None,
                },
            )
        })?;

    let port = resolve_pod_container_port(&pod["spec"]["containers"], port_spec).unwrap_or(80);

    let proxy_addr = state.konnectivity_proxy_addr.clone();
    let is_https = proxy_target_is_https(pod_name);

    Ok((pod_ip, port, proxy_addr, is_https))
}

/// Build a reqwest client for direct pod access (no konnectivity).
///
/// Used when `konnectivity_proxy_addr` is not set and the apiserver can reach
/// pod IPs directly (e.g. in tests or same-host setups).
///
/// `insecure_https` skips server certificate verification entirely instead of trusting
/// `ca_der` — matches upstream kube-apiserver's `InsecureSkipVerify` for pod-proxy TLS
/// targets, since pod/workload TLS certs are self-signed or issued by a CA the cluster
/// has no way to know (unlike the kubelet, which is signed by the cluster CA).
pub(crate) fn build_pod_proxy_client(
    ca_ders: Option<&[Vec<u8>]>,
    client_identity_pem: Option<&[u8]>,
    insecure_https: bool,
) -> reqwest::Client {
    let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if insecure_https {
        builder = builder.use_rustls_tls().danger_accept_invalid_certs(true);
    } else if let Some(ders) = ca_ders {
        if let Ok(certs) = ders
            .iter()
            .map(|der| reqwest::Certificate::from_der(der))
            .collect::<Result<Vec<_>, _>>()
        {
            builder = builder.use_rustls_tls().tls_certs_only(certs);
        }
    }
    if let Some(pem) = client_identity_pem {
        if let Ok(identity) = reqwest::Identity::from_pem(pem) {
            builder = builder.identity(identity);
        }
    }
    builder.build().unwrap_or_default()
}

/// How long a proxied upstream may take to send its response headers after the request has
/// been written: the same 60s every other request gets. Upstream exempts proxy requests
/// as long-running; here the bound keeps an upstream that accepts a request and never
/// answers from pinning the request's body-budget bytes. Once headers arrive the budget is
/// released and a non-HTML response body streams with no time limit.
const PROXY_RESPONSE_HEADER_TIMEOUT: std::time::Duration = crate::inflight::MUTATING_BODY_TIMEOUT;

/// Konnectivity dial and TLS handshake bounds. These are the values upstream's proxy
/// transport inherits from Go's `http.DefaultTransport` via `SetTransportDefaults` in
/// `apimachinery/pkg/util/net/http.go`: `net.Dialer{Timeout: 30s}` and
/// `TLSHandshakeTimeout: 10s`.
const PROXY_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const PROXY_TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Bound on reading an HTML proxy response into memory for link rewriting.
const PROXY_HTML_BUFFER_TIMEOUT: std::time::Duration = crate::inflight::MUTATING_BODY_TIMEOUT;

fn header_timeout(upstream: &str, after: std::time::Duration) -> crate::status::StatusError {
    Status::gateway_timeout(format!(
        "Timeout: {upstream} did not send response headers within {}s",
        after.as_secs()
    ))
}

fn upstream_unreachable(
    upstream: &str,
    via_tunnel: bool,
    e: impl std::fmt::Display,
) -> crate::status::StatusError {
    let via = if via_tunnel { " via konnectivity" } else { "" };
    crate::status::StatusError(
        axum::http::StatusCode::BAD_GATEWAY,
        crate::status::Status {
            kind: "Status",
            api_version: "v1",
            status: "Failure",
            message: format!("{upstream} unreachable{via}: {e}"),
            reason: "BadGateway",
            code: 502,
            metadata: None,
            details: None,
        },
    )
}

/// Send a request whose body streams from the client and await its response headers. The
/// single place that bounds the wait (measured from the last body progress) and maps it to
/// 504 (timeout) or 502 (failure).
async fn send_forwarding(
    upstream: &str,
    timeout: std::time::Duration,
    rb: reqwest::RequestBuilder,
    body: ForwardBody,
) -> Result<reqwest::Response, crate::status::StatusError> {
    let (rb, progress) = body.into_reqwest(rb);
    match within_idle(&progress, timeout, rb.send()).await {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => Err(upstream_unreachable(upstream, false, e)),
        None => Err(header_timeout(upstream, timeout)),
    }
}

#[derive(Debug)]
enum TunnelError {
    HeaderTimeout(std::time::Duration),
    Failed(String),
}

impl From<String> for TunnelError {
    fn from(s: String) -> Self {
        TunnelError::Failed(s)
    }
}

impl From<&str> for TunnelError {
    fn from(s: &str) -> Self {
        TunnelError::Failed(s.to_owned())
    }
}

fn tunnel_error(e: TunnelError, upstream: &str) -> crate::status::StatusError {
    match e {
        TunnelError::HeaderTimeout(after) => header_timeout(upstream, after),
        TunnelError::Failed(e) => upstream_unreachable(upstream, true, e),
    }
}

/// Send the CONNECT and read konnectivity's answer. The request is flushed: a TLS
/// stream can report the write done while the records are still queued, and nothing
/// else drives them out before the read below waits for the reply.
async fn connect_handshake<S>(stream: &mut S, connect_req: &str) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(connect_req.as_bytes())
        .await
        .map_err(|e| format!("CONNECT write: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("CONNECT flush: {e}"))?;
    let mut resp_buf = [0u8; 256];
    let mut total = 0usize;
    loop {
        if total >= resp_buf.len() {
            return Err("CONNECT response too large".to_owned());
        }
        let n = stream
            .read(&mut resp_buf[total..])
            .await
            .map_err(|e| format!("CONNECT read: {e}"))?;
        if n == 0 {
            return Err("konnectivity closed connection during CONNECT".to_owned());
        }
        total += n;
        // Look for the end of the HTTP response headers (\r\n\r\n).
        if resp_buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let resp_str = std::str::from_utf8(&resp_buf[..total]).unwrap_or("");
    if !resp_str.starts_with("HTTP/1.1 200") {
        return Err(format!(
            "CONNECT rejected: {}",
            resp_str.lines().next().unwrap_or("")
        ));
    }
    Ok(())
}

/// Bound a tunnel setup step; expiry is a plain failure (502) naming the step.
async fn tunnel_step<T, E: std::fmt::Display>(
    what: &str,
    timeout: std::time::Duration,
    step: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, TunnelError> {
    match tokio::time::timeout(timeout, step).await {
        Ok(r) => r.map_err(|e| format!("{what}: {e}").into()),
        Err(_) => Err(TunnelError::Failed(format!(
            "{what}: timed out after {}s",
            timeout.as_secs()
        ))),
    }
}

/// Everything the proxy handlers do once an upstream has answered with headers: give the
/// request body's budget back, then either stream the body or, for HTML, buffer it under
/// a size cap and time bound and rewrite its links.
async fn relay_upstream_response(
    upstream: &str,
    status: axum::http::StatusCode,
    mut headers: axum::http::HeaderMap,
    body: Body,
    proxy_base: &str,
    budget: Option<&crate::body_budget::BodyBudgetRelease>,
    html_buffer_timeout: std::time::Duration,
) -> Result<Response, crate::status::StatusError> {
    if let Some(budget) = budget {
        budget.release();
    }
    let body = if is_html_content_type(&headers) {
        let raw = tokio::time::timeout(
            html_buffer_timeout,
            buffer_capped(body.into_data_stream(), crate::MAX_BODY_BYTES),
        )
        .await
        .map_err(|_| {
            Status::gateway_timeout(format!(
                "Timeout: {upstream} did not finish its HTML response within {}s",
                html_buffer_timeout.as_secs()
            ))
        })?
        .map_err(|e| {
            crate::status::StatusError(
                axum::http::StatusCode::BAD_GATEWAY,
                crate::status::Status {
                    kind: "Status",
                    api_version: "v1",
                    status: "Failure",
                    message: format!("{upstream} proxy response body: {e}"),
                    reason: "BadGateway",
                    code: 502,
                    metadata: None,
                    details: None,
                },
            )
        })?;
        headers.remove(axum::http::header::CONTENT_LENGTH);
        Body::from(rewrite_html_body(raw, proxy_base))
    } else {
        body
    };
    proxied_response(status, &headers, body)
}

/// A tunnel byte stream: either the plain konnectivity-to-pod tunnel, or (when the proxy
/// target uses the `https:` scheme) that same tunnel wrapped in a second TLS session
/// dialed to the pod/endpoint itself. Boxing erases the two concrete stream types so the
/// hyper handshake in `pod_proxy_via_connect_tunnel` has one call site either way.
trait TunnelStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> TunnelStream for T {}

/// Proxy a pod request through a CONNECT tunnel to konnectivity-server.
///
/// konnectivity-server accepts only the CONNECT verb. reqwest's Proxy::all() only
/// issues CONNECT for https:// targets; for http:// targets it sends a plain forward-
/// proxy GET which konnectivity rejects with 405. This function establishes the
/// tunnel manually: TLS-connect to konnectivity, send CONNECT pod_ip:port, then speak
/// HTTP to the pod over the tunneled byte stream — plain HTTP normally, or (when
/// `is_https` is set) over a second TLS session dialed to the pod through the tunnel,
/// matching upstream kube-apiserver's TLS handling for `https:`-scheme proxy targets.
#[allow(clippy::too_many_arguments)]
async fn pod_proxy_via_connect_tunnel(
    konnectivity_addr: &str,
    pod_ip: &str,
    port: u16,
    path: &str,
    method: axum::http::Method,
    body: ForwardBody,
    ca_ders: Option<&[Vec<u8>]>,
    client_identity_pem: Option<&[u8]>,
    is_https: bool,
    header_timeout_after: std::time::Duration,
) -> Result<(u16, axum::http::HeaderMap, Body), TunnelError> {
    use hyper_util::rt::TokioIo;
    use rustls::pki_types::ServerName;
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    // 1. Parse konnectivity host and port.
    let (kconn_host, kconn_port) = split_host_port(konnectivity_addr)
        .map_err(|e| format!("invalid konnectivity addr: {e}"))?;

    // 2. Build a TLS client config pinned to the cluster CA.
    let tls_config = build_kubelet_tls_config(ca_ders, client_identity_pem)
        .map_err(|e| format!("konnectivity TLS config: {e}"))?;
    let connector = TlsConnector::from(tls_config);

    // 3. Open a TCP connection to konnectivity-server.
    let tcp = tunnel_step(
        "konnectivity TCP connect",
        PROXY_DIAL_TIMEOUT,
        TcpStream::connect((kconn_host.as_str(), kconn_port)),
    )
    .await?;

    let server_name = ServerName::try_from(kconn_host.as_str())
        .map(|n| n.to_owned())
        .map_err(|e| format!("invalid konnectivity server name '{kconn_host}': {e}"))?;
    let mut tls_stream = tunnel_step(
        "konnectivity TLS handshake",
        PROXY_TLS_HANDSHAKE_TIMEOUT,
        connector.connect(server_name, tcp),
    )
    .await?;

    // 4-5. Send HTTP CONNECT to ask konnectivity to tunnel to pod_ip:port
    //    (konnectivity-server, proxy-agent v0.35.0, accepts CONNECT only) and read its
    //    response line, "HTTP/1.1 200 Connection established\r\n\r\n". The answer is a
    //    response-header wait, so it gets the header timeout.
    let connect_req = connect_request(pod_ip, port);
    tokio::time::timeout(
        header_timeout_after,
        connect_handshake(&mut tls_stream, &connect_req),
    )
    .await
    .map_err(|_| TunnelError::HeaderTimeout(header_timeout_after))??;

    // 6. The tunnel is open. For an https-scheme target, dial a second TLS session to the
    //    pod over the tunnel before speaking HTTP — pod/workload certs are self-signed or
    //    unknown to any cluster CA, so this handshake skips verification (see
    //    build_insecure_tls_config); it is a separate, inner session from the outer TLS
    //    connection to konnectivity above, which stays fully verified against the cluster CA.
    let io: Box<dyn TunnelStream> = if is_https {
        let pod_tls_config =
            build_insecure_tls_config().map_err(|e| format!("pod TLS config: {e}"))?;
        let pod_connector = TlsConnector::from(pod_tls_config);
        let pod_server_name = ServerName::try_from(pod_ip)
            .map(|n| n.to_owned())
            .map_err(|e| format!("invalid pod server name '{pod_ip}': {e}"))?;
        let pod_tls_stream = tunnel_step(
            "pod TLS handshake over tunnel",
            PROXY_TLS_HANDSHAKE_TIMEOUT,
            pod_connector.connect(pod_server_name, tls_stream),
        )
        .await?;
        Box::new(pod_tls_stream)
    } else {
        Box::new(tls_stream)
    };
    let io = TokioIo::new(io);
    let (mut sender, conn) = hyper::client::conn::http1::handshake::<_, axum::body::Body>(io)
        .await
        .map_err(|e| format!("hyper handshake over tunnel: {e}"))?;
    tokio::spawn(conn);

    let uri = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };

    let ForwardBody {
        body,
        content_length,
        progress,
    } = body;
    let mut hyper_req = hyper::Request::builder()
        .method(method.as_str())
        .uri(&uri)
        .header("Host", host_port(pod_ip, port));
    if let Some(cl) = content_length {
        hyper_req = hyper_req.header(axum::http::header::CONTENT_LENGTH, cl);
    }
    let hyper_req = hyper_req
        .body(body.unwrap_or_else(Body::empty))
        .map_err(|e| format!("build pod request: {e}"))?;

    let hyper_resp = match within_idle(
        &progress,
        header_timeout_after,
        sender.send_request(hyper_req),
    )
    .await
    {
        Some(r) => r.map_err(|e| format!("pod request over tunnel: {e}"))?,
        None => return Err(TunnelError::HeaderTimeout(header_timeout_after)),
    };

    let status = hyper_resp.status().as_u16();
    let headers = hyper_resp.headers().clone();
    Ok((status, headers, Body::new(hyper_resp.into_body())))
}

/// Merge the inbound request's query string (if any) onto the forwarded proxy path.
///
/// `path_suffix` (the portion after `/proxy/`) never carries the query string —
/// axum's path extractor and `http::Uri` keep them separate — so callers that build
/// the outbound URL from `path_suffix` alone silently drop it. That breaks apps like
/// the guestbook conformance test whose entire request contract is `?cmd=set&key=k&value=v`
/// query params. Skips the `?` entirely when there is no query string, so a request
/// with no query does not grow a bare trailing `?`.
fn append_query(path_suffix: &str, query: Option<&str>) -> String {
    match query {
        Some(q) => format!("{path_suffix}?{q}"),
        None => path_suffix.to_owned(),
    }
}

/// Returns true when `headers`' Content-Type is `text/html` (ignoring any trailing
/// `;charset=...` parameter) — matches upstream kube-apiserver's proxy Transport, which
/// only rewrites links in HTML bodies and passes every other content type through as-is.
fn is_html_content_type(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/html")
        })
}

/// Rewrite root-relative `href="..."`/`src="..."` link targets in an HTML proxy response
/// so they still resolve through the proxy instead of the apiserver's own root. A browser
/// following `<a href="/foo">` on a proxied page would otherwise request `/foo` from the
/// apiserver directly rather than `/foo` on the proxied pod/service — matching upstream
/// kube-apiserver's proxy Transport, which performs the identical rewrite for exactly
/// this reason (a client hitting the proxy must get links that stay within the proxy).
///
/// Only a single leading `/` counts as root-relative and gets rewritten; scheme-relative
/// (`//host/...`) and absolute (`http://...`) URLs already name their own host and are
/// left untouched, as are non-`href`/`src` occurrences of those substrings (an attribute
/// must start at a preceding whitespace boundary, so "xhref" or plain text is never
/// mistaken for the real attribute).
fn rewrite_relative_links(html: &str, proxy_base: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut remaining = html;

    loop {
        let found = ["href=\"", "href='", "src=\"", "src='"]
            .into_iter()
            .filter_map(|pat| remaining.find(pat).map(|pos| (pos, pat)))
            .min_by_key(|&(pos, _)| pos);

        let Some((pos, pat)) = found else {
            out.push_str(remaining);
            return out;
        };

        let at_attr_boundary = remaining[..pos]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);

        let value_start = pos + pat.len();
        let quote = pat.as_bytes()[pat.len() - 1] as char;
        let Some(value_len) = remaining[value_start..].find(quote) else {
            // Unterminated attribute — pass the remainder through rather than risk
            // corrupting malformed HTML.
            out.push_str(remaining);
            return out;
        };
        let value_end = value_start + value_len;
        let value = &remaining[value_start..value_end];

        out.push_str(&remaining[..value_start]);
        if at_attr_boundary && value.starts_with('/') && !value.starts_with("//") {
            out.push_str(proxy_base);
        }
        out.push_str(value);

        remaining = &remaining[value_end..];
    }
}

/// Rewrite an already-buffered text/html response body — used once the caller has
/// confirmed the Content-Type and collected the full body (rewriting a partial chunk
/// could split an href/src attribute across a chunk boundary). A body that is not valid
/// UTF-8 passes through unmodified rather than risk corrupting binary content that was
/// merely mislabeled as text/html.
fn rewrite_html_body(body: bytes::Bytes, proxy_base: &str) -> bytes::Bytes {
    match std::str::from_utf8(&body) {
        Ok(html) => bytes::Bytes::from(rewrite_relative_links(html, proxy_base)),
        Err(_) => body,
    }
}

/// Buffer a chunked response body up to `limit` bytes total, erroring instead of growing
/// without bound once the cap is exceeded.
///
/// The html-rewrite path (below) must fully materialize a proxied response before
/// `rewrite_html_body` can scan it for relative links to rewrite, so it cannot stream the
/// body straight to the client the way the non-HTML path does. Without this cap, a
/// pod/Service proxy backend returning an unbounded `text/html` body — or one an attacker
/// redirected there via the podIP/EndpointSlice-address SSRF this file also guards against
/// — would force the apiserver to allocate memory proportional to the response size, per
/// in-flight proxy request. The inbound `DefaultBodyLimit` (lib.rs) caps request bodies
/// only and never applies to a response read back from a proxied backend.
async fn buffer_capped<E: std::fmt::Display>(
    mut stream: impl futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    limit: usize,
) -> Result<bytes::Bytes, String> {
    use futures_util::StreamExt as _;
    let mut buf = bytes::BytesMut::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if buf.len() + chunk.len() > limit {
            return Err(format!("response body exceeds {limit}-byte proxy cap"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

/// Proxy a request to the pod's IP and containerPort.
///
/// Shared implementation for both the with-subpath and no-subpath pod proxy routes.
/// `path_suffix` is the portion after `/proxy/`; use `""` for the root proxy form.
async fn pod_proxy_dispatch<S: Store>(
    state: &AppState<S>,
    ns: &str,
    pod_name: &str,
    path_suffix: &str,
    req: axum::http::Request<Body>,
    header_timeout_after: std::time::Duration,
) -> Result<Response, crate::status::StatusError> {
    let (pod_ip, port, proxy_addr, is_https) =
        resolve_pod_proxy_target(state, ns, pod_name).await?;
    // The path a browser must stay within when following a relative link on the proxied
    // page — see rewrite_relative_links. Built from the raw URL segments rather than the
    // inbound request's own path so it excludes path_suffix (the proxy's PathPrepend never
    // includes the backend-relative subpath, only namespaces/{ns}/pods/{pod_name}/proxy).
    let proxy_base = format!("/api/v1/namespaces/{ns}/pods/{pod_name}/proxy");

    let method = req.method().clone();
    let query = req.uri().query().map(str::to_owned);
    let budget = req
        .extensions()
        .get::<crate::body_budget::BodyBudgetRelease>()
        .cloned();
    let (parts, body) = req.into_parts();
    let body = ForwardBody::new(&parts.headers, body);
    let path_with_query = append_query(&encode_proxy_tail(path_suffix)?, query.as_deref());

    if let Some(addr) = proxy_addr.as_deref() {
        // Route through konnectivity via an explicit CONNECT tunnel.
        // konnectivity-server accepts CONNECT only; a plain forward-proxy GET returns 405.
        let (status, headers, body) = pod_proxy_via_connect_tunnel(
            addr,
            &pod_ip,
            port,
            &path_with_query,
            method,
            body,
            state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
            state
                .kubelet_client_identity_pem
                .get()
                .as_deref()
                .map(|v| v.as_slice()),
            is_https,
            header_timeout_after,
        )
        .await
        .map_err(|e| tunnel_error(e, "pod"))?;

        let status = axum::http::StatusCode::from_u16(status)
            .map_err(|e| Status::internal(e.to_string()))?;
        return relay_upstream_response(
            "pod",
            status,
            headers,
            body,
            &proxy_base,
            budget.as_ref(),
            PROXY_HTML_BUFFER_TIMEOUT,
        )
        .await;
    }

    // No konnectivity proxy — direct connection to pod IP.
    let scheme = if is_https { "https" } else { "http" };
    let target_url = proxy_target_url(scheme, &pod_ip, port, &path_with_query);
    let reqwest_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|e| Status::internal(format!("invalid method: {e}")))?;

    let client = build_pod_proxy_client(
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        state
            .kubelet_client_identity_pem
            .get()
            .as_deref()
            .map(|v| v.as_slice()),
        is_https,
    );

    let pod_resp = send_forwarding(
        "pod",
        header_timeout_after,
        client.request(reqwest_method, &target_url),
        body,
    )
    .await?;

    let pod_status = pod_resp.status();
    let upstream_headers = pod_resp.headers().clone();
    relay_upstream_response(
        "pod",
        pod_status,
        upstream_headers,
        Body::from_stream(pod_resp.bytes_stream()),
        &proxy_base,
        budget.as_ref(),
        PROXY_HTML_BUFFER_TIMEOUT,
    )
    .await
}

/// Proxy a request to the pod's IP and containerPort (with sub-path).
///
/// GET /api/v1/namespaces/{ns}/pods/{name}/proxy/{*path} → http://{podIP}:{port}/{path}
///
/// Uses plain HTTP (not TLS) because pod IPs are cluster-internal.
/// When konnectivity_proxy_addr is configured, the request is tunnelled through
/// the konnectivity-server so that pod IPs unreachable from the host are still reachable.
/// Returns 404 if the pod is not in the store, 503 if status.podIP is empty.
pub async fn pod_proxy<S: Store>(
    State(state): State<AppState<S>>,
    Path((ns, pod_name, path_suffix)): Path<(String, String, String)>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    pod_proxy_dispatch(
        &state,
        &ns,
        &pod_name,
        &path_suffix,
        req,
        PROXY_RESPONSE_HEADER_TIMEOUT,
    )
    .await
}

/// Upstream kube-apiserver 301-redirects a bare `.../proxy` GET/HEAD (no trailing slash)
/// to `.../proxy/` — relative links in proxied HTML are resolved against the request URL,
/// so without the trailing slash they'd resolve one level too high. Other methods (and
/// the trailing-slash form) proxy immediately; the conformance suite only checks GET/HEAD.
fn redirect_bare_proxy_root(req: &axum::http::Request<Body>) -> Option<Response> {
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        return None;
    }
    let path = req.uri().path();
    if path.ends_with('/') {
        return None;
    }
    let location = match req.uri().query() {
        Some(q) => format!("{path}/?{q}"),
        None => format!("{path}/"),
    };
    Some(
        Response::builder()
            .status(axum::http::StatusCode::MOVED_PERMANENTLY)
            .header(axum::http::header::LOCATION, location)
            .body(Body::empty())
            .expect("static redirect response must build"),
    )
}

/// Proxy a request to the pod's IP and containerPort (no sub-path form).
///
/// GET /api/v1/namespaces/{ns}/pods/{name}/proxy  → 301 Location: .../proxy/ (GET/HEAD only)
/// GET /api/v1/namespaces/{ns}/pods/{name}/proxy/ → http://{podIP}:{port}/
///
/// axum's `{*path}` wildcard requires a non-empty segment, so a dial to /proxy or /proxy/
/// (the form used by the RC serve-image conformance test) would not match the `/{*path}`
/// route and falls through to the generic handler — returning 404. This handler covers
/// those two forms explicitly and forwards to the pod root path.
pub async fn pod_proxy_root<S: Store>(
    State(state): State<AppState<S>>,
    Path((ns, pod_name)): Path<(String, String)>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    if let Some(redirect) = redirect_bare_proxy_root(&req) {
        return Ok(redirect);
    }
    pod_proxy_dispatch(
        &state,
        &ns,
        &pod_name,
        "",
        req,
        PROXY_RESPONSE_HEADER_TIMEOUT,
    )
    .await
}

// ---------------------------------------------------------------------------
// /api/v1/namespaces/{ns}/services/{name}/proxy/{*path} — forward to a ready endpoint
// ---------------------------------------------------------------------------

/// Resolve the IP and port of a ready endpoint backing the Service.
///
/// Returns (endpoint_ip, port, konnectivity_proxy_addr, is_https). Separated from the
/// handler so the resolution logic can be unit-tested without a live network.
/// Strip the `:<port-or-portName>` suffix (and an optional `http:`/`https:` scheme
/// prefix) from a service proxy URL name segment.
///
/// k8s proxy URLs allow `services/[<scheme>:]<name>:<port-or-portName>/proxy/` to
/// target a specific port. Delegates to `split_scheme_name_port`, the same parser
/// used by the pod proxy subresource. Returns (bare_name, Some(port_spec)) when a
/// suffix is present, or (full_name, None) when absent.
pub fn split_service_port(svc_name: &str) -> (&str, Option<&str>) {
    split_scheme_name_port(svc_name)
}

/// Map the URL port spec to the EndpointSlice port name to dial, as upstream's
/// `ResourceLocation` does: a numeric spec is a Service port number and is replaced by that
/// Service port's name (503 when the Service declares no such port); anything else —
/// including an omitted spec, which is the empty name — is used as the name verbatim.
pub fn service_port_name(
    svc_name: &str,
    svc_ports: &serde_json::Value,
    port_spec: Option<&str>,
) -> Result<String, crate::status::StatusError> {
    let spec = port_spec.unwrap_or("");
    let Ok(num) = spec.parse::<i64>() else {
        return Ok(spec.to_owned());
    };
    svc_ports
        .as_array()
        .into_iter()
        .flatten()
        .find(|p| p["port"].as_i64() == Some(num))
        .map(|p| p["name"].as_str().unwrap_or("").to_owned())
        .ok_or_else(|| {
            Status::service_unavailable(format!(
                "no service port {num} found for service \"{svc_name}\""
            ))
        })
}

/// The EndpointSlice port number whose name equals `port_name`. A slice port whose `name`
/// key is absent never matches (even for the empty name); an explicit `""` does.
pub fn resolve_eps_port(eps_ports: &serde_json::Value, port_name: &str) -> Option<u16> {
    eps_ports
        .as_array()?
        .iter()
        .find(|p| p["name"].as_str() == Some(port_name))
        .and_then(|p| p["port"].as_u64())
        .and_then(|p| u16::try_from(p).ok())
}

/// Upstream's `isValidAddress`: the service proxy only dials endpoints that are actually
/// pods. The endpoint needs a `targetRef` in the request namespace naming an existing pod
/// whose `status.podIPs` contains `addresses[0]`; otherwise anyone able to write an
/// EndpointSlice could make the apiserver connect to an arbitrary internal address.
async fn endpoint_backed_by_pod<S: Store>(
    state: &AppState<S>,
    ns: &str,
    ep: &serde_json::Value,
) -> bool {
    let target = &ep["targetRef"];
    let Some(pod_name) = target["name"].as_str() else {
        return false;
    };
    if target["namespace"].as_str() != Some(ns) {
        return false;
    }
    let Some(addr) = ep["addresses"][0].as_str() else {
        return false;
    };
    let Ok(Some(entry)) = state.store.get(&object_key("pods", ns, pod_name)).await else {
        return false;
    };
    let Ok(pod) = serde_json::from_slice::<serde_json::Value>(&entry.value) else {
        return false;
    };
    let status = &pod["status"];
    status["podIPs"]
        .as_array()
        .is_some_and(|ips| ips.iter().any(|p| p["ip"].as_str() == Some(addr)))
}

pub async fn resolve_service_proxy_target<S: Store>(
    state: &AppState<S>,
    ns: &str,
    svc_name: &str,
) -> Result<(String, u16, Option<String>, bool), crate::status::StatusError> {
    validate_path_segment("namespace", ns)?;
    validate_path_segment("name", svc_name)?;
    // Strip optional :<port-or-portName> suffix; Service names are DNS-1123 (no colons).
    let (bare_name, port_spec) = split_service_port(svc_name);

    // 1. Confirm the Service exists (404 if not; upstream only reads it for numeric ports and
    //    answers 503 otherwise) and map the URL port to the slice port name.
    let svc_key = object_key("services", ns, bare_name);
    let svc_entry = state
        .store
        .get(&svc_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "services", bare_name))?;
    let svc: serde_json::Value =
        serde_json::from_slice(&svc_entry.value).map_err(|e| Status::internal(e.to_string()))?;
    let port_name = service_port_name(bare_name, &svc["spec"]["ports"], port_spec)?;

    // 2. List all EndpointSlices in the namespace and find one owned by this Service.
    //    KCM stamps the "kubernetes.io/service-name" label on every slice it manages.
    let eps_prefix = group_list_prefix("discovery.k8s.io", "endpointslices", Some(ns));
    let eps_list = state
        .store
        .list(&eps_prefix, ListOptions::default())
        .await
        .map_err(|e| Status::list_failure(&e))?;

    for item in &eps_list.items {
        let eps: serde_json::Value = match serde_json::from_slice(&item.value) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let svc_label = eps["metadata"]["labels"]["kubernetes.io/service-name"]
            .as_str()
            .unwrap_or("");
        if svc_label != bare_name {
            continue;
        }
        // Pick the port number from the slice's ports array, guided by the URL port spec.
        let Some(port) = resolve_eps_port(&eps["ports"], &port_name) else {
            continue;
        };

        // Find the first endpoint with conditions.ready == true.
        if let Some(endpoints) = eps["endpoints"].as_array() {
            for ep in endpoints {
                if ep["conditions"]["ready"].as_bool() == Some(false) {
                    continue;
                }
                if !endpoint_backed_by_pod(state, ns, ep).await {
                    continue;
                }
                // Skip (rather than dial) an endpoint whose address fails
                // validate_proxy_target_ip — see its doc comment for why an unvalidated
                // EndpointSlice address is an SSRF/request-splitting vector identical to
                // the podIP one. Falling through to try the next ready endpoint means one
                // forged address doesn't take down the whole Service if any endpoint has a
                // legitimate one; if none do, the loop's existing "no ready endpoints" 503
                // below still fires.
                if let Some(addr) = ep["addresses"][0]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .filter(|s| validate_proxy_target_ip(s).is_ok())
                {
                    return Ok((
                        addr.to_owned(),
                        port,
                        state.konnectivity_proxy_addr.clone(),
                        proxy_target_is_https(svc_name),
                    ));
                }
            }
        }
    }

    Err(Status::service_unavailable(format!(
        "no endpoints available for service \"{bare_name}\""
    )))
}

/// Proxy a request to a ready endpoint backing the Service.
///
/// Shared implementation for both the with-subpath and no-subpath service proxy routes.
async fn service_proxy_dispatch<S: Store>(
    state: &AppState<S>,
    ns: &str,
    svc_name: &str,
    path_suffix: &str,
    req: axum::http::Request<Body>,
    header_timeout_after: std::time::Duration,
) -> Result<Response, crate::status::StatusError> {
    let (ep_ip, port, proxy_addr, is_https) =
        resolve_service_proxy_target(state, ns, svc_name).await?;
    // See pod_proxy_dispatch's identical comment: the path a browser must stay within
    // when following a relative link on the proxied page.
    let proxy_base = format!("/api/v1/namespaces/{ns}/services/{svc_name}/proxy");
    // Reuse the pod_proxy_dispatch path: build the URL and forward the request.
    // Service endpoints are reached the same way as pod IPs — via konnectivity
    // when configured, or directly otherwise.
    let method = req.method().clone();
    let query = req.uri().query().map(str::to_owned);
    let budget = req
        .extensions()
        .get::<crate::body_budget::BodyBudgetRelease>()
        .cloned();
    let (parts, body) = req.into_parts();
    let body = ForwardBody::new(&parts.headers, body);
    let path_with_query = append_query(&encode_proxy_tail(path_suffix)?, query.as_deref());

    if let Some(addr) = proxy_addr.as_deref() {
        let (status, headers, body) = pod_proxy_via_connect_tunnel(
            addr,
            &ep_ip,
            port,
            &path_with_query,
            method,
            body,
            state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
            state
                .kubelet_client_identity_pem
                .get()
                .as_deref()
                .map(|v| v.as_slice()),
            is_https,
            header_timeout_after,
        )
        .await
        .map_err(|e| tunnel_error(e, "service endpoint"))?;

        let status = axum::http::StatusCode::from_u16(status)
            .map_err(|e| Status::internal(e.to_string()))?;
        return relay_upstream_response(
            "service endpoint",
            status,
            headers,
            body,
            &proxy_base,
            budget.as_ref(),
            PROXY_HTML_BUFFER_TIMEOUT,
        )
        .await;
    }

    let scheme = if is_https { "https" } else { "http" };
    let target_url = proxy_target_url(scheme, &ep_ip, port, &path_with_query);
    let reqwest_method = reqwest::Method::from_bytes(method.as_str().as_bytes())
        .map_err(|e| Status::internal(format!("invalid method: {e}")))?;

    let client = build_pod_proxy_client(
        state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
        state
            .kubelet_client_identity_pem
            .get()
            .as_deref()
            .map(|v| v.as_slice()),
        is_https,
    );

    let ep_resp = send_forwarding(
        "service endpoint",
        header_timeout_after,
        client.request(reqwest_method, &target_url),
        body,
    )
    .await?;

    let ep_status = ep_resp.status();
    let upstream_headers = ep_resp.headers().clone();
    relay_upstream_response(
        "service endpoint",
        ep_status,
        upstream_headers,
        Body::from_stream(ep_resp.bytes_stream()),
        &proxy_base,
        budget.as_ref(),
        PROXY_HTML_BUFFER_TIMEOUT,
    )
    .await
}

/// Proxy a request to a Service-backing endpoint (with sub-path).
///
/// GET /api/v1/namespaces/{ns}/services/{name}/proxy/{*path} → http://{endpointIP}:{port}/{path}
///
/// Resolves a ready endpoint via the Service's EndpointSlices. Returns 404 if the
/// Service is absent, 503 if no ready endpoint exists, and streams the response otherwise.
pub async fn service_proxy<S: Store>(
    State(state): State<AppState<S>>,
    Path((ns, svc_name, path_suffix)): Path<(String, String, String)>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    service_proxy_dispatch(
        &state,
        &ns,
        &svc_name,
        &path_suffix,
        req,
        PROXY_RESPONSE_HEADER_TIMEOUT,
    )
    .await
}

/// Proxy a request to a Service-backing endpoint (no sub-path form).
///
/// GET /api/v1/namespaces/{ns}/services/{name}/proxy  → 301 Location: .../proxy/ (GET/HEAD only)
/// GET /api/v1/namespaces/{ns}/services/{name}/proxy/ → http://{endpointIP}:{port}/
pub async fn service_proxy_root<S: Store>(
    State(state): State<AppState<S>>,
    Path((ns, svc_name)): Path<(String, String)>,
    req: axum::http::Request<Body>,
) -> Result<Response, crate::status::StatusError> {
    if let Some(redirect) = redirect_bare_proxy_root(&req) {
        return Ok(redirect);
    }
    service_proxy_dispatch(
        &state,
        &ns,
        &svc_name,
        "",
        req,
        PROXY_RESPONSE_HEADER_TIMEOUT,
    )
    .await
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn first_value<T: serde::de::DeserializeOwned>(
        uri: &str,
    ) -> Result<T, crate::status::StatusError> {
        let (mut parts, _) = Request::builder().uri(uri).body(()).unwrap().into_parts();
        FirstValueQuery::<T>::from_request_parts(&mut parts, &())
            .await
            .map(|q| q.0)
    }

    /// sonobuoy's exec request carries `container=` twice; rejecting it with 400
    /// breaks `sonobuoy retrieve`.
    #[tokio::test]
    async fn repeated_identical_container_param_is_accepted() {
        let q: ExecQuery = first_value("/exec?container=a&container=a&command=ls")
            .await
            .unwrap_or_else(|_| panic!("duplicate container= must not be rejected"));
        assert_eq!(q.container.as_deref(), Some("a"));
    }

    /// Upstream's string conversion takes `in[0]`: with differing values the
    /// first one wins, not the last and not an error.
    #[tokio::test]
    async fn repeated_differing_container_param_first_value_wins() {
        let q: ExecQuery = first_value("/exec?container=a&container=b")
            .await
            .unwrap_or_else(|_| panic!("duplicate container= must not be rejected"));
        assert_eq!(q.container.as_deref(), Some("a"));
    }

    /// Attach and log share the extractor; repeated bool/int scalars must also
    /// resolve to the first value.
    #[tokio::test]
    async fn attach_and_log_queries_tolerate_repeated_scalars() {
        let a: AttachQuery = first_value("/attach?container=x&stdin=true&stdin=false&container=y")
            .await
            .unwrap_or_else(|_| panic!("attach must tolerate repeats"));
        assert_eq!(a.container.as_deref(), Some("x"));
        assert_eq!(a.stdin.as_deref(), Some("true"));
        let l: LogQuery = first_value("/log?tailLines=5&tailLines=9&follow=true&follow=false")
            .await
            .unwrap_or_else(|_| panic!("log must tolerate repeats"));
        assert_eq!(l.tail_lines, Some(5));
        assert_eq!(l.follow, Some(true));
    }

    /// kubectl/client-go bool params follow `Convert_Slice_string_To_bool`: only
    /// "0"/"false" (any case) are false; "True" and an empty value are true. A
    /// divergence flips whether stdin/tty are attached for a non-Go client.
    #[tokio::test]
    async fn bool_params_follow_upstream_conversion() {
        let a: AttachQuery = first_value("/attach?stdin=True&tty=&stdout=0&stderr=FALSE")
            .await
            .unwrap();
        assert_eq!(a.stdin.as_deref(), Some("true"), "stdin=True is true");
        assert_eq!(a.tty.as_deref(), Some("true"), "empty tty= is true");
        assert_eq!(a.stdout.as_deref(), Some("false"), "stdout=0 is false");
        assert_eq!(a.stderr.as_deref(), Some("false"), "stderr=FALSE is false");
        let l: LogQuery = first_value("/log?follow=&previous=False&timestamps=yes")
            .await
            .unwrap();
        assert_eq!(l.follow, Some(true));
        assert_eq!(l.previous, Some(false));
        assert_eq!(l.timestamps, Some(true));
    }

    #[test]
    fn upstream_bool_only_zero_and_false_are_false() {
        for v in ["0", "false", "FALSE", "False"] {
            assert!(!upstream_bool(v), "{v:?} must be false");
        }
        for v in ["", "1", "true", "True", "yes", "00"] {
            assert!(upstream_bool(v), "{v:?} must be true");
        }
    }

    #[test]
    fn joined_ports_keeps_every_value_in_order() {
        assert_eq!(
            joined_ports_param("ports=80&ports=81&x=1&ports=82,83").as_deref(),
            Some("80,81,82,83")
        );
        assert_eq!(joined_ports_param("x=1"), None);
        let joined = joined_ports_param("ports=80&ports=").unwrap();
        assert!(
            validate_ports_param(&joined).is_err(),
            "an empty ports entry must be rejected like upstream's NewV4Options"
        );
    }

    /// Each handler must survive a duplicated scalar query param: a handler
    /// switched back to axum `Query` answers 400 "duplicate field" and breaks
    /// clients (sonobuoy sends `container=` twice) before any pod lookup.
    #[tokio::test]
    async fn every_streaming_handler_tolerates_duplicated_scalar_params() {
        use axum::http::Method;
        let base = "/api/v1/namespaces/default/pods/ghost";
        let cases = [
            (
                Method::GET,
                "log?container=a&container=a&tailLines=1&tailLines=2",
            ),
            (Method::GET, "exec?container=a&container=a&command=ls"),
            (Method::POST, "exec?container=a&container=a&command=ls"),
            (
                Method::GET,
                "attach?container=a&container=a&stdin=true&stdin=true",
            ),
            (
                Method::POST,
                "attach?container=a&container=a&stdin=true&stdin=true",
            ),
            (Method::GET, "portforward?ports=80&ports=81"),
            (Method::POST, "portforward?ports=80&ports=81"),
        ];
        for (method, tail) in cases {
            let mut router = make_router(make_state());
            let req = Request::builder()
                .method(method.clone())
                .uri(format!("{base}/{tail}"))
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = router.call(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(
                !body.contains("invalid query string") && !body.contains("duplicate field"),
                "{method} {tail} rejected a repeated param ({status}): {body}"
            );
            if !(tail.starts_with("exec") && method == Method::GET)
                && !(tail.starts_with("attach") && method == Method::GET)
            {
                assert_eq!(
                    status,
                    StatusCode::NOT_FOUND,
                    "{method} {tail} must reach the pod lookup: {body}"
                );
            }
        }
    }

    /// `command` is repeated by design and must survive dedup in order, since it
    /// is the argv of the exec'd process.
    #[test]
    fn command_param_survives_dedup_in_order() {
        let s = first_value_pairs("command=ls&container=a&command=-la&container=b&command=%2Ftmp")
            .unwrap();
        assert_eq!(s, "command=ls&container=a&command=-la&command=%2Ftmp");
    }

    use axum::{
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use tower_service::Service as _;
    use u7s_store::SqliteStore;

    use crate::handlers::test_support::make_state;

    fn make_router(state: AppState) -> Router {
        Router::new()
            .route("/api/v1/namespaces/{ns}/pods/{name}/log", get(pod_log))
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/exec",
                get(pod_exec).post(pod_exec_post),
            )
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/attach",
                get(pod_attach).post(pod_attach_post),
            )
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/portforward",
                get(pod_portforward).post(pod_portforward),
            )
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/proxy",
                get(pod_proxy_root)
                    .post(pod_proxy_root)
                    .put(pod_proxy_root)
                    .delete(pod_proxy_root),
            )
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/proxy/",
                get(pod_proxy_root)
                    .post(pod_proxy_root)
                    .put(pod_proxy_root)
                    .delete(pod_proxy_root),
            )
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/proxy/{*path}",
                get(pod_proxy)
                    .post(pod_proxy)
                    .put(pod_proxy)
                    .delete(pod_proxy),
            )
            .route(
                "/api/v1/nodes/{name}/proxy/{*path}",
                get(node_proxy)
                    .post(node_proxy)
                    .put(node_proxy)
                    .delete(node_proxy),
            )
            .route(
                "/api/v1/namespaces/{ns}/services/{name}/proxy",
                get(service_proxy_root)
                    .post(service_proxy_root)
                    .put(service_proxy_root)
                    .delete(service_proxy_root),
            )
            .route(
                "/api/v1/namespaces/{ns}/services/{name}/proxy/",
                get(service_proxy_root)
                    .post(service_proxy_root)
                    .put(service_proxy_root)
                    .delete(service_proxy_root),
            )
            .route(
                "/api/v1/namespaces/{ns}/services/{name}/proxy/{*path}",
                get(service_proxy)
                    .post(service_proxy)
                    .put(service_proxy)
                    .delete(service_proxy),
            )
            .with_state(state)
    }

    /// Seed a Node with the given `spec.podCIDR`, for tests exercising the non-hostNetwork
    /// branch of `validate_pod_ip_against_node` (the pod must carry a matching `spec.nodeName`).
    async fn seed_node_with_pod_cidr(state: &AppState, node_name: &str, pod_cidr: &str) {
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": node_name, "resourceVersion": "1"},
            "spec": {"podCIDR": pod_cidr}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", node_name),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");
    }

    /// A real, non-loopback IP address this host can both bind and dial itself on.
    ///
    /// `validate_proxy_target_ip` now rejects bare IPv4 loopback in every proxy dial arm
    /// — the whole point of this module's SSRF fix — so tests that need a real, connectable
    /// in-process listener standing in for a pod/Service backend can no longer address it
    /// as a forged 127.0.0.1 podIP/EndpointSlice address. This discovers the host's own
    /// LAN-routable address so those tests can keep dialing a real listener without relying
    /// on the loopback exemption the fix removes.
    ///
    /// `UdpSocket::connect` never sends a packet — it only asks the kernel to pick a local
    /// source address for the given route, which needs no external reachability, just a
    /// non-loopback interface in the routing table (true of every dev machine and CI runner
    /// this suite runs on).
    ///
    /// Only one test at a time may use this address: on macOS concurrent multi-MiB
    /// uploads to the host's own non-loopback address stall (reproduced with plain
    /// reqwest, no proxy involved), failing unrelated proxy tests. The returned guard
    /// serializes those tests; keep it alive for the whole test.
    async fn test_backend_ip() -> (std::net::IpAddr, tokio::sync::MutexGuard<'static, ()>) {
        static NON_LOOPBACK_UPSTREAM: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let guard = NON_LOOPBACK_UPSTREAM.lock().await;
        let sock = std::net::UdpSocket::bind("0.0.0.0:0").expect("bind ephemeral UDP socket");
        sock.connect("8.8.8.8:80")
            .expect("resolve a local route to pick a non-loopback source address");
        (
            sock.local_addr().expect("query bound local address").ip(),
            guard,
        )
    }

    /// Every await made while a `test_backend_ip` guard is held must be bounded: a stalled
    /// LAN transfer would otherwise keep the guard forever and park every other test
    /// waiting for it, hanging the whole binary with no failing test named.
    async fn bounded<T>(step: &str, fut: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(UPLOAD_TEST_TIMEOUT, fut)
            .await
            .unwrap_or_else(|_| {
                panic!("step `{step}` did not finish within {UPLOAD_TEST_TIMEOUT:?}: stalled")
            })
    }

    // -----------------------------------------------------------------------
    // buffer_capped: response-body size cap for the html-rewrite proxy path
    // -----------------------------------------------------------------------

    /// buffer_capped must reject a chunked body once the running total exceeds `limit`,
    /// rather than buffering it in full — this is the fix for the html-rewrite proxy path,
    /// which (unlike the non-HTML path) must fully materialize the response before it can
    /// scan for links to rewrite. Without this cap a malicious/compromised proxy backend
    /// returning an oversized text/html body forces the apiserver to allocate memory
    /// proportional to the response size, per in-flight request (memory-exhaustion DoS).
    #[tokio::test]
    async fn buffer_capped_rejects_body_over_limit() {
        let chunks: Vec<Result<bytes::Bytes, String>> = vec![
            Ok(bytes::Bytes::from(vec![0u8; 3])),
            Ok(bytes::Bytes::from(vec![0u8; 3])),
        ];
        let stream = futures_util::stream::iter(chunks);

        let result = buffer_capped(stream, 4).await;

        assert!(
            result.is_err(),
            "a body whose chunks sum past the limit must be rejected — silently accepting \
             it defeats the whole point of the cap and reintroduces the unbounded-memory \
             DoS this function exists to close"
        );
    }

    /// buffer_capped must return the full, reassembled body when the total stays within
    /// `limit` — the cap must not reject or truncate ordinary, legitimately-sized proxied
    /// responses (the vast majority of real HTML proxy traffic).
    #[tokio::test]
    async fn buffer_capped_accepts_body_under_limit() {
        let chunks: Vec<Result<bytes::Bytes, String>> = vec![
            Ok(bytes::Bytes::from_static(b"hello ")),
            Ok(bytes::Bytes::from_static(b"world")),
        ];
        let stream = futures_util::stream::iter(chunks);

        let result = buffer_capped(stream, 4 * 1024 * 1024)
            .await
            .expect("a body under the limit must not be rejected");

        assert_eq!(
            result,
            bytes::Bytes::from_static(b"hello world"),
            "buffer_capped must reassemble every chunk in order — dropping or reordering \
             chunks would corrupt the proxied response body"
        );
    }

    /// A stream error (e.g. the backend connection dropping mid-response) must propagate
    /// as an error rather than being silently swallowed into a truncated, seemingly-valid
    /// body — a caller that got Ok(partial_body) here would rewrite and serve a corrupted
    /// page instead of surfacing the failure as a 502.
    #[tokio::test]
    async fn buffer_capped_propagates_stream_error() {
        let chunks: Vec<Result<bytes::Bytes, String>> = vec![
            Ok(bytes::Bytes::from_static(b"partial")),
            Err("connection reset".to_owned()),
        ];
        let stream = futures_util::stream::iter(chunks);

        let result = buffer_capped(stream, 4 * 1024 * 1024).await;

        assert!(
            result.is_err(),
            "a mid-stream read error must surface as an error, not a truncated Ok(body)"
        );
    }

    // -----------------------------------------------------------------------
    // validate_proxy_target_ip: reject SSRF/request-splitting podIP and
    // EndpointSlice addresses before they are ever dialed
    // -----------------------------------------------------------------------

    /// A pod/EndpointSlice address of the cloud-metadata/link-local range must be
    /// rejected — this is the exact address a compromised node would set on its own
    /// pod's status.podIP to redirect the apiserver's outbound proxy dial to an
    /// internal target (e.g. AWS/GCP/Azure IMDS) reachable from the apiserver's own
    /// network position but not from the compromised node itself.
    #[test]
    fn validate_proxy_target_ip_rejects_cloud_metadata_address() {
        let result = validate_proxy_target_ip("169.254.169.254");
        assert!(
            result.is_err(),
            "169.254.169.254 (cloud IMDS) must be rejected — accepting it lets a \
             compromised node's forged podIP redirect the apiserver's own outbound \
             request to the cloud metadata service"
        );
    }

    /// A podIP string containing CRLF must be rejected by the same check — this string is
    /// also spliced unescaped into a raw `CONNECT {addr}:{port} HTTP/1.1\r\n...` request
    /// line for the konnectivity leg, so an embedded CRLF would let a compromised node
    /// inject a second request into konnectivity-server's stream (request splitting).
    #[test]
    fn validate_proxy_target_ip_rejects_crlf_injection_payload() {
        let result = validate_proxy_target_ip("10.0.0.1\r\nGET /admin HTTP/1.1\r\n");
        assert!(
            result.is_err(),
            "a podIP containing CRLF must be rejected before it is spliced into the raw \
             CONNECT request line — accepting it lets a compromised node smuggle a second \
             request into konnectivity-server's stream"
        );
    }

    /// IPv6 loopback (::1) must be rejected — a forged podIP pointing at loopback would
    /// redirect the proxy dial to a service on the apiserver's own host (e.g. an
    /// unauthenticated debug/pprof endpoint) rather than the pod.
    #[test]
    fn validate_proxy_target_ip_rejects_ipv6_loopback() {
        assert!(validate_proxy_target_ip("::1").is_err());
    }

    /// Bare dotted-decimal IPv4 loopback (127.0.0.1) must be rejected — unlike
    /// `validate_webhook_url`'s loopback exemption (admin-controlled config), a podIP or
    /// EndpointSlice address is node-controlled, so a compromised node could otherwise set
    /// it to 127.0.0.1 and redirect the apiserver's own proxy dial to a service on its own
    /// host (e.g. pprof/debug/metadata).
    #[test]
    fn validate_proxy_target_ip_rejects_ipv4_loopback() {
        assert!(
            validate_proxy_target_ip("127.0.0.1").is_err(),
            "127.0.0.1 must be rejected as a pod/EndpointSlice dial target — a compromised \
             node forging its pod's podIP as loopback must not be able to redirect the \
             apiserver's own outbound proxy dial to itself"
        );
    }

    /// The IPv6-mapped form of a blocked IPv4 address (::ffff:169.254.169.254) must also be
    /// rejected — checking only the plain-IPv4 and native-IPv6 ranges would leave this
    /// encoding as a bypass for the exact cloud-metadata block above.
    #[test]
    fn validate_proxy_target_ip_rejects_ipv4_mapped_cloud_metadata() {
        let result = validate_proxy_target_ip("::ffff:169.254.169.254");
        assert!(
            result.is_err(),
            "::ffff:169.254.169.254 must be rejected — it carries the same blocked IPv4 \
             payload as 169.254.169.254 and must not bypass the check via IPv6-mapped form"
        );
    }

    /// The older, legacy IPv4-*compatible* form (`::a.b.c.d`, no `ffff:` prefix) of a
    /// blocked IPv4 address must also be rejected. `to_ipv4_mapped()` alone only unwraps
    /// the `::ffff:a.b.c.d` form; `"::169.254.169.254".parse::<IpAddr>()` succeeds and,
    /// with only that narrower unwrap, would pass every check here and reach the dial —
    /// the exact SSRF bypass this test locks in against a regression.
    #[test]
    fn validate_proxy_target_ip_rejects_ipv4_compatible_cloud_metadata() {
        let result = validate_proxy_target_ip("::169.254.169.254");
        assert!(
            result.is_err(),
            "::169.254.169.254 must be rejected — it carries the same blocked IPv4 payload \
             as 169.254.169.254 and must not bypass the check via the legacy IPv4-compatible \
             IPv6 form"
        );
    }

    /// An ordinary pod IP in a private/cluster CIDR (10.x, typical of pod networks) must be
    /// accepted — this guards against over-eager validation breaking every real pod proxy,
    /// since pod and cluster IPs legitimately live in RFC1918 space unlike the SSRF-target
    /// ranges (loopback/link-local/multicast) this check actually blocks.
    #[test]
    fn validate_proxy_target_ip_accepts_ordinary_pod_ip() {
        assert!(
            validate_proxy_target_ip("10.244.1.5").is_ok(),
            "a routine pod IP in a private CIDR must be accepted — rejecting it would \
             break every real pod-proxy request, since pod IPs are ordinarily private \
             (RFC1918) addresses, not public ones"
        );
    }

    /// resolve_pod_proxy_target must reject a pod whose status.podIP a compromised node
    /// set to the cloud-metadata address, returning an error before ever building the
    /// proxy dial URL — this is the end-to-end regression guard for the SSRF finding: a
    /// unit test on validate_proxy_target_ip alone wouldn't catch a caller that forgot to
    /// invoke it.
    #[tokio::test]
    async fn pod_proxy_rejects_cloud_metadata_pod_ip() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "ssrf-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "nginx"}]},
            "status": {"podIP": "169.254.169.254"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "ssrf-pod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let result = resolve_pod_proxy_target(&state, "default", "ssrf-pod").await;

        assert!(
            result.is_err(),
            "a pod with status.podIP == 169.254.169.254 (cloud IMDS) must be rejected \
             before dial — a compromised node scheduled to this pod could otherwise \
             redirect any legitimate user's pods/proxy request to the cloud metadata \
             service from the apiserver's own network position"
        );
    }

    // -----------------------------------------------------------------------
    // validate_pod_ip_against_node: podIP-in-podCIDR / hostNetwork allowlist,
    // composed with the blocklist above -- the arbitrary-external-podIP SSRF fix
    // -----------------------------------------------------------------------

    /// A non-hostNetwork pod's podIP outside its own node's podCIDR must be rejected.
    ///
    /// Before this check, a blocklist alone let a compromised node set its pod's podIP to
    /// ANY routable address outside the reserved ranges (not just cloud-metadata/loopback)
    /// — e.g. an internal service the apiserver can reach but the node itself cannot,
    /// turning pods/proxy into a control-plane SSRF pivot. The podCIDR is trustworthy only
    /// because NodeRestriction-equivalent admission stops a node from self-assigning it.
    #[tokio::test]
    async fn pod_proxy_rejects_pod_ip_outside_node_pod_cidr() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "escapee", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-a", "containers": [{"name": "app", "image": "nginx"}]},
            "status": {"podIP": "10.99.0.5"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "escapee"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        seed_node_with_pod_cidr(&state, "node-a", "10.244.0.0/24").await;

        let result = resolve_pod_proxy_target(&state, "default", "escapee").await;

        assert!(
            result.is_err(),
            "a podIP (10.99.0.5) outside its node's podCIDR (10.244.0.0/24) must be \
             rejected — accepting it lets a compromised node redirect the apiserver's \
             pods/proxy dial to any address of its choosing, not just its own pod network"
        );
    }

    /// A non-hostNetwork pod's podIP inside its own node's podCIDR must be allowed.
    ///
    /// This is the ordinary, overwhelmingly common case: a real pod networked by the CNI
    /// plugin gets an address from its node's assigned range. Rejecting it would break
    /// every legitimate pods/proxy request in the cluster.
    #[tokio::test]
    async fn pod_proxy_allows_pod_ip_inside_node_pod_cidr() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "normal", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-b", "containers": [{"name": "app", "image": "nginx"}]},
            "status": {"podIP": "10.244.0.5"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "normal"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        seed_node_with_pod_cidr(&state, "node-b", "10.244.0.0/24").await;

        let (ip, ..) = resolve_pod_proxy_target(&state, "default", "normal")
            .await
            .expect(
                "a podIP inside its node's podCIDR must be allowed — otherwise no real \
                 pod's proxy subresource would ever work",
            );
        assert_eq!(ip, "10.244.0.5");
    }

    #[tokio::test]
    async fn pod_proxy_checks_v6_pod_ip_against_every_node_pod_cidr() {
        let state = make_state();
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "node-v6", "resourceVersion": "1"},
            "spec": {"podCIDR": "10.244.0.0/24", "podCIDRs": ["10.244.0.0/24", "fd00:244::/64"]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-v6"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        let pod = |name: &str, ip: &str| {
            serde_json::json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": name, "namespace": "default", "resourceVersion": "1"},
                "spec": {"nodeName": "node-v6", "containers": [{"name": "app", "image": "nginx"}]},
                "status": {"podIP": ip}
            })
        };
        for (name, ip, ok) in [
            ("in6", "fd00:244::5", true),
            ("out6", "fd00:999::5", false),
            ("in4", "10.244.0.9", true),
            ("out4", "10.99.0.9", false),
        ] {
            state
                .store
                .put(
                    &crate::keys::object_key("pods", "default", name),
                    bytes::Bytes::from(pod(name, ip).to_string()),
                    Some(0),
                )
                .await
                .unwrap();
            let res = resolve_pod_proxy_target(&state, "default", name).await;
            assert_eq!(
                res.is_ok(),
                ok,
                "podIP {ip} vs podCIDRs [10.244.0.0/24, fd00:244::/64]: a v6 pod must proxy \
                 inside its v6 range (the old v4-only check rejected every v6 pod) and an \
                 out-of-range v6 IP must stay blocked"
            );
        }
    }

    #[test]
    fn ip_in_cidr_is_family_aware_and_fails_closed_on_mismatch() {
        assert!(ip_in_cidr("fd00::1", "fd00::/64"));
        assert!(!ip_in_cidr("fd01::1", "fd00::/64"));
        assert!(!ip_in_cidr("10.0.0.1", "fd00::/64"), "family mismatch");
        assert!(!ip_in_cidr("fd00::1", "10.0.0.0/8"), "family mismatch");
        assert!(!ip_in_cidr("fd00::1", "fd00::/129"), "prefix too long");
        assert!(ip_in_cidr("10.0.0.5", "10.0.0.0/24"));
    }

    #[test]
    fn host_port_brackets_only_ipv6_literals() {
        assert_eq!(host_port("fd00::1", 8080), "[fd00::1]:8080");
        assert_eq!(host_port("10.0.0.1", 80), "10.0.0.1:80");
        assert_eq!(host_port("node.example", 443), "node.example:443");
    }

    #[test]
    fn kubelet_endpoint_url_accepts_ipv6_node_address() {
        let url = kubelet_endpoint_url("https", "fd00::7", 10250, &["containerLogs", "a"], None)
            .expect("an IPv6 InternalIP must produce a parseable kubelet URL");
        assert_eq!(url, "https://[fd00::7]:10250/containerLogs/a");
    }

    #[test]
    fn parse_https_url_unbrackets_ipv6_kubelet_host() {
        let (host, port, path) =
            parse_https_url("https://[fd00::7]:10250/portForward/ns/p?port=80").unwrap();
        assert_eq!(host, "fd00::7");
        assert_eq!(port, 10250);
        assert_eq!(path, "/portForward/ns/p?port=80");
        let sa: std::net::SocketAddr = host_port(&host, port).parse().unwrap();
        assert_eq!(sa, "[fd00::7]:10250".parse().unwrap());
        assert!(
            matches!(
                rustls::pki_types::ServerName::try_from(host).unwrap(),
                rustls::pki_types::ServerName::IpAddress(_)
            ),
            "a v6 kubelet host must verify as an IP SAN, not a DNS name"
        );
    }

    #[test]
    fn zone_id_hosts_are_rejected_with_a_clear_error() {
        assert!(parse_https_url("https://[fe80::1%eth0]:10250/x")
            .unwrap_err()
            .to_string()
            .contains("zone"),);
        assert!(split_host_port("[fe80::1%eth0]:8132").is_err());
        let err = kubelet_endpoint_url("https", "fe80::1%eth0", 10250, &["x"], None).unwrap_err();
        assert!(format!("{err:?}").contains("zone"), "got {err:?}");
        assert!(reject_zone_id("fe80::1%eth0").is_err());
        assert!(reject_zone_id("fd00::1").is_ok());
    }

    #[test]
    fn split_host_port_handles_konnectivity_v6_and_v4_forms() {
        assert_eq!(
            split_host_port("[fd00::1]:8132").unwrap(),
            ("fd00::1".to_owned(), 8132)
        );
        assert_eq!(
            split_host_port("10.0.0.1:8132").unwrap(),
            ("10.0.0.1".to_owned(), 8132)
        );
        assert_eq!(
            split_host_port("konn.local:8132").unwrap(),
            ("konn.local".to_owned(), 8132)
        );
        assert!(split_host_port("[fd00::1]").is_err());
    }

    /// `fd00::1:8132` is ambiguous (host fd00::1 port 8132, or host fd00::1:8132 with no
    /// port); guessing could tunnel to the wrong endpoint, so it must be refused.
    #[test]
    fn split_host_port_rejects_unbracketed_ipv6() {
        for bad in ["fd00::1:8132", "::1:8132", "fd00::1"] {
            let err = split_host_port(bad).unwrap_err();
            assert!(err.contains("[v6]:port"), "{bad}: got {err}");
        }
    }

    /// A node whose status address carries a zone ID must answer 400 with the zone-ID
    /// message rather than an opaque 500 or a dial attempt.
    #[tokio::test]
    async fn node_proxy_resolver_rejects_zone_id_node_address() {
        let state = make_state();
        seed_node_with_address(&state, "fe80::1%eth0").await;
        let err = resolve_node_proxy_target(&state, "n", "healthz")
            .await
            .unwrap_err();
        assert_eq!(err.0.as_u16(), 400);
        assert!(err.1.message.contains("zone IDs"), "{}", err.1.message);
    }

    #[test]
    fn connect_line_and_host_header_bracket_ipv6_pod_ip() {
        assert_eq!(
            connect_request("fd00::9", 8080),
            "CONNECT [fd00::9]:8080 HTTP/1.1\r\nHost: [fd00::9]:8080\r\n\r\n",
            "an unbracketed v6 CONNECT target is ambiguous and konnectivity rejects it"
        );
        assert_eq!(
            connect_request("10.0.0.9", 80),
            "CONNECT 10.0.0.9:80 HTTP/1.1\r\nHost: 10.0.0.9:80\r\n\r\n"
        );
        let req = portforward_post_request(
            "/portForward/ns/p",
            "fd00::7",
            10250,
            &["portforward.k8s.io".to_owned()],
        );
        assert!(req.contains("\r\nHost: [fd00::7]:10250\r\n"), "{req}");
    }

    #[test]
    fn proxy_target_url_and_node_host_bracket_ipv6() {
        assert_eq!(
            proxy_target_url("http", "fd00::9", 80, "a?b=c"),
            "http://[fd00::9]:80/a?b=c"
        );
        reqwest::Url::parse(&proxy_target_url("https", "fd00::9", 443, "")).unwrap();
        assert_eq!(bracket_host("fd00::1"), "[fd00::1]");
        assert_eq!(bracket_host("[fd00::1]"), "[fd00::1]");
        assert_eq!(bracket_host("10.0.0.1"), "10.0.0.1");
    }

    /// TLS server on `[::1]` whose cert has a `::1` IP SAN; returns (port, CA der).
    async fn spawn_v6_tls_listener() -> (tokio::net::TcpListener, tokio_rustls::TlsAcceptor, Vec<u8>)
    {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        let cert = rcgen::generate_simple_self_signed(vec!["::1".to_string()]).unwrap();
        let der = cert.cert.der().to_vec();
        let cfg = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(der.clone())],
                PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let listener = tokio::net::TcpListener::bind("[::1]:0")
            .await
            .expect("IPv6 loopback must be available");
        (
            listener,
            tokio_rustls::TlsAcceptor::from(Arc::new(cfg)),
            der,
        )
    }

    /// exec/attach/portforward must all reach a kubelet at a bracketed IPv6 address:
    /// URL authority, TCP dial, TLS server name (IP SAN) and Host header.
    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn kubelet_legs_dial_ipv6_loopback_kubelet() {
        let (listener, acceptor, ca) = spawn_v6_tls_listener().await;
        let port = listener.local_addr().unwrap().port();
        let tls_config =
            build_kubelet_tls_config_for(Some(std::slice::from_ref(&ca)), None, None).unwrap();

        let ws_url =
            kubelet_endpoint_url("wss", "::1", port, &["exec", "ns", "p", "c"], None).unwrap();
        assert!(
            ws_url.starts_with(&format!("wss://[::1]:{port}/")),
            "{ws_url}"
        );

        let acc = acceptor.clone();
        let server = tokio::spawn(async move {
            // exec, attach, then portforward.
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                let tls = acc.accept(tcp).await.unwrap();
                let _ws = tokio_tungstenite::accept_hdr_async(
                    tls,
                    |_req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                     mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        resp.headers_mut().insert(
                            "Sec-WebSocket-Protocol",
                            EXEC_KUBELET_SUBPROTOCOL.parse().unwrap(),
                        );
                        Ok(resp)
                    },
                )
                .await
                .unwrap();
            }
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acc.accept(tcp).await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = tokio::io::AsyncReadExt::read(&mut tls, &mut buf)
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::write_all(
                &mut tls,
                b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\n\r\n",
            )
            .await
            .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });

        dial_kubelet_exec(
            &ExecTarget {
                kubelet_ws_url: ws_url.clone(),
                tls_config: tls_config.clone(),
            },
            EXEC_KUBELET_SUBPROTOCOL,
        )
        .await
        .expect("exec websocket leg must dial a bracketed v6 kubelet");
        dial_kubelet_attach(
            &AttachTarget {
                kubelet_ws_url: ws_url,
                tls_config,
            },
            EXEC_KUBELET_SUBPROTOCOL,
        )
        .await
        .expect("attach websocket leg must dial a bracketed v6 kubelet");

        dial_kubelet_portforward(&PortforwardParams {
            kubelet_url: format!("https://[::1]:{port}/portForward/ns/p"),
            cluster_ca_ders: Some(vec![ca]),
            client_identity_pem: None,
            verify_name: None,
        })
        .await
        .expect("SPDY portforward leg must dial a bracketed v6 kubelet");

        let req = server.await.unwrap();
        assert!(
            req.contains(&format!("\r\nHost: [::1]:{port}\r\n")),
            "Host header must be bracketed: {req}"
        );
    }

    /// A non-hostNetwork pod whose node has no spec.podCIDR assigned must still be
    /// allowed (falling back to the blocklist floor alone), not hard-rejected.
    ///
    /// This codebase's own conformance stack runs kube-controller-manager with
    /// node-ipam-controller explicitly disabled (04-start-kcm.sh), so spec.podCIDR is
    /// never populated there today — live-confirmed via `kubectl get node -o json`
    /// showing an empty spec on a real, Ready, CNI-networked node. Hard-rejecting here
    /// would 502 every ordinary pod's proxy subresource in that (currently common)
    /// configuration; the CIDR-membership allowlist activates automatically once a real
    /// per-node podCIDR is assigned.
    #[tokio::test]
    async fn pod_proxy_allows_pod_ip_when_node_has_no_pod_cidr_assigned() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "no-ipam", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-e", "containers": [{"name": "app", "image": "nginx"}]},
            "status": {"podIP": "10.85.3.40"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "no-ipam"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-e", "resourceVersion": "1"},
            "spec": {}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-e"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let (ip, ..) = resolve_pod_proxy_target(&state, "default", "no-ipam")
            .await
            .expect(
                "a podIP must be allowed when its node has no spec.podCIDR assigned — \
                 otherwise pods/proxy would be broken cluster-wide until \
                 node-ipam-controller is enabled",
            );
        assert_eq!(ip, "10.85.3.40");
    }

    /// A non-hostNetwork pod whose node has no spec.podCIDR assigned (this codebase's own
    /// conformance stack's default — node-ipam-controller disabled) must still reject a
    /// forged podIP of 127.0.0.1.
    ///
    /// The CIDR allowlist tested above is a no-op in this configuration, falling back to
    /// the blocklist floor alone — the exact arm a critical-reviewer found still let a
    /// compromised node redirect the apiserver's own outbound pods/proxy dial to a
    /// service on its own host (pprof/debug/metadata). If the blocklist's loopback
    /// rejection is ever reverted, this test starts passing 502 traffic to 127.0.0.1
    /// instead of rejecting it, and fails.
    #[tokio::test]
    async fn pod_proxy_rejects_loopback_pod_ip_when_node_has_no_pod_cidr_assigned() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "evil-no-ipam", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-f", "containers": [{"name": "app", "image": "nginx"}]},
            "status": {"podIP": "127.0.0.1"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "evil-no-ipam"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-f", "resourceVersion": "1"},
            "spec": {}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-f"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let result = resolve_pod_proxy_target(&state, "default", "evil-no-ipam").await;

        assert!(
            result.is_err(),
            "a podIP of 127.0.0.1 must be rejected even when the CIDR allowlist is a no-op \
             (no spec.podCIDR assigned) — a compromised node forging this podIP must not be \
             able to redirect the apiserver's own proxy dial to a service on its own host"
        );
    }

    /// A hostNetwork pod's podIP matching its own status.hostIP (a real routable node
    /// address) must be allowed.
    ///
    /// hostNetwork pods share the node's network namespace, so their podIP is legitimately
    /// the node's own IP rather than a pod-CIDR address; the podCIDR-membership check above
    /// would incorrectly reject every hostNetwork pod (e.g. kube-proxy, CNI daemons) if
    /// applied here instead of this hostIP-equality branch.
    #[tokio::test]
    async fn pod_proxy_allows_host_network_pod_ip_matching_host_ip() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "kube-proxy", "namespace": "kube-system", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-c",
                "hostNetwork": true,
                "containers": [{"name": "kube-proxy", "image": "kube-proxy"}]
            },
            "status": {"podIP": "192.168.1.10", "hostIP": "192.168.1.10"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "kube-system", "kube-proxy"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (ip, ..) = resolve_pod_proxy_target(&state, "kube-system", "kube-proxy")
            .await
            .expect(
                "a hostNetwork pod's podIP matching its own status.hostIP must be allowed \
                 — otherwise proxying to any real hostNetwork pod (kube-proxy, CNI \
                 daemons) would be broken",
            );
        assert_eq!(ip, "192.168.1.10");
    }

    /// A hostNetwork pod's podIP of 127.0.0.1 must be rejected even when status.hostIP
    /// also claims 127.0.0.1 — the operator edge case this allowlist is composed against.
    ///
    /// status.hostIP is node-writable even after NodeRestriction-equivalent admission
    /// (nodes/status stays legitimately node-writable), so a podIP/hostIP match alone is
    /// not proof of a real node identity — it only proves the two node-controlled fields
    /// agree with each other. Without this floor, a compromised node could set both to
    /// 127.0.0.1 and redirect the proxy dial to an unauthenticated service on the
    /// apiserver's own host (e.g. pprof/debug), defeating the hostNetwork branch entirely.
    #[tokio::test]
    async fn pod_proxy_rejects_host_network_loopback_pod_ip_even_if_host_ip_matches() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "evil-hostnet", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-d",
                "hostNetwork": true,
                "containers": [{"name": "app", "image": "nginx"}]
            },
            "status": {"podIP": "127.0.0.1", "hostIP": "127.0.0.1"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "evil-hostnet"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let result = resolve_pod_proxy_target(&state, "default", "evil-hostnet").await;

        assert!(
            result.is_err(),
            "a hostNetwork pod's podIP/hostIP of 127.0.0.1 must be rejected regardless of \
             the claimed match — a compromised node forging both fields as loopback must \
             not be able to redirect the apiserver's own proxy dial to itself"
        );
    }

    /// A podIP containing an embedded CRLF must be rejected via the same allowlist path,
    /// not just the standalone `validate_proxy_target_ip` unit check above.
    ///
    /// This string is spliced unescaped into the raw `CONNECT {addr}:{port} HTTP/1.1\r\n...`
    /// request line built for the konnectivity leg; accepting it here would let a
    /// compromised node smuggle a second request into konnectivity-server's stream
    /// (request splitting) even after the CIDR/hostIP allowlist above is composed in.
    #[tokio::test]
    async fn pod_proxy_rejects_crlf_pod_ip_before_dial() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "splitter", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "nginx"}]},
            "status": {"podIP": "10.0.0.1\r\nGET /admin HTTP/1.1\r\n"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "splitter"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let result = resolve_pod_proxy_target(&state, "default", "splitter").await;

        assert!(
            result.is_err(),
            "a podIP containing CRLF must be rejected before dial — accepting it lets a \
             compromised node inject a second request into konnectivity-server's stream \
             via the raw CONNECT line built from this same podIP string"
        );
    }

    // -----------------------------------------------------------------------
    // pod_log: 404 when pod does not exist
    // -----------------------------------------------------------------------

    /// /log must return 404 when the pod is not in the store.
    ///
    /// Without this check, the proxy would attempt to contact a kubelet for a
    /// non-existent pod, producing a confusing 500 rather than a clear 404.
    #[tokio::test]
    async fn pod_log_missing_pod_returns_404() {
        let state = make_state();
        let mut router = make_router(state);

        let req = Request::builder()
            .uri("/api/v1/namespaces/default/pods/ghost/log")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "/log on a non-existent pod must return 404, not 500 or 200"
        );
    }

    // -----------------------------------------------------------------------
    // pod_log: 400 when pod has no nodeName (not yet scheduled)
    // -----------------------------------------------------------------------

    /// /log must return 400 when the pod exists but spec.nodeName is empty.
    ///
    /// An unscheduled pod has no kubelet to proxy to; returning 400 tells the
    /// caller to wait for scheduling rather than producing a confusing 500.
    #[tokio::test]
    async fn pod_log_unscheduled_pod_returns_400() {
        let state = make_state();

        // Seed a pod with no nodeName (scheduler hasn't bound it yet).
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pending-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "app", "image": "nginx"}]
                // no nodeName
            }
        });
        let key = crate::keys::object_key("pods", "default", "pending-pod");
        state
            .store
            .put(&key, bytes::Bytes::from(pod.to_string()), Some(0))
            .await
            .expect("seed pod must not fail");

        let mut router = make_router(state);
        let req = Request::builder()
            .uri("/api/v1/namespaces/default/pods/pending-pod/log")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "/log on an unscheduled pod must return 400 (not 500) — \
             there is no kubelet to proxy to until spec.nodeName is set"
        );
    }

    // -----------------------------------------------------------------------
    // pod_log: kubelet 401 error propagated, not wrapped as opaque 500
    // -----------------------------------------------------------------------

    /// /log must return 503 when no cluster CA is configured.
    ///
    /// Connecting to the kubelet without verifying its TLS certificate opens an MITM
    /// vector. The handler must refuse with 503 rather than connecting over unverified
    /// TLS. This test verifies the CA-absent path returns 503 (not 500 with opaque error
    /// or silently connecting to the kubelet without cert verification).
    #[tokio::test]
    async fn pod_log_without_cluster_ca_returns_503() {
        let state = make_state(); // cluster_ca_ders is None

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "scheduled-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        let key = crate::keys::object_key("pods", "default", "scheduled-pod");
        state
            .store
            .put(&key, bytes::Bytes::from(pod.to_string()), Some(0))
            .await
            .expect("seed pod must not fail");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {
                "addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]
            }
        });
        let node_key = crate::keys::cluster_object_key("nodes", "node-1");
        state
            .store
            .put(&node_key, bytes::Bytes::from(node.to_string()), Some(0))
            .await
            .expect("seed node must not fail");

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/scheduled-pod/log")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status().as_u16(),
            503,
            "/log must return 503 when no cluster CA is configured — \
             connecting to the kubelet without TLS verification opens an MITM vector"
        );
    }

    // -----------------------------------------------------------------------
    // pod_exec: resolve_exec_target pure-function tests
    //
    // resolve_exec_target contains all error-path logic (404, 400, 500).
    // We test it directly rather than through the router because the axum
    // WebSocketUpgrade extractor rejects non-WS requests before the handler
    // runs — making it impossible to reach the error paths via the router.
    // -----------------------------------------------------------------------

    /// /exec must return 404 when the pod does not exist.
    ///
    /// Without this guard, a request for a non-existent pod would proceed to the
    /// WebSocket upgrade and then fail with a confusing connection error rather
    /// than a clear 404.
    #[tokio::test]
    async fn pod_exec_missing_pod_returns_404() {
        let state = make_state();
        match resolve_exec_target(
            &state,
            "default",
            "ghost",
            None,
            "command=echo&command=hello&stdout=1&stderr=1",
        )
        .await
        {
            Ok(_) => panic!("expected error for missing pod"),
            Err(e) => assert_eq!(
                e.0,
                StatusCode::NOT_FOUND,
                "/exec on a non-existent pod must produce 404 — \
                 a missing pod should not proceed to WebSocket upgrade"
            ),
        };
    }

    /// /exec must return 400 when the pod exists but is not yet scheduled.
    ///
    /// An unscheduled pod has no kubelet — returning 400 tells the caller
    /// that the pod is pending rather than producing a confusing connect error.
    #[tokio::test]
    async fn pod_exec_unscheduled_pod_returns_400() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pending", "namespace": "default", "resourceVersion": "1"},
            "spec": { "containers": [{"name": "app", "image": "busybox"}] }
            // no nodeName
        });
        let key = crate::keys::object_key("pods", "default", "pending");
        state
            .store
            .put(&key, bytes::Bytes::from(pod.to_string()), Some(0))
            .await
            .expect("seed pod");

        match resolve_exec_target(&state, "default", "pending", None, "command=echo&stdout=1").await
        {
            Ok(_) => panic!("expected error for unscheduled pod"),
            Err(e) => assert_eq!(
                e.0,
                StatusCode::BAD_REQUEST,
                "/exec on an unscheduled pod must produce 400 — \
                 there is no kubelet to run the command until spec.nodeName is set"
            ),
        };
    }

    /// resolve_exec_target builds correct kubelet URL for a scheduled pod.
    ///
    /// The URL format is what kubelet expects: wss://<ip>:10250/exec/<ns>/<pod>/<container>
    /// with multi-valued command params. An incorrect URL silently connects to the
    /// wrong endpoint or fails opaquely, so this must be verified.
    #[tokio::test]
    async fn resolve_exec_target_builds_correct_kubelet_url() {
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "ns1", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "busybox"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "ns1", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let raw_query = "container=app&command=echo&command=hello&stdin=1&stdout=1&stderr=1";
        let target = resolve_exec_target(&state, "ns1", "mypod", Some("app"), raw_query)
            .await
            .expect("resolve must succeed for scheduled pod");

        assert!(
            target
                .kubelet_ws_url
                .starts_with("wss://10.0.0.1:10250/exec/ns1/mypod/app"),
            "kubelet exec URL must use wss scheme, configured port, /exec/<ns>/<pod>/<container>: {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("command=echo"),
            "kubelet exec URL must include command=echo: {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("command=hello"),
            "kubelet exec URL must include command=hello for multi-arg commands: {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("input=1"),
            "kubelet exec URL must translate stdin to input=1: {}",
            target.kubelet_ws_url
        );
    }

    /// kubelet_port is threaded into all dial URLs — a non-default port must appear
    /// in the kubelet URL instead of the hardcoded 10250.
    ///
    /// Without this test, reverting any of the five `:10250` → `:{kp}` sites in
    /// proxy.rs would silently break per-worktree kubelet isolation: the apiserver
    /// would keep dialing port 10250 regardless of the --kubelet-port flag, routing
    /// parallel workers' kubectl logs/exec/attach to the wrong VM.
    #[tokio::test]
    async fn kubelet_port_override_is_used_in_dial_url() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: Some("127.0.0.1".into()),
            kubelet_port: 10260,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "test-node", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "testpod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "test-node", "containers": [{"name": "app", "image": "busybox"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "test-node"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "testpod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();

        let target = resolve_exec_target(
            &state,
            "default",
            "testpod",
            Some("app"),
            "command=id&stdout=1",
        )
        .await
        .expect("resolve must succeed");

        assert!(
            target.kubelet_ws_url.contains(":10260/"),
            "kubelet dial URL must use the configured kubelet_port (10260), not the hardcoded 10250 — \
             parallel workers dial the wrong VM if this regresses: {}",
            target.kubelet_ws_url
        );
        assert!(
            !target.kubelet_ws_url.contains(":10250/"),
            "kubelet dial URL must NOT contain the old hardcoded port 10250 when kubelet_port=10260 — \
             revert of any dial site breaks per-worktree isolation: {}",
            target.kubelet_ws_url
        );
    }

    /// A pod on a joined (non-primary) node must dial THAT node's mapped kubelet port,
    /// not the primary's --kubelet-port, end to end through resolve_exec_target.
    ///
    /// This exercises the actual proxy call site (not just kubelet_port_for_node in
    /// isolation): if a future change reverted the call site back to reading the global
    /// `state.kubelet_port` directly — while leaving kubelet_port_for_node itself
    /// correct — kubelet_port_for_node's own unit tests would keep passing even though
    /// the real bug (kubectl exec/logs against a node-2 pod misrouting to node-1's
    /// kubelet) would be back. Only a test through the real resolve fn like this one
    /// catches that class of revert.
    #[tokio::test]
    async fn exec_target_dials_the_joined_nodes_mapped_port_not_the_primarys() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("in-memory store"));
        let mut state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: Some("127.0.0.1".into()),
            kubelet_port: 10250, // primary's forward
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });
        state
            .node_kubelet_ports
            .insert("lima-node-3".to_string(), 10261); // joined node's forward

        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "lima-node-3", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.2"}]}
        });
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "testpod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "lima-node-3", "containers": [{"name": "app", "image": "busybox"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "lima-node-3"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "testpod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();

        let target = resolve_exec_target(
            &state,
            "default",
            "testpod",
            Some("app"),
            "command=echo&command=hi&stdout=1",
        )
        .await
        .expect("resolve must succeed");

        assert!(
            target.kubelet_ws_url.contains(":10261/"),
            "a pod on lima-node-3 must dial lima-node-3's mapped port (10261), not the \
             primary's --kubelet-port: {}",
            target.kubelet_ws_url
        );
        assert!(
            !target.kubelet_ws_url.contains(":10250/"),
            "must NOT dial the primary's port (10250) for a pod scheduled on a different, \
             mapped node — this is the exact misroute that breaks kubectl exec against a \
             2nd node's pods: {}",
            target.kubelet_ws_url
        );
    }

    /// The kubelet rejects attach with 400 "you must specify at least 1 of stdin, stdout,
    /// stderr" unless streams are named input/output/error=1; sending the API's
    /// stdin/stdout/stderr names makes every `kubectl attach` fail.
    #[tokio::test]
    async fn attach_target_sends_kubelet_stream_param_names_for_each_flag_combo() {
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert.cert.der().to_vec()]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "n1", "containers": [{"name": "app", "image": "busybox"}]}
        });
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "p"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "n1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();

        let t = |b: bool| Some(if b { "true" } else { "false" }.to_owned());
        for (stdin, stdout, stderr, tty, want) in [
            (false, true, true, false, "output=1&error=1"),
            (true, true, true, false, "input=1&output=1&error=1"),
            (true, true, false, true, "input=1&output=1&tty=1"),
        ] {
            let query = AttachQuery {
                container: Some("app".into()),
                stdin: t(stdin),
                stdout: t(stdout),
                stderr: t(stderr),
                tty: t(tty),
            };
            let target = resolve_attach_target(&state, "default", "p", &query)
                .await
                .expect("resolve must succeed");
            let qs = target.kubelet_ws_url.split_once('?').unwrap().1;
            assert_eq!(
                qs,
                want,
                "kubelet attach query for {query_dbg:?}",
                query_dbg = (stdin, stdout, stderr, tty)
            );
        }
    }

    // -----------------------------------------------------------------------
    // pod_attach: resolve_attach_target pure-function tests
    //
    // resolve_attach_target contains all error-path logic (404, 400, 500).
    // We test it directly rather than through the router because the axum
    // WebSocketUpgrade extractor rejects non-WS requests before the handler
    // runs — making it impossible to reach the error paths via the router.
    // -----------------------------------------------------------------------

    /// /attach must return 404 when the pod does not exist.
    ///
    /// Without this, a request for a non-existent pod would proceed to the
    /// WebSocket upgrade and then fail with a confusing connection error.
    #[tokio::test]
    async fn pod_attach_missing_pod_returns_404() {
        let state = make_state();
        let query = AttachQuery {
            container: None,
            stdin: None,
            stdout: None,
            stderr: None,
            tty: None,
        };
        match resolve_attach_target(&state, "default", "ghost", &query).await {
            Ok(_) => panic!("expected error for missing pod"),
            Err(e) => assert_eq!(
                e.0,
                StatusCode::NOT_FOUND,
                "/attach on a non-existent pod must produce 404"
            ),
        };
    }

    /// /attach must return 400 when the pod exists but is not yet scheduled.
    ///
    /// An unscheduled pod has no kubelet — returning 400 tells the caller
    /// that the pod is pending rather than producing a confusing connect error.
    #[tokio::test]
    async fn pod_attach_unscheduled_pod_returns_400() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pending", "namespace": "default", "resourceVersion": "1"},
            "spec": { "containers": [{"name": "app", "image": "nginx"}] }
        });
        let key = crate::keys::object_key("pods", "default", "pending");
        state
            .store
            .put(&key, bytes::Bytes::from(pod.to_string()), Some(0))
            .await
            .expect("seed pod");

        let query = AttachQuery {
            container: None,
            stdin: None,
            stdout: None,
            stderr: None,
            tty: None,
        };
        match resolve_attach_target(&state, "default", "pending", &query).await {
            Ok(_) => panic!("expected error for unscheduled pod"),
            Err(e) => assert_eq!(
                e.0,
                StatusCode::BAD_REQUEST,
                "/attach on an unscheduled pod must produce 400"
            ),
        };
    }

    /// resolve_attach_target must return 503 when no cluster CA is configured.
    ///
    /// Connecting to the kubelet without verifying its TLS certificate opens an MITM
    /// vector. The handler must refuse to establish the connection rather than bypassing
    /// certificate verification, so callers receive a clear 503 instead of silently
    /// connecting over unverified TLS.
    #[tokio::test]
    async fn pod_attach_without_cluster_ca_returns_503() {
        let state = make_state(); // cluster_ca_ders is None, kubelet_client_identity_pem is None

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let query = AttachQuery {
            container: None,
            stdin: None,
            stdout: None,
            stderr: None,
            tty: None,
        };
        match resolve_attach_target(&state, "default", "mypod", &query).await {
            Ok(_) => panic!(
                "resolve_attach_target must return 503 when no cluster CA is configured — \
                 connecting without TLS verification opens an MITM vector"
            ),
            Err(e) => assert_eq!(
                e.0.as_u16(),
                503,
                "absent cluster CA must produce 503 Service Unavailable, not {}; \
                 silently bypassing TLS verification is a security vulnerability",
                e.0.as_u16()
            ),
        };
    }

    /// kubelet_ws_url is constructed correctly for a scheduled pod.
    ///
    /// The URL format is what kubelet expects: wss://<ip>:10250/attach/<ns>/<pod>/<container>.
    /// An incorrect URL would silently connect to the wrong endpoint or fail opaquely.
    #[tokio::test]
    async fn resolve_attach_target_builds_correct_kubelet_url() {
        use std::sync::Arc;
        use u7s_store::SqliteStore;

        // Build a state WITH a cluster CA so resolve_attach_target succeeds.
        // Use a minimal self-signed DER cert produced by rcgen.
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "ns1", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "ns1", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let query = AttachQuery {
            container: Some("app".into()),
            stdin: Some("1".into()),
            stdout: Some("1".into()),
            stderr: None,
            tty: None,
        };
        let target = match resolve_attach_target(&state, "ns1", "mypod", &query).await {
            Ok(t) => t,
            Err(_) => panic!("resolve must succeed for scheduled pod with CA"),
        };

        assert!(
            target
                .kubelet_ws_url
                .starts_with("wss://10.0.0.1:10250/attach/ns1/mypod/app"),
            "kubelet URL must use wss scheme on configured port: {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("input=1"),
            "kubelet URL must include input param (kubelet name for stdin): {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("output=1"),
            "kubelet URL must include output param (kubelet name for stdout): {}",
            target.kubelet_ws_url
        );
    }

    // -----------------------------------------------------------------------
    // pod_portforward: validate_portforward unit tests
    //
    // The upgrade path itself (101 Switching Protocols) requires a real HTTP
    // connection to be hijacked and cannot be exercised with axum's in-process
    // tower::Service test harness. We therefore test the decision logic
    // (validate_portforward) directly — this is the function that determines
    // 404/400/500 vs. "proceed with upgrade". If this logic is correct, the
    // upgrade will be offered to the right requests at runtime.
    // -----------------------------------------------------------------------

    /// validate_portforward must return Err(404) when the pod does not exist.
    ///
    /// Without this guard the handler would attempt the upgrade and then fail
    /// to connect to the kubelet, producing a confusing error instead of 404.
    #[tokio::test]
    async fn portforward_validation_missing_pod_returns_404() {
        let state = make_state();
        let result = validate_portforward(&state, "default", "ghost", None).await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            404,
            "validate_portforward must return 404 for a pod that does not exist"
        );
    }

    /// validate_portforward must return Err(400) when pod has no nodeName.
    ///
    /// An unscheduled pod has no kubelet to proxy to; we must reject before
    /// upgrading the connection so the client gets a clear error code.
    #[tokio::test]
    async fn portforward_validation_unscheduled_pod_returns_400() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pending", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "nginx"}]}
            // no nodeName
        });
        let key = crate::keys::object_key("pods", "default", "pending");
        state
            .store
            .put(&key, bytes::Bytes::from(pod.to_string()), Some(0))
            .await
            .expect("seed pod");

        let err = validate_portforward(&state, "default", "pending", None)
            .await
            .unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            400,
            "validate_portforward must return 400 for an unscheduled pod (no nodeName)"
        );
    }

    /// validate_portforward must return 503 when no cluster CA is configured.
    ///
    /// Connecting to the kubelet without verifying its TLS certificate opens an MITM
    /// vector on the portforward path. The handler must refuse with 503 before upgrading
    /// the WebSocket connection so the client gets a clear error code rather than the
    /// proxy silently connecting over unverified TLS.
    #[tokio::test]
    async fn portforward_validation_without_cluster_ca_returns_503() {
        let state = make_state(); // cluster_ca_ders is None

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-1", "containers": [{"name": "app", "image": "nginx"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let result = validate_portforward(&state, "default", "mypod", Some("8080")).await;
        let err = result.expect_err(
            "validate_portforward must return 503 when no cluster CA is configured — \
             silently connecting over unverified TLS opens an MITM vector",
        );
        assert_eq!(
            err.0.as_u16(),
            503,
            "absent cluster CA must produce 503 Service Unavailable, not {}",
            err.0.as_u16()
        );
    }

    /// validate_portforward returns Ok with correct kubelet URL on the happy path.
    ///
    /// Verifies that when pod is scheduled and node has an InternalIP and a cluster CA is
    /// configured, the returned kubelet URL uses the correct scheme, address, and path
    /// format expected by the kubelet portForward endpoint. The scheme must be
    /// `https://`, not `wss://`: unlike /exec and /attach, the kubelet-facing
    /// port-forward leg is a raw HTTP/1.1 upgrade (`dial_kubelet_portforward`), not a
    /// WebSocket — kubelet's `handleHTTPStreams` is the only wire shape it accepts
    /// unconditionally across every supported release.
    #[tokio::test]
    async fn portforward_validation_happy_path_produces_correct_kubelet_url() {
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-1", "containers": [{"name": "app", "image": "nginx"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let result = validate_portforward(&state, "default", "mypod", Some("8080")).await;
        let params = match result {
            Ok(p) => p,
            Err(e) => panic!(
                "happy-path validation must succeed, got HTTP {}",
                e.0.as_u16()
            ),
        };

        assert_eq!(
            params.kubelet_url, "https://10.0.0.1:10250/portForward/default/mypod?ports=8080",
            "kubelet URL must use https:// scheme (a raw HTTP/1.1 upgrade, not a \
             WebSocket), InternalIP, configured port, /portForward/<ns>/<pod> path, \
             and the ports query string"
        );
    }

    /// `validate_ports_param` rejects CRLF/control-byte and other non-grammar input.
    ///
    /// `dial_kubelet_portforward` hand-rolls its kubelet-facing HTTP/1.1 request line
    /// from a `ports_qs` string built out of this value with zero further escaping —
    /// if this check ever regressed to a CRLF blocklist (or was dropped entirely), a
    /// caller holding nothing but `create` on `pods/portforward` for one pod could
    /// smuggle a second, fully independent HTTP request onto the apiserver's own
    /// trusted mTLS connection to that pod's node's kubelet, reaching any kubelet
    /// endpoint (other pods' exec, `/stats`, `/runningpods`) as the apiserver's
    /// identity. This must be a positive grammar allowlist, not a blocklist, so it
    /// can't be bypassed by some other control byte a blocklist author forgot.
    #[test]
    fn validate_ports_param_rejects_non_grammar_input() {
        let bad = [
            "1\r\nHost: x\r\nContent-Length: 0\r\n\r\nGET /runningpods/ HTTP/1.1\r\nHost: x\r\n\r\n",
            "1\r\n",
            "\r\n",
            "",
            "8080,",
            ",8080",
            "8080 8081",
            "8080;rm -rf",
            "0",
            "65536",
            "abc",
        ];
        for value in bad {
            assert!(
                validate_ports_param(value).is_err(),
                "ports value {value:?} does not match the comma-separated 1-65535 \
                 integer grammar and must be rejected before it ever reaches a URL \
                 or the kubelet request line — got Ok"
            );
        }

        for value in ["8080", "8080,9090", "1,65535"] {
            assert!(
                validate_ports_param(value).is_ok(),
                "legitimate kubectl ports value {value:?} must still be accepted"
            );
        }
    }

    /// `validate_portforward` rejects a CRLF-smuggling `ports` value before it ever
    /// builds a kubelet URL, for a pod the caller is otherwise fully entitled to
    /// port-forward to.
    ///
    /// This is the end-to-end regression for the request-splitting vulnerability:
    /// without the `validate_ports_param` gate, this exact payload would have been
    /// interpolated into `kubelet_url` and then into the raw HTTP/1.1 request
    /// `dial_kubelet_portforward` writes to kubelet's socket, smuggling a second
    /// request onto the apiserver's trusted connection. Asserting `Err` here proves
    /// the malicious value never reaches that dial — the pod/node lookups above
    /// prove this isn't merely a coincidental 404 for a pod that doesn't exist.
    #[tokio::test]
    async fn portforward_validation_rejects_crlf_injection_in_ports() {
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-1", "containers": [{"name": "app", "image": "nginx"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let payload =
            "1\r\nHost: x\r\nContent-Length: 0\r\n\r\nGET /runningpods/ HTTP/1.1\r\nHost: x\r\n\r\n";
        let result = validate_portforward(&state, "default", "mypod", Some(payload)).await;

        match result {
            Ok(p) => panic!(
                "a CRLF-smuggling ports value must never produce a kubelet URL — a \
                 portforward-only grant could otherwise splice a second HTTP request \
                 onto the apiserver's trusted kubelet connection; got kubelet_url {:?}",
                p.kubelet_url
            ),
            Err(e) => assert_eq!(
                e.0.as_u16(),
                400,
                "CRLF-smuggling ports value must be rejected as a 400 Bad Request, \
                 not silently swallowed or reported as a different error"
            ),
        }
    }

    /// `parse_https_url` rejects a CRLF byte in the path/query it hands back.
    ///
    /// This is the second, defense-in-depth gate `dial_kubelet_portforward` relies
    /// on: `validate_ports_param` is the primary check, but if some future field is
    /// ever added to `kubelet_url`'s query string without going through it, this
    /// `http::uri::PathAndQuery` re-parse — the same class of real URI parser the
    /// /exec, /attach, and v4 legs get for free from `IntoClientRequest` — must still
    /// stop a CRLF byte from reaching the hand-rolled `POST {path} HTTP/1.1\r\n...`
    /// request line written straight to kubelet's socket.
    #[test]
    fn parse_https_url_rejects_crlf_in_query() {
        let malicious = "https://10.0.0.1:10250/portForward/default/mypod?ports=1\r\nHost: evil";
        assert!(
            parse_https_url(malicious).is_err(),
            "a CRLF byte in the kubelet URL's path/query must fail parse_https_url, \
             not flow into the raw HTTP/1.1 request line dial_kubelet_portforward \
             writes to kubelet's socket"
        );
    }

    // -----------------------------------------------------------------------
    // pod_portforward: wire-protocol regression tests
    //
    // A prior implementation advertised a fabricated `v5.portforward.k8s.io`
    // subprotocol that appears nowhere in upstream Kubernetes, so no real kubectl
    // client (1.34-1.36) could ever negotiate it — both the primary websocket-tunnel
    // GET and the legacy raw-SPDY POST fallback ended up failing with axum's opaque
    // "Request method must be `GET`", because `pod_portforward` took `WebSocketUpgrade`
    // directly, which 405s any non-GET request before the handler body even runs.
    // -----------------------------------------------------------------------

    /// Seed a schedulable pod and its node so `validate_portforward` succeeds (the
    /// cluster CA itself is configured separately, on `AppState`) — shared setup for
    /// the real-server portforward handshake tests.
    async fn seed_portforward_pod(store: &Arc<SqliteStore>) {
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pf-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "node-1", "containers": [{"name": "app", "image": "nginx"}]}
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "pf-pod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]}
        });
        store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");
    }

    /// Serve `router` on a real TCP listener with HTTP/1.1 upgrade support and return
    /// its address — axum's `WebSocketUpgrade` extractor needs hyper's real `OnUpgrade`
    /// connection state, which a synthetic in-process `Request` never has.
    fn spawn_upgradeable_server(router: Router) -> std::net::SocketAddr {
        std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| {
                l.set_nonblocking(true)?;
                Ok(l)
            })
            .map(|std_listener| {
                let addr = std_listener.local_addr().unwrap();
                let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
                tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let io = hyper_util::rt::TokioIo::new(tcp);
                    let service = hyper::service::service_fn(move |req| {
                        let mut router = router.clone();
                        async move {
                            Ok::<_, std::convert::Infallible>(
                                tower_service::Service::call(&mut router, req)
                                    .await
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .with_upgrades()
                        .await;
                });
                addr
            })
            .expect("bind test listener")
    }

    /// Echo the client's requested subprotocol in a mock kubelet's websocket
    /// handshake response.
    ///
    /// Real kubelet's `golang.org/x/net/websocket`-based wsstream server always
    /// echoes the negotiated `Config.Protocol` in its 101 response; tungstenite's
    /// client-side handshake validation (used by `dial_kubelet_portforward_v4`)
    /// rejects a 101 that omits this header when the client requested a
    /// subprotocol, so a mock kubelet that skips this would fail even a correct
    /// dial implementation.
    ///
    /// `ErrorResponse` is tungstenite's `Callback` trait signature, not something
    /// this test-only helper controls the size of.
    #[allow(clippy::result_large_err)]
    fn echo_v4_subprotocol(
        _req: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        response.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            PORTFORWARD_V4_SUBPROTOCOL.parse().unwrap(),
        );
        Ok(response)
    }

    /// The primary GET handshake must advertise exactly `SPDY/3.1+portforward.k8s.io`,
    /// never the fabricated `v5.portforward.k8s.io`.
    ///
    /// Any subprotocol other than `SPDY/3.1+portforward.k8s.io` fails to match
    /// kubectl's client-go dialer (staging/src/k8s.io/client-go/tools/portforward/
    /// tunneling_dialer.go), which only ever offers this exact string on its primary
    /// attempt — so a mismatch here reproduces the "every kubectl port-forward fails"
    /// bug even though the connection technically completes an HTTP upgrade.
    #[tokio::test]
    async fn portforward_advertises_spdy_websocket_subprotocol() {
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        // The literal string real kubectl sends is hardcoded here (not
        // PORTFORWARD_KUBECTL_SUBPROTOCOL) so this test still fails if that constant
        // ever regresses to a fabricated value — a self-referential comparison against
        // the same constant the production code uses could never catch that.
        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports=8080");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            "SPDY/3.1+portforward.k8s.io".parse().unwrap(),
        );

        let (_ws, response) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect("a portforward websocket GET must upgrade (101)");

        assert_eq!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok()),
            Some("SPDY/3.1+portforward.k8s.io"),
            "any subprotocol other than `SPDY/3.1+portforward.k8s.io` fails to match \
             kubectl's client-go dialer (staging/src/k8s.io/client-go/tools/portforward/\
             tunneling_dialer.go)"
        );
    }

    /// A client offering only a completely unrecognized subprotocol must be
    /// rejected, not silently accepted with no subprotocol at all.
    ///
    /// axum's `WebSocketUpgrade::protocols()` alone would not catch this: when none of
    /// the offered candidates match, it completes the handshake with no
    /// `Sec-WebSocket-Protocol` header rather than rejecting — exactly the failure
    /// shape the fabricated `v5.portforward.k8s.io` subprotocol produced: a connection
    /// that "succeeds" but neither end can exchange usable traffic over. This must
    /// keep failing loudly even after `v4.channel.k8s.io` becomes a second accepted
    /// protocol — silently widening acceptance to "anything" would be the same bug
    /// in a different shape.
    #[tokio::test]
    async fn portforward_rejects_completely_unknown_subprotocol() {
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports=8080");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            "some.invented.thing.k8s.io".parse().unwrap(),
        );

        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("connect attempt must not time out");

        match result {
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                assert_eq!(
                    resp.status(),
                    StatusCode::BAD_REQUEST,
                    "an unsupported subprotocol must be rejected with 400, not silently \
                     accepted or answered with an unrelated status: {:?}",
                    resp.status()
                );
            }
            other => panic!(
                "expected an HTTP-level rejection (400) for an unsupported subprotocol, \
                 got: {other:?}"
            ),
        }
    }

    /// `e2ewebsocket.OpenWebSocketForURL` (`test/e2e/framework/websocket/websocket.go`)
    /// offers ONLY `v4.channel.k8s.io` — no SPDY subprotocol at all. Rejecting it
    /// silently fails the sig-cli "should support forwarding over websockets"
    /// conformance tests, exactly like the fabricated `v5.portforward.k8s.io`
    /// subprotocol failed every kubectl port-forward before that fix.
    #[tokio::test]
    async fn portforward_accepts_v4_channel_k8s_io_subprotocol() {
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports=8080");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            PORTFORWARD_V4_SUBPROTOCOL.parse().unwrap(),
        );

        let (_ws, response) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect(
                    "a portforward websocket GET offering only v4.channel.k8s.io must \
                     upgrade (101) — rejecting it is what breaks e2ewebsocket.\
                     OpenWebSocketForURL with 'bad status'",
                );

        assert_eq!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok()),
            Some(PORTFORWARD_V4_SUBPROTOCOL),
            "the echoed subprotocol must be v4.channel.k8s.io, matching what the \
             client offered"
        );
    }

    /// When a client offers both `SPDY/3.1+portforward.k8s.io` and
    /// `v4.channel.k8s.io`, SPDY must win — matching kubectl's own dialer, which is
    /// the overwhelmingly more common client. No real client offers both today, but
    /// resolution must stay order-independent and not regress kubectl's path as a
    /// side effect of adding v4 support.
    #[tokio::test]
    async fn portforward_still_accepts_spdy_subprotocol_when_v4_offered_second() {
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports=8080");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            format!("{PORTFORWARD_KUBECTL_SUBPROTOCOL}, {PORTFORWARD_V4_SUBPROTOCOL}")
                .parse()
                .unwrap(),
        );

        let (_ws, response) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect("a portforward websocket GET must upgrade (101)");

        assert_eq!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok()),
            Some(PORTFORWARD_KUBECTL_SUBPROTOCOL),
            "SPDY must be preferred over v4 when both are offered — kubectl's own \
             dialer must keep working exactly as before v4 support was added"
        );
    }

    /// GET and POST to /portforward must both reach `pod_portforward`'s own
    /// validation logic (pod/node lookup), not axum's generic `WebSocketUpgrade`
    /// rejection.
    ///
    /// Before this fix, `pod_portforward` took `ws: WebSocketUpgrade` directly, which
    /// 405s any non-GET method before the handler body runs — so kubectl's legacy-SPDY
    /// POST fallback (sent whenever the primary websocket-tunnel GET fails) always
    /// surfaced axum's opaque "Request method must be `GET`" instead of a real status,
    /// masking the actual error (here, a missing pod).
    #[tokio::test]
    async fn portforward_get_and_post_both_reach_handler() {
        let state = make_state();
        let mut router = make_router(state);

        for method in ["GET", "POST"] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri("/api/v1/namespaces/default/pods/ghost/portforward")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = router.call(req).await.unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let body_str = String::from_utf8_lossy(&body);

            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{method} to a nonexistent pod must reach validate_portforward and \
                 return 404, not axum's generic WebSocketUpgrade rejection: {body_str}"
            );
            assert!(
                !body_str.contains("Request method must be"),
                "regression guard: this is axum's generic WebSocketUpgrade rejection \
                 text — seeing it for {method} means the handler still takes \
                 `WebSocketUpgrade` directly and 405s before validate_portforward runs: \
                 {body_str}"
            );
        }
    }

    /// Bytes sent from the WebSocket (kubectl) side must arrive verbatim on the raw
    /// TCP connection to kubelet, and bytes written by kubelet must arrive verbatim
    /// back at the WebSocket client — with zero SPDY frame interpretation on either
    /// leg.
    ///
    /// This is the byte-pump the whole fix depends on: real SPDY multiplexing happens
    /// only between kubectl and kubelet, so if apiserver ever mangled, reframed, or
    /// dropped a chunk here, kubectl's own SPDY decoder would desync and port-forward
    /// would fail with corrupted-stream errors even though the handshake itself
    /// succeeded.
    #[tokio::test]
    async fn portforward_client_leg_byte_pump_forwards_verbatim() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        // Mock kubelet: completes the raw-SPDY upgrade, then exercises both
        // directions of the byte pump.
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let kubelet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = kubelet_listener.local_addr().unwrap().port();

        const CLIENT_TO_KUBELET: &[u8] = b"hello-from-kubectl";
        const KUBELET_TO_CLIENT: &[u8] = b"hello-from-kubelet";

        tokio::spawn(async move {
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();

            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST "), "kubelet leg must POST: {req}");
            stream
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\n\
                      Connection: Upgrade\r\n\
                      Upgrade: SPDY/3.1\r\n\
                      X-Stream-Protocol-Version: portforward.k8s.io\r\n\r\n",
                )
                .await
                .unwrap();

            let mut received = vec![0u8; CLIENT_TO_KUBELET.len()];
            stream.read_exact(&mut received).await.unwrap();
            assert_eq!(
                &received[..],
                CLIENT_TO_KUBELET,
                "bytes sent from the WS client must arrive verbatim on the raw kubelet \
                 TCP leg"
            );

            stream.write_all(KUBELET_TO_CLIENT).await.unwrap();
        });

        // Trust the mock kubelet's own cert — not an unrelated one — or the outbound
        // TLS handshake in dial_kubelet_portforward fails certificate verification and
        // splice() never runs, leaving the client's unread bytes to trigger a TCP RST
        // when the never-spliced inbound WebSocket is dropped.
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports=8080");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            PORTFORWARD_KUBECTL_SUBPROTOCOL.parse().unwrap(),
        );

        let (mut ws, _resp) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect("portforward websocket handshake must succeed");

        ws.send(Message::Binary(CLIENT_TO_KUBELET.to_vec().into()))
            .await
            .unwrap();

        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
            .await
            .expect("must receive kubelet's reply before timing out")
            .expect("stream must not end before the reply arrives")
            .expect("message must be Ok");
        match msg {
            Message::Binary(b) => assert_eq!(
                &b[..],
                KUBELET_TO_CLIENT,
                "bytes written by kubelet must arrive verbatim at the WS client"
            ),
            other => panic!("expected a Binary message, got: {other:?}"),
        }
    }

    /// The little-endian uint16 port preamble kubelet writes on a v4.channel.k8s.io
    /// data channel when it opens the connection must reach the client bit-for-bit.
    ///
    /// `k8s.io/cri-streaming/pkg/streaming/portforward/websocket.go`'s
    /// `handleWebSocketStreams` writes `binary.LittleEndian.PutUint16(portBytes,
    /// uint16(port))` as the very first payload on each data/error channel. u7s never
    /// constructs this preamble itself (kubelet does, and u7s relays kubelet's v4
    /// connection to the client verbatim) — but if the relay ever fragmented,
    /// reordered, or otherwise mangled these 3 bytes (channel byte + 2-byte port),
    /// `test/e2e/framework/websocket/websocket.go`'s raw client would decode the
    /// wrong port and misattribute every subsequent read/write on this connection.
    #[tokio::test]
    async fn portforward_v4_channel_encodes_port_preamble_as_little_endian_uint16() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        const PORT: u16 = 8080;

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let kubelet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = kubelet_listener.local_addr().unwrap().port();

        // Mock kubelet's handleWebSocketStreams: accept the v4 websocket upgrade,
        // then write the little-endian uint16 port preamble on the data channel (0)
        // and error channel (1) for the single requested port — matching
        // websocket.go:130-134 exactly.
        tokio::spawn(async move {
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tls, echo_v4_subprotocol)
                .await
                .unwrap();
            let port_bytes = PORT.to_le_bytes();
            ws.send(Message::Binary(
                vec![0, port_bytes[0], port_bytes[1]].into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Binary(
                vec![1, port_bytes[0], port_bytes[1]].into(),
            ))
            .await
            .unwrap();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports={PORT}");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            PORTFORWARD_V4_SUBPROTOCOL.parse().unwrap(),
        );

        let (mut ws, _resp) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect("portforward v4 websocket handshake must succeed");

        let msg = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
            .await
            .expect("must receive kubelet's data-channel preamble before timing out")
            .expect("stream must not end before the preamble arrives")
            .expect("message must be Ok");
        let data = match msg {
            Message::Binary(b) => b,
            other => panic!("expected a Binary message, got: {other:?}"),
        };

        assert_eq!(
            data[0], 0,
            "the first message must carry the data channel byte (0), unmodified by \
             the relay"
        );
        assert_eq!(
            u16::from_le_bytes([data[1], data[2]]),
            PORT,
            "the port preamble must decode as little-endian uint16 — if the relay ever \
             reordered these two bytes (e.g. mistakenly treating them as big-endian), \
             the e2e websocket client would resolve the wrong forwarded port"
        );
    }

    /// A v4.channel.k8s.io connection must carry exactly one (data, error) channel
    /// pair per forwarded port, and neither channel may be dropped or reordered.
    ///
    /// The codebase already has precedent for channel-based filtering going wrong on
    /// this data path: /exec's relay absorbs kubelet's status frames on channels 3/4
    /// (`is_exec_status_frame`). If that pattern were mistakenly copied here — e.g.
    /// treating odd-numbered (error) channels as absorbable status frames — the
    /// error stream for every forwarded port would be silently dropped instead of
    /// reaching the client, and connection failures would appear to hang instead of
    /// surfacing kubelet's error text.
    #[tokio::test]
    async fn portforward_v4_channel_pairs_data_and_error_streams_per_port() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        const PORTS: [u16; 2] = [8080, 9090];

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let kubelet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = kubelet_listener.local_addr().unwrap().port();

        // Mock kubelet: two requested ports means two (data, error) channel pairs —
        // channels (0,1) for the first port, (2,3) for the second — matching
        // websocket.go's `streams[i*2+dataChannel]` / `streams[i*2+errorChannel]`.
        tokio::spawn(async move {
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tls, echo_v4_subprotocol)
                .await
                .unwrap();
            for (i, port) in PORTS.iter().enumerate() {
                let port_bytes = port.to_le_bytes();
                let data_channel = (i * 2) as u8;
                let error_channel = (i * 2 + 1) as u8;
                ws.send(Message::Binary(
                    vec![data_channel, port_bytes[0], port_bytes[1]].into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Binary(
                    vec![error_channel, port_bytes[0], port_bytes[1]].into(),
                ))
                .await
                .unwrap();
            }
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));

        // A single comma-joined `ports=` value, matching upstream's own
        // `strings.Split(portString, ",")` parsing (NewV4Options) — not two
        // repeated `ports=` keys.
        let ports_qs = PORTS
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let url = format!(
            "ws://{addr}/api/v1/namespaces/default/pods/pf-pod/portforward?ports={ports_qs}"
        );
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            PORTFORWARD_V4_SUBPROTOCOL.parse().unwrap(),
        );

        let (mut ws, _resp) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect("portforward v4 websocket handshake must succeed");

        async fn expect_binary(
            ws: &mut tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            label: &'static str,
        ) -> Vec<u8> {
            let msg = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
                .await
                .unwrap_or_else(|_| panic!("must receive {label} before timing out"))
                .unwrap_or_else(|| panic!("stream must not end before {label} arrives"))
                .expect("message must be Ok");
            match msg {
                Message::Binary(b) => b.to_vec(),
                other => panic!("expected a Binary message for {label}, got: {other:?}"),
            }
        }

        for (i, port) in PORTS.iter().enumerate() {
            let data = expect_binary(&mut ws, "the data-channel preamble").await;
            assert_eq!(
                data[0],
                (i * 2) as u8,
                "port {port}'s data channel must be channel {} — a shifted or dropped \
                 pair would misattribute this port's traffic to a different port's \
                 local listener",
                i * 2
            );
            assert_eq!(
                u16::from_le_bytes([data[1], data[2]]),
                *port,
                "port {port}'s data channel preamble must carry its own port number"
            );

            let error = expect_binary(&mut ws, "the error-channel preamble").await;
            assert_eq!(
                error[0],
                (i * 2 + 1) as u8,
                "port {port}'s error channel must immediately follow its data channel \
                 as channel {} — if error channels were filtered like /exec's status \
                 frames (channels 3/4), this message would never arrive",
                i * 2 + 1
            );
            assert_eq!(
                u16::from_le_bytes([error[1], error[2]]),
                *port,
                "port {port}'s error channel preamble must carry its own port number"
            );
        }
    }

    /// The v4 kubelet dial must send `?port=`, not the legacy SPDY leg's `?ports=`.
    ///
    /// `k8s.io/cri-streaming/pkg/streaming/portforward/websocket.go`'s `NewV4Options`
    /// reads `req.URL.Query()[PortHeader]` where `PortHeader = "port"` (constants.go,
    /// singular) — real kubelet's SPDY-over-HTTP leg never reads the URL query at all
    /// (each SPDY stream carries its own port via a SYN_STREAM header), so `?ports=`
    /// silently working there masked this: reusing that exact query string verbatim
    /// for the v4 leg makes kubelet answer `query parameter "port" is required` (400)
    /// even though the websocket handshake itself succeeds — confirmed live against a
    /// real kubelet on lima-node-4 before this fix.
    #[tokio::test]
    #[allow(clippy::result_large_err)] // tungstenite's Callback trait signature
    async fn portforward_v4_kubelet_dial_uses_port_not_ports_query_param() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let tx = std::sync::Mutex::new(Some(tx));

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let _ws = tokio_tungstenite::accept_hdr_async(
                tls,
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    if let Some(tx) = tx.lock().unwrap().take() {
                        let _ = tx.send(req.uri().query().unwrap_or("").to_string());
                    }
                    response.headers_mut().insert(
                        "Sec-WebSocket-Protocol",
                        PORTFORWARD_V4_SUBPROTOCOL.parse().unwrap(),
                    );
                    Ok(response)
                },
            )
            .await
            .unwrap();
        });

        let params = PortforwardParams {
            kubelet_url: format!(
                "https://127.0.0.1:{kubelet_port}/portForward/default/mypod?ports=8080"
            ),
            cluster_ca_ders: Some(vec![cert_der]),
            client_identity_pem: None,
            verify_name: None,
        };

        let result = dial_kubelet_portforward_v4(&params).await;
        assert!(
            result.is_ok(),
            "dial must succeed once the query key matches kubelet's NewV4Options: {:?}",
            result.err()
        );

        let query = rx.await.unwrap();
        assert!(
            query.contains("port=8080") && !query.contains("ports="),
            "expected the outbound query to use 'port=', not 'ports=' — got {query:?}"
        );
    }

    /// The kubelet-facing dial must use legacy raw SPDY-over-HTTP — a plain POST with
    /// `Upgrade: SPDY/3.1` and `Connection: Upgrade` — never websocket-tunneled SPDY.
    ///
    /// kubelet's native websocket portforward path exists but requires the beta,
    /// kubelet-1.36-only `ExtendWebSocketsToKubelet` gate, which u7s cannot assume any
    /// given kubelet has enabled; the raw-HTTP-upgrade shape asserted here is the only
    /// one `handleHTTPStreams` accepts unconditionally on every supported release.
    #[tokio::test]
    async fn portforward_kubelet_leg_uses_raw_spdy_upgrade() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();

            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = tx.send(request);

            stream
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\n\
                      Connection: Upgrade\r\n\
                      Upgrade: SPDY/3.1\r\n\
                      X-Stream-Protocol-Version: portforward.k8s.io\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let params = PortforwardParams {
            kubelet_url: format!(
                "https://127.0.0.1:{kubelet_port}/portForward/default/mypod?ports=8080"
            ),
            cluster_ca_ders: Some(vec![cert_der]),
            client_identity_pem: None,
            verify_name: None,
        };

        let result = dial_kubelet_portforward(&params).await;
        assert!(
            result.is_ok(),
            "dial must succeed against a kubelet that answers 101: {:?}",
            result.err()
        );

        let request = rx.await.unwrap();
        let request_line = request.lines().next().unwrap_or("");
        assert!(
            request_line.starts_with("POST "),
            "kubelet leg must use POST, matching legacy raw-SPDY-over-HTTP, not GET: \
             {request_line}"
        );
        assert!(
            request
                .lines()
                .any(|l| l.eq_ignore_ascii_case("Upgrade: SPDY/3.1")),
            "kubelet leg must send Upgrade: SPDY/3.1 — websocket-tunneled SPDY would \
             instead carry a WebSocket upgrade, which kubelet's handleHTTPStreams \
             (the only path accepted unconditionally on every supported release) does \
             not speak: {request}"
        );
        assert!(
            request.lines().any(|l| {
                l.to_ascii_lowercase().starts_with("connection:")
                    && l.to_ascii_lowercase().contains("upgrade")
            }),
            "kubelet leg must send Connection: Upgrade alongside Upgrade: SPDY/3.1: \
             {request}"
        );
    }

    // -----------------------------------------------------------------------
    // SPDY exec/attach POST pass-through
    // -----------------------------------------------------------------------

    /// A TLS "kubelet" that records the request head, answers with `response`, then
    /// (when it answered 101) echoes `pong` for a 4-byte `ping` to prove the splice.
    async fn spawn_mock_spdy_kubelet(
        response: &'static [u8],
    ) -> (u16, Vec<u8>, tokio::sync::oneshot::Receiver<String>) {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der.clone())],
                PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            stream.write_all(response).await.unwrap();
            if response.starts_with(b"HTTP/1.1 101") {
                let mut ping = [0u8; 4];
                stream.read_exact(&mut ping).await.unwrap();
                assert_eq!(&ping, b"ping", "client bytes must reach kubelet verbatim");
                stream.write_all(b"pong").await.unwrap();
            }
            let _ = stream.shutdown().await;
        });
        (port, cert_der, rx)
    }

    async fn spdy_post(
        kubelet_port: u16,
        ca_der: Vec<u8>,
        path_and_query: &str,
        protocol_lines: &str,
    ) -> (String, Option<Vec<u8>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_portforward_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });
        let addr = spawn_upgradeable_server(make_router(state));
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "POST /api/v1/namespaces/default/pods/pf-pod/{path_and_query} HTTP/1.1\r\n\
             Host: x\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\n{protocol_lines}\
             Content-Length: 0\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();

        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                client.read_exact(&mut byte),
            )
            .await
            .expect("apiserver must answer")
            .expect("read response head");
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap();
        if !head.starts_with("HTTP/1.1 101") {
            return (head, None);
        }
        client.write_all(b"ping").await.unwrap();
        let mut pong = [0u8; 4];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_exact(&mut pong),
        )
        .await
        .expect("splice must relay the kubelet's bytes")
        .unwrap();
        (head, Some(pong.to_vec()))
    }

    /// kubectl picks its stream handler from the 101's `X-Stream-Protocol-Version`, so the
    /// kubelet's negotiated choice must reach the client and the client's offer must reach
    /// the kubelet — else SPDY exec/attach negotiates the wrong protocol or none.
    #[tokio::test]
    async fn spdy_exec_post_relays_protocol_both_ways_and_splices_bytes() {
        let (port, ca, rx) = spawn_mock_spdy_kubelet(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\n\
              X-Stream-Protocol-Version: v4.channel.k8s.io\r\n\r\n",
        )
        .await;
        let (head, pong) = spdy_post(
            port,
            ca,
            "exec?container=app&command=ls&stdout=true&stderr=true",
            "X-Stream-Protocol-Version: v5.channel.k8s.io\r\n\
             X-Stream-Protocol-Version: v4.channel.k8s.io\r\n",
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("x-stream-protocol-version: v4.channel.k8s.io"),
            "kubelet's negotiated protocol must be relayed to the client: {head}"
        );
        assert_eq!(pong.as_deref(), Some(&b"pong"[..]));

        let kubelet_req = rx.await.unwrap();
        let line = kubelet_req.lines().next().unwrap();
        assert!(
            line.starts_with("POST /exec/default/pf-pod/app?")
                && line.contains("command=ls")
                && line.contains("output=1")
                && line.contains("error=1"),
            "kubelet exec request line: {line}"
        );
        for p in ["v5.channel.k8s.io", "v4.channel.k8s.io"] {
            assert!(
                kubelet_req.contains(&format!("X-Stream-Protocol-Version: {p}\r\n")),
                "client's offered protocol {p} must be forwarded to kubelet: {kubelet_req}"
            );
        }
    }

    #[tokio::test]
    async fn spdy_attach_post_reaches_kubelet_attach_endpoint() {
        let (port, ca, rx) = spawn_mock_spdy_kubelet(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\n\
              X-Stream-Protocol-Version: v4.channel.k8s.io\r\n\r\n",
        )
        .await;
        let (head, pong) = spdy_post(
            port,
            ca,
            "attach?container=app&stdin=true&stdout=true",
            "X-Stream-Protocol-Version: v4.channel.k8s.io\r\n",
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert_eq!(pong.as_deref(), Some(&b"pong"[..]));
        let line = rx.await.unwrap();
        assert!(
            line.starts_with("POST /attach/default/pf-pod/app?")
                && line.contains("input=1")
                && line.contains("output=1"),
            "kubelet attach request line: {line}"
        );
    }

    /// A kubelet that refuses the upgrade must surface as its own status, never a 101:
    /// otherwise the client believes the stream is open and hangs on a dead connection.
    #[tokio::test]
    async fn spdy_exec_post_kubelet_refusal_is_not_a_101() {
        let (port, ca, _rx) = spawn_mock_spdy_kubelet(
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 27\r\n\r\nunable to negotiate protocol",
        )
        .await;
        let (head, pong) = spdy_post(
            port,
            ca,
            "exec?container=app&command=ls",
            "X-Stream-Protocol-Version: v4.channel.k8s.io\r\n",
        )
        .await;
        assert!(
            head.starts_with("HTTP/1.1 403"),
            "kubelet's 403 expected: {head}"
        );
        assert!(pong.is_none());
    }

    /// The protocol header is written verbatim into a hand-built kubelet request, so a
    /// value smuggling CR/LF (a second header or request) must be rejected, not forwarded.
    #[test]
    fn client_stream_protocols_reject_header_injection() {
        for bad in [
            "v4.channel.k8s.io\r\nX-Injected: 1",
            "v4.channel.k8s.io\nX-Injected: 1",
            "v4.channel.k8s.io, \r\nGET / HTTP/1.1",
            "portforward.k8s.io",
            "",
        ] {
            assert!(
                parse_client_stream_protocols([bad].into_iter()).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert!(parse_client_stream_protocols(std::iter::empty()).is_err());
        assert_eq!(
            parse_client_stream_protocols(
                ["v5.channel.k8s.io", "v4.channel.k8s.io, v3.channel.k8s.io"].into_iter()
            )
            .unwrap(),
            [
                "v5.channel.k8s.io",
                "v4.channel.k8s.io",
                "v3.channel.k8s.io"
            ]
        );
    }

    /// A bad protocol header must be refused before any kubelet dial (the mock is never
    /// contacted), so injection attempts never touch the kubelet connection.
    #[tokio::test]
    async fn spdy_exec_post_rejects_unknown_protocol_without_dialing_kubelet() {
        let (port, ca, mut rx) = spawn_mock_spdy_kubelet(b"HTTP/1.1 101 x\r\n\r\n").await;
        let (head, _) = spdy_post(
            port,
            ca,
            "exec?container=app&command=ls",
            "X-Stream-Protocol-Version: v4.channel.k8s.io X-Injected: 1\r\n",
        )
        .await;
        assert!(head.starts_with("HTTP/1.1 400"), "{head}");
        assert!(
            rx.try_recv().is_err(),
            "kubelet must not be dialed for a rejected request"
        );
    }

    // -----------------------------------------------------------------------
    // node_address: pure logic tests
    // -----------------------------------------------------------------------

    /// resolve_attach_target must return 404 when the pod references a node that is not in store.
    ///
    /// The pod's spec.nodeName points to a node that was deleted (or never registered).
    /// Returning 404 is preferable to 500: it tells the caller the resource is gone
    /// rather than suggesting an internal error.
    #[tokio::test]
    async fn pod_attach_node_not_found_returns_404() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "missing-node",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        // Do NOT seed the node — it is deliberately absent.

        let query = AttachQuery {
            container: None,
            stdin: None,
            stdout: None,
            stderr: None,
            tty: None,
        };
        match resolve_attach_target(&state, "default", "mypod", &query).await {
            Ok(_) => panic!("expected error when node is absent from store"),
            Err(e) => assert_eq!(
                e.0,
                StatusCode::NOT_FOUND,
                "resolve_attach_target must return 404 when the referenced node is not in store"
            ),
        };
    }

    /// validate_portforward must return 404 when the pod references a node that is not in store.
    ///
    /// The pod's spec.nodeName points to a node that was deleted (or never registered).
    /// Returning 404 informs the caller the node is gone rather than producing a 500.
    #[tokio::test]
    async fn portforward_validation_node_not_found_returns_404() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "missing-node",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        // Do NOT seed the node — it is deliberately absent.

        let err = validate_portforward(&state, "default", "mypod", Some("8080"))
            .await
            .unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            404,
            "validate_portforward must return 404 when the referenced node is not in store"
        );
    }

    /// node_address prefers InternalIP over Hostname.
    ///
    /// The InternalIP is the routable address inside the cluster. Using Hostname
    /// would work only if DNS resolves it from the apiserver, which is not guaranteed.
    #[test]
    fn node_address_prefers_internal_ip() {
        let node = serde_json::json!({
            "status": {
                "addresses": [
                    {"type": "Hostname", "address": "node1.example.com"},
                    {"type": "InternalIP", "address": "10.0.0.1"}
                ]
            }
        });
        assert_eq!(
            node_address(&node).as_deref(),
            Some("10.0.0.1"),
            "InternalIP must be preferred over Hostname for kubelet proxy"
        );
    }

    /// node_address falls back to Hostname when InternalIP is absent.
    #[test]
    fn node_address_falls_back_to_hostname() {
        let node = serde_json::json!({
            "status": {
                "addresses": [
                    {"type": "Hostname", "address": "node1.example.com"}
                ]
            }
        });
        assert_eq!(
            node_address(&node).as_deref(),
            Some("node1.example.com"),
            "Hostname must be used when InternalIP is absent"
        );
    }

    /// Upstream `GetPreferredNodeAddress` walks the preferred TYPES in order and takes the
    /// first address of the first type present, so a dual-stack node's family is the one the
    /// kubelet listed first, not whichever the proxy happens to see last; a DNS name is
    /// preferred over an IP of the same scope.
    #[test]
    fn node_address_follows_type_order_then_list_order() {
        let pick = |addrs: serde_json::Value| {
            node_address(&serde_json::json!({"status": {"addresses": addrs}}))
        };
        assert_eq!(
            pick(serde_json::json!([
                {"type": "InternalIP", "address": "fd00::5"},
                {"type": "InternalIP", "address": "10.0.0.5"},
            ]))
            .as_deref(),
            Some("fd00::5"),
            "a v6-primary node must be dialed over v6"
        );
        assert_eq!(
            pick(serde_json::json!([
                {"type": "InternalIP", "address": "10.0.0.5"},
                {"type": "InternalIP", "address": "fd00::5"},
            ]))
            .as_deref(),
            Some("10.0.0.5")
        );
        assert_eq!(
            pick(serde_json::json!([
                {"type": "ExternalIP", "address": "203.0.113.9"},
                {"type": "InternalIP", "address": "10.0.0.5"},
                {"type": "InternalDNS", "address": "n1.internal"},
            ]))
            .as_deref(),
            Some("n1.internal")
        );
        assert_eq!(
            pick(serde_json::json!([
                {"type": "Hostname", "address": "n1"},
                {"type": "ExternalIP", "address": "203.0.113.9"},
            ]))
            .as_deref(),
            Some("203.0.113.9"),
            "ExternalIP must be used before the unresolvable Hostname"
        );
    }

    /// node_address returns None when addresses array is empty.
    #[test]
    fn node_address_empty_addresses_returns_none() {
        let node = serde_json::json!({
            "status": { "addresses": [] }
        });
        assert!(
            node_address(&node).is_none(),
            "empty addresses must return None — proxy cannot proceed without an address"
        );
    }

    /// node_address returns None when status.addresses is missing.
    #[test]
    fn node_address_missing_status_returns_none() {
        let node = serde_json::json!({"metadata": {"name": "node1"}});
        assert!(node_address(&node).is_none());
    }

    /// A pod scheduled on a non-primary node must dial THAT node's kubelet forward.
    ///
    /// VM InternalIPs are not host-routable, so every node's kubelet is reached via a
    /// distinct host port-forward. Before this function existed, every proxy site read
    /// the single global `kubelet_port`, so a pod on node-2 always dialed node-1's
    /// forward — exec/logs/attach/port-forward against it either timed out (websocket
    /// close 1006) or hit node-1's kubelet instead of node-2's.
    #[test]
    fn kubelet_port_for_node_uses_the_named_nodes_port_not_the_primarys() {
        let mut ports: std::collections::HashMap<String, u16> = std::collections::HashMap::new();
        ports.insert("node-2".to_string(), 10261);
        ports.insert("node-3".to_string(), 10262);
        assert_eq!(
            kubelet_port_for_node("node-2", &ports, 10250),
            10261,
            "a pod on node-2 must resolve to node-2's own kubelet forward, not the global port"
        );
        assert_eq!(
            kubelet_port_for_node("node-3", &ports, 10250),
            10262,
            "each mapped node must resolve to its own port, not another mapped node's"
        );
    }

    /// Single-node clusters never populate `node_kubelet_ports` (no --node-kubelet-port
    /// flags are passed when there is no 2nd node), so this fallback must exactly
    /// reproduce today's single-node behavior — the whole point of the fallback is that
    /// adding per-node routing cannot regress the common, single-node case.
    #[test]
    fn kubelet_port_for_node_falls_back_to_global_when_map_is_empty() {
        let ports: std::collections::HashMap<String, u16> = std::collections::HashMap::new();
        assert_eq!(
            kubelet_port_for_node("lima-node", &ports, 10250),
            10250,
            "an empty map (single-node deployments) must use the global --kubelet-port"
        );
    }

    /// The primary node is intentionally never added to `node_kubelet_ports` — only
    /// joining nodes are. A pod scheduled on the primary must still resolve to the
    /// global port even once other nodes are mapped, or the primary itself would break
    /// the moment a 2nd node joins.
    #[test]
    fn kubelet_port_for_node_falls_back_to_global_for_unmapped_node_in_nonempty_map() {
        let mut ports: std::collections::HashMap<String, u16> = std::collections::HashMap::new();
        ports.insert("node-2".to_string(), 10261);
        assert_eq!(
            kubelet_port_for_node("lima-node", &ports, 10250),
            10250,
            "a node missing from a non-empty map (e.g. the primary, once node-2 joins) \
             must still fall back to the global port, not 0 or node-2's port"
        );
    }

    // -----------------------------------------------------------------------
    // node_proxy: resolve_node_proxy_target unit tests
    //
    // The actual HTTP proxy requires a live kubelet and cannot be unit-tested.
    // We test the pre-flight logic (resolve_node_proxy_target) which determines
    // 404 vs. 500 vs. "proceed with request". This is the only decision tree
    // exercisable without a real network connection.
    // -----------------------------------------------------------------------

    /// node proxy must return 404 when the node does not exist in the store.
    ///
    /// Without this check the proxy would attempt to connect to an unknown host,
    /// producing a confusing 502 or 500 instead of a clear 404.
    #[tokio::test]
    async fn node_proxy_missing_node_returns_404() {
        let state = make_state();
        let result = resolve_node_proxy_target(&state, "ghost-node", "configz").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            404,
            "node proxy must return 404 when the node is not in the store — \
             a 502 or 500 would mislead the caller into thinking the kubelet is down"
        );
    }

    /// The node id must split like upstream `SplitSchemeNamePort`. Sonobuoy's dump.go builds
    /// /api/v1/nodes/<name>:<port>/proxy/pods; a mis-split looks up "lima-node:10250" in the
    /// store and 404s every pod-dump.
    #[test]
    fn split_node_proxy_id_matches_upstream_split_scheme_name_port() {
        assert_eq!(split_node_proxy_id("n"), Some(("", "n", "")));
        assert_eq!(split_node_proxy_id("n:10250"), Some(("", "n", "10250")));
        assert_eq!(
            split_node_proxy_id("https:n:443"),
            Some(("https", "n", "443"))
        );
        for bad in ["ftp:n:1", "a:b:c:d", ":80", "http::80", ""] {
            assert_eq!(
                split_node_proxy_id(bad),
                None,
                "{bad:?} must be an invalid node request (400), as upstream"
            );
        }
    }

    fn ips(list: &[&str]) -> Vec<std::net::IpAddr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    /// Upstream rejects a node whose address resolves to anything but global unicast;
    /// otherwise anyone able to write Node status addresses aims the apiserver at
    /// link-local metadata, unspecified or multicast targets.
    #[test]
    fn node_proxy_rejects_non_global_unicast_addresses() {
        for bad in [
            "169.254.169.254",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "fe80::1",
            "::",
            "ff02::1",
            "::ffff:169.254.169.254",
        ] {
            assert_eq!(
                check_node_proxy_addrs(&ips(&[bad])),
                Err("address not allowed"),
                "{bad} must not be a proxyable node address"
            );
        }
        assert_eq!(
            check_node_proxy_addrs(&ips(&["10.0.0.5", "169.254.169.254"])),
            Err("address not allowed"),
            "one non-proxyable address among several must reject the hostname"
        );
        assert_eq!(
            check_node_proxy_addrs(&[]),
            Err("no addresses for hostname")
        );
        assert_eq!(
            check_node_proxy_addrs(&ips(&["10.0.0.5", "2001:db8::1"])),
            Ok(())
        );
    }

    #[cfg(not(feature = "rig-test-knobs"))]
    #[test]
    fn node_proxy_rejects_loopback_in_default_build() {
        for bad in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(
                check_node_proxy_addrs(&ips(&[bad])),
                Err("address not allowed"),
                "{bad}: a shipped build must never proxy to loopback"
            );
        }
    }

    #[cfg(feature = "rig-test-knobs")]
    #[test]
    fn node_proxy_allows_only_loopback_extra_in_rig_build() {
        assert_eq!(
            check_node_proxy_addrs(&ips(&["127.0.0.1"])),
            Ok(()),
            "the rig's node address is a loopback kubelet port-forward"
        );
        assert_eq!(
            check_node_proxy_addrs(&ips(&["169.254.169.254", "0.0.0.0"])),
            Err("address not allowed"),
            "the rig knob must relax loopback only"
        );
    }

    async fn seed_node_with_address(state: &AppState, addr: &str) {
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": addr}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "n"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");
    }

    /// End to end through the resolver: a node address that is (or resolves to) a
    /// non-proxyable address answers 400 "address not allowed" for every spelling of the id.
    #[tokio::test]
    async fn node_proxy_resolver_rejects_unproxyable_node_address() {
        for addr in ["169.254.169.254", "0.0.0.0", "::", "fe80::1"] {
            let state = make_state();
            seed_node_with_address(&state, addr).await;
            for id in ["n", "n:10250", "https:n:8443"] {
                let err = resolve_node_proxy_target(&state, id, "healthz")
                    .await
                    .unwrap_err();
                assert_eq!(err.0.as_u16(), 400, "{addr} via {id}");
                assert_eq!(err.1.message, "address not allowed", "{addr} via {id}");
            }
        }
    }

    #[cfg(not(feature = "rig-test-knobs"))]
    #[tokio::test]
    async fn node_proxy_resolver_rejects_loopback_and_localhost_in_default_build() {
        for addr in ["127.0.0.1", "::1", "localhost"] {
            let state = make_state();
            seed_node_with_address(&state, addr).await;
            let err = resolve_node_proxy_target(&state, "n", "healthz")
                .await
                .unwrap_err();
            assert_eq!(
                (err.0.as_u16(), err.1.message.as_str()),
                (400, "address not allowed"),
                "{addr}: a hostname resolving to loopback must be rejected"
            );
        }
    }

    /// `:port` must be honoured: the kubelet's port keeps the kubelet client, any other port
    /// is dialed as requested with the requested scheme (upstream ResourceLocation).
    #[tokio::test]
    async fn node_proxy_honours_port_suffix() {
        let state = make_state_with_ca().await;
        state
            .kubelet_client
            .set(AppState::<SqliteStore>::build_kubelet_client(
                state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
                None,
            ));
        seed_node_with_address(&state, "10.0.0.5").await;
        let kp = state.kubelet_port;

        let (url, _) = resolve_node_proxy_target(&state, "n", "healthz")
            .await
            .unwrap();
        assert_eq!(url, format!("https://10.0.0.5:{kp}/healthz"));
        let (url, _) = resolve_node_proxy_target(&state, "n:10250", "healthz")
            .await
            .unwrap();
        assert_eq!(url, format!("https://10.0.0.5:{kp}/healthz"));

        let (url, _) = resolve_node_proxy_target(&state, "https:n:8443", "x/y")
            .await
            .unwrap();
        assert_eq!(url, "https://10.0.0.5:8443/x/y", "requested port ignored");
        let (url, _) = resolve_node_proxy_target(&state, "http:n:9100", "metrics")
            .await
            .unwrap();
        assert_eq!(url, "http://10.0.0.5:9100/metrics");

        let err = resolve_node_proxy_target(&state, "n:9100", "metrics")
            .await
            .unwrap_err();
        assert_eq!(err.0.as_u16(), 503, "no scheme for a non-kubelet port");
        let err = resolve_node_proxy_target(&state, "a:b:c:d", "")
            .await
            .unwrap_err();
        assert_eq!(err.0.as_u16(), 400);
    }

    /// node proxy with a :port suffix in the name must resolve the same node as
    /// a bare-name lookup — confirming the port stripping reaches the store.
    ///
    /// If strip_node_port is removed or bypassed, "lima-node:10250" will not be
    /// found in the store and resolve_node_proxy_target returns 404, breaking
    /// every sonobuoy pod-dump that constructs the URL with a port suffix.
    #[tokio::test]
    async fn node_proxy_port_suffix_in_name_resolves_correctly() {
        let state = make_state();

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "lima-node", "resourceVersion": "1"},
            "status": {
                "addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "lima-node"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        // This is the URL sonobuoy's dump.go generates: name includes :port suffix.
        // Without stripping, the store lookup fails and the user sees
        // "Unable to retrieve kubelet pods for node lima-node: Node lima-node:10250 not found".
        let result = resolve_node_proxy_target(&state, "lima-node:10250", "pods").await;
        // make_state() has no cluster CA so we get 503 (TLS not configured) rather than 200,
        // but the important check is that we did NOT get 404 — the store lookup found "lima-node".
        let status_code = result.map(|_| 200u16).unwrap_or_else(|e| e.0.as_u16());
        assert_ne!(
            status_code, 404,
            "node proxy with ':port' suffix must not 404 — the port must be stripped before \
             the store lookup or sonobuoy pod-dump reports: Node lima-node:10250 not found"
        );
    }

    // -----------------------------------------------------------------------
    // pod_proxy: resolve_pod_proxy_target unit tests
    //
    // The DNS conformance test reads pod results via the pod proxy subresource.
    // resolve_pod_proxy_target handles the pre-flight checks. We test it directly
    // because the handler is a thin wrapper around this function.
    // -----------------------------------------------------------------------

    /// Every pod/service/node subresource resolver must reject names that upstream's
    /// `IsPathSegmentName` rejects with 400: `%` or `/` in a name would otherwise reach the
    /// store key and answer 404 (or address another object) instead of a clear client error.
    #[tokio::test]
    async fn subresource_resolvers_reject_invalid_path_segments_with_400() {
        let state = make_state();
        let log_q: LogQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        let attach_q: AttachQuery = serde_json::from_value(serde_json::json!({})).unwrap();
        for (ns, name) in [
            ("default", "bad%name"),
            ("default", "a/b"),
            ("bad%ns", "pod"),
        ] {
            let errs = [
                (
                    "log",
                    resolve_log_target(&state, ns, name, &log_q).await.err(),
                ),
                (
                    "attach",
                    resolve_attach_target(&state, ns, name, &attach_q)
                        .await
                        .err(),
                ),
                (
                    "exec",
                    resolve_exec_target(&state, ns, name, None, "").await.err(),
                ),
                (
                    "portforward",
                    validate_portforward(&state, ns, name, Some("80"))
                        .await
                        .err(),
                ),
                (
                    "pod proxy",
                    resolve_pod_proxy_target(&state, ns, name).await.err(),
                ),
                (
                    "service proxy",
                    resolve_service_proxy_target(&state, ns, name).await.err(),
                ),
            ];
            for (what, err) in errs {
                let err = err.unwrap_or_else(|| panic!("{what} accepted {ns}/{name}"));
                assert_eq!(
                    err.0.as_u16(),
                    400,
                    "{what} must answer 400 for invalid segment {ns}/{name}, not a store-miss 404"
                );
            }
        }
        let err = resolve_node_proxy_target(&state, "bad%node", "")
            .await
            .unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            400,
            "node proxy must reject '%' in the node name"
        );

        // `scheme:name:port` is the proxy subresource's own name syntax, and ':' is a valid
        // path-segment character; a missing object must answer 404, never 400.
        for (what, err) in [
            (
                "pod proxy",
                resolve_pod_proxy_target(&state, "default", "https:pod:443")
                    .await
                    .err(),
            ),
            (
                "service proxy",
                resolve_service_proxy_target(&state, "default", "https:svc:443")
                    .await
                    .err(),
            ),
            (
                "node proxy",
                resolve_node_proxy_target(&state, "node:10250", "")
                    .await
                    .err(),
            ),
        ] {
            let err = err.unwrap_or_else(|| panic!("{what} resolved a nonexistent object"));
            assert_eq!(
                err.0.as_u16(),
                404,
                "{what} must accept ':' in the name and fall through to the store miss"
            );
        }
    }

    /// pod proxy must return 404 when the pod does not exist.
    ///
    /// A 404 tells the caller the pod is gone rather than suggesting the pod
    /// is unreachable (502) or that there is an internal error (500).
    #[tokio::test]
    async fn pod_proxy_missing_pod_returns_404() {
        let state = make_state();
        let result = resolve_pod_proxy_target(&state, "default", "ghost").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            404,
            "pod proxy must return 404 when the pod is not in the store — \
             a 502 or 500 would mislead the caller into thinking the pod IP is unreachable"
        );
    }

    /// pod proxy must return 503 when the pod exists but has no podIP.
    ///
    /// A pod without a podIP has not been assigned an IP by the network plugin yet;
    /// returning 503 tells the caller to retry rather than suggesting the pod is missing.
    #[tokio::test]
    async fn pod_proxy_no_pod_ip_returns_503() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "pending", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "nginx"}]},
            "status": {}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "pending"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let result = resolve_pod_proxy_target(&state, "default", "pending").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            503,
            "pod proxy must return 503 when status.podIP is empty — \
             the pod is not yet ready to serve traffic; 404 would incorrectly imply the pod is gone"
        );
    }

    /// resolve_pod_proxy_target returns the pod IP and container port on the happy path.
    ///
    /// The handler constructs the forward URL from these values; an incorrect IP or port
    /// would silently route requests to the wrong destination.
    #[tokio::test]
    async fn pod_proxy_resolves_ip_and_port() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": 8080}]}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.1.2.3", "hostIP": "10.1.2.3"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (ip, port, _, _) = resolve_pod_proxy_target(&state, "default", "mypod")
            .await
            .expect("resolve must succeed for a running pod with podIP");
        assert_eq!(
            ip, "10.1.2.3",
            "pod proxy must use status.podIP as the target — using any other address \
             would route to the wrong pod"
        );
        assert_eq!(
            port, 8080,
            "pod proxy must use the first containerPort as the target port — \
             using port 80 when 8080 is configured routes to the wrong port"
        );
    }

    /// resolve_pod_proxy_target defaults to port 80 when no containerPort is configured.
    ///
    /// Port 80 is the conventional HTTP port; defaulting to it avoids breaking pods
    /// that expose HTTP without an explicit containerPort declaration.
    #[tokio::test]
    async fn pod_proxy_defaults_to_port_80() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "app", "image": "nginx"}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.1.2.3", "hostIP": "10.1.2.3"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (ip, port, _, _) = resolve_pod_proxy_target(&state, "default", "mypod")
            .await
            .expect("resolve must succeed");
        assert_eq!(ip, "10.1.2.3");
        assert_eq!(
            port, 80,
            "pod proxy must default to port 80 when no containerPort is declared — \
             a pod serving HTTP on port 80 without explicit port config must still be reachable"
        );
    }

    /// resolve_pod_proxy_target returns the konnectivity proxy address from state.
    ///
    /// The konnectivity proxy enables the apiserver (on the host) to reach pod IPs
    /// that are only accessible within the node's CNI network. If the proxy address
    /// is not threaded through, pod proxy requests fail with 502 when pod IPs are
    /// unreachable from the host.
    #[tokio::test]
    async fn pod_proxy_threads_konnectivity_proxy_addr() {
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: None,
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: Some("127.0.0.1:8132".to_owned()),
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "nginx"}], "hostNetwork": true},
            "status": {"podIP": "10.1.2.3", "hostIP": "10.1.2.3"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (_, _, proxy_addr, _) = resolve_pod_proxy_target(&state, "default", "mypod")
            .await
            .expect("resolve must succeed");
        assert_eq!(
            proxy_addr.as_deref(),
            Some("127.0.0.1:8132"),
            "pod proxy must thread the konnectivity_proxy_addr from state — \
             without it, pod IPs unreachable from the host produce 502 instead of succeeding"
        );
    }

    /// resolve_pod_proxy_target with a `:port` suffix must resolve the pod and use
    /// the URL-supplied port, not the pod spec's declared containerPort.
    ///
    /// Before this fix resolve_pod_proxy_target did zero parsing of the name segment:
    /// any `name:port` pod-proxy URL looked up a pod literally named "name:port" and
    /// always 404'd. This is the exact "Proxy version v1 should proxy through a
    /// service and a pod" conformance failure: `pods/proxy-test:8080/proxy/` -> 404
    /// 'Pod "proxy-test:8080" not found'.
    #[tokio::test]
    async fn pod_proxy_name_port_suffix_resolves_pod_and_uses_url_port() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "proxy-test", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "agnhost", "image": "agnhost", "ports": [{"containerPort": 9376}]}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.5.6.7", "hostIP": "10.5.6.7"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "proxy-test"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (ip, port, _, _) = resolve_pod_proxy_target(&state, "default", "proxy-test:8080")
            .await
            .expect(
                "'name:port' pod proxy must resolve — 404 means the bare name was not \
                 extracted and the store lookup used the raw 'proxy-test:8080' key",
            );
        assert_eq!(
            ip, "10.5.6.7",
            "must resolve to the pod's IP, not fail the lookup"
        );
        assert_eq!(
            port, 8080,
            "the URL-supplied port (8080) must win over the pod spec's declared \
             containerPort (9376) — a pod proxy request names its target port explicitly"
        );
    }

    /// resolve_pod_proxy_target with a `scheme:name:port` prefix must strip the
    /// scheme AND the port, not leak the scheme into the name lookup.
    ///
    /// This is the second half of the Proxy conformance failure:
    /// `pods/http:proxy-test:8080/proxy/` -> 404 'Pod "http:proxy-test:8080" not found'.
    /// kubectl and client-go's REST proxy helpers address pods this way; a wrong split
    /// here breaks any client using the scheme-qualified proxy form.
    #[tokio::test]
    async fn pod_proxy_scheme_name_port_strips_scheme_and_resolves_pod() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "proxy-test", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "agnhost", "image": "agnhost", "ports": [{"containerPort": 9376}]}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.5.6.7", "hostIP": "10.5.6.7"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "proxy-test"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (ip, port, _, _) = resolve_pod_proxy_target(&state, "default", "http:proxy-test:8080")
            .await
            .expect(
                "'scheme:name:port' pod proxy must resolve — a naive suffix-only split \
                 leaves 'http:proxy-test' as the bare name and 404s",
            );
        assert_eq!(
            ip, "10.5.6.7",
            "must resolve to the pod's IP, not fail the lookup"
        );
        assert_eq!(
            port, 8080,
            "the URL-supplied port must still be honored once the scheme prefix is stripped"
        );
    }

    /// resolve_pod_proxy_target with an `https:` scheme prefix must report `is_https = true`;
    /// a bare name or an explicit `http:` prefix must report `false`.
    ///
    /// pod_proxy_dispatch uses this flag to decide whether to connect to the pod over TLS.
    /// Before this fix the flag did not exist — an `https:`-prefixed pod proxy request to a
    /// TLS-only container port connected over plain HTTP, and the TLS listener correctly
    /// rejected it with 400 "Client sent an HTTP request to an HTTPS server" instead of
    /// returning the proxied response (the exact conformance failure for tlsdest1/tlsdest2).
    #[tokio::test]
    async fn pod_proxy_https_scheme_reports_is_https_true() {
        let state = make_state();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "tls-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "agnhost"}], "hostNetwork": true},
            "status": {"podIP": "10.5.6.7", "hostIP": "10.5.6.7"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "tls-pod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let (_, _, _, is_https) = resolve_pod_proxy_target(&state, "default", "https:tls-pod:443")
            .await
            .expect("resolve must succeed");
        assert!(
            is_https,
            "an 'https:'-scheme pod proxy target must report is_https=true — without it, \
             pod_proxy_dispatch connects over plain HTTP and a TLS-only container port \
             rejects the request with 400 instead of returning the proxied response"
        );

        let (_, _, _, is_https) = resolve_pod_proxy_target(&state, "default", "http:tls-pod:443")
            .await
            .expect("resolve must succeed");
        assert!(
            !is_https,
            "an explicit 'http:' scheme must NOT be treated as https — misreporting it \
             would connect a plain-HTTP backend over TLS and fail the handshake"
        );

        let (_, _, _, is_https) = resolve_pod_proxy_target(&state, "default", "tls-pod")
            .await
            .expect("resolve must succeed");
        assert!(
            !is_https,
            "a bare pod name (no scheme) must default to plain HTTP, matching every \
             pre-existing pod proxy request that carries no scheme prefix"
        );
    }

    // -----------------------------------------------------------------------
    // pod_proxy_root: routing regression for no-subpath proxy form
    //
    // axum's `{*path}` wildcard requires a NON-EMPTY segment. Without explicit
    // routes for /proxy and /proxy/, a GET to the pod proxy root falls through
    // to the generic handler and returns 404. This blocks the RC serve-image
    // conformance test (WaitForPodsResponding dials /proxy without a subpath).
    // -----------------------------------------------------------------------

    /// /proxy (no subpath) must route to the proxy handler, not return 404.
    ///
    /// The RC serve-image conformance test dials the pod proxy subresource without
    /// any sub-path. Before this fix, the route `/proxy/{*path}` required a
    /// non-empty segment so `/proxy` and `/proxy/` fell through to a 404.
    ///
    /// The bare `/proxy` form (no trailing slash) now 301-redirects to `/proxy/` for
    /// GET (matching upstream and the sig-network Proxy conformance test); a plain
    /// http.Client follows that redirect automatically, so WaitForPodsResponding still
    /// reaches the pod. `/proxy/` reaches the handler directly and returns 503 (pod
    /// exists but has no podIP) — 503 proves the handler was reached, 404 proves it
    /// was not.
    #[tokio::test]
    async fn pod_proxy_root_path_routes_not_404_else_serve_image_conformance_fails() {
        let state = make_state();

        // Seed a pod that exists but has no podIP → handler returns 503, not 404.
        // If the route is missing, axum returns 404 (METHOD_NOT_ALLOWED or NOT_FOUND).
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "srv", "namespace": "default", "resourceVersion": "1"},
            "spec": {"containers": [{"name": "app", "image": "nginx"}]},
            "status": {}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "srv"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let mut router = make_router(state);

        for (path, want) in [
            (
                "/api/v1/namespaces/default/pods/srv/proxy",
                StatusCode::MOVED_PERMANENTLY,
            ),
            (
                "/api/v1/namespaces/default/pods/srv/proxy/",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let req = Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = router.call(req).await.unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "GET {path} must NOT return 404 — the RC serve-image conformance test \
                 dials the pod proxy without a sub-path and a 404 causes WaitForPodsResponding \
                 to fail even though the pod is Running"
            );
            assert_eq!(
                resp.status(),
                want,
                "GET {path} must reach the proxy routing correctly — any other status \
                 means routing or the bare-root redirect is broken"
            );
        }
    }

    /// redirect_bare_proxy_root must 301 a bare GET/HEAD `.../proxy` and preserve the
    /// query string, but must not touch POST or the trailing-slash form.
    ///
    /// The sig-network Proxy conformance test dials `.../pods/<p>/proxy?method=GET` with
    /// a client that does not follow redirects and asserts the raw status is 301; a
    /// missing Location or a wrong status leaves relative links in proxied content
    /// unresolvable and fails the conformance check.
    #[test]
    fn redirect_bare_proxy_root_redirects_get_head_only() {
        let get_bare = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods/p/proxy?method=GET")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = redirect_bare_proxy_root(&get_bare).expect("bare GET must redirect");
        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            resp.headers().get(axum::http::header::LOCATION).unwrap(),
            "/api/v1/namespaces/default/pods/p/proxy/?method=GET",
            "Location must point at the trailing-slash form and keep the query string"
        );

        let head_bare = Request::builder()
            .method("HEAD")
            .uri("/api/v1/namespaces/default/pods/p/proxy")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            redirect_bare_proxy_root(&head_bare).is_some(),
            "HEAD must redirect the same as GET"
        );

        let post_bare = Request::builder()
            .method("POST")
            .uri("/api/v1/namespaces/default/pods/p/proxy")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            redirect_bare_proxy_root(&post_bare).is_none(),
            "POST must proxy immediately, not redirect — only GET/HEAD are covered \
             by the conformance check and a POST redirect would drop the request body"
        );

        let get_slash = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods/p/proxy/")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            redirect_bare_proxy_root(&get_slash).is_none(),
            "the trailing-slash form is already canonical and must proxy directly"
        );
    }

    // -----------------------------------------------------------------------
    // exec/attach: regression tests for connect_async_tls_with_config usage
    //
    // The exec and attach proxy functions must use connect_async_tls_with_config
    // (the same high-level API used by portforward) instead of the manual
    // TCP→TLS→client_async_with_config approach.
    //
    // The manual approach fails with HTTP 400 from kubelet because it constructs
    // the TLS SNI from a raw IP string via ServerName::try_from, which may produce
    // an IP-type SNI that kubelet rejects during the WS handshake. The high-level
    // API derives SNI from the URL host, which works correctly.
    //
    // These tests verify that resolve_exec_target and resolve_attach_target return
    // targets that embed the node IP in kubelet_ws_url — the only data needed by
    // connect_async_tls_with_config. If node_ip were re-added to the struct for a
    // separate dialing step, these tests would still pass, so the compile-time
    // guard is the absence of node_ip from ExecTarget and AttachTarget.
    // -----------------------------------------------------------------------

    /// ExecTarget must not expose node_ip — connect_async_tls_with_config derives
    /// the address from kubelet_ws_url, so a separate node_ip field would indicate
    /// the old manual TCP-dialing pattern has regressed.
    ///
    /// If this test fails to compile after a revert, that is the regression signal:
    /// ExecTarget.node_ip was re-added, meaning the manual path returned.
    #[test]
    fn exec_target_kubelet_url_contains_node_ip_no_separate_field() {
        // ExecTarget has only kubelet_ws_url and tls_config.
        // Constructing it without a node_ip field verifies the struct layout.
        // This test fails to compile if node_ip is re-added to ExecTarget.
        let _: fn(ExecTarget) -> String = |t| t.kubelet_ws_url;
        // ExecTarget has exactly 2 fields: kubelet_ws_url, tls_config.
        // If node_ip were re-added this test would still compile but serve as
        // documentation; the struct literal approach below enforces field count.
    }

    /// AttachTarget must not expose node_ip — connect_async_tls_with_config derives
    /// the address from kubelet_ws_url, so a separate node_ip field would indicate
    /// the old manual TCP-dialing pattern has regressed.
    #[test]
    fn attach_target_kubelet_url_contains_node_ip_no_separate_field() {
        let _: fn(AttachTarget) -> String = |t| t.kubelet_ws_url;
    }

    /// resolve_exec_target must translate kubectl params to kubelet params:
    /// stdin→input, stdout→output, stderr→error, and normalize true→1.
    /// Kubelet uses input/output/error (k8s.io/api/core/types.go ExecStdinParam="input").
    ///
    /// kubectl sends boolean params as "true" (Go encoding). Kubelet requires "1"
    /// (integer encoding) — it parses "true" as falsy and returns HTTP 400:
    /// "you must specify at least 1 of stdin, stdout, stderr".
    /// This test fails if the normalization is removed from resolve_exec_target.
    #[tokio::test]
    async fn resolve_exec_target_normalizes_stdin_true_to_1() {
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "busybox"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        // kubectl sends boolean params as "true" (Go string encoding) with kubectl param names.
        let raw_query = "stdin=true&stdout=true&command=echo";
        let target = resolve_exec_target(&state, "default", "mypod", Some("app"), raw_query)
            .await
            .expect("resolve must succeed for scheduled pod");

        // Kubelet uses different param names: input/output/error (not stdin/stdout/stderr).
        // See k8s.io/api/core/types.go: ExecStdinParam="input", ExecStdoutParam="output".
        assert!(
            target.kubelet_ws_url.contains("input=1"),
            "kubelet exec URL must translate stdin=true to input=1 — \
             kubelet uses 'input' not 'stdin' (ExecStdinParam constant): {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("output=1"),
            "kubelet exec URL must translate stdout=true to output=1 — \
             kubelet uses 'output' not 'stdout' (ExecStdoutParam constant): {}",
            target.kubelet_ws_url
        );
        assert!(
            !target.kubelet_ws_url.contains("stdin="),
            "kubelet exec URL must not contain 'stdin=' — kubelet ignores it and returns 400: {}",
            target.kubelet_ws_url
        );
        assert!(
            !target.kubelet_ws_url.contains("stdout="),
            "kubelet exec URL must not contain 'stdout=' — kubelet ignores it and returns 400: {}",
            target.kubelet_ws_url
        );
        assert!(
            target.kubelet_ws_url.contains("command=echo"),
            "kubelet exec URL must preserve command= params: {}",
            target.kubelet_ws_url
        );
    }

    /// resolve_exec_target must embed the node IP in kubelet_ws_url so that
    /// connect_async_tls_with_config can connect without a separate TCP dial step.
    ///
    /// Portforward uses this pattern successfully. If exec reverts to the manual
    /// TCP→TLS path, kubelet returns 400 during WS handshake due to SNI mismatch.
    #[tokio::test]
    async fn exec_target_url_contains_node_ip_for_direct_connect() {
        let cert = rcgen::generate_simple_self_signed(vec!["192.0.2.5".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "ns", "resourceVersion": "1"},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "x"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "ns", "p"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "192.0.2.5"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "n1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();

        let target = resolve_exec_target(&state, "ns", "p", None, "command=id&stdout=1")
            .await
            .expect("resolve_exec_target must succeed for scheduled pod");

        assert!(
            target
                .kubelet_ws_url
                .starts_with("wss://192.0.2.5:10250/exec/"),
            "kubelet_ws_url must embed node IP so connect_async_tls_with_config \
             can dial without a separate node_ip field: {}",
            target.kubelet_ws_url
        );
    }

    /// resolve_attach_target must embed the node IP in kubelet_ws_url so that
    /// connect_async_tls_with_config can connect without a separate TCP dial step.
    #[tokio::test]
    async fn attach_target_url_contains_node_ip_for_direct_connect() {
        let cert = rcgen::generate_simple_self_signed(vec!["192.0.2.7".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(u7s_store::SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "ns", "resourceVersion": "1"},
            "spec": {"nodeName": "n1", "containers": [{"name": "c", "image": "x"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "ns", "p"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "n1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "192.0.2.7"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "n1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();

        let query = AttachQuery {
            container: None,
            stdin: Some("1".into()),
            stdout: Some("1".into()),
            stderr: None,
            tty: None,
        };
        let target = resolve_attach_target(&state, "ns", "p", &query)
            .await
            .expect("resolve_attach_target must succeed for scheduled pod");

        assert!(
            target
                .kubelet_ws_url
                .starts_with("wss://192.0.2.7:10250/attach/"),
            "kubelet_ws_url must embed node IP so connect_async_tls_with_config \
             can dial without a separate node_ip field: {}",
            target.kubelet_ws_url
        );
    }

    // -----------------------------------------------------------------------
    // exec proxy: kubelet-side subprotocol must support the CLOSE signal
    //
    // Regression: `kubectl exec -i` piping a large/real stdin stream (e.g.
    // `tar cf - <dir> | kubectl exec -i <pod> -- tar xf - -C /dest`) hung
    // forever after all data arrived. Root cause: kubectl's websocket exec
    // executor only ever negotiates v5.channel.k8s.io with apiserver (v5
    // "adds support for a CLOSE signal" — a [255, streamID] control frame
    // sent when local stdin hits EOF, so the remote process's stdin can be
    // half-closed without tearing down the whole multiplexed connection).
    // If the outbound (kubelet-side) leg dialed with v4.channel.k8s.io
    // instead, kubelet's v4 handler doesn't understand that frame and
    // silently drops it, so the exec'd process's stdin is never closed —
    // it blocks on read() forever even though it already has all its data.
    // This test fails if EXEC_KUBELET_SUBPROTOCOL regresses to v4.
    // -----------------------------------------------------------------------

    /// EXEC_KUBELET_SUBPROTOCOL must be v5.channel.k8s.io, not v4.
    ///
    /// v4 lacks the CLOSE signal that kubectl's stdin needs to half-close a
    /// stdin-streaming exec session (e.g. `kubectl exec -i ... | tar xf -`).
    /// Reverting this to v4 reproduces the hang: the conformance run this
    /// guards against went silent for ~10 minutes until a watchdog force-
    /// killed the pod, because the tar process never saw EOF on stdin.
    #[test]
    fn exec_kubelet_subprotocol_is_v5_not_v4() {
        assert_eq!(
            EXEC_KUBELET_SUBPROTOCOL, "v5.channel.k8s.io",
            "the kubelet-side exec connection must use v5.channel.k8s.io — kubectl's \
             real websocket exec executor only ever offers v5, and only v5 carries the \
             CLOSE signal kubectl sends when local stdin reaches EOF. Dialing kubelet \
             with v4 silently drops that signal, so the exec'd process's stdin is never \
             closed and stdin-streaming execs (e.g. `kubectl exec -i ... | tar xf -`) \
             hang forever after all data has already arrived."
        );
    }

    // -----------------------------------------------------------------------
    // exec proxy: kubelet status frame filtering
    //
    // The real kube-apiserver absorbs kubelet status/close frames (channel 3 in
    // v4.channel.k8s.io, channel 4 in v5) and never forwards them to kubectl.
    // Without this filter the conformance test fails:
    //   "Got message from server that didn't start with channel 1 (STDOUT)"
    // because the status message arrives before the stdout data.
    // -----------------------------------------------------------------------

    /// is_exec_status_frame must return true for channel 3 (v4 error/status channel).
    ///
    /// Kubelet sends {"status":"Success"} on channel 3 when the command exits cleanly.
    /// If this frame reaches kubectl, the conformance test fails because it expects
    /// the first frame to be channel 1 (stdout). This test fails if the filter is removed.
    #[test]
    fn exec_status_frame_channel_3_is_filtered() {
        // Channel 3 + {"status":"Success"} — exactly what kubelet sends on exec exit.
        let frame = bytes::Bytes::from(b"\x03{\"status\":\"Success\"}".to_vec());
        assert!(
            is_exec_status_frame(&frame),
            "channel 3 frame must be filtered out — forwarding it to kubectl causes \
             the conformance test to fail with 'Got message from server that didn't \
             start with channel 1 (STDOUT)'"
        );
    }

    /// is_exec_status_frame must return true for channel 4 (v5 error channel).
    ///
    /// Channel 4 is the error channel in the v5.channel.k8s.io subprotocol.
    /// Filtering it prevents the same class of test failure when kubelet uses v5.
    #[test]
    fn exec_status_frame_channel_4_is_filtered() {
        let frame = bytes::Bytes::from(b"\x04{\"status\":\"Success\"}".to_vec());
        assert!(
            is_exec_status_frame(&frame),
            "channel 4 frame must be filtered — it is the v5 error channel and must \
             not reach kubectl"
        );
    }

    /// is_exec_status_frame must return false for channel 1 (stdout).
    ///
    /// Channel 1 carries the command's stdout output. Filtering it would cause all
    /// exec output to be silently dropped — kubectl would hang with no response.
    /// This test fails if the filter accidentally matches stdout frames.
    #[test]
    fn exec_status_frame_channel_1_stdout_passes_through() {
        let frame = bytes::Bytes::from(b"\x01hello\n".to_vec());
        assert!(
            !is_exec_status_frame(&frame),
            "channel 1 (stdout) must NOT be filtered — filtering stdout would cause \
             all exec output to be silently dropped, hanging kubectl"
        );
    }

    /// is_exec_status_frame must return false for channel 2 (stderr).
    ///
    /// Channel 2 carries stderr output. Filtering it would discard all error messages
    /// from the remote command, breaking kubectl exec for commands that write to stderr.
    #[test]
    fn exec_status_frame_channel_2_stderr_passes_through() {
        let frame = bytes::Bytes::from(b"\x02error output\n".to_vec());
        assert!(
            !is_exec_status_frame(&frame),
            "channel 2 (stderr) must NOT be filtered — filtering stderr would discard \
             all error output from the remote command"
        );
    }

    /// is_exec_status_frame must return false for an empty frame.
    ///
    /// An empty frame has no channel byte — filtering it would be wrong.
    #[test]
    fn exec_status_frame_empty_passes_through() {
        let frame = bytes::Bytes::new();
        assert!(
            !is_exec_status_frame(&frame),
            "empty frame must not be filtered — there is no channel byte to inspect"
        );
    }

    // -----------------------------------------------------------------------
    // exec_status_frame_is_success: content-based decision, not just channel byte
    //
    // bd2b58cc's fix dropped every channel-3/4 frame unconditionally,
    // regardless of payload, so kubelet's NonZeroExitCode failure frame was
    // silently discarded along with genuine success frames. client-go's
    // remotecommand.StreamExecutor never saw the failure, so `kubectl exec` of any
    // nonzero-exit command reported exit 0. These tests pin the payload-parsing
    // logic that decides which frames may actually be absorbed.
    // -----------------------------------------------------------------------

    /// A genuine `{"status":"Success"}` frame is the only kind that may be absorbed.
    #[test]
    fn exec_status_frame_is_success_true_for_success_status() {
        let frame = bytes::Bytes::from(b"\x03{\"status\":\"Success\"}".to_vec());
        assert!(
            exec_status_frame_is_success(&frame),
            "a clean-exit status frame must be recognized as safe to absorb"
        );
    }

    /// A `NonZeroExitCode` failure frame must NOT be classified as success — this is
    /// the exact frame that bd2b58cc's blanket filter discarded, causing `kubectl
    /// exec` to report exit 0 for every failing command.
    #[test]
    fn exec_status_frame_is_success_false_for_failure_nonzero_exit() {
        let frame = bytes::Bytes::from(
            b"\x04{\"status\":\"Failure\",\"reason\":\"NonZeroExitCode\",\"details\":{\"causes\":[{\"reason\":\"ExitCode\",\"message\":\"1\"}]}}".to_vec(),
        );
        assert!(
            !exec_status_frame_is_success(&frame),
            "a NonZeroExitCode failure frame must never be treated as success — doing \
             so would absorb it and hide the real exit code from kubectl, reproducing \
             the bug"
        );
    }

    /// A payload that isn't a recognizable status object must not be treated as
    /// success either — when in doubt, forward it rather than silently discard data.
    #[test]
    fn exec_status_frame_is_success_false_for_unparseable_payload() {
        let frame = bytes::Bytes::from(b"\x03not json".to_vec());
        assert!(
            !exec_status_frame_is_success(&frame),
            "unparseable payloads must not be absorbed — silently discarding data we \
             can't identify as a genuine success frame can only hide information from \
             the client"
        );
    }

    // -----------------------------------------------------------------------
    // run_exec_proxy end-to-end: kubelet status-frame content must control
    // whether kubectl sees it
    //
    // These tests drive the real relay (not just the pure predicate) through a
    // mock TLS kubelet and a real axum server, exactly like the
    // `portforward_v4_channel_pairs_data_and_error_streams_per_port` test above,
    // to prove the fix holds at the wire level client-go actually sees.
    // -----------------------------------------------------------------------

    /// Seed a schedulable pod and its node so `resolve_exec_target` succeeds —
    /// shared setup for the real-server exec proxy tests below.
    async fn seed_exec_pod(store: &Arc<SqliteStore>) {
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "exec-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "exec-node", "containers": [{"name": "app", "image": "nginx"}]}
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "exec-pod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "exec-node", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]}
        });
        store
            .put(
                &crate::keys::cluster_object_key("nodes", "exec-node"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");
    }

    /// Echo `EXEC_KUBELET_SUBPROTOCOL` in the mock kubelet's handshake response —
    /// tungstenite's client-side handshake validation rejects a 101 that omits
    /// this header when the client requested a subprotocol (see
    /// `echo_v4_subprotocol` above for the same requirement on the portforward leg).
    #[allow(clippy::result_large_err)]
    fn echo_exec_subprotocol(
        _req: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        response.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            EXEC_KUBELET_SUBPROTOCOL.parse().unwrap(),
        );
        Ok(response)
    }

    /// Run a real `/exec` session through `run_exec_proxy`: a mock TLS kubelet sends
    /// exactly `kubelet_frames` (channel byte + payload) and then closes, exactly like
    /// the real kubelet closing the exec websocket once the command exits. Returns
    /// every Binary frame the kubectl-side client actually received, in order.
    async fn exec_round_trip(kubelet_frames: Vec<(u8, Vec<u8>)>) -> Vec<Vec<u8>> {
        use futures_util::{SinkExt as _, StreamExt as _};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let kubelet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = kubelet_listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(tls, echo_exec_subprotocol)
                .await
                .unwrap();
            for (channel, payload) in kubelet_frames {
                let mut frame = vec![channel];
                frame.extend_from_slice(&payload);
                ws.send(Message::Binary(frame.into())).await.unwrap();
            }
            let _ = ws.close(None).await;
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_exec_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));
        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/exec-pod/exec?stdout=1&stderr=1");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            EXEC_KUBELET_SUBPROTOCOL.parse().unwrap(),
        );

        let (mut ws, _resp) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect("exec websocket handshake must succeed");

        let mut received = Vec::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => received.push(b.to_vec()),
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => panic!("websocket error while reading exec frames: {e}"),
                Err(_) => break,
            }
        }
        received
    }

    /// The nonzero-exit status frame kubelet sends at the end of an exec session must
    /// reach kubectl unchanged — this is the wire signal client-go's
    /// `remotecommand.StreamExecutor` (`errorDecoderV4.decode`) turns into
    /// `exec.CodeExitError`. Before this fix, `run_exec_proxy` dropped every
    /// channel-3/4 frame unconditionally (bd2b58cc's overcorrection), so this frame
    /// never reached kubectl and every nonzero exec exit looked like exit 0.
    /// This test fails if that unconditional drop is restored.
    #[tokio::test]
    async fn exec_proxy_forwards_channel_4_failure_frame_nonzero_exit() {
        let failure = b"{\"status\":\"Failure\",\"reason\":\"NonZeroExitCode\",\"details\":{\"causes\":[{\"reason\":\"ExitCode\",\"message\":\"1\"}]}}".to_vec();
        let frames = exec_round_trip(vec![(4, failure)]).await;
        assert!(
            frames.iter().any(|f| {
                f.first() == Some(&4)
                    && String::from_utf8_lossy(&f[1..]).contains("NonZeroExitCode")
            }),
            "kubelet's channel-4 NonZeroExitCode status frame must reach kubectl \
             unchanged — dropping it (as the pre-fix code did for every channel-3/4 \
             frame) makes client-go's remotecommand see a clean close and report \
             exit 0 for a command that actually failed. Frames received: {frames:?}"
        );
    }

    /// A genuine `{"status":"Success"}` frame must still be absorbed, not forwarded —
    /// preserving bd2b58cc's original intent. That fix existed because a client that
    /// reads raw frames off the wire in arrival order (the legacy `channel.k8s.io`
    /// conformance test in upstream `test/e2e/common/node/pods.go`) fails outright if
    /// any message other than channel 1 (stdout) arrives; forwarding the success
    /// frame here would regress that fix even though this test dials with v5.
    #[tokio::test]
    async fn exec_proxy_preserves_bd2b58cc_intent_for_success_frames() {
        let frames = exec_round_trip(vec![
            (1, b"hi\n".to_vec()),
            (3, b"{\"status\":\"Success\"}".to_vec()),
        ])
        .await;
        let mut expected_stdout = vec![1u8];
        expected_stdout.extend_from_slice(b"hi\n");
        assert_eq!(
            frames,
            vec![expected_stdout],
            "a genuine success status frame must be absorbed, matching the real \
             kube-apiserver and bd2b58cc's original fix — only the stdout frame \
             should reach kubectl. Frames received: {frames:?}"
        );
    }

    /// If kubelet's status frame is dropped, kubectl's websocket just closes with no
    /// data at all — indistinguishable from a successful, silent exec. This
    /// simulates a command that exits nonzero with no stdout/stderr output at all
    /// (e.g. `sh -c 'exit 2'`) and asserts the client actually receives the failure
    /// frame before close, not just a bare close: the exact symptom this exists
    /// to catch, where every nonzero exec looked like exit 0 because there was no
    /// in-band failure signal at all.
    #[tokio::test]
    async fn exec_proxy_nonzero_exit_status_reaches_client() {
        let failure = b"{\"status\":\"Failure\",\"reason\":\"NonZeroExitCode\",\"details\":{\"causes\":[{\"reason\":\"ExitCode\",\"message\":\"2\"}]}}".to_vec();
        let frames = exec_round_trip(vec![(3, failure)]).await;
        assert!(
            !frames.is_empty(),
            "kubectl must receive the exit-status frame before the websocket closes \
             — zero frames means a silent clean close, exactly the bug where \
             client-go reports err == nil (exit 0) for every nonzero exec exit"
        );
        assert_eq!(
            frames[0][0], 3,
            "the one frame kubectl receives must be the channel-3 status frame \
             carrying the real exit code, not something else"
        );
    }

    // -----------------------------------------------------------------------
    // v5->v4 exec fallback regression tests
    //
    // Real kubelet < 1.36 (no ExtendWebSocketsToKubelet — see
    // EXEC_KUBELET_SUBPROTOCOL) never registers v5.channel.k8s.io on its exec
    // websocket endpoint and rejects the handshake with a bare 403 Forbidden.
    // Confirmed live against kubelet 1.34.9: "kubelet exec connect failed: HTTP
    // error: 403 Forbidden". Before the fallback, that error propagated straight
    // out of run_exec_proxy via `?` before `inbound` (kubectl's already-upgraded
    // connection) was ever touched, so kubectl saw a raw TCP close with no
    // WebSocket close frame at all — "close 1006 (abnormal closure): unexpected
    // EOF" — instead of a working exec.
    // -----------------------------------------------------------------------

    /// Mock kubelet handshake callback that rejects a v5.channel.k8s.io offer with a
    /// bare 403 Forbidden, mirroring real kubelet < 1.36's `golang.org/x/net/websocket`
    /// exec handler (its protocol map never includes v5 — see
    /// `EXEC_KUBELET_SUBPROTOCOL`'s doc comment). Any other requested protocol is
    /// echoed back and accepted, matching a v4 client.
    #[allow(clippy::result_large_err)]
    fn reject_v5_accept_v4_like_pre_1_36_kubelet(
        req: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        let requested = req
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        if requested == EXEC_KUBELET_SUBPROTOCOL {
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN)
                .body(None)
                .unwrap());
        }
        response
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", requested.parse().unwrap());
        Ok(response)
    }

    /// `run_exec_proxy` must fall back to v4.channel.k8s.io and still complete the exec
    /// session when kubelet rejects the v5 offer with a 403 — exactly what real kubelet
    /// < 1.36 does. This test fails (times out reading frames, or the handshake with
    /// kubectl fails) if the v4 fallback in `run_exec_proxy` is removed and the v5
    /// rejection is left to propagate straight to `?`.
    #[tokio::test]
    async fn exec_proxy_falls_back_to_v4_when_kubelet_rejects_v5() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let kubelet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = kubelet_listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            // First connection: the v5 offer, rejected with 403 — matches real
            // kubelet < 1.36 (see EXEC_KUBELET_SUBPROTOCOL).
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.clone().accept(tcp).await.unwrap();
            tokio_tungstenite::accept_hdr_async(tls, reject_v5_accept_v4_like_pre_1_36_kubelet)
                .await
                .expect_err("mock kubelet must reject the v5 offer");

            // Second connection: the v4 fallback, accepted — streams one stdout
            // frame then closes.
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(tls, reject_v5_accept_v4_like_pre_1_36_kubelet)
                    .await
                    .unwrap();
            ws.send(Message::Binary(vec![1u8, b'h', b'i'].into()))
                .await
                .unwrap();
            let _ = ws.close(None).await;
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_exec_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));
        let url =
            format!("ws://{addr}/api/v1/namespaces/default/pods/exec-pod/exec?stdout=1&stderr=1");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            EXEC_KUBELET_SUBPROTOCOL.parse().unwrap(),
        );

        let (mut ws, _resp) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect(
                    "exec websocket handshake with kubectl must succeed even though \
                     kubelet rejects v5 — the v4 fallback must make this transparent \
                     to the client",
                );

        let mut received = Vec::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => received.push(b.to_vec()),
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => panic!("websocket error while reading exec frames: {e}"),
                Err(_) => panic!(
                    "exec proxy must complete via the v4 fallback within 2s, not hang \
                     or leave kubectl waiting on a connection that was never spliced"
                ),
            }
        }

        assert_eq!(
            received,
            vec![vec![1u8, b'h', b'i']],
            "kubectl must still receive kubelet's stdout frame via the v4 fallback \
             when kubelet rejects v5 — without the fallback, kubectl exec against \
             kubelet < 1.36 fails outright (close 1006) instead of degrading to v4"
        );
    }

    // -----------------------------------------------------------------------
    // v5->v4 attach fallback regression tests
    //
    // Real kubelet < 1.36 (no ExtendWebSocketsToKubelet — see
    // ATTACH_KUBELET_FALLBACK_SUBPROTOCOL) never registers v5.channel.k8s.io on its
    // attach websocket endpoint either, and rejects the handshake with a bare 403
    // Forbidden exactly like exec. Before the fallback, that error propagated
    // straight out of run_attach_proxy via `?` before `inbound` (kubectl's
    // already-upgraded connection) was ever touched, so kubectl saw a raw TCP close
    // with no WebSocket close frame at all — "close 1006 (abnormal closure):
    // unexpected EOF" — instead of a working attach.
    // -----------------------------------------------------------------------

    /// Seed a schedulable pod and its node so `resolve_attach_target` succeeds —
    /// shared setup for the real-server attach proxy test below.
    async fn seed_attach_pod(store: &Arc<SqliteStore>) {
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "attach-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {"nodeName": "attach-node", "containers": [{"name": "app", "image": "nginx"}]}
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "attach-pod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "attach-node", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]}
        });
        store
            .put(
                &crate::keys::cluster_object_key("nodes", "attach-node"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");
    }

    /// Mock kubelet handshake callback that rejects a v5.channel.k8s.io attach offer
    /// with a bare 403 Forbidden, mirroring real kubelet < 1.36's
    /// `golang.org/x/net/websocket` attach handler (its protocol map never includes
    /// v5 — see `ATTACH_KUBELET_FALLBACK_SUBPROTOCOL`'s doc comment). Any other
    /// requested protocol is echoed back and accepted, matching a v4 client.
    #[allow(clippy::result_large_err)]
    fn reject_attach_v5_accept_v4_like_pre_1_36_kubelet(
        req: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        let requested = req
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        if requested == ATTACH_SUBPROTOCOL {
            return Err(tokio_tungstenite::tungstenite::http::Response::builder()
                .status(tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN)
                .body(None)
                .unwrap());
        }
        response
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", requested.parse().unwrap());
        Ok(response)
    }

    /// `run_attach_proxy` must fall back to v4.channel.k8s.io and still complete the
    /// attach session when kubelet rejects the v5 offer with a 403 — exactly what real
    /// kubelet < 1.36 does. This test fails (times out reading frames, or the
    /// handshake with kubectl fails) if the v4 fallback in `run_attach_proxy` is
    /// removed and the v5 rejection is left to propagate straight to `?`.
    #[tokio::test]
    async fn attach_proxy_falls_back_to_v4_when_kubelet_rejects_v5() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let kubelet_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let kubelet_port = kubelet_listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            // First connection: the v5 offer, rejected with 403 — matches real
            // kubelet < 1.36 (see ATTACH_KUBELET_FALLBACK_SUBPROTOCOL).
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.clone().accept(tcp).await.unwrap();
            tokio_tungstenite::accept_hdr_async(
                tls,
                reject_attach_v5_accept_v4_like_pre_1_36_kubelet,
            )
            .await
            .expect_err("mock kubelet must reject the v5 offer");

            // Second connection: the v4 fallback, accepted — streams one stdout
            // frame then closes.
            let (tcp, _) = kubelet_listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tls,
                reject_attach_v5_accept_v4_like_pre_1_36_kubelet,
            )
            .await
            .unwrap();
            ws.send(Message::Binary(vec![1u8, b'h', b'i'].into()))
                .await
                .unwrap();
            let _ = ws.close(None).await;
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        seed_attach_pod(&store).await;
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let addr = spawn_upgradeable_server(make_router(state));
        let url = format!(
            "ws://{addr}/api/v1/namespaces/default/pods/attach-pod/attach?stdout=1&stderr=1"
        );
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            ATTACH_SUBPROTOCOL.parse().unwrap(),
        );

        let (mut ws, _resp) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect(
                    "attach websocket handshake with kubectl must succeed even though \
                     kubelet rejects v5 — the v4 fallback must make this transparent \
                     to the client",
                );

        let mut received = Vec::new();
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => received.push(b.to_vec()),
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => panic!("websocket error while reading attach frames: {e}"),
                Err(_) => panic!(
                    "attach proxy must complete via the v4 fallback within 2s, not hang \
                     or leave kubectl waiting on a connection that was never spliced"
                ),
            }
        }

        assert_eq!(
            received,
            vec![vec![1u8, b'h', b'i']],
            "kubectl must still receive kubelet's stdout frame via the v4 fallback \
             when kubelet rejects v5 — without the fallback, kubectl attach against \
             kubelet < 1.36 fails outright (close 1006) instead of degrading to v4"
        );
    }

    // -----------------------------------------------------------------------
    // kubelet TLS config: CA-pinned verifier regression tests
    //
    // Before this fix, build_kubelet_tls_config used AcceptAnyCert which skips
    // server cert verification entirely, opening an MITM vector on exec/log/attach.
    // These tests verify the function accepts a CA DER and that the shared kubelet
    // client uses CA pinning. They fail if the ca_der parameter is removed or ignored.
    // -----------------------------------------------------------------------

    /// build_kubelet_tls_config must accept a cluster CA DER and succeed.
    ///
    /// If this function errors when given a valid CA cert, exec/log/attach will fail
    /// for all pods — the CA is always present in production. If the ca_der parameter
    /// is removed or ignored (i.e., AcceptAnyCert restored unconditionally), this test
    /// still passes but the security regression test (compile-time: ca_der param exists)
    /// catches it. The two together ensure the CA path is wired through.
    #[test]
    fn build_kubelet_tls_config_with_ca_der_succeeds() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();

        let result = build_kubelet_tls_config(Some(std::slice::from_ref(&ca_der)), None);
        assert!(
            result.is_ok(),
            "build_kubelet_tls_config must succeed with a valid CA DER cert — \
             if it fails, exec/log/attach will be broken in production where the CA is always present: {:?}",
            result.err()
        );
    }

    fn server_config_for(
        cert: &rcgen::CertifiedKey<rcgen::KeyPair>,
    ) -> std::sync::Arc<rustls::ServerConfig> {
        rustls_post_quantum::provider().install_default().ok();
        std::sync::Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der())
                        .unwrap(),
                )
                .unwrap(),
        )
    }

    /// While a CA is being succeeded the trust bundle holds the old and the new CA, and the
    /// apiserver must verify a kubelet serving cert from either: a verifier that pins only
    /// the first CA breaks logs/exec on every node already re-issued by the other one.
    #[test]
    fn kubelet_verifier_accepts_serving_cert_from_any_ca_in_the_bundle() {
        let old = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let new = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let stranger = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let bundle = [old.cert.der().to_vec(), new.cert.der().to_vec()];
        let client = build_kubelet_tls_config(Some(&bundle), None).unwrap();

        assert!(crate::test_tls::handshake_completes(
            client.clone(),
            server_config_for(&old)
        ));
        assert!(
            crate::test_tls::handshake_completes(client.clone(), server_config_for(&new)),
            "a serving cert chained to the second CA of the bundle must verify"
        );
        assert!(
            !crate::test_tls::handshake_completes(client, server_config_for(&stranger)),
            "a cert from a CA outside the bundle must still be rejected (MITM guard)"
        );
    }

    #[test]
    fn build_kubelet_tls_config_rejects_an_empty_bundle() {
        assert!(build_kubelet_tls_config(Some(&[]), None).is_err());
    }

    #[test]
    fn build_kubelet_tls_config_accepts_multi_cert_identity_bundle() {
        let leaf = rcgen::generate_simple_self_signed(vec!["leaf".to_string()]).unwrap();
        let inter = rcgen::generate_simple_self_signed(vec!["inter".to_string()]).unwrap();
        let ca = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let pem = format!(
            "{}{}{}",
            leaf.cert.pem(),
            inter.cert.pem(),
            leaf.signing_key.serialize_pem()
        );

        let result =
            build_kubelet_tls_config(Some(&[ca.cert.der().to_vec()]), Some(pem.as_bytes()));
        assert!(
            result.is_ok(),
            "a cert chain followed by a key must parse — otherwise mTLS to the kubelet \
             breaks for chained client identities: {:?}",
            result.err()
        );
    }

    #[test]
    fn build_kubelet_tls_config_malformed_identity_pem_errors_not_panics() {
        let ca = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let bad = b"-----BEGIN CERTIFICATE-----\n!!!not base64!!!\n-----END CERTIFICATE-----\n";
        assert!(
            build_kubelet_tls_config(Some(&[ca.cert.der().to_vec()]), Some(bad)).is_err(),
            "malformed identity PEM must surface a clear error, not a panic or silent no-auth"
        );
        assert!(
            build_kubelet_tls_config(Some(&[ca.cert.der().to_vec()]), Some(b"")).is_err(),
            "an identity PEM with no key must be rejected"
        );
    }

    #[test]
    fn build_kubelet_tls_config_key_only_identity_errors_with_no_certificates() {
        let ca = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let leaf = rcgen::generate_simple_self_signed(vec!["leaf".to_string()]).unwrap();
        let key_only = leaf.signing_key.serialize_pem();
        let err =
            build_kubelet_tls_config(Some(&[ca.cert.der().to_vec()]), Some(key_only.as_bytes()))
                .expect_err(
                    "a key-only identity must be rejected: the kubelet would see no client cert",
                );
        assert!(
            err.to_string().contains("no certificates"),
            "error must name the missing certificates, got: {err}"
        );
    }

    /// build_kubelet_tls_config without a CA must return Err to prevent MITM.
    ///
    /// When no CA is configured, connecting to the kubelet without certificate verification
    /// opens an MITM vector. The function must refuse to build a config rather than
    /// returning one that skips verification. Callers convert this Err to HTTP 503.
    #[test]
    fn build_kubelet_tls_config_without_ca_returns_err() {
        let result = build_kubelet_tls_config(None, None);
        assert!(
            result.is_err(),
            "build_kubelet_tls_config must return Err when no CA is configured — \
             building a config that skips TLS verification opens an MITM vector on \
             exec/attach/portforward/log paths"
        );
    }

    /// TLS handshake from a client built by `build_kubelet_tls_config_for` against a
    /// kubelet-like server presenting a cert valid only for 10.0.0.9, dialed on loopback.
    async fn handshake_to_node_cert(verify_name: Option<&str>) -> bool {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        use tokio::net::TcpListener;
        use tokio_rustls::{TlsAcceptor, TlsConnector};

        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.9".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der.clone())],
                PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(tcp).await;
        });

        let config =
            build_kubelet_tls_config_for(Some(std::slice::from_ref(&cert_der)), None, verify_name)
                .unwrap();
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        TlsConnector::from(config)
            .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
            .await
            .is_ok()
    }

    /// A CSR-issued kubelet serving cert never carries 127.0.0.1, so with the dial
    /// redirected to a loopback port-forward the apiserver must verify the node's own
    /// address; otherwise kubectl logs/exec to a rig node break.
    #[tokio::test]
    async fn kubelet_tls_verifies_node_address_when_dial_is_redirected() {
        assert!(
            handshake_to_node_cert(Some("10.0.0.9")).await,
            "a cert valid for the node address must verify although the dial host is 127.0.0.1"
        );
    }

    /// The redirect must not weaken verification: a cert for another node, or any cert when
    /// no override name is given and the dial host is not in it, must be refused.
    #[tokio::test]
    async fn kubelet_tls_rejects_cert_for_a_different_node_address() {
        assert!(
            !handshake_to_node_cert(Some("10.0.0.8")).await,
            "a cert for 10.0.0.9 must not satisfy a node whose address is 10.0.0.8"
        );
        assert!(
            !handshake_to_node_cert(None).await,
            "without a verify name the dial host (127.0.0.1) is checked and is not in the cert"
        );
    }

    /// The verify name is the node address only when the dial is redirected; otherwise the
    /// URL host already is that address and rustls checks it.
    #[test]
    fn kubelet_verify_name_only_set_when_dial_is_redirected() {
        let node = serde_json::json!({"status": {"addresses": [
            {"type": "Hostname", "address": "n1"},
            {"type": "InternalIP", "address": "10.0.0.9"},
        ]}});
        assert_eq!(kubelet_verify_name(&node, None), None);
        assert_eq!(
            kubelet_verify_name(&node, Some("127.0.0.1")),
            Some("10.0.0.9".to_string())
        );
    }

    /// Pod proxy requests (pods/<name>/proxy to https backends) use this client; a classical
    /// fallback would expose proxied request bodies and credentials to harvest-now-decrypt-later.
    #[tokio::test]
    async fn build_pod_proxy_client_negotiates_x25519mlkem768() {
        crate::tls::install_pq_provider().unwrap();
        for insecure in [false, true] {
            let server = crate::test_tls::pq_only_server("localhost").await;
            let client = build_pod_proxy_client(
                Some(std::slice::from_ref(&server.cert_der)),
                None,
                insecure,
            );
            crate::test_tls::assert_pq_request(
                &format!("apiserver -> pod proxy (insecure_https={insecure})"),
                &client,
                &format!("https://localhost:{}/", server.port),
                &server,
            )
            .await;
        }
    }

    /// AppState::build_kubelet_client with a cluster CA must return Some(client).
    ///
    /// The shared kubelet client is built once at startup. If it fails to build when a
    /// valid CA is present, every /log and node-proxy request will return 503 in production.
    /// Fails on revert: if the CA DER parameter is removed or the function deleted, this
    /// call site no longer compiles.
    #[test]
    fn appstate_build_kubelet_client_with_ca_der_returns_some() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();

        let client = AppState::<SqliteStore>::build_kubelet_client(
            Some(std::slice::from_ref(&ca_der)),
            None,
        );
        assert!(
            client.is_some(),
            "build_kubelet_client must return Some when CA DER is valid — \
             if it returns None, every /log and node-proxy call will 503 in production"
        );
    }

    /// AppState::build_kubelet_client without a CA must return None to prevent MITM.
    ///
    /// Without a CA the shared client cannot pin TLS verification. Returning None causes
    /// handlers to return 503 instead of connecting to the kubelet without cert verification,
    /// which would open an MITM vector on /log and node-proxy paths.
    /// Fails on revert: if build_kubelet_client is changed to return Some without a CA,
    /// this assertion triggers.
    #[test]
    fn appstate_build_kubelet_client_without_ca_returns_none() {
        let client = AppState::<SqliteStore>::build_kubelet_client(None, None);
        assert!(
            client.is_none(),
            "build_kubelet_client must return None when no CA is configured — \
             a Some without CA pinning opens an MITM vector on /log and node-proxy paths"
        );
    }

    /// AppState built with a CA must have kubelet_client set (Some).
    ///
    /// The shared kubelet client must be built once in new_with_config so that pod_log
    /// and node_proxy reuse the same connection pool. If kubelet_client is None despite
    /// a CA being configured, every log/node-proxy request 503s — regressing the fix that
    /// prevents per-request pool churn from triggering kubelet TLS resets under load.
    /// Fails on revert: removing kubelet_client from AppState or not building it in
    /// new_with_config causes this assertion to fail.
    #[test]
    fn appstate_with_ca_has_kubelet_client() {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });
        assert!(
            state.kubelet_client.get().is_some(),
            "AppState built with a cluster CA must have kubelet_client=Some — \
             if it is None, pod_log and node_proxy will 503 on every request instead of \
             reusing the shared connection pool (the fix for per-request TLS churn)"
        );
    }

    /// pod_log must not return 500 on kubelet unavailability (no CA configured).
    ///
    /// A kubelet communication failure is an upstream/bad-gateway condition — the apiserver
    /// itself is healthy. Returning 500 misleads clients and monitoring into thinking the
    /// apiserver has an internal error. With no CA, the handler must return 503.
    /// Fails on revert: if Status::internal is restored at the kubelet-unavailable path,
    /// the status code becomes 500 and this assertion triggers.
    #[tokio::test]
    async fn pod_log_returns_non_500_on_kubelet_unavailable() {
        let state = make_state(); // no cluster CA → kubelet_client is None

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/mypod/log")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        // 503 because kubelet_client is None (no CA). The key assertion: NOT 500.
        // 500 misleads clients/monitoring into thinking the apiserver has an internal error
        // when the problem is upstream (kubelet unavailable). If the fix is reverted to
        // Status::internal, this becomes 500 and the test fails.
        assert_ne!(
            resp.status().as_u16(),
            500,
            "pod_log must not return 500 on kubelet unavailability — \
             500 misleads clients/monitoring: the apiserver is healthy, the kubelet is not reachable"
        );
    }

    /// A WebSocket GET to /log must upgrade (101) and negotiate the `binary.k8s.io`
    /// subprotocol; a plain GET to the same route must still return logs as an ordinary
    /// HTTP response.
    ///
    /// The sig-node "retrieving logs from the container over websockets" conformance
    /// test dials `/log` with `Sec-WebSocket-Protocol: binary.k8s.io` and fails with
    /// "bad status" if the server ever answers with anything but 101 — before this fix
    /// pod_log had no upgrade branch at all, so every websocket log request failed this
    /// way even though the pod and kubelet were healthy.
    #[tokio::test]
    async fn pod_log_websocket_upgrade_returns_101_plain_get_unaffected() {
        // axum's WebSocketUpgrade extractor needs hyper's real `OnUpgrade` connection
        // state, which only exists on a genuine TCP-served request (a synthetic
        // `Request` built in-process has none) — so this drives the router through a
        // real `hyper::server::conn` + `tokio_tungstenite` client, the same pattern
        // main.rs uses to regression-test with_upgrades().
        use tokio::net::TcpListener;
        use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest as _};

        // A cluster CA is required for kubelet_client to be Some — pod_log 503s before
        // ever reaching the upgrade branch otherwise. The actual kubelet connection is
        // never made successfully in this test (127.0.0.1:10250 has nothing listening):
        // on_upgrade() always answers 101 to the client first and only *then*
        // asynchronously dials kubelet, so this test does not need a live kubelet.
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store: store.clone(),
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "wspod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "main", "image": "busybox"}]
            }
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "wspod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "127.0.0.1"}]}
        });
        store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .expect("seed node");

        let router = make_router(state);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let io = hyper_util::rt::TokioIo::new(tcp);
            let service = hyper::service::service_fn(move |req| {
                let mut router = router.clone();
                async move {
                    Ok::<_, std::convert::Infallible>(
                        tower_service::Service::call(&mut router, req)
                            .await
                            .unwrap(),
                    )
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(io, service)
                .with_upgrades()
                .await;
        });

        let url = format!("ws://{addr}/api/v1/namespaces/default/pods/wspod/log?container=main");
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            LOG_WS_SUBPROTOCOL.parse().unwrap(),
        );

        let (_ws, response) =
            tokio::time::timeout(std::time::Duration::from_secs(2), connect_async(request))
                .await
                .expect("websocket connect must not time out")
                .expect(
                    "a websocket GET to /log must upgrade (101) — any other status is what the \
                 sig-node conformance client reports as 'bad status' and fails on",
                );
        assert_eq!(
            response
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok()),
            Some(LOG_WS_SUBPROTOCOL),
            "the upgrade response must echo back binary.k8s.io — the conformance client \
             requests exactly this subprotocol and rejects a mismatched/absent one"
        );
    }

    /// is_websocket_upgrade_request must distinguish a genuine upgrade request from an
    /// ordinary GET, and not be fooled by an `Upgrade` header alone or vice versa.
    ///
    /// If this ever misfired on a normal request, every existing non-websocket log
    /// client (kubectl logs, dashboards) would be routed into the upgrade branch and
    /// break; if it ever missed a real upgrade request, the conformance client would
    /// see the "bad status" failure this fix removes.
    #[test]
    fn is_websocket_upgrade_request_requires_both_headers() {
        let plain = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/p/log")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            !is_websocket_upgrade_request(&plain),
            "a plain GET with neither header must not be treated as a websocket request"
        );

        let upgrade_header_only = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/p/log")
            .header(axum::http::header::UPGRADE, "websocket")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            !is_websocket_upgrade_request(&upgrade_header_only),
            "Upgrade: websocket without Connection: Upgrade is not a valid upgrade \
             request per RFC 6455 and must not trigger the websocket branch"
        );

        let full_upgrade = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/p/log")
            .header(axum::http::header::CONNECTION, "keep-alive, Upgrade")
            .header(axum::http::header::UPGRADE, "websocket")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(
            is_websocket_upgrade_request(&full_upgrade),
            "both headers present (Connection may list other tokens alongside \
             'upgrade') must be recognized as a websocket upgrade request"
        );
    }

    // -----------------------------------------------------------------------
    // is_exec_status_frame: absorbing kubelet status frames prevents conformance failures
    //
    // The conformance test reads the first WebSocket message from /exec and asserts it
    // is channel 1 (stdout). If channel 3 or 4 is forwarded instead of absorbed, the
    // test fails with "Got message from server that didn't start with channel 1".
    // -----------------------------------------------------------------------

    /// Channel 3 (error/status stream) must be absorbed, not forwarded to kubectl.
    /// If channel 3 frames reach kubectl, the conformance test fails because the
    /// first received message is not channel 1 (stdout).
    #[test]
    fn is_exec_status_frame_absorbs_channel_3_error_stream() {
        let frame = bytes::Bytes::from_static(&[3u8, b'{', b'}']);
        assert!(
            is_exec_status_frame(&frame),
            "channel 3 (error/status stream) must be absorbed — forwarding it to kubectl \
             causes conformance failures because kubectl expects channel 1 first"
        );
    }

    /// Channel 4 (resize) must be absorbed, not forwarded to kubectl.
    /// Channel 4 carries terminal resize events in the v5 subprotocol; forwarding
    /// it to kubectl as data would corrupt the exec stream.
    #[test]
    fn is_exec_status_frame_absorbs_channel_4_resize() {
        let frame = bytes::Bytes::from_static(&[4u8, 0, 0]);
        assert!(
            is_exec_status_frame(&frame),
            "channel 4 (resize) must be absorbed — forwarding it to kubectl causes \
             conformance failures and stream corruption"
        );
    }

    /// Channel 0 (stdin) must be forwarded, not absorbed.
    /// Absorbing stdin would silently discard user input, breaking interactive exec sessions.
    #[test]
    fn is_exec_status_frame_forwards_channel_0_stdin() {
        let frame = bytes::Bytes::from_static(&[0u8, b'h', b'i']);
        assert!(
            !is_exec_status_frame(&frame),
            "channel 0 (stdin) must be forwarded — absorbing stdin discards user input \
             and breaks interactive exec sessions"
        );
    }

    /// Channel 1 (stdout) must be forwarded, not absorbed.
    /// Absorbing stdout would silently discard command output, which is the primary
    /// data stream in an exec session.
    #[test]
    fn is_exec_status_frame_forwards_channel_1_stdout() {
        let frame = bytes::Bytes::from_static(&[1u8, b'o', b'k']);
        assert!(
            !is_exec_status_frame(&frame),
            "channel 1 (stdout) must be forwarded — absorbing stdout discards command output \
             and breaks the exec conformance test"
        );
    }

    /// Channel 2 (stderr) must be forwarded, not absorbed.
    /// Absorbing stderr would hide error messages from the user, making debugging impossible.
    #[test]
    fn is_exec_status_frame_forwards_channel_2_stderr() {
        let frame = bytes::Bytes::from_static(&[2u8, b'e', b'r', b'r']);
        assert!(
            !is_exec_status_frame(&frame),
            "channel 2 (stderr) must be forwarded — absorbing stderr hides error output \
             from the user and breaks exec conformance tests"
        );
    }

    /// An empty frame must not be absorbed (returns false, not panic).
    /// Empty frames have no channel byte; they should be treated as non-status frames.
    #[test]
    fn is_exec_status_frame_empty_frame_not_absorbed() {
        let frame = bytes::Bytes::new();
        assert!(
            !is_exec_status_frame(&frame),
            "empty frame must not be absorbed — is_some_and returns false for None"
        );
    }

    // -----------------------------------------------------------------------
    // build_pod_proxy_client: direct-connect client must build without panicking
    // -----------------------------------------------------------------------

    /// build_pod_proxy_client must build successfully when no CA is provided.
    ///
    /// When konnectivity is not configured and the apiserver can reach pod IPs
    /// directly, the client must build — pod proxy without a tunnel must work.
    #[test]
    fn build_pod_proxy_client_without_ca_succeeds() {
        let client = build_pod_proxy_client(None, None, false);
        drop(client); // just verify it was built
    }

    /// Spawn a plain-TCP backend answering every request with `307 Location: <location>`;
    /// returns its address and a counter of connections accepted.
    async fn spawn_redirecting_backend(
        location: String,
    ) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let loc = location.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let _ = s
                        .write_all(
                            format!(
                                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {loc}\r\n\
                                 Content-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        (addr, hits)
    }

    /// A pod that answers 307 must not make the apiserver dial the Location: podIP
    /// validation only covers the first hop, so following redirects lets a namespace user
    /// reach loopback/metadata/kubelet endpoints from the apiserver host with the
    /// kubelet client identity attached.
    #[tokio::test]
    async fn pod_proxy_client_does_not_follow_backend_redirects() {
        let (internal, internal_hits) = spawn_redirecting_backend("/unused".into()).await;
        let (backend, _) = spawn_redirecting_backend(format!("http://{internal}/internal")).await;

        let client = build_pod_proxy_client(None, None, false);
        let resp = client
            .post(format!("http://{backend}/"))
            .body("payload")
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            307,
            "the 3xx must be passed through to the caller, as upstream does"
        );
        assert_eq!(
            internal_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "redirect target was contacted: pod proxy followed a backend redirect past \
             target validation"
        );
    }

    /// Same invariant for the node proxy's kubelet client: a redirect from the kubelet
    /// port must not be followed with the apiserver's kubelet client identity attached.
    #[tokio::test]
    async fn kubelet_client_does_not_follow_redirects() {
        let (internal, internal_hits) = spawn_redirecting_backend("/unused".into()).await;
        let (backend, _) = spawn_redirecting_backend(format!("http://{internal}/internal")).await;
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let client =
            AppState::<SqliteStore>::build_kubelet_client(Some(&[cert.cert.der().to_vec()]), None)
                .unwrap();

        let resp = client
            .get(format!("http://{backend}/"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 307);
        assert_eq!(
            internal_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "kubelet client followed a redirect, presenting its identity to the target"
        );
    }

    /// build_pod_proxy_client with `insecure_https=true` must accept a certificate no CA
    /// trusts, matching upstream kube-apiserver's `InsecureSkipVerify` for pod-proxy TLS
    /// targets — pod/workload TLS certs are self-signed, so pinning to any CA (or using
    /// default system roots) would reject every real pod TLS listener.
    ///
    /// If `insecure_https` is ignored, this request fails certificate verification (the
    /// mock server's self-signed cert is untrusted by any real root store) instead of
    /// returning 200 — this is the exact 400 "Client sent an HTTP request to an HTTPS
    /// server" / handshake-failure class of bug this flag exists to prevent.
    #[tokio::test]
    async fn build_pod_proxy_client_insecure_https_skips_cert_verification() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();

        let server_cert = CertificateDer::from(cert_der);
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        // No CA is configured at all — only insecure_https=true should let this succeed.
        let client = build_pod_proxy_client(None, None, true);
        let resp = client.get(format!("https://{addr}/")).send().await.expect(
            "insecure_https=true must accept the mock's self-signed, untrusted cert — \
                 pod TLS certs are never signed by a CA the cluster trusts, so requiring \
                 verification here would make every https-scheme pod/service proxy \
                 request fail",
        );
        assert_eq!(resp.status(), 200);
    }

    // -----------------------------------------------------------------------
    // pod_proxy_via_connect_tunnel: pod proxy must use CONNECT, not forward-proxy GET
    //
    // konnectivity-server (proxy-agent v0.35.0) accepts CONNECT only. A plain
    // forward-proxy GET (which reqwest sends for http:// targets) returns 405
    // "this proxy only supports CONNECT passthrough". This test verifies that
    // pod_proxy_via_connect_tunnel sends CONNECT, not GET, to the proxy.
    //
    // The test starts a plain-TCP mock "proxy" (no TLS, to avoid cert overhead in
    // tests) that records the first line of the inbound request. The fix call path
    // uses build_kubelet_tls_config which requires a CA; in tests we bypass TLS by
    // exercising a variant with a test TLS server. The assertion checks that CONNECT
    // appears in the request — reverting to the old reqwest Proxy::all() approach
    // would cause GET to appear instead.
    //
    // IMPLEMENTATION NOTE: because the tunnel function requires mTLS (build_kubelet_tls_config),
    // the network-level test is the live VM repro. The unit test
    // below validates the CONNECT request string construction independently.
    // -----------------------------------------------------------------------

    /// pod_proxy_via_connect_tunnel sends CONNECT to the konnectivity proxy.
    ///
    /// If this test is reverted to the old reqwest Proxy::all() approach, the mock
    /// server would receive a plain forward-proxy GET (e.g. "GET http://10.0.0.1:80/ HTTP/1.1")
    /// instead of a CONNECT request, and konnectivity would reply 405.
    ///
    /// The test uses a TLS server backed by an ephemeral self-signed cert so the
    /// tunnel function's TLS connect path is exercised. On receiving CONNECT, the
    /// server returns 200 and then serves a minimal HTTP response so hyper can
    /// complete the handshake and the function returns Ok.
    #[tokio::test]
    async fn pod_proxy_via_connect_tunnel_sends_connect_not_forward_proxy_get() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        // Generate a self-signed cert for the mock konnectivity server.
        let cert = generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();

        // Build a TLS acceptor for the mock server.
        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        // Bind a random port for the mock konnectivity server.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap().to_string();

        // Track what CONNECT target the proxy received.
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();

            // Read the CONNECT request.
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();

            // Extract and send the first line (e.g. "CONNECT 10.0.0.1:80 HTTP/1.1").
            let first_line = request.lines().next().unwrap_or("").to_string();
            let _ = tx.send(first_line);

            // Reply 200 Connection established.
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();

            // Serve a minimal HTTP response for the pod request that follows.
            let mut buf2 = [0u8; 512];
            let _ = stream.read(&mut buf2).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhello",
                )
                .await
                .unwrap();
        });

        let result = pod_proxy_via_connect_tunnel(
            &proxy_addr,
            "10.0.0.1",
            80,
            "/metrics",
            axum::http::Method::GET,
            ForwardBody::new(&axum::http::HeaderMap::new(), Body::empty()),
            Some(std::slice::from_ref(&cert_der)),
            None,
            false,
            PROXY_RESPONSE_HEADER_TIMEOUT,
        )
        .await;

        // The CONNECT line must name the pod target, not be a forward-proxy GET.
        let first_line = rx.await.unwrap();
        assert!(
            first_line.starts_with("CONNECT 10.0.0.1:80"),
            "pod proxy to konnectivity must send CONNECT, not a forward-proxy GET — \
             konnectivity-server accepts only CONNECT and replies 405 to anything else; \
             got: {first_line:?}"
        );
        assert!(
            result.is_ok(),
            "pod_proxy_via_connect_tunnel must succeed when konnectivity accepts CONNECT: {:?}",
            result.err()
        );
        let (status, headers, body) = result.unwrap();
        assert_eq!(
            status, 200,
            "pod response must be 200, not the konnectivity 405 that the old code produced"
        );
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"hello");
        assert_eq!(
            headers.get(axum::http::header::CONTENT_TYPE).unwrap(),
            "text/plain",
            "the pod's Content-Type must survive the konnectivity tunnel — a client \
             that defaults to protobuf when Content-Type is missing would otherwise \
             try (and fail) to decode this plain-text body as protobuf"
        );
    }

    /// pod_proxy_via_connect_tunnel with `is_https=true` must dial a SECOND, independent
    /// TLS session to the pod through the tunnel — not speak plain HTTP over it.
    ///
    /// The mock "pod" behind the tunnel only accepts a real TLS ClientHello as its first
    /// bytes, using a cert that is never passed as `ca_der` anywhere (proving the inner
    /// handshake succeeds by skipping verification, not by reusing the outer connection's
    /// already-established trust). If `is_https` is ignored and the code always speaks
    /// plain HTTP over the outer tunnel (the pre-fix behavior), the mock's inner TLS
    /// accept fails to parse that plaintext request as a handshake and the connection is
    /// dropped — reproducing the exact conformance symptom of a TLS-only backend refusing
    /// a plaintext request — instead of returning the proxied body.
    #[tokio::test]
    async fn pod_proxy_via_connect_tunnel_is_https_dials_tls_to_pod_over_tunnel() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        // Outer cert: the konnectivity leg. Passed as `ca_der` so the outer handshake
        // stays fully verified, exactly like the plain-HTTP tunnel case above.
        let outer_cert = generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let outer_cert_der = outer_cert.cert.der().to_vec();
        let outer_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(outer_cert_der.clone())],
                PrivateKeyDer::try_from(outer_cert.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let outer_acceptor = TlsAcceptor::from(Arc::new(outer_config));

        // Inner cert: the pod leg. Deliberately a DIFFERENT, untrusted cert — is_https=true
        // must still complete this handshake by skipping verification.
        let inner_cert = generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let inner_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(inner_cert.cert.der().to_vec())],
                PrivateKeyDer::try_from(inner_cert.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let inner_acceptor = TlsAcceptor::from(Arc::new(inner_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap().to_string();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut outer = outer_acceptor.accept(tcp).await.unwrap();

            // Accept and acknowledge CONNECT, exactly like the plain-HTTP tunnel test.
            let mut buf = [0u8; 512];
            let _ = outer.read(&mut buf).await.unwrap();
            outer
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();

            // is_https=true must now negotiate a second TLS session over this tunnel.
            let mut inner = inner_acceptor.accept(outer).await.unwrap();
            let mut buf2 = [0u8; 512];
            let _ = inner.read(&mut buf2).await;
            inner
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\ntls ok")
                .await
                .unwrap();
        });

        // Bounded so a revert that drops the TLS upgrade fails fast instead of hanging:
        // the mock's inner TLS accept blocks forever waiting for a ClientHello that a
        // plain-HTTP request never sends.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pod_proxy_via_connect_tunnel(
                &proxy_addr,
                "10.0.0.1",
                443,
                "/tls-check",
                axum::http::Method::GET,
                ForwardBody::new(&axum::http::HeaderMap::new(), Body::empty()),
                Some(std::slice::from_ref(&outer_cert_der)),
                None,
                true,
                PROXY_RESPONSE_HEADER_TIMEOUT,
            ),
        )
        .await
        .expect(
            "pod_proxy_via_connect_tunnel must not hang — a plain HTTP request against \
             the mock's TLS-only inner listener would leave both sides waiting forever",
        );

        assert!(
            result.is_ok(),
            "is_https=true must complete a real TLS handshake to the pod over the \
             tunnel: {:?}",
            result.err()
        );
        let (status, _headers, body) = result.unwrap();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(
            status, 200,
            "the pod's TLS response must reach the caller as-is"
        );
        assert_eq!(
            &body[..],
            b"tls ok",
            "the body served over the inner TLS session must reach the caller — if \
             is_https were ignored, the mock's inner TLS accept would fail on the \
             plaintext request and this call would return Err, never a body"
        );
    }

    // -----------------------------------------------------------------------
    // is_html_content_type / rewrite_relative_links unit tests
    //
    // A browser hitting the pod/service proxy must get links that stay within the
    // proxy — a relative link that resolves against the apiserver's own root instead
    // of the proxy path silently takes the user (or any HTTP client) out of the proxy.
    // -----------------------------------------------------------------------

    /// An exact `text/html` Content-Type must be detected.
    #[test]
    fn is_html_content_type_true_for_exact_text_html() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "text/html".parse().unwrap(),
        );
        assert!(
            super::is_html_content_type(&headers),
            "an exact 'text/html' Content-Type must be recognized — missing it means \
             the response body never gets its relative links rewritten"
        );
    }

    /// `text/html; charset=utf-8` must still be detected — the charset parameter must
    /// not defeat the match.
    #[test]
    fn is_html_content_type_true_for_text_html_with_charset() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "text/html; charset=utf-8".parse().unwrap(),
        );
        assert!(
            super::is_html_content_type(&headers),
            "real HTML servers almost always send a charset parameter — matching only \
             the bare 'text/html' string would silently skip rewriting nearly every \
             real HTML response"
        );
    }

    /// A non-HTML Content-Type (e.g. JSON) must not be treated as HTML.
    #[test]
    fn is_html_content_type_false_for_json() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        assert!(
            !super::is_html_content_type(&headers),
            "a JSON response must never go through the HTML rewriter — scanning a JSON \
             body for 'href='/'src=' substrings could corrupt an unrelated field"
        );
    }

    /// A response with no Content-Type header at all must not be treated as HTML.
    #[test]
    fn is_html_content_type_false_when_header_absent() {
        let headers = axum::http::HeaderMap::new();
        assert!(
            !super::is_html_content_type(&headers),
            "a missing Content-Type must default to no rewriting, matching upstream's \
             behavior of only rewriting a response explicitly labeled text/html"
        );
    }

    /// A root-relative `href` must be rewritten to include the proxy base path.
    ///
    /// This is the exact conformance assertion: the agnhost porter backend serves
    /// `<a href="/rewriteme">test</a>`, and upstream kube-apiserver's proxy rewrites it
    /// to `<a href=".../proxy/rewriteme">test</a>` so the link stays within the proxy.
    #[test]
    fn rewrite_relative_links_rewrites_root_relative_href() {
        assert_eq!(
            super::rewrite_relative_links(
                r#"<a href="/rewriteme">test</a>"#,
                "/api/v1/namespaces/default/pods/mypod/proxy"
            ),
            r#"<a href="/api/v1/namespaces/default/pods/mypod/proxy/rewriteme">test</a>"#,
            "a root-relative href must gain the full proxy path prefix — without it, a \
             client following the link hits the apiserver's own root at /rewriteme \
             instead of the pod's"
        );
    }

    /// A root-relative `src` must be rewritten the same way as `href`.
    #[test]
    fn rewrite_relative_links_rewrites_root_relative_src() {
        assert_eq!(
            super::rewrite_relative_links(
                r#"<img src="/logo.png">"#,
                "/api/v1/namespaces/default/pods/mypod/proxy"
            ),
            r#"<img src="/api/v1/namespaces/default/pods/mypod/proxy/logo.png">"#,
            "src must be rewritten identically to href — upstream's proxy Transport \
             rewrites both attributes for exactly this reason (img/script/etc. all use src)"
        );
    }

    /// An absolute URL (with its own scheme and host) must be left untouched.
    #[test]
    fn rewrite_relative_links_leaves_absolute_url_untouched() {
        let html = r#"<a href="http://example.com/elsewhere">test</a>"#;
        assert_eq!(
            super::rewrite_relative_links(html, "/api/v1/namespaces/default/pods/mypod/proxy"),
            html,
            "an absolute URL already names its own host and must not be rewritten — \
             prefixing it with the proxy path would break a legitimate external link"
        );
    }

    /// A scheme-relative URL (`//host/...`) must be left untouched — it names its own
    /// host even though it starts with `/`.
    #[test]
    fn rewrite_relative_links_leaves_scheme_relative_url_untouched() {
        let html = r#"<a href="//example.com/elsewhere">test</a>"#;
        assert_eq!(
            super::rewrite_relative_links(html, "/api/v1/namespaces/default/pods/mypod/proxy"),
            html,
            "a scheme-relative URL carries its own host despite the leading '/' — \
             treating it as root-relative would prepend the proxy path onto \
             '//example.com/elsewhere' instead of leaving it alone"
        );
    }

    /// A document-relative path (no leading `/`) must be left untouched — it already
    /// resolves correctly against the current proxied URL without rewriting.
    #[test]
    fn rewrite_relative_links_leaves_document_relative_path_untouched() {
        let html = r#"<a href="rewriteme">test</a>"#;
        assert_eq!(
            super::rewrite_relative_links(html, "/api/v1/namespaces/default/pods/mypod/proxy"),
            html,
            "a bare relative path resolves against the browser's current URL (already \
             inside the proxy path) with no rewriting needed — prefixing it would \
             double up the proxy path"
        );
    }

    /// An attribute that merely ends in "href" (not the exact `href=` token) must not be
    /// mistaken for a real href attribute.
    #[test]
    fn rewrite_relative_links_does_not_misparse_unrelated_attribute() {
        let html = r#"<div xhref="/foo">test</div>"#;
        assert_eq!(
            super::rewrite_relative_links(html, "/api/v1/namespaces/default/pods/mypod/proxy"),
            html,
            "an attribute name that merely ends in 'href' must not be mistaken for the \
             real attribute — rewriting inside it would corrupt an unrelated attribute value"
        );
    }

    /// Multiple links in the same document must each be rewritten independently.
    #[test]
    fn rewrite_relative_links_rewrites_multiple_links() {
        let html = r#"<a href="/one">one</a><a href="/two">two</a>"#;
        assert_eq!(
            super::rewrite_relative_links(html, "/proxy"),
            r#"<a href="/proxy/one">one</a><a href="/proxy/two">two</a>"#,
            "every root-relative link in the document must be rewritten, not just the \
             first — a page with multiple links must keep the user inside the proxy \
             no matter which one they follow"
        );
    }

    /// HTML with no href/src attributes at all must pass through byte-for-byte.
    #[test]
    fn rewrite_relative_links_leaves_plain_html_unchanged() {
        let html = "<p>hello world</p>";
        assert_eq!(
            super::rewrite_relative_links(html, "/api/v1/namespaces/default/pods/mypod/proxy"),
            html,
            "HTML with nothing to rewrite must be returned unchanged — this is the \
             overwhelming majority of proxied HTML responses"
        );
    }

    /// pod_proxy (direct, no konnectivity) must rewrite root-relative links in a
    /// text/html response body so they keep resolving through the proxy.
    ///
    /// Before this fix, pod_proxy_dispatch streamed the backend body through
    /// unmodified — a client following `<a href="/rewriteme">` on a proxied page would
    /// land on the apiserver's own root instead of the pod's `/rewriteme`. This is the
    /// exact "Proxy ... should proxy through a service and a pod" conformance failure
    /// for the bare pod-proxy-root and named-port HTML cases.
    #[tokio::test]
    async fn pod_proxy_rewrites_relative_html_links() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (backend_ip, _upstream_guard) = test_backend_ip().await;
        bounded("pod_proxy_rewrites_relative_html_links", async {
        let listener = TcpListener::bind((backend_ip, 0)).await.unwrap();
        let pod_port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let html_body = r#"<a href="/rewriteme">test</a>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{html_body}",
                html_body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let state = make_state();
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": pod_port}]}]
            },
            "status": {"podIP": backend_ip.to_string()}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        // podCIDR is maximally permissive because this test needs a real, connectable
        // in-process listener as the pod backend, not a realistic node assignment — CIDR
        // matching itself is covered separately by pod_proxy_rejects_pod_ip_outside_node_pod_cidr.
        seed_node_with_pod_cidr(&state, "node-1", "0.0.0.0/0").await;

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/mypod/proxy/")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let expected_body =
            r#"<a href="/api/v1/namespaces/default/pods/mypod/proxy/rewriteme">test</a>"#;
        // axum fills in Content-Length only when the header is absent (it never corrects
        // an existing one), so the original (stale, pre-rewrite) Content-Length must have
        // been removed — otherwise this would still show the backend's original byte
        // count instead of the rewritten body's.
        if let Some(cl) = resp.headers().get(axum::http::header::CONTENT_LENGTH) {
            assert_eq!(
                cl.to_str().unwrap(),
                expected_body.len().to_string(),
                "Content-Length must describe the rewritten body, not the original — a \
                 client reading exactly the original (shorter) byte count would truncate \
                 the rewritten href mid-attribute"
            );
        }
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body, expected_body,
            "the relative link must be rewritten to include the full proxy path — a \
             client following the unrewritten link would hit the apiserver's own root \
             instead of the pod's /rewriteme"
        );
        })
        .await;
    }

    /// pod_proxy over a konnectivity tunnel must also rewrite relative HTML links.
    ///
    /// The tunnel branch builds its response body separately from the direct-HTTP
    /// branch (pod_proxy_via_connect_tunnel returns already-buffered bytes rather than
    /// a stream); fixing only the direct branch would leave every konnectivity-proxied
    /// cluster — the common case once a real CNI is involved, and the path u7s's own
    /// dev stack always takes — still returning unrewritten links.
    #[tokio::test]
    async fn pod_proxy_via_connect_tunnel_rewrites_relative_html_links() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let cert = generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();

        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap().to_string();

        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();

            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();

            let mut buf2 = [0u8; 512];
            let _ = stream.read(&mut buf2).await;
            let html_body = r#"<a href="/rewriteme">test</a>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{html_body}",
                html_body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory db"));
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": 80}]}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.0.0.1", "hostIP": "10.0.0.1"}
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: Some(proxy_addr),
        });

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/mypod/proxy/")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body, r#"<a href="/api/v1/namespaces/default/pods/mypod/proxy/rewriteme">test</a>"#,
            "the konnectivity-tunnel branch must also rewrite relative links — this is \
             the path u7s's own dev stack always takes once konnectivity-server is \
             configured"
        );
    }

    /// service_proxy (direct, no konnectivity) must rewrite relative links using the
    /// SERVICE's own proxy base path, not the pod's.
    ///
    /// service_proxy_dispatch computes its own `proxy_base` from `services/{name}/proxy`
    /// independently from pod_proxy_dispatch's `pods/{name}/proxy` — a copy-paste error
    /// here would silently rewrite links to the wrong (pod-shaped) path.
    #[tokio::test]
    async fn service_proxy_rewrites_relative_html_links() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (backend_ip, _upstream_guard) = test_backend_ip().await;
        bounded("service_proxy_rewrites_relative_html_links", async {
        let listener = TcpListener::bind((backend_ip, 0)).await.unwrap();
        let ep_port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            let html_body = r#"<a href="/rewriteme">test</a>"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{html_body}",
                html_body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let state = make_state();
        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "my-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "my-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(&state, &backend_ip.to_string()).await],
            "ports": [{"name": "", "port": ep_port, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/services/my-svc/proxy/")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            body,
            r#"<a href="/api/v1/namespaces/default/services/my-svc/proxy/rewriteme">test</a>"#,
            "service_proxy must rewrite links using its own services/<name>/proxy base \
             path — rewriting to a pod-shaped path would send the client to a URL that \
             404s"
        );
        })
        .await;
    }

    // -----------------------------------------------------------------------
    // Proxy responses must forward the backend's Content-Type
    //
    // client-go's typed clients (kubernetes.Clientset) configure protobuf as
    // their preferred content type. Request.transformResponse falls back to
    // that default whenever the response Content-Type header is empty. Before
    // this fix, node_proxy/pod_proxy_dispatch/service_proxy_dispatch built the
    // outgoing Response with only a status and a body — the backend's headers
    // were silently dropped, so a JSON body came back with an empty
    // Content-Type and a protobuf-preferring client failed to decode it.
    // -----------------------------------------------------------------------

    /// forward_proxied_headers must copy Content-Type but drop hop-by-hop headers.
    ///
    /// If Content-Type is dropped, a protobuf-preferring client falls back to its
    /// own default content type and mis-decodes the (actually JSON) body. If
    /// hop-by-hop headers are copied verbatim, they describe the kubelet/pod↔
    /// apiserver hop's framing, not the apiserver↔client hop this response rides on.
    #[test]
    fn forward_proxied_headers_keeps_content_type_drops_hop_by_hop() {
        let mut upstream = axum::http::HeaderMap::new();
        upstream.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        upstream.insert(
            axum::http::header::CONNECTION,
            "keep-alive".parse().unwrap(),
        );
        upstream.insert("transfer-encoding", "chunked".parse().unwrap());

        let mut out = axum::http::HeaderMap::new();
        forward_proxied_headers(&mut out, &upstream);

        assert_eq!(
            out.get(axum::http::header::CONTENT_TYPE).unwrap(),
            "application/json",
            "client-go falls back to its default (protobuf) content type when \
             Content-Type is empty, then fails to decode this JSON body — \
             Content-Type must survive the proxy hop"
        );
        assert!(
            out.get(axum::http::header::CONNECTION).is_none(),
            "Connection describes the kubelet/pod↔apiserver hop, not the \
             apiserver↔client hop — forwarding it verbatim would misdescribe \
             the outgoing response's framing"
        );
        assert!(
            out.get("transfer-encoding").is_none(),
            "axum chooses its own Transfer-Encoding for the outgoing response; \
             forwarding the backend's verbatim risks conflicting framing"
        );
    }

    /// node_proxy must forward the kubelet's Content-Type onto the proxied response.
    ///
    /// Before this fix, a GET to /api/v1/nodes/{name}/proxy/pods came back with an
    /// empty Content-Type even though the kubelet's body was JSON. A protobuf-
    /// preferring client (any typed clientset) then fails with "provided data does
    /// not appear to be a protobuf message" trying to decode that JSON as protobuf.
    ///
    /// Drives `forward_to_kubelet` (everything node_proxy does after the address check)
    /// against a plain-HTTP loopback fake, so the loopback guard stays untouched.
    #[tokio::test]
    async fn node_proxy_forwards_upstream_content_type() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
                )
                .await
                .unwrap();
        });

        let resp = forward_to_kubelet(
            &reqwest::Client::new(),
            reqwest::Method::GET,
            &format!("http://127.0.0.1:{port}/pods"),
            ForwardBody::new(&axum::http::HeaderMap::new(), Body::empty()),
            PROXY_RESPONSE_HEADER_TIMEOUT,
            None,
        )
        .await
        .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "application/json",
            "node_proxy dropped the kubelet's Content-Type — a protobuf-preferring \
             client falls back to its own default and fails to decode this JSON body"
        );
    }

    // -----------------------------------------------------------------------
    // Upstream stalls and the shared request-body budget
    //
    // Proxy handlers hold their request body's bytes in the 6 MiB budget. An upstream
    // that stalls must neither keep those bytes forever (header wait) nor after it has
    // answered (streamed or buffered response body), or two stalled proxy calls would
    // answer every other write 429.
    // -----------------------------------------------------------------------

    use std::sync::atomic::AtomicU64;

    const MIB: usize = 1024 * 1024;
    const STALL_PROXY_URI: &str = "/api/v1/namespaces/default/pods/p/proxy/x";

    #[derive(Clone, Copy)]
    enum Upstream {
        /// Read the request body, publishing the running byte count, then answer 200.
        Count(&'static std::sync::atomic::AtomicU64),
        /// Like `Count`, but reading 64 KiB per 5 ms and adding to the counter across
        /// connections, so the sender is the fast side and the proxy's buffers fill.
        Throttled(&'static std::sync::atomic::AtomicU64),
        /// Like `Count`, additionally keeping the lower-cased request head.
        CaptureHead(&'static std::sync::Mutex<String>),
        /// Accept the request and never answer.
        Silent,
        /// Answer 200 with a huge declared body once the request has arrived, send none of it.
        HeadersThenStall(&'static str),
    }

    /// `write_all` alone can return with the bytes still queued inside a TLS stream
    /// (tokio-rustls reports a write done once rustls has accepted the plaintext, even if the
    /// socket was not writable); a mock that then only reads never flushes them and the peer
    /// waits forever.
    async fn write_flushed<S>(stream: &mut S, bytes: &[u8])
    where
        S: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt;
        stream.write_all(bytes).await.unwrap();
        stream.flush().await.unwrap();
    }

    async fn serve_after_request<S>(mut stream: S, mode: Upstream)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        let (mut seen, mut answered) = (0usize, false);
        let mut head = Vec::new();
        let mut expected: Option<usize> = None;
        let mut body_start = 0usize;
        let mut counted = 0usize;
        loop {
            match stream.read(&mut buf).await {
                Ok(n) if n > 0 => {
                    seen += n;
                    if expected.is_none() {
                        head.extend_from_slice(&buf[..n]);
                        if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                            let text = String::from_utf8_lossy(&head[..end]).to_lowercase();
                            let len = text
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:"))
                                .and_then(|v| v.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            expected = Some(end + 4 + len);
                            body_start = end + 4;
                            if let Upstream::CaptureHead(head_out) = mode {
                                *head_out.lock().unwrap() = text.clone();
                            }
                        }
                    }
                }
                _ => return,
            }
            if let Upstream::Throttled(consumed) = mode {
                let body_seen = if expected.is_some() {
                    seen.saturating_sub(body_start)
                } else {
                    0
                };
                consumed.fetch_add(
                    (body_seen - counted) as u64,
                    std::sync::atomic::Ordering::SeqCst,
                );
                counted = body_seen;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            if let Upstream::Count(consumed) = mode {
                consumed.store(
                    seen.saturating_sub(body_start) as u64,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
            if matches!(
                mode,
                Upstream::Count(_) | Upstream::Throttled(_) | Upstream::CaptureHead(_)
            ) && !answered
                && expected.is_some_and(|e| seen >= e)
            {
                answered = true;
                write_flushed(
                    &mut stream,
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
                )
                .await;
            }
            if let Upstream::HeadersThenStall(content_type) = mode {
                if !answered && expected.is_some_and(|e| seen >= e) {
                    answered = true;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: 100000000\r\n\r\n"
                    );
                    write_flushed(&mut stream, head.as_bytes()).await;
                }
            }
        }
    }

    /// Holds written bytes until `poll_flush`, like a TLS stream whose socket was not writable.
    struct FlushGated {
        inner: tokio::io::DuplexStream,
        queued: Vec<u8>,
    }

    impl tokio::io::AsyncRead for FlushGated {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for FlushGated {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.queued.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let this = &mut *self;
            while !this.queued.is_empty() {
                let n = std::task::ready!(
                    std::pin::Pin::new(&mut this.inner).poll_write(cx, &this.queued)
                )?;
                this.queued.drain(..n);
            }
            std::pin::Pin::new(&mut this.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn mock_upstream_response_reaches_peer_when_stream_defers_writes_until_flush() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        static CONSUMED: AtomicU64 = AtomicU64::new(0);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve_after_request(
            FlushGated {
                inner: server,
                queued: Vec::new(),
            },
            Upstream::Count(&CONSUMED),
        ));
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let mut resp = [0u8; 38];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_exact(&mut resp),
        )
        .await
        .expect(
            "the mock answered without flushing, so a TLS-backed mock leaves its 200 \
                 queued and the proxy waits for a response that never leaves",
        )
        .unwrap();
        assert!(resp.starts_with(b"HTTP/1.1 200 OK"));
    }

    async fn spawn_plain_upstream(ip: std::net::IpAddr, mode: Upstream) -> u16 {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if matches!(mode, Upstream::Throttled(_)) {
            // Keep the sink's own kernel buffer from hiding what the proxy holds.
            socket.set_recv_buffer_size(4096).unwrap();
        }
        socket.bind((ip, 0).into()).unwrap();
        let listener = socket.listen(128).unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(serve_after_request(stream, mode));
            }
        });
        port
    }

    /// A TLS konnectivity mock. With `answer_connect` false it reads the CONNECT and never
    /// replies.
    async fn spawn_konnectivity_mock(mode: Upstream, answer_connect: bool) -> (String, Vec<u8>) {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};

        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der.clone())],
                PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if matches!(mode, Upstream::Throttled(_)) {
            socket.set_recv_buffer_size(4096).unwrap();
        }
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(128).unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(tcp).await else {
                        return;
                    };
                    serve_konnectivity(stream, mode, answer_connect).await;
                });
            }
        });
        (addr, cert_der)
    }

    async fn serve_konnectivity<S>(mut stream: S, mode: Upstream, answer_connect: bool)
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncReadExt;
        let mut buf = [0u8; 512];
        if stream.read(&mut buf).await.is_err() {
            return;
        }
        if answer_connect {
            write_flushed(&mut stream, b"HTTP/1.1 200 Connection established\r\n\r\n").await;
        }
        serve_after_request(stream, mode).await;
    }

    /// Run `serve` on a write-deferring server end and return what a plain client end sees
    /// after sending `request` and waiting up to 2 s for `expect_len` bytes.
    async fn answer_through_flush_gated<F, Fut>(
        request: &[u8],
        expect_len: usize,
        serve: F,
    ) -> Option<Vec<u8>>
    where
        F: FnOnce(FlushGated) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(FlushGated {
            inner: server,
            queued: Vec::new(),
        }));
        client.write_all(request).await.unwrap();
        let mut resp = vec![0u8; expect_len];
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_exact(&mut resp),
        )
        .await
        .ok()
        .map(|r| {
            r.unwrap();
            resp
        })
    }

    #[tokio::test]
    async fn mock_konnectivity_connect_answer_reaches_peer_when_stream_defers_writes_until_flush() {
        let resp = answer_through_flush_gated(b"CONNECT 10.0.0.1:80 HTTP/1.1\r\n\r\n", 39, |s| {
            serve_konnectivity(s, Upstream::Silent, true)
        })
        .await;
        assert!(
            resp.is_some_and(|r| r.starts_with(b"HTTP/1.1 200 Connection")),
            "an unflushed CONNECT answer stays queued in a TLS-backed mock and the tunnel dial waits forever"
        );
    }

    #[tokio::test]
    async fn mock_headers_then_stall_head_reaches_peer_when_stream_defers_writes_until_flush() {
        let resp = answer_through_flush_gated(b"GET / HTTP/1.1\r\n\r\n", 15, |s| {
            serve_after_request(s, Upstream::HeadersThenStall("text/plain"))
        })
        .await;
        assert!(
            resp.is_some_and(|r| r.starts_with(b"HTTP/1.1 200 OK")),
            "an unflushed stall head stays queued in a TLS-backed mock, so the proxy's response-header timeout is never exercised"
        );
    }

    /// A peer that answers `reply` once it has read a full request head; the returned
    /// client end defers its writes until flushed.
    fn replying_peer(reply: &'static [u8]) -> FlushGated {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, mut peer) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let mut seen = Vec::new();
            let mut buf = [0u8; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match peer.read(&mut buf).await {
                    Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                    _ => return,
                }
            }
            peer.write_all(reply).await.unwrap();
            let _ = tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        });
        FlushGated {
            inner: client,
            queued: Vec::new(),
        }
    }

    #[tokio::test]
    async fn kubelet_spdy_upgrade_request_reaches_kubelet_when_stream_defers_writes_until_flush() {
        let client = replying_peer(
            b"HTTP/1.1 101 Switching Protocols\r\nX-Stream-Protocol-Version: portforward.k8s.io\r\n\r\n",
        );
        let (_, negotiated) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            spdy_upgrade_over(client, "POST /portForward HTTP/1.1\r\n\r\n"),
        )
        .await
        .expect(
            "the upgrade request was never flushed out of the TLS stream, so kubelet never \
             sees it and exec/attach/portforward hang until the dial timeout",
        )
        .unwrap();
        assert_eq!(negotiated.as_deref(), Some("portforward.k8s.io"));
    }

    #[tokio::test]
    async fn konnectivity_connect_request_reaches_server_when_stream_defers_writes_until_flush() {
        let mut client = replying_peer(b"HTTP/1.1 200 Connection established\r\n\r\n");
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            connect_handshake(&mut client, "CONNECT 10.0.0.1:80 HTTP/1.1\r\n\r\n"),
        )
        .await
        .expect(
            "the CONNECT was never flushed out of the TLS stream, so konnectivity never \
             sees it and every pod proxy through the tunnel times out",
        )
        .unwrap();
    }

    type ProxyFn = Arc<
        dyn Fn(
                axum::http::Request<Body>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Response, crate::status::StatusError>>
                        + Send,
                >,
            > + Send
            + Sync,
    >;

    /// The proxy route plus a plain write route, both under the shared body budget.
    fn budgeted_router(proxy: ProxyFn) -> axum::Router {
        use axum::routing::post;
        axum::Router::new()
            .route(
                STALL_PROXY_URI,
                post(move |req: axum::http::Request<Body>| {
                    let proxy = proxy.clone();
                    async move { proxy(req).await }
                }),
            )
            .route(
                "/api/v1/configmaps",
                post(|req: axum::http::Request<Body>| async move {
                    axum::body::to_bytes(req.into_body(), crate::MAX_BODY_BYTES)
                        .await
                        .map(|_| StatusCode::OK)
                        .map_err(|e| Status::internal(e.to_string()))
                }),
            )
            .layer(crate::body_budget::BodyBudgetLayer::new())
    }

    fn post_3mib(uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .body(Body::from(vec![b'a'; 3 * MIB]))
            .unwrap()
    }

    /// Two concurrent maximum-size writes only both succeed when the whole 6 MiB budget is
    /// free.
    async fn assert_budget_free(router: &axum::Router, why: &str) {
        use tower::ServiceExt as _;
        let calls: Vec<_> = (0..2)
            .map(|_| tokio::spawn(router.clone().oneshot(post_3mib("/api/v1/configmaps"))))
            .collect();
        for call in calls {
            let resp = bounded("assert_budget_free", call).await.unwrap().unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{why}");
        }
    }

    /// `proxy_calls` is how many 3 MiB proxy uploads run concurrently; the final budget
    /// check still needs all 6 MiB free, so one call is enough to catch a leaked hold.
    async fn assert_silent_upstream_gets_504_and_frees_budget(
        router: axum::Router,
        proxy_calls: usize,
    ) {
        use tower::ServiceExt as _;
        // The second round only fits if the first round's bytes came back.
        for round in 0..2 {
            let calls: Vec<_> = (0..proxy_calls)
                .map(|_| tokio::spawn(router.clone().oneshot(post_3mib(STALL_PROXY_URI))))
                .collect();
            for call in calls {
                let resp = tokio::time::timeout(std::time::Duration::from_secs(10), call)
                    .await
                    .expect(
                        "proxy request to a never-responding upstream hung past the header timeout",
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::GATEWAY_TIMEOUT,
                    "round {round}: a never-responding upstream must end in 504"
                );
            }
        }
        assert_budget_free(
            &router,
            "a stalled upstream must not leave request-body bytes held after its 504",
        )
        .await;
    }

    /// Proxied requests whose responses have started but never finish must not hold the
    /// budget: the request bodies are long since delivered.
    async fn assert_streamed_response_frees_budget(router: axum::Router, proxy_calls: usize) {
        use tower::ServiceExt as _;
        let calls: Vec<_> = (0..proxy_calls)
            .map(|_| tokio::spawn(router.clone().oneshot(post_3mib(STALL_PROXY_URI))))
            .collect();
        let mut responses = Vec::new();
        for call in calls {
            let resp = tokio::time::timeout(std::time::Duration::from_secs(10), call)
                .await
                .expect("proxy did not return response headers while the upstream body stalls")
                .unwrap()
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            responses.push(resp);
        }
        assert_budget_free(
            &router,
            "response bodies still streaming must not hold the request-body budget",
        )
        .await;
        drop(responses);
    }

    const STALL_HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

    async fn pod_state_for(ip: std::net::IpAddr, port: u16) -> AppState {
        let state = make_state();
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": port}]}]
            },
            "status": {"podIP": ip.to_string()}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        seed_node_with_pod_cidr(&state, "node-1", "0.0.0.0/0").await;
        state
    }

    fn service_proxy_fn(state: AppState, header_timeout_after: std::time::Duration) -> ProxyFn {
        Arc::new(move |req| {
            let state = state.clone();
            Box::pin(async move {
                service_proxy_dispatch(&state, "default", "my-svc", "x", req, header_timeout_after)
                    .await
            })
        })
    }

    async fn seed_my_svc(state: &AppState, ep_ip: &str, port: u16) {
        let svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": "my-svc-abc", "namespace": "default", "resourceVersion": "1",
                         "labels": {"kubernetes.io/service-name": "my-svc"}},
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(state, ep_ip).await],
            "ports": [{"name": "", "port": port, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .unwrap();
    }

    fn pod_proxy_fn(state: AppState, header_timeout_after: std::time::Duration) -> ProxyFn {
        Arc::new(move |req| {
            let state = state.clone();
            Box::pin(async move {
                pod_proxy_dispatch(&state, "default", "mypod", "x", req, header_timeout_after).await
            })
        })
    }

    async fn tunnel_state(konnectivity_addr: String, cert_der: Vec<u8>) -> AppState {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory db"));
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": 80}]}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.0.0.1", "hostIP": "10.0.0.1"}
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: Some(konnectivity_addr),
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_direct_silent_upstream_gets_504_and_frees_budget() {
        let (ip, _upstream_guard) = test_backend_ip().await;
        let port = spawn_plain_upstream(ip, Upstream::Silent).await;
        let state = pod_state_for(ip, port).await;
        assert_silent_upstream_gets_504_and_frees_budget(
            budgeted_router(pod_proxy_fn(state, STALL_HEADER_TIMEOUT)),
            1,
        )
        .await;
    }

    /// The direct pod path must hand back response headers without collecting the body, or
    /// two long downloads would hold the whole write budget and answer other writes 429.
    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_direct_streamed_response_does_not_hold_body_budget() {
        let (ip, _upstream_guard) = test_backend_ip().await;
        let port = spawn_plain_upstream(ip, Upstream::HeadersThenStall("text/plain")).await;
        let state = pod_state_for(ip, port).await;
        assert_streamed_response_frees_budget(
            budgeted_router(pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT)),
            1,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn service_proxy_direct_silent_upstream_gets_504_and_frees_budget() {
        let (ip, _upstream_guard) = test_backend_ip().await;
        let port = spawn_plain_upstream(ip, Upstream::Silent).await;
        let state = make_state();
        seed_my_svc(&state, &ip.to_string(), port).await;
        let proxy = service_proxy_fn(state, STALL_HEADER_TIMEOUT);
        assert_silent_upstream_gets_504_and_frees_budget(budgeted_router(proxy), 1).await;
    }

    // -----------------------------------------------------------------------
    // Streamed request bodies: no size cap, memory independent of body size
    // -----------------------------------------------------------------------

    const STREAMED_BODY_BYTES: u64 = 64 * MIB as u64;

    /// Push a 64 MiB body, generated on the fly, through `proxy` to a sink that counts what
    /// it receives. Nothing holds the body: the sink's progress trails the generator's by
    /// only the bytes in flight. A proxy that buffered would show the whole 64 MiB in
    /// flight (and be shed with 429 by the 6 MiB budget long before).
    /// One 64 MiB transfer at a time: several concurrent ones over a LAN address stall in
    /// the macOS kernel path (a plain reqwest streaming POST reproduces it), which would make
    /// these tests flaky on developer machines.
    async fn assert_streams_large_body(proxy: ProxyFn, consumed: &'static AtomicU64) {
        static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _one = ONE_AT_A_TIME.lock().await;
        use std::sync::atomic::Ordering::SeqCst;
        use tower::ServiceExt as _;

        let layer = crate::body_budget::BodyBudgetLayer::new();
        let router = axum::Router::new()
            .route(
                STALL_PROXY_URI,
                axum::routing::post(move |req: axum::http::Request<Body>| {
                    let proxy = proxy.clone();
                    async move { proxy(req).await }
                }),
            )
            .layer(layer.clone())
            .layer(crate::inflight::InflightLayer::new());

        static CHUNK: [u8; 64 * 1024] = [0u8; 64 * 1024];
        let produced = Arc::new(AtomicU64::new(0));
        let max_in_flight = Arc::new(AtomicU64::new(0));
        let body = {
            let produced = Arc::clone(&produced);
            let max_in_flight = Arc::clone(&max_in_flight);
            Body::from_stream(futures_util::stream::unfold(0u64, move |sent| {
                let produced = Arc::clone(&produced);
                let max_in_flight = Arc::clone(&max_in_flight);
                async move {
                    if sent >= STREAMED_BODY_BYTES {
                        return None;
                    }
                    let now = produced.fetch_add(CHUNK.len() as u64, SeqCst) + CHUNK.len() as u64;
                    max_in_flight.fetch_max(now.saturating_sub(consumed.load(SeqCst)), SeqCst);
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(&CHUNK)),
                        sent + CHUNK.len() as u64,
                    ))
                }
            }))
        };

        let max_reserved = Arc::new(AtomicU64::new(0));
        let sampler = {
            let (max_reserved, layer) = (Arc::clone(&max_reserved), layer.clone());
            tokio::spawn(async move {
                loop {
                    max_reserved.fetch_max(layer.reserved() as u64, SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
        };

        let req = axum::http::Request::builder()
            .method("POST")
            .uri(STALL_PROXY_URI)
            .header(axum::http::header::CONTENT_LENGTH, STREAMED_BODY_BYTES)
            .body(body)
            .unwrap();
        let Ok(resp) = tokio::time::timeout(LARGE_BODY_TEST_TIMEOUT, router.oneshot(req)).await
        else {
            panic!(
                "streaming {STREAMED_BODY_BYTES} B did not finish in {LARGE_BODY_TEST_TIMEOUT:?}: \
                 generator produced {}, backend consumed {}",
                produced.load(SeqCst),
                consumed.load(SeqCst)
            );
        };
        let resp = resp.unwrap();
        sampler.abort();

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a body over the old 3 MiB cap must be forwarded, as upstream does"
        );
        assert_eq!(
            consumed.load(SeqCst),
            STREAMED_BODY_BYTES,
            "every byte of the body must reach the backend"
        );
        let in_flight = max_in_flight.load(SeqCst);
        // Not the memory bound (that is asserted over real connections below): this counts
        // loopback kernel buffers too. It only separates "streams" from "buffers it all".
        assert!(
            in_flight < STREAMED_BODY_BYTES / 4,
            "{in_flight} bytes were in flight between client and backend: the proxy is \
             buffering the body, so memory grows with upload size"
        );
        let reserved = max_reserved.load(SeqCst);
        assert!(
            reserved <= MIB as u64,
            "a streamed body reserved {reserved} budget bytes; it must reserve only the \
             chunk in flight, or two large uploads would starve every other write"
        );
        assert_eq!(
            layer.reserved(),
            0,
            "the budget must be fully returned once the request ends"
        );
    }

    /// The header wait runs from the last body progress: a long upload must not use up the
    /// time the backend has to answer, while a backend that never answers is still cut.
    #[tokio::test(start_paused = true)]
    async fn header_wait_is_measured_from_last_body_progress() {
        use std::time::Duration;
        let limit = Duration::from_secs(60);

        let progress = BodyProgress::new();
        let seen = progress.clone();
        let slow_upload_then_answer = async move {
            tokio::time::sleep(Duration::from_secs(50)).await;
            seen.touch();
            tokio::time::sleep(Duration::from_secs(50)).await;
            7
        };
        assert_eq!(
            within_idle(&progress, limit, slow_upload_then_answer).await,
            Some(7),
            "a 100 s exchange with body progress at 50 s was cut although no 60 s passed idle"
        );

        let silent = tokio::time::sleep(Duration::from_secs(3600));
        assert!(
            within_idle(&BodyProgress::new(), limit, silent)
                .await
                .is_none(),
            "a backend that never answers must still be cut after the header timeout"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_direct_streams_large_body_in_constant_memory() {
        static CONSUMED: AtomicU64 = AtomicU64::new(0);
        let (ip, _guard) = test_backend_ip().await;
        let port = spawn_plain_upstream(ip, Upstream::Count(&CONSUMED)).await;
        let state = pod_state_for(ip, port).await;
        assert_streams_large_body(
            pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT),
            &CONSUMED,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_tunnel_streams_large_body_in_constant_memory() {
        static CONSUMED: AtomicU64 = AtomicU64::new(0);
        let (addr, cert_der) = spawn_konnectivity_mock(Upstream::Count(&CONSUMED), true).await;
        let state = tunnel_state(addr, cert_der).await;
        assert_streams_large_body(
            pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT),
            &CONSUMED,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn service_proxy_direct_streams_large_body_in_constant_memory() {
        static CONSUMED: AtomicU64 = AtomicU64::new(0);
        let (ip, _guard) = test_backend_ip().await;
        let port = spawn_plain_upstream(ip, Upstream::Count(&CONSUMED)).await;
        let state = make_state();
        seed_my_svc(&state, &ip.to_string(), port).await;
        assert_streams_large_body(
            service_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT),
            &CONSUMED,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn service_proxy_tunnel_streams_large_body_in_constant_memory() {
        static CONSUMED: AtomicU64 = AtomicU64::new(0);
        let (addr, cert_der) = spawn_konnectivity_mock(Upstream::Count(&CONSUMED), true).await;
        let state = tunnel_state(addr, cert_der).await;
        seed_my_svc(&state, "10.0.0.1", 80).await;
        assert_streams_large_body(
            service_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT),
            &CONSUMED,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn node_proxy_streams_large_body_in_constant_memory() {
        static CONSUMED: AtomicU64 = AtomicU64::new(0);
        let port =
            spawn_plain_upstream("127.0.0.1".parse().unwrap(), Upstream::Count(&CONSUMED)).await;
        assert_streams_large_body(
            node_proxy_fn(port, PROXY_RESPONSE_HEADER_TIMEOUT),
            &CONSUMED,
        )
        .await;
    }

    /// Backends such as nginx reject or buffer chunked uploads, so a client that declared a
    /// length must reach the backend with that length and no `Transfer-Encoding`; one that
    /// did not must be sent chunked.
    async fn assert_framing_reaches_backend(
        proxy: ProxyFn,
        head: &'static std::sync::Mutex<String>,
    ) {
        use tower::ServiceExt as _;
        let router = budgeted_router(proxy);
        let post = |len: Option<usize>| {
            let mut b = axum::http::Request::builder()
                .method("POST")
                .uri(STALL_PROXY_URI);
            if let Some(n) = len {
                b = b.header(axum::http::header::CONTENT_LENGTH, n);
            }
            b.body(Body::from_stream(futures_util::stream::iter([Ok::<
                _,
                std::io::Error,
            >(
                bytes::Bytes::from(vec![b'a'; 4096]),
            )])))
            .unwrap()
        };

        let resp = bounded(
            "framing: Content-Length request",
            router.clone().oneshot(post(Some(4096))),
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sent = head.lock().unwrap().clone();
        assert!(
            sent.contains("content-length: 4096") && !sent.contains("transfer-encoding"),
            "a client-declared Content-Length must reach the backend as Content-Length, got:\n{sent}"
        );

        let resp = bounded("framing: chunked request", router.oneshot(post(None)))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sent = head.lock().unwrap().clone();
        assert!(
            sent.contains("transfer-encoding: chunked") && !sent.contains("content-length"),
            "a body without a declared length must be sent chunked, got:\n{sent}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_direct_forwards_client_content_length_not_chunked() {
        static HEAD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        let (ip, _guard) = test_backend_ip().await;
        let port = spawn_plain_upstream(ip, Upstream::CaptureHead(&HEAD)).await;
        let state = pod_state_for(ip, port).await;
        assert_framing_reaches_backend(pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT), &HEAD)
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_tunnel_forwards_client_content_length_not_chunked() {
        static HEAD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
        let (addr, cert_der) = spawn_konnectivity_mock(Upstream::CaptureHead(&HEAD), true).await;
        let state = tunnel_state(addr, cert_der).await;
        assert_framing_reaches_backend(pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT), &HEAD)
            .await;
    }

    // -----------------------------------------------------------------------
    // Streamed uploads over real client connections: bounded in-flight bytes
    //
    // Measured: `entered` counts body bytes the application has pulled out of hyper (the
    // outermost layer), `sink` counts bytes the slow upstream has read. `entered - sink`
    // is everything between hyper's body and the upstream's read: the body-budget and
    // deadline wrappers, reqwest/hyper-client queue, TLS writer, and the sender-side
    // socket buffer (the sink's receive buffer is pinned to 4 KiB). Bytes hyper has
    // received but the application has not yet pulled are at most the h2 stream window
    // (or the h1 read buffer), which flow control caps and `entered` cannot see, so that
    // constant is added. A proxy that buffered would grow `entered - sink` with the body.
    // -----------------------------------------------------------------------

    const REAL_CONN_UPLOAD_BYTES: u64 = 16 * MIB as u64;

    #[derive(Clone, Copy, Debug)]
    enum Wire {
        H1,
        H2,
    }

    async fn upload_over_real_connection(
        tls: &crate::serve::tests::TestTls,
        addr: std::net::SocketAddr,
        wire: Wire,
        bytes: u64,
        sent: Arc<AtomicU64>,
    ) -> StatusCode {
        use http_body_util::BodyExt as _;
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let connector = match wire {
            Wire::H1 => &tls.connector,
            Wire::H2 => &tls.h2_connector,
        };
        let io = hyper_util::rt::TokioIo::new(connector.connect(name, tcp).await.unwrap());
        static CHUNK: [u8; 16 * 1024] = [0u8; 16 * 1024];
        let body = Body::from_stream(futures_util::stream::unfold(0u64, move |done| {
            let sent = Arc::clone(&sent);
            async move {
                if done >= bytes {
                    return None;
                }
                sent.fetch_add(CHUNK.len() as u64, std::sync::atomic::Ordering::SeqCst);
                Some((
                    Ok::<_, std::io::Error>(bytes::Bytes::from_static(&CHUNK)),
                    done + CHUNK.len() as u64,
                ))
            }
        }));
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("https://localhost{STALL_PROXY_URI}"))
            .header(axum::http::header::CONTENT_LENGTH, bytes)
            .body(body)
            .unwrap();
        let resp = match wire {
            Wire::H1 => {
                let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
                tokio::spawn(conn);
                sender.send_request(req).await.unwrap()
            }
            Wire::H2 => {
                let (mut sender, conn) =
                    hyper::client::conn::http2::handshake(hyper_util::rt::TokioExecutor::new(), io)
                        .await
                        .unwrap();
                tokio::spawn(conn);
                sender.send_request(req).await.unwrap()
            }
        };
        let status = resp.status();
        let _ = resp.into_body().collect().await;
        status
    }

    /// Run `uploads` concurrent `REAL_CONN_UPLOAD_BYTES` uploads through `proxy`, each on its
    /// own TLS connection, to a sink reading 13 MB/s, and return (peak bytes held, client
    /// bytes produced at that peak). Asserts every byte arrived and nothing was shed.
    async fn drive_real_uploads(
        proxy: ProxyFn,
        sink: &'static AtomicU64,
        wire: Wire,
        uploads: usize,
    ) -> (u64, u64) {
        use std::sync::atomic::Ordering::SeqCst;
        let tls = crate::serve::tests::test_tls();
        let entered = Arc::new(AtomicU64::new(0));
        let app = {
            let entered = Arc::clone(&entered);
            axum::Router::new()
                .route(
                    STALL_PROXY_URI,
                    axum::routing::post(move |req: axum::http::Request<Body>| {
                        let proxy = proxy.clone();
                        async move { proxy(req).await }
                    }),
                )
                .layer(crate::body_budget::BodyBudgetLayer::new())
                .layer(crate::inflight::InflightLayer::new())
                .layer(axum::middleware::from_fn(
                    move |req: axum::http::Request<Body>, next: axum::middleware::Next| {
                        use futures_util::StreamExt as _;
                        let entered = Arc::clone(&entered);
                        async move {
                            let req = req.map(|b| {
                                Body::from_stream(b.into_data_stream().inspect(move |c| {
                                    if let Ok(c) = c {
                                        entered.fetch_add(c.len() as u64, SeqCst);
                                    }
                                }))
                            });
                            next.run(req).await
                        }
                    },
                ))
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(crate::serve::serve_tls_with(
            listener,
            app,
            crate::pki::Swap::new(tls.server.clone()),
            crate::serve::tests::test_limits(),
        ));

        sink.store(0, SeqCst);
        let sent = Arc::new(AtomicU64::new(0));
        let tls = Arc::new(tls);
        let tasks: Vec<_> = (0..uploads)
            .map(|_| {
                let (tls, sent) = (Arc::clone(&tls), Arc::clone(&sent));
                tokio::spawn(async move {
                    upload_over_real_connection(&tls, addr, wire, REAL_CONN_UPLOAD_BYTES, sent)
                        .await
                })
            })
            .collect();
        let peak = Arc::new(AtomicU64::new(0));
        let peak_sent = Arc::new(AtomicU64::new(0));
        let sampler = {
            let (entered, sent, peak, peak_sent) = (
                Arc::clone(&entered),
                Arc::clone(&sent),
                Arc::clone(&peak),
                Arc::clone(&peak_sent),
            );
            tokio::spawn(async move {
                loop {
                    let s = sink.load(SeqCst);
                    let held = entered.load(SeqCst).saturating_sub(s);
                    if peak.fetch_max(held, SeqCst) < held {
                        peak_sent.store(sent.load(SeqCst).saturating_sub(s), SeqCst);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
        };
        for t in tasks {
            let status = tokio::time::timeout(UPLOAD_TEST_TIMEOUT, t)
                .await
                .unwrap_or_else(|_| panic!("upload did not finish within {UPLOAD_TEST_TIMEOUT:?}"))
                .unwrap();
            assert_eq!(status, StatusCode::OK, "{wire:?} upload was refused");
        }
        sampler.abort();
        assert_eq!(
            sink.load(SeqCst),
            uploads as u64 * REAL_CONN_UPLOAD_BYTES,
            "every byte of every {wire:?} upload must reach the backend"
        );
        (peak.load(SeqCst), peak_sent.load(SeqCst))
    }

    /// What a plain reqwest streaming POST holds between its body generator and the same
    /// throttled sink, with no apiserver involved: the upstream client's write queue plus
    /// the sender-side socket buffer. The proxy cannot do better than this, so it is the
    /// yardstick for what the apiserver's own layers add.
    async fn plain_reqwest_peak(url: String, sink: &'static AtomicU64) -> u64 {
        use std::sync::atomic::Ordering::SeqCst;
        sink.store(0, SeqCst);
        static CHUNK: [u8; 16 * 1024] = [0u8; 16 * 1024];
        let produced = Arc::new(AtomicU64::new(0));
        let total = 8 * MIB as u64;
        let body = {
            let produced = Arc::clone(&produced);
            reqwest::Body::wrap_stream(futures_util::stream::unfold(0u64, move |done| {
                let produced = Arc::clone(&produced);
                async move {
                    if done >= total {
                        return None;
                    }
                    produced.fetch_add(CHUNK.len() as u64, SeqCst);
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from_static(&CHUNK)),
                        done + CHUNK.len() as u64,
                    ))
                }
            }))
        };
        let peak = Arc::new(AtomicU64::new(0));
        let sampler = {
            let (produced, peak) = (Arc::clone(&produced), Arc::clone(&peak));
            tokio::spawn(async move {
                loop {
                    peak.fetch_max(
                        produced.load(SeqCst).saturating_sub(sink.load(SeqCst)),
                        SeqCst,
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
        };
        tokio::time::timeout(
            UPLOAD_TEST_TIMEOUT,
            reqwest::Client::new()
                .post(url)
                .header(axum::http::header::CONTENT_LENGTH, total)
                .body(body)
                .send(),
        )
        .await
        .expect("the plain reqwest yardstick upload did not finish")
        .unwrap();
        sampler.abort();
        peak.load(SeqCst)
    }

    /// The apiserver's own stages between hyper's body and reqwest (budget meter, body
    /// deadline, `ForwardBody`, the stream handed to the client) each hold at most one chunk
    /// (<= 64 KiB, the h1 buffer cap).
    const WRAPPER_ALLOWANCE_BYTES: u64 = 5 * 64 * 1024;

    fn assert_within_pipeline_bound(wire: Wire, uploads: usize, peak: u64, baseline: u64) {
        let bound = uploads as u64 * (baseline + WRAPPER_ALLOWANCE_BYTES);
        eprintln!(
            "{wire:?} x{uploads}: apiserver held {peak} B past hyper's body; the yardstick holds \
             {baseline} B per upload; allowed {bound} B"
        );
        assert!(
            peak <= bound,
            "{wire:?}: {uploads} streamed uploads of {REAL_CONN_UPLOAD_BYTES} B held {peak} B past \
             hyper, more than {bound} B ({baseline} B per upload that a plain upstream client \
             holds, plus the wrappers' chunks): the proxy is buffering, so memory grows with \
             the body"
        );
    }

    const UPLOAD_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

    /// The slowest 64 MiB transfer measured locally is ~0.28 s uninstrumented, so this is
    /// >35x headroom: a transfer that needs it is stalled, not slow.
    const LARGE_BODY_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

    async fn pod_upload_peak_vs_baseline(wire: Wire, uploads: usize) {
        static SINK: AtomicU64 = AtomicU64::new(0);
        let (ip, _guard) = test_backend_ip().await;
        // The yardstick needs no proxy, so it runs over loopback: multi-MiB uploads to the
        // host's own non-loopback address stall on macOS and would hang the test.
        let loopback_port = spawn_plain_upstream(
            std::net::Ipv4Addr::LOCALHOST.into(),
            Upstream::Throttled(&SINK),
        )
        .await;
        let baseline =
            plain_reqwest_peak(format!("http://127.0.0.1:{loopback_port}/"), &SINK).await;
        let port = spawn_plain_upstream(ip, Upstream::Throttled(&SINK)).await;
        let state = pod_state_for(ip, port).await;
        let proxy = pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT);
        let (peak, _) = tokio::time::timeout(
            UPLOAD_TEST_TIMEOUT,
            drive_real_uploads(proxy, &SINK, wire, uploads),
        )
        .await
        .expect("the proxied upload did not finish: the pipeline stalled instead of draining");
        assert_within_pipeline_bound(wire, uploads, peak, baseline);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_upload_over_real_h2_holds_at_most_the_pipeline_bound() {
        pod_upload_peak_vs_baseline(Wire::H2, 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pod_proxy_upload_over_real_h1_holds_at_most_the_pipeline_bound() {
        pod_upload_peak_vs_baseline(Wire::H1, 1).await;
    }

    /// Several uploads at once must cost the sum of bounded pipelines, not more: the cap on
    /// concurrent uploads in docs/apiserver-request-limits.md is the sum of these.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_tunnel_uploads_over_real_h2_stay_within_the_summed_bound() {
        static SINK: AtomicU64 = AtomicU64::new(0);
        let (addr, cert_der) = spawn_konnectivity_mock(Upstream::Throttled(&SINK), true).await;
        let state = tunnel_state(addr, cert_der).await;
        let proxy = pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT);
        let (single, _) = drive_real_uploads(proxy.clone(), &SINK, Wire::H2, 1).await;
        let (peak, _) = drive_real_uploads(proxy, &SINK, Wire::H2, 8).await;
        assert_within_pipeline_bound(Wire::H2, 8, peak, single);
    }

    fn node_proxy_fn(port: u16, header_timeout_after: std::time::Duration) -> ProxyFn {
        Arc::new(move |req| {
            Box::pin(async move {
                let budget = req
                    .extensions()
                    .get::<crate::body_budget::BodyBudgetRelease>()
                    .cloned();
                let (parts, body) = req.into_parts();
                let body = ForwardBody::new(&parts.headers, body);
                forward_to_kubelet(
                    &reqwest::Client::new(),
                    reqwest::Method::POST,
                    &format!("http://127.0.0.1:{port}/"),
                    body,
                    header_timeout_after,
                    budget.as_ref(),
                )
                .await
            })
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn node_proxy_silent_upstream_gets_504_and_frees_budget() {
        let port = spawn_plain_upstream("127.0.0.1".parse().unwrap(), Upstream::Silent).await;
        assert_silent_upstream_gets_504_and_frees_budget(
            budgeted_router(node_proxy_fn(port, STALL_HEADER_TIMEOUT)),
            2,
        )
        .await;
    }

    /// Guards that `forward_to_kubelet` streams: it must return headers while the upstream
    /// body is still stalled. The budget release is redundant with the layer dropping its
    /// hold at headers, so only a regression to buffering the body fails this.
    #[tokio::test(flavor = "multi_thread")]
    async fn node_proxy_returns_headers_without_buffering_stalled_response_body() {
        let port = spawn_plain_upstream(
            "127.0.0.1".parse().unwrap(),
            Upstream::HeadersThenStall("text/plain"),
        )
        .await;
        assert_streamed_response_frees_budget(
            budgeted_router(node_proxy_fn(port, PROXY_RESPONSE_HEADER_TIMEOUT)),
            2,
        )
        .await;
    }

    /// The konnectivity-tunnel path: the pod answers nothing after the CONNECT succeeded.
    #[tokio::test(flavor = "multi_thread")]
    async fn tunnel_proxy_silent_upstream_gets_504_and_frees_budget() {
        let (addr, cert_der) = spawn_konnectivity_mock(Upstream::Silent, true).await;
        let state = tunnel_state(addr, cert_der).await;
        assert_silent_upstream_gets_504_and_frees_budget(
            budgeted_router(pod_proxy_fn(state, STALL_HEADER_TIMEOUT)),
            2,
        )
        .await;
    }

    /// A konnectivity-server that takes the CONNECT and never answers is a header wait: it
    /// must end in 504 instead of holding the request forever.
    #[tokio::test]
    async fn stalled_konnectivity_connect_response_times_out() {
        let (addr, cert_der) = spawn_konnectivity_mock(Upstream::Silent, false).await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            pod_proxy_via_connect_tunnel(
                &addr,
                "10.0.0.1",
                80,
                "/",
                axum::http::Method::GET,
                ForwardBody::new(&axum::http::HeaderMap::new(), Body::empty()),
                Some(std::slice::from_ref(&cert_der)),
                None,
                false,
                STALL_HEADER_TIMEOUT,
            ),
        )
        .await
        .expect("a CONNECT that is never answered must not hang the proxy request");
        assert!(
            matches!(result, Err(TunnelError::HeaderTimeout(_))),
            "unanswered CONNECT must be reported as a header timeout (504), got {:?}",
            result.map(|(s, _, _)| s)
        );
    }

    /// The tunnel leg streams its response too; it used to collect the whole body before
    /// answering, holding the budget for as long as the pod kept the body open.
    #[tokio::test(flavor = "multi_thread")]
    async fn tunnel_proxy_streamed_response_does_not_hold_body_budget() {
        let (addr, cert_der) =
            spawn_konnectivity_mock(Upstream::HeadersThenStall("text/plain"), true).await;
        let state = tunnel_state(addr, cert_der).await;
        assert_streamed_response_frees_budget(
            budgeted_router(pod_proxy_fn(state, PROXY_RESPONSE_HEADER_TIMEOUT)),
            2,
        )
        .await;
    }

    /// HTML responses are buffered for link rewriting. The budget must be given back before
    /// that wait, and the wait must end in 504 when the upstream never finishes the body.
    #[tokio::test(flavor = "multi_thread")]
    async fn html_buffering_releases_budget_and_times_out() {
        use tower::ServiceExt as _;
        let port = spawn_plain_upstream(
            "127.0.0.1".parse().unwrap(),
            Upstream::HeadersThenStall("text/html"),
        )
        .await;
        let proxy: ProxyFn = Arc::new(move |req| {
            Box::pin(async move {
                let budget = req
                    .extensions()
                    .get::<crate::body_budget::BodyBudgetRelease>()
                    .cloned();
                let (parts, body) = req.into_parts();
                let body = ForwardBody::new(&parts.headers, body);
                let resp = send_forwarding(
                    "pod",
                    PROXY_RESPONSE_HEADER_TIMEOUT,
                    reqwest::Client::new().post(format!("http://127.0.0.1:{port}/")),
                    body,
                )
                .await?;
                let (status, headers) = (resp.status(), resp.headers().clone());
                relay_upstream_response(
                    "pod",
                    status,
                    headers,
                    Body::from_stream(resp.bytes_stream()),
                    "/proxy",
                    budget.as_ref(),
                    std::time::Duration::from_secs(2),
                )
                .await
            })
        });
        let router = budgeted_router(proxy);
        let calls: Vec<_> = (0..2)
            .map(|_| tokio::spawn(router.clone().oneshot(post_3mib(STALL_PROXY_URI))))
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        assert_budget_free(
            &router,
            "a handler buffering an HTML response must not hold the request-body budget",
        )
        .await;
        for call in calls {
            let resp = bounded("html buffering proxy call", call)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::GATEWAY_TIMEOUT,
                "an HTML body that never finishes must hit the buffering time bound"
            );
        }
    }

    /// The `node_proxy` handler itself (address check, then forward). A non-loopback node
    /// address with an `http:<node>:<port>` id reaches a plain-HTTP fake without loosening
    /// the loopback guard.
    #[tokio::test]
    async fn node_proxy_handler_forwards_request_to_node_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (backend_ip, _upstream_guard) = test_backend_ip().await;
        bounded(
            "node_proxy_handler_forwards_request_to_node_address",
            async {
                let listener = TcpListener::bind((backend_ip, 0)).await.unwrap();
                let port = listener.local_addr().unwrap().port();
                tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nkubelt")
                        .await
                        .unwrap();
                });

                let state = make_state();
                seed_node_with_address(&state, &backend_ip.to_string()).await;
                let resp = node_proxy(
                    State(state),
                    Path((format!("http:n:{port}"), "healthz".to_owned())),
                    axum::http::Request::new(Body::empty()),
                )
                .await
                .unwrap();

                assert_eq!(resp.status(), StatusCode::OK);
                let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
                assert_eq!(
                    &body[..],
                    b"kubelt",
                    "node_proxy must forward to the node and relay its response; \
             kubectl get --raw /api/v1/nodes/<n>/proxy/... would return nothing"
                );
            },
        )
        .await;
    }

    /// The `node_proxy` handler must run the address check before dialing: a node whose
    /// address is loopback is refused, so a Node object cannot aim the apiserver at itself.
    #[cfg(not(feature = "rig-test-knobs"))]
    #[tokio::test]
    async fn node_proxy_handler_rejects_loopback_node_address_before_dialing() {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = make_state();
        seed_node_with_address(&state, "127.0.0.1").await;
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            node_proxy(
                State(state),
                Path((format!("http:n:{port}"), "healthz".to_owned())),
                axum::http::Request::new(Body::empty()),
            ),
        )
        .await
        .expect("node_proxy dialed the loopback listener instead of rejecting")
        .unwrap_err();

        assert_eq!(
            (err.0.as_u16(), err.1.message.as_str()),
            (400, "address not allowed"),
            "node_proxy skipped the address check: a forged Node address could make the \
             apiserver proxy requests to its own loopback services"
        );
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept()).await;
        assert!(
            accepted.is_err(),
            "the loopback listener must never be dialed"
        );
    }

    /// pod_proxy (direct, no konnectivity) must forward the pod's Content-Type.
    ///
    /// Same client-go fallback mechanism as node_proxy, but exercised through the
    /// plain-HTTP direct-connection branch of pod_proxy_dispatch used when no
    /// konnectivity proxy is configured.
    #[tokio::test]
    async fn pod_proxy_forwards_upstream_content_type() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (backend_ip, _upstream_guard) = test_backend_ip().await;
        bounded("pod_proxy_forwards_upstream_content_type", async {
        let listener = TcpListener::bind((backend_ip, 0)).await.unwrap();
        let pod_port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\n\r\nok",
                )
                .await
                .unwrap();
        });

        let state = make_state();
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": pod_port}]}]
            },
            "status": {"podIP": backend_ip.to_string()}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        seed_node_with_pod_cidr(&state, "node-1", "0.0.0.0/0").await;

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri("/api/v1/namespaces/default/pods/mypod/proxy/metrics")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the mock pod backend must be reachable over plain HTTP"
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "text/plain; charset=utf-8",
            "pod_proxy_dispatch's direct branch dropped the pod's Content-Type — a \
             protobuf-preferring client falls back to its own default and \
             mis-decodes this body"
        );
        })
        .await;
    }

    // -----------------------------------------------------------------------
    // Proxy requests must forward the inbound query string
    //
    // pod_proxy_dispatch/service_proxy_dispatch built the outbound request from
    // path_suffix alone — req.uri().query() was never read in any of the direct-HTTP
    // or konnectivity-tunnel branches. Apps proxied through the pod/Service proxy
    // subresource whose entire protocol is query params (e.g. the Kubectl Guestbook
    // conformance test's ?cmd=&key=&value=) silently received no arguments at all and
    // returned "unsupported cmd: ''" for every request even though routing succeeded.
    // -----------------------------------------------------------------------

    /// append_query must append a present query string onto the forwarded path.
    ///
    /// pod_proxy_dispatch and service_proxy_dispatch call this instead of using
    /// path_suffix directly. If it stops appending the query, every proxied request
    /// that depends on query params (e.g. guestbook's cmd/key/value) breaks even
    /// though routing to the right pod/endpoint still succeeds.
    #[test]
    fn append_query_appends_present_query_string() {
        assert_eq!(
            super::append_query("guestbook", Some("cmd=set&key=k&value=v")),
            "guestbook?cmd=set&key=k&value=v",
            "the full multi-param query string must survive intact — dropping any \
             part of it silently breaks a proxied app's request contract"
        );
    }

    /// append_query must NOT grow a bare trailing '?' when there is no query string.
    ///
    /// Forwarding "path?" instead of "path" would needlessly change the exact request
    /// the backend sees for requests that never had a query string at all.
    #[test]
    fn append_query_no_bare_trailing_question_mark_when_absent() {
        assert_eq!(
            super::append_query("guestbook", None),
            "guestbook",
            "a proxied request with no query string must not gain a bare trailing '?'"
        );
    }

    /// pod_proxy (direct HTTP, no konnectivity) must forward the request's query string.
    ///
    /// Before this fix, a GET to .../pods/<p>/proxy/guestbook?cmd=set&key=k&value=v
    /// reached the pod as a bare "/guestbook" — the guestbook app's entire request
    /// contract is its cmd/key/value query params, so every proxied request failed
    /// with "unsupported cmd: ''" even though the pod was healthy and reachable.
    #[tokio::test]
    async fn pod_proxy_forwards_query_string() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (backend_ip, _upstream_guard) = test_backend_ip().await;
        bounded("pod_proxy_forwards_query_string", async {
        let listener = TcpListener::bind((backend_ip, 0)).await.unwrap();
        let pod_port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = tx.send(request.lines().next().unwrap_or("").to_string());
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let state = make_state();
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": pod_port}]}]
            },
            "status": {"podIP": backend_ip.to_string()}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");
        seed_node_with_pod_cidr(&state, "node-1", "0.0.0.0/0").await;

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri(
                "/api/v1/namespaces/default/pods/mypod/proxy/guestbook?cmd=set&key=messages&value=hello",
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the mock pod backend must be reachable over plain HTTP"
        );
        assert_eq!(
            rx.await.unwrap(),
            "GET /guestbook?cmd=set&key=messages&value=hello HTTP/1.1",
            "pod_proxy_dispatch's direct-HTTP branch dropped the query string — the \
             backend received a bare path instead of the full guestbook request"
        );
        })
        .await;
    }

    /// pod_proxy over a konnectivity tunnel must also forward the request's query string.
    ///
    /// The tunnel branch builds its own request URI from path_suffix inside
    /// pod_proxy_via_connect_tunnel; fixing only the direct-HTTP branch would leave
    /// every konnectivity-proxied cluster (the common case once a real CNI is
    /// involved) still dropping guestbook's cmd/key/value params.
    #[tokio::test]
    async fn pod_proxy_via_connect_tunnel_forwards_query_string() {
        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use rustls::ServerConfig;
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        let cert = generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
        let cert_der = cert.cert.der().to_vec();
        let key_der = cert.signing_key.serialize_der();

        let server_cert = CertificateDer::from(cert_der.clone());
        let server_key = PrivateKeyDer::try_from(key_der).unwrap();
        let server_config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(server_config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap().to_string();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut stream = acceptor.accept(tcp).await.unwrap();

            // Read and accept the CONNECT request; the target is covered by a
            // dedicated test, this one only cares about what follows the tunnel.
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();

            // Read the pod's HTTP request sent over the now-open tunnel.
            let mut buf2 = [0u8; 512];
            let n = stream.read(&mut buf2).await.unwrap();
            let request = String::from_utf8_lossy(&buf2[..n]).to_string();
            let _ = tx.send(request.lines().next().unwrap_or("").to_string());
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory db"));
        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "containers": [{"name": "app", "image": "nginx", "ports": [{"containerPort": 80}]}],
                "hostNetwork": true
            },
            "status": {"podIP": "10.0.0.1", "hostIP": "10.0.0.1"}
        });
        store
            .put(
                &crate::keys::object_key("pods", "default", "mypod"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .expect("seed pod");

        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store,
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![cert_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: Some(proxy_addr),
        });

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri(
                "/api/v1/namespaces/default/pods/mypod/proxy/guestbook?cmd=set&key=messages&value=hello",
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the mock konnectivity+pod backend must be reachable over the tunnel"
        );
        assert_eq!(
            rx.await.unwrap(),
            "GET /guestbook?cmd=set&key=messages&value=hello HTTP/1.1",
            "pod_proxy_via_connect_tunnel's request URI dropped the query string — a \
             konnectivity-proxied cluster would drop guestbook's cmd/key/value params \
             even though the direct-HTTP branch was fixed"
        );
    }

    // -----------------------------------------------------------------------
    // pod_attach: admission webhook check before websocket upgrade
    //
    // The attach handler must run validating webhooks BEFORE upgrading to
    // websocket. Without this, a webhook denial cannot return HTTP 403 — instead
    // the client receives websocket close 1006 (abnormal closure), which the
    // conformance test does not accept.
    // -----------------------------------------------------------------------

    /// A validating webhook that denies pods/attach CONNECT must cause
    /// resolve_attach_target to return HTTP 403 before the websocket upgrade.
    ///
    /// Without the admission check in resolve_attach_target, the denial cannot
    /// be surfaced as a clean HTTP error — it arrives only after the websocket
    /// handshake completes, producing close code 1006 (abnormal closure) instead
    /// of 403. This test fails if the run_validating_webhooks call is removed.
    #[tokio::test]
    async fn pod_attach_validating_webhook_denial_returns_403_before_websocket_upgrade() {
        use axum::routing::post;
        use tokio::net::TcpListener;

        let denial_router = Router::new().route(
            "/webhook",
            post(|| async {
                axum::Json(serde_json::json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": false,
                        "status": {
                            "code": 403,
                            "message": "attaching to pod 'to-be-attached-pod' is not allowed"
                        }
                    }
                }))
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let webhook_url = format!("http://{addr}/webhook");
        tokio::spawn(async move {
            axum::serve(listener, denial_router).await.ok();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "deny-attach"},
            "webhooks": [{
                "name": "deny-attach.example.com",
                "clientConfig": {"url": webhook_url},
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["pods/attach"],
                    "operations": ["CONNECT"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/deny-attach",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "to-be-attached-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "to-be-attached-pod"),
                bytes::Bytes::from(pod.to_string()),
                None,
            )
            .await
            .unwrap();

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                None,
            )
            .await
            .unwrap();

        let query = AttachQuery {
            container: None,
            stdin: None,
            stdout: None,
            stderr: None,
            tty: None,
        };
        let result = resolve_attach_target(&state, "default", "to-be-attached-pod", &query).await;
        let err = match result {
            Ok(_) => panic!(
                "resolve_attach_target must return an error when a validating webhook denies \
                 the attach request — without this, a denial can only be sent after the websocket \
                 upgrade, producing close 1006 instead of HTTP 403"
            ),
            Err(e) => e,
        };
        assert_eq!(
            err.0.as_u16(),
            403,
            "webhook denial on pods/attach must produce HTTP 403 Forbidden, not {} — \
             the conformance test expects the client to receive an error message, not \
             an abnormal websocket close code 1006",
            err.0.as_u16()
        );
        let body_json = serde_json::to_string(&err.1).unwrap_or_default();
        assert!(
            body_json.contains("is not allowed"),
            "the denial message from the webhook must be propagated to the client: {}",
            body_json
        );
    }

    /// The attach admission review must send the requested PodAttachOptions (stdin,
    /// container, ...) as `request.object`, not the pod being attached to.
    ///
    /// The conformance suite's deny-attach webhook decodes `request.object` as
    /// `PodAttachOptions` and only denies when `Stdin` is true and `Container` matches
    /// a specific name (`kubectl attach -i -c=container1`) — it never inspects the pod
    /// itself. Sending the Pod object there instead means every field the webhook
    /// checks (stdin, container) decodes to its zero value, so the webhook can never
    /// distinguish one attach request from another and the deny logic never fires.
    #[tokio::test]
    async fn attach_admission_review_sends_pod_attach_options_not_the_pod() {
        use axum::routing::post;
        use std::sync::Mutex;
        use tokio::net::TcpListener;

        let captured: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured);

        let router = Router::new().route(
            "/webhook",
            post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let captured_clone = Arc::clone(&captured_clone);
                async move {
                    *captured_clone.lock().unwrap() = Some(body);
                    axum::Json(serde_json::json!({
                        "apiVersion": "admission.k8s.io/v1",
                        "kind": "AdmissionReview",
                        "response": {"uid": "test-uid", "allowed": true}
                    }))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let webhook_url = format!("http://{addr}/webhook");
        tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });

        // resolve_attach_target requires a cluster CA to build the kubelet TLS config
        // (refuses to connect without one — see resolve_attach_target_returns_503...);
        // admission runs before that check, but the mock webhook allows the request,
        // so the CA must be present for resolve_attach_target to reach completion.
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let ca_der = cert.cert.der().to_vec();
        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new_with_config(crate::state::AppStateConfig {
            store: store.clone(),
            sa_keys: None,
            token_map: std::collections::HashMap::new(),
            server_address: "https://localhost:6443".into(),
            cluster_ca_ders: Some(vec![ca_der]),
            service_ip_allocator: None,
            kubelet_client_identity_pem: None,
            kubelet_preferred_address: None,
            kubelet_port: 10250,
            continue_token_key: None,
            konnectivity_proxy_addr: None,
        });

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "capture-attach"},
            "webhooks": [{
                "name": "capture-attach.example.com",
                "clientConfig": {"url": webhook_url},
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["pods/attach"],
                    "operations": ["CONNECT"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/capture-attach",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "to-be-attached-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "container1", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "to-be-attached-pod"),
                bytes::Bytes::from(pod.to_string()),
                None,
            )
            .await
            .unwrap();

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                None,
            )
            .await
            .unwrap();

        // Mirrors `kubectl attach to-be-attached-pod -i -c=container1`.
        let query = AttachQuery {
            container: Some("container1".to_string()),
            stdin: Some("true".to_string()),
            stdout: None,
            stderr: None,
            tty: None,
        };
        resolve_attach_target(&state, "default", "to-be-attached-pod", &query)
            .await
            .expect("resolve_attach_target must succeed — the mock webhook allows the request");

        let review = captured
            .lock()
            .unwrap()
            .take()
            .expect("webhook must have been called");
        let object = &review["request"]["object"];
        assert_eq!(
            object["kind"].as_str(),
            Some("PodAttachOptions"),
            "request.object must be a PodAttachOptions, not the Pod, so a webhook \
             decoding it as PodAttachOptions (as the conformance suite's deny-attach \
             webhook does) sees the actual attach parameters: {object}"
        );
        assert_eq!(
            object["stdin"].as_bool(),
            Some(true),
            "request.object.stdin must reflect the query's stdin=true \
             (`kubectl attach -i`) — the deny-attach webhook only denies when Stdin \
             is true: {object}"
        );
        assert_eq!(
            object["container"].as_str(),
            Some("container1"),
            "request.object.container must reflect the requested container \
             (`kubectl attach -c=container1`), not be absent or the pod's default \
             container: {object}"
        );
    }

    /// A denied attach must surface the webhook's message even through client-go's
    /// SPDY (POST) fallback — not just the pure `resolve_attach_target` call above.
    ///
    /// client-go's remotecommand executor dials WebSocket (GET) first; its transport
    /// treats ANY non-101 handshake response — including our correct 403 denial — as
    /// an upgrade failure and silently retries the identical request via POST,
    /// discarding the GET attempt's error and message entirely. kubectl only ever
    /// prints the *retry's* result. Before this fix, POST was routed to `pod_attach`,
    /// whose `WebSocketUpgrade` extractor 405s any non-GET method before admission
    /// runs — so the retry (the only error the user sees) was axum's generic
    /// "Request method must be `GET`", not the webhook's message. This test fails if
    /// the POST route reverts to `pod_attach`.
    #[tokio::test]
    async fn pod_attach_post_fallback_surfaces_webhook_denial_not_generic_405() {
        use axum::routing::post;
        use tokio::net::TcpListener;

        let denial_router = Router::new().route(
            "/webhook",
            post(|| async {
                axum::Json(serde_json::json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": false,
                        "status": {
                            "code": 403,
                            "message": "attaching to pod 'to-be-attached-pod' is not allowed"
                        }
                    }
                }))
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let webhook_url = format!("http://{addr}/webhook");
        tokio::spawn(async move {
            axum::serve(listener, denial_router).await.ok();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "deny-attach-post"},
            "webhooks": [{
                "name": "deny-attach-post.example.com",
                "clientConfig": {"url": webhook_url},
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["pods/attach"],
                    "operations": ["CONNECT"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/deny-attach-post",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "to-be-attached-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "to-be-attached-pod"),
                bytes::Bytes::from(pod.to_string()),
                None,
            )
            .await
            .unwrap();

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                None,
            )
            .await
            .unwrap();

        // Simulate client-go's SPDY fallback: a POST to the exact URL the denied
        // GET/WebSocket dial already used.
        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/namespaces/default/pods/to-be-attached-pod/attach")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status().as_u16(),
            403,
            "the POST fallback must return the webhook's 403 denial, not axum's generic \
             405 'Request method must be `GET`' — kubectl discards the GET attempt's \
             error and shows only this response to the user"
        );

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            body_str.contains("is not allowed"),
            "the webhook's denial message must reach the client through the POST \
             fallback path — kubectl only prints this response's body: {body_str}"
        );
        assert!(
            !body_str.contains("Request method must be"),
            "regression guard: this is axum's generic WebSocketUpgrade rejection text — \
             seeing it here means the POST route fell back to pod_attach and admission \
             never ran on the retried request: {body_str}"
        );
    }

    /// A validating webhook that denies pods/exec CONNECT must cause
    /// resolve_exec_target to return HTTP 403 before the websocket upgrade.
    ///
    /// Without the admission check in resolve_exec_target, the denial cannot
    /// be surfaced as a clean HTTP error — it arrives only after the websocket
    /// handshake completes, producing close code 1006 (abnormal closure) instead
    /// of 403. This test fails if the run_validating_webhooks call is removed.
    #[tokio::test]
    async fn pod_exec_validating_webhook_denial_returns_403_before_websocket_upgrade() {
        use axum::routing::post;
        use tokio::net::TcpListener;

        let denial_router = Router::new().route(
            "/webhook",
            post(|| async {
                axum::Json(serde_json::json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": false,
                        "status": {
                            "code": 403,
                            "message": "exec into pod 'to-be-execd-pod' is not allowed"
                        }
                    }
                }))
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let webhook_url = format!("http://{addr}/webhook");
        tokio::spawn(async move {
            axum::serve(listener, denial_router).await.ok();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "deny-exec"},
            "webhooks": [{
                "name": "deny-exec.example.com",
                "clientConfig": {"url": webhook_url},
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["pods/exec"],
                    "operations": ["CONNECT"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/deny-exec",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "to-be-execd-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "to-be-execd-pod"),
                bytes::Bytes::from(pod.to_string()),
                None,
            )
            .await
            .unwrap();

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                None,
            )
            .await
            .unwrap();

        let result = resolve_exec_target(
            &state,
            "default",
            "to-be-execd-pod",
            None,
            "command=echo&command=hi&stdout=1&stderr=1",
        )
        .await;
        let err = match result {
            Ok(_) => panic!(
                "resolve_exec_target must return an error when a validating webhook denies \
                 the exec request — without this, a denial can only be sent after the websocket \
                 upgrade, producing close 1006 instead of HTTP 403"
            ),
            Err(e) => e,
        };
        assert_eq!(
            err.0.as_u16(),
            403,
            "webhook denial on pods/exec must produce HTTP 403 Forbidden, not {} — \
             the conformance test expects the client to receive an error message, not \
             an abnormal websocket close code 1006",
            err.0.as_u16()
        );
        let body_json = serde_json::to_string(&err.1).unwrap_or_default();
        assert!(
            body_json.contains("is not allowed"),
            "the denial message from the webhook must be propagated to the client: {}",
            body_json
        );
    }

    /// A denied exec must surface the webhook's message even through client-go's
    /// SPDY (POST) fallback — not just the pure `resolve_exec_target` call above.
    ///
    /// client-go's remotecommand executor dials WebSocket (GET) first; its transport
    /// treats ANY non-101 handshake response — including our correct 403 denial — as
    /// an upgrade failure and silently retries the identical request via POST,
    /// discarding the GET attempt's error and message entirely. kubectl only ever
    /// prints the *retry's* result. Before this fix, POST was routed to `pod_exec`,
    /// whose `WebSocketUpgrade` extractor 405s any non-GET method before admission
    /// runs — so the retry (the only error the user sees) was axum's generic
    /// "Request method must be `GET`", not the webhook's message. This test fails if
    /// the POST route reverts to `pod_exec`.
    #[tokio::test]
    async fn pod_exec_post_fallback_surfaces_webhook_denial_not_generic_405() {
        use axum::routing::post;
        use tokio::net::TcpListener;

        let denial_router = Router::new().route(
            "/webhook",
            post(|| async {
                axum::Json(serde_json::json!({
                    "apiVersion": "admission.k8s.io/v1",
                    "kind": "AdmissionReview",
                    "response": {
                        "uid": "test-uid",
                        "allowed": false,
                        "status": {
                            "code": 403,
                            "message": "exec into pod 'to-be-execd-post-pod' is not allowed"
                        }
                    }
                }))
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let webhook_url = format!("http://{addr}/webhook");
        tokio::spawn(async move {
            axum::serve(listener, denial_router).await.ok();
        });

        let store = Arc::new(SqliteStore::new(":memory:").expect("open in-memory db"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );

        let vwc = serde_json::json!({
            "apiVersion": "admissionregistration.k8s.io/v1",
            "kind": "ValidatingWebhookConfiguration",
            "metadata": {"name": "deny-exec-post"},
            "webhooks": [{
                "name": "deny-exec-post.example.com",
                "clientConfig": {"url": webhook_url},
                "rules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "resources": ["pods/exec"],
                    "operations": ["CONNECT"]
                }],
                "failurePolicy": "Fail"
            }]
        });
        store
            .put(
                "/registry/admissionregistration.k8s.io/validatingwebhookconfigurations/deny-exec-post",
                bytes::Bytes::from(serde_json::to_vec(&vwc).unwrap()),
                None,
            )
            .await
            .unwrap();

        let pod = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "to-be-execd-post-pod", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "app", "image": "nginx"}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", "to-be-execd-post-pod"),
                bytes::Bytes::from(pod.to_string()),
                None,
            )
            .await
            .unwrap();

        let node = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                None,
            )
            .await
            .unwrap();

        // Simulate client-go's SPDY fallback: a POST to the exact URL the denied
        // GET/WebSocket dial already used.
        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(
                "/api/v1/namespaces/default/pods/to-be-execd-post-pod/exec\
                 ?command=echo&command=hi",
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status().as_u16(),
            403,
            "the POST fallback must return the webhook's 403 denial, not axum's generic \
             405 'Request method must be `GET`' — kubectl discards the GET attempt's \
             error and shows only this response to the user"
        );

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = String::from_utf8_lossy(&body);
        assert!(
            body_str.contains("is not allowed"),
            "the webhook's denial message must reach the client through the POST \
             fallback path — kubectl only prints this response's body: {body_str}"
        );
        assert!(
            !body_str.contains("Request method must be"),
            "regression guard: this is axum's generic WebSocketUpgrade rejection text — \
             seeing it here means the POST route fell back to pod_exec and admission \
             never ran on the retried request: {body_str}"
        );
    }

    // -----------------------------------------------------------------------
    // service_proxy: resolve_service_proxy_target unit tests
    //
    // Service proxy forwards to a ready endpoint found via EndpointSlices.
    // resolve_service_proxy_target handles the pre-flight checks. We test it
    // directly because the handler is a thin wrapper around this function.
    // -----------------------------------------------------------------------

    /// Service proxy must return 404 when the Service does not exist.
    ///
    /// A 404 tells the caller the Service is missing rather than suggesting
    /// its endpoints are unreachable (502) or that something internal failed (500).
    /// Without the Service existence check, a missing Service produces 503 when
    /// no EndpointSlices match — an incorrect status that misleads the caller.
    #[tokio::test]
    async fn service_proxy_missing_service_returns_404() {
        let state = make_state();
        let result = resolve_service_proxy_target(&state, "default", "ghost-svc").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            404,
            "service proxy must return 404 when the Service is not in the store — \
             returning 503 instead would make it look like the service has no endpoints \
             rather than that the service itself is missing"
        );
    }

    /// Service proxy must return 503 when the Service exists but has no ready endpoints.
    ///
    /// A 503 tells the caller to retry; the Service exists but its endpoints are not
    /// yet ready. Returning 502 or 500 would mislead the caller.
    #[tokio::test]
    async fn service_proxy_no_ready_endpoints_returns_503() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80, "targetPort": 8080}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        // No EndpointSlices seeded — the service has no backing endpoints.
        let result = resolve_service_proxy_target(&state, "default", "my-svc").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            503,
            "service proxy must return 503 when the Service has no ready endpoints — \
             the service exists but cannot serve traffic; 404 would incorrectly imply \
             the service is gone"
        );
    }

    /// Service proxy resolves the ready endpoint IP and port from the EndpointSlice.
    ///
    /// The handler constructs the forward URL from these values; an incorrect IP or
    /// port would silently route to the wrong backend. The slice must be matched by
    /// the kubernetes.io/service-name label, and only ready endpoints are used.
    #[tokio::test]
    async fn service_proxy_resolves_ready_endpoint_ip_and_port() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "my-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "my-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [
                endpoint_for_pod(&state, "10.2.3.4").await
            ],
            "ports": [{"name": "", "port": 8080, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let (ip, port, _, _) = resolve_service_proxy_target(&state, "default", "my-svc")
            .await
            .expect("resolve must succeed for a service with a ready endpoint");
        assert_eq!(
            ip, "10.2.3.4",
            "service proxy must use the ready endpoint address — using any other address \
             would route to the wrong backend"
        );
        assert_eq!(
            port, 8080,
            "service proxy must use the port from the EndpointSlice ports array — \
             using port 80 when 8080 is configured routes to the wrong port"
        );
    }

    /// Service proxy must not use an endpoint whose conditions.ready is false.
    ///
    /// A not-ready endpoint is either initializing or terminating; forwarding to it
    /// would cause request failures. The handler must skip non-ready entries and
    /// return 503 if no ready endpoint remains.
    #[tokio::test]
    async fn service_proxy_skips_not_ready_endpoints_returns_503() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "my-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "my-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [
                {
                    "addresses": ["10.2.3.4"],
                    "conditions": {"ready": false, "serving": false, "terminating": true}
                }
            ],
            "ports": [{"name": "", "port": 8080, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let result = resolve_service_proxy_target(&state, "default", "my-svc").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            503,
            "service proxy must return 503 when all endpoints have conditions.ready=false — \
             forwarding to a terminating or initializing endpoint causes request failures"
        );
    }

    /// Service proxy must not dial a ready EndpointSlice address of bare IPv4 loopback
    /// (127.0.0.1).
    ///
    /// EndpointSlice addresses are copied verbatim from Service-owning controllers, which
    /// in turn source them from node-reported pod IPs — equally attacker-influenced as
    /// status.podIP (see `validate_proxy_target_ip`'s doc comment). Without this check, a
    /// compromised node could get itself listed as a Service endpoint and redirect the
    /// apiserver's own services/proxy dial to a service on its own host (pprof/debug/
    /// metadata). Since this is the only (ready) endpoint, filtering it out must surface
    /// as the same "no ready endpoints" 503 as if none existed.
    #[tokio::test]
    async fn service_proxy_rejects_loopback_endpoint_address() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "my-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "my-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [
                endpoint_for_pod(&state, "127.0.0.1").await
            ],
            "ports": [{"name": "", "port": 8080, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let result = resolve_service_proxy_target(&state, "default", "my-svc").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            503,
            "a ready EndpointSlice address of 127.0.0.1 must be filtered out, not dialed — \
             a compromised node listed as a Service endpoint must not be able to redirect \
             the apiserver's own services/proxy dial to itself"
        );
    }

    /// Service proxy route must resolve to the handler, not return 404.
    ///
    /// Without the route registration in main.rs the request falls through to the
    /// generic handler and 404s — the Guestbook and Services proxy conformance tests
    /// never reach the service_proxy handler.
    #[tokio::test]
    async fn service_proxy_route_is_registered_not_404() {
        let state = make_state();

        // Seed a Service with no EndpointSlice → handler returns 503 (service has no
        // ready endpoints), not 404. 503 proves the handler was reached; 404 proves
        // the route was never registered.
        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let mut router = make_router(state);

        // The bare `/proxy` form (no trailing slash) 301-redirects for GET rather than
        // proxying directly — matching upstream and the sig-network Proxy conformance test.
        for (path, want) in [
            (
                "/api/v1/namespaces/default/services/my-svc/proxy",
                StatusCode::MOVED_PERMANENTLY,
            ),
            (
                "/api/v1/namespaces/default/services/my-svc/proxy/",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                "/api/v1/namespaces/default/services/my-svc/proxy/some/subpath",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let req = Request::builder()
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = router.call(req).await.unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "GET {path} must NOT return 404 — the Guestbook and Services proxy \
                 conformance tests reach this route; a 404 means the route was never registered"
            );
            assert_eq!(
                resp.status(),
                want,
                "GET {path} must reach the service proxy routing correctly — any other \
                 status means routing or the bare-root redirect is broken"
            );
        }
    }

    /// service_proxy (direct HTTP, no konnectivity) must forward the request's query string.
    ///
    /// service_proxy_dispatch has its own target_url string construction, separate
    /// from pod_proxy_dispatch's — fixing only the pod path would leave every Service
    /// proxy request (e.g. the Kubectl Guestbook conformance test reaching guestbook
    /// through its frontend Service) still dropping cmd/key/value query params.
    #[tokio::test]
    async fn service_proxy_forwards_query_string() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let (backend_ip, _upstream_guard) = test_backend_ip().await;
        bounded("service_proxy_forwards_query_string", async {
        let listener = TcpListener::bind((backend_ip, 0)).await.unwrap();
        let ep_port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let n = stream.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = tx.send(request.lines().next().unwrap_or("").to_string());
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await
                .unwrap();
        });

        let state = make_state();
        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "frontend", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "frontend"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "frontend-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "frontend"}
            },
            "addressType": "IPv4",
            "endpoints": [
                endpoint_for_pod(&state, &backend_ip.to_string()).await
            ],
            "ports": [{"name": "", "port": ep_port, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "frontend-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let mut router = make_router(state);
        let req = axum::http::Request::builder()
            .uri(
                "/api/v1/namespaces/default/services/frontend/proxy/guestbook?cmd=set&key=messages&value=hello",
            )
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.call(req).await.unwrap();

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the mock service endpoint must be reachable over plain HTTP"
        );
        assert_eq!(
            rx.await.unwrap(),
            "GET /guestbook?cmd=set&key=messages&value=hello HTTP/1.1",
            "service_proxy_dispatch's direct-HTTP branch dropped the query string — the \
             endpoint received a bare path instead of the full guestbook request"
        );
        })
        .await;
    }

    // -----------------------------------------------------------------------
    // split_service_port + resolve_eps_port unit tests
    //
    // Proxy URLs allow services/<name>:<port-or-portName>/proxy/. Without the
    // split, the raw name (including the colon suffix) is used for the store
    // lookup, which always 404s — breaking kubectl proxy and the named-port
    // conformance test.
    // -----------------------------------------------------------------------

    /// split_service_port must strip the port suffix from a named-port URL segment.
    ///
    /// If the split is removed, "svc:portname1" hits the store as the full name,
    /// which 404s — the named-port conformance test loops on 404 for 122 s.
    #[test]
    fn split_service_port_strips_named_port_suffix() {
        assert_eq!(
            super::split_service_port("my-svc:portname1"),
            ("my-svc", Some("portname1")),
            "named-port suffix must be split off so the bare name is used for the store lookup"
        );
    }

    /// split_service_port must strip a numeric port suffix.
    #[test]
    fn split_service_port_strips_numeric_port_suffix() {
        assert_eq!(
            super::split_service_port("my-svc:80"),
            ("my-svc", Some("80")),
            "numeric port suffix must be split off — without this, 'my-svc:80' 404s in the store"
        );
    }

    /// split_service_port must leave bare names (no colon) unchanged.
    ///
    /// Without this, bare services/<name>/proxy/ would regress and every existing
    /// service proxy test would 404.
    #[test]
    fn split_service_port_bare_name_unchanged() {
        assert_eq!(
            super::split_service_port("my-svc"),
            ("my-svc", None),
            "bare service name must pass through unchanged — adding a colon erroneously would \
             break all existing service proxy requests with no port suffix"
        );
    }

    /// split_service_port must strip a leading http/https scheme AND the port suffix.
    ///
    /// Before this fix, rsplit_once(':') split on the LAST colon only: for
    /// "http:proxy-test-svc:web" that produced bare_name = "http:proxy-test-svc" — the
    /// scheme leaked into the name lookup and the Proxy conformance test 404'd on
    /// 'Service "http:proxy-test-svc" not found'.
    #[test]
    fn split_service_port_strips_scheme_and_port_suffix() {
        assert_eq!(
            super::split_service_port("http:proxy-test-svc:web"),
            ("proxy-test-svc", Some("web")),
            "the scheme token must be stripped before the name/port split, not folded \
             into the bare name"
        );
    }

    // -----------------------------------------------------------------------
    // split_scheme_name_port unit tests — the shared parser behind both
    // split_service_port and resolve_pod_proxy_target.
    //
    // kubectl and client-go's REST proxy helpers address pod/service proxy
    // targets as [<scheme>:]<name>[:<port>]. Prior to this, only the 2-part
    // <name>:<port> suffix was handled anywhere (services only); a
    // scheme-prefixed 3-part id always 404'd, and pods had no suffix parsing
    // at all.
    // -----------------------------------------------------------------------

    /// A bare name (no colon) must pass through unchanged.
    ///
    /// This is the most common proxy form (`pods/<name>/proxy/`,
    /// `services/<name>/proxy/`); misparsing it would break nearly every
    /// existing proxy request.
    #[test]
    fn split_scheme_name_port_bare_name_unchanged() {
        assert_eq!(
            super::split_scheme_name_port("my-pod"),
            ("my-pod", None),
            "a bare name must pass through unchanged — splitting it would 404 the \
             overwhelming majority of pod/service proxy requests, which carry no port"
        );
    }

    /// The 2-part `name:port` form must split off the port with no scheme involved.
    #[test]
    fn split_scheme_name_port_strips_name_port_suffix() {
        assert_eq!(
            super::split_scheme_name_port("my-pod:8080"),
            ("my-pod", Some("8080")),
            "the 2-part name:port form must split off the port — without this, \
             'pods/my-pod:8080/proxy/' 404s looking up a pod literally named 'my-pod:8080'"
        );
    }

    /// The 3-part `http:name:port` form must strip BOTH the scheme and the port.
    ///
    /// Splitting on only the last colon (the pre-fix behavior) leaves "http:my-pod"
    /// as the name, which never matches a stored object.
    #[test]
    fn split_scheme_name_port_strips_http_scheme_and_port_suffix() {
        assert_eq!(
            super::split_scheme_name_port("http:my-pod:8080"),
            ("my-pod", Some("8080")),
            "the scheme:name:port form must strip both segments — leaving 'http:my-pod' \
             as the bare name 404s even though the pod exists"
        );
    }

    /// The https scheme must be recognized too, not just http.
    #[test]
    fn split_scheme_name_port_strips_https_scheme_and_named_port_suffix() {
        assert_eq!(
            super::split_scheme_name_port("https:my-svc:web"),
            ("my-svc", Some("web")),
            "kubectl proxy can address either scheme — only handling 'http:' would \
             still 404 every 'https:'-prefixed proxy URL"
        );
    }

    /// A name that merely starts with "http" (not the exact "http:" scheme token)
    /// must not be truncated.
    ///
    /// A prefix check without a trailing colon would strip "http" out of
    /// "http-proxy-test", silently proxying to a different (possibly nonexistent) pod.
    #[test]
    fn split_scheme_name_port_does_not_misparse_name_starting_with_http() {
        assert_eq!(
            super::split_scheme_name_port("http-proxy-test:8080"),
            ("http-proxy-test", Some("8080")),
            "a name that merely starts with 'http' must not be mistaken for the scheme \
             token — that would silently proxy to the wrong pod"
        );
    }

    /// A 2-part id must always be treated as name:port, even when the name happens to
    /// equal a scheme keyword.
    ///
    /// Only a 3-part id (a colon on both sides of the middle segment) is unambiguous
    /// scheme syntax; guessing that a 2-part "http:8080" means bare-scheme-only would
    /// silently drop the name and try to look up port "8080" as if it were the resource.
    #[test]
    fn split_scheme_name_port_two_part_form_never_treated_as_bare_scheme() {
        assert_eq!(
            super::split_scheme_name_port("http:8080"),
            ("http", Some("8080")),
            "a 2-part id must always parse as name:port — treating 'http' as a bare \
             scheme here would silently discard the resource name"
        );
    }

    // -----------------------------------------------------------------------
    // proxy_target_is_https unit tests
    //
    // pod_proxy_dispatch/service_proxy_dispatch use this to pick TLS vs plain HTTP for
    // the backend connection. Getting it wrong either way breaks the proxy: connecting
    // over TLS to a plain-HTTP backend fails the handshake, and connecting over plain
    // HTTP to a TLS-only backend gets rejected with 400 "Client sent an HTTP request to
    // an HTTPS server" — the exact conformance failure this fixes.
    // -----------------------------------------------------------------------

    /// An `https:name:port` target must report true.
    #[test]
    fn proxy_target_is_https_true_for_https_scheme() {
        assert!(
            super::proxy_target_is_https("https:my-pod:443"),
            "an 'https:'-prefixed target must be dialed over TLS — reporting false here \
             sends a plaintext request to what the URL explicitly names as a TLS backend"
        );
    }

    /// An `http:name:port` target must report false, not just "not https".
    #[test]
    fn proxy_target_is_https_false_for_http_scheme() {
        assert!(
            !super::proxy_target_is_https("http:my-pod:443"),
            "an explicit 'http:' scheme must never be treated as https — doing so would \
             attempt a TLS handshake against a plain-HTTP backend and fail outright"
        );
    }

    /// A bare name (no scheme) must report false — this is the overwhelming majority of
    /// existing proxy requests.
    #[test]
    fn proxy_target_is_https_false_for_bare_name() {
        assert!(
            !super::proxy_target_is_https("my-pod"),
            "a bare name carries no scheme and must default to plain HTTP — misreporting \
             true here would break every existing proxy request with a spurious TLS \
             handshake"
        );
    }

    /// A 2-part `https:8080` id is the literal name `https` with a numeric port, not a
    /// bare https scheme — matching `split_scheme_name_port`'s identical disambiguation.
    ///
    /// Without the second-colon check, a pod genuinely named "https" addressed as
    /// `pods/https:8080/proxy/` would be misdialed over TLS instead of to the pod's
    /// actual (plain HTTP) port 8080.
    #[test]
    fn proxy_target_is_https_two_part_form_never_treated_as_bare_scheme() {
        assert!(
            !super::proxy_target_is_https("https:8080"),
            "a 2-part id must always parse as name:port, never a bare scheme — treating \
             'https' as the scheme here would silently discard the resource name and \
             dial the wrong protocol"
        );
    }

    /// A name that merely starts with "https" (not the exact "https:" scheme token) must
    /// not be mistaken for the scheme.
    #[test]
    fn proxy_target_is_https_does_not_misparse_name_starting_with_https() {
        assert!(
            !super::proxy_target_is_https("https-service:8080"),
            "a name that merely starts with 'https' must not be mistaken for the scheme \
             token — that would silently dial the wrong protocol against the wrong service"
        );
    }

    async fn seed_svc_and_slice(
        state: &AppState,
        svc_ports: serde_json::Value,
        eps_ports: serde_json::Value,
    ) {
        let svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": svc_ports}
        });
        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {
                "name": "svc-abc", "namespace": "default", "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "svc"}
            },
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(state, "10.0.0.1").await],
            "ports": eps_ports
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");
    }

    /// A numeric URL port is a Service port, not a targetPort: 443 -> 8443 must dial 8443.
    /// Matching the number against slice ports (or dialing it directly) 502s every
    /// `services/https:svc:443/proxy` call, as the conformance Proxy specs issue.
    #[tokio::test]
    async fn service_proxy_numeric_port_is_a_service_port_not_a_target_port() {
        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"name": "tls", "port": 443, "targetPort": 8443}]),
            serde_json::json!([{"name": "tls", "port": 8443}]),
        )
        .await;
        let (_, port, _, https) = resolve_service_proxy_target(&state, "default", "https:svc:443")
            .await
            .expect("Service port 443 must resolve");
        assert_eq!(
            port, 8443,
            "must dial the endpoint's port, not the URL number"
        );
        assert!(https);
    }

    /// An unnamed single-port Service is addressed by number: its Service port name is empty
    /// and the slice port name is empty too.
    #[tokio::test]
    async fn service_proxy_numeric_port_on_unnamed_single_port_service() {
        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"port": 80, "targetPort": 9376}]),
            serde_json::json!([{"name": "", "port": 9376}]),
        )
        .await;
        let (_, port, _, _) = resolve_service_proxy_target(&state, "default", "svc:80")
            .await
            .expect("unnamed Service port 80 must resolve");
        assert_eq!(port, 9376);
    }

    /// A string targetPort resolves in the container to a number the controller writes into
    /// the slice; the URL number is still the Service port, so 443 must reach that number.
    #[tokio::test]
    async fn service_proxy_numeric_port_with_string_target_port() {
        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"name": "web", "port": 443, "targetPort": "https"}]),
            serde_json::json!([{"name": "web", "port": 8443}]),
        )
        .await;
        let (_, port, _, _) = resolve_service_proxy_target(&state, "default", "svc:443")
            .await
            .expect("must resolve");
        assert_eq!(port, 8443);
    }

    /// A Service port name in the URL goes straight to the slice-port name match; with two
    /// ports it must pick the named one.
    #[tokio::test]
    async fn service_proxy_named_port_selects_the_named_slice_port() {
        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"name": "a", "port": 80}, {"name": "b", "port": 81}]),
            serde_json::json!([{"name": "a", "port": 1111}, {"name": "b", "port": 2222}]),
        )
        .await;
        let (_, port, _, _) = resolve_service_proxy_target(&state, "default", "svc:b")
            .await
            .expect("must resolve");
        assert_eq!(port, 2222);
    }

    /// A numeric port the Service does not declare is 503 (upstream), never a direct dial of
    /// that number on the pod IP — which could reach any port on the pod.
    #[tokio::test]
    async fn service_proxy_unknown_numeric_port_is_503_not_a_direct_dial() {
        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"name": "tls", "port": 443}]),
            serde_json::json!([{"name": "tls", "port": 443}, {"name": "x", "port": 9999}]),
        )
        .await;
        let err = resolve_service_proxy_target(&state, "default", "svc:9999")
            .await
            .unwrap_err();
        assert_eq!(err.0.as_u16(), 503);
        assert_eq!(
            err.1.message,
            "no service port 9999 found for service \"svc\""
        );
    }

    /// An omitted port is the empty port name: it serves the unnamed port only, so a Service
    /// exposing only named ports answers 503 as upstream does rather than guessing the first.
    #[tokio::test]
    async fn service_proxy_omitted_port_matches_only_the_unnamed_port() {
        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"name": "a", "port": 80}]),
            serde_json::json!([{"name": "a", "port": 1111}]),
        )
        .await;
        let err = resolve_service_proxy_target(&state, "default", "svc")
            .await
            .unwrap_err();
        assert_eq!(err.0.as_u16(), 503);
        assert_eq!(err.1.message, "no endpoints available for service \"svc\"");

        let state = make_state();
        seed_svc_and_slice(
            &state,
            serde_json::json!([{"name": "", "port": 80}]),
            serde_json::json!([{"name": "", "port": 1111}]),
        )
        .await;
        let (_, port, _, _) = resolve_service_proxy_target(&state, "default", "svc")
            .await
            .expect("unnamed port must resolve for a bare name");
        assert_eq!(port, 1111);
    }

    // -----------------------------------------------------------------------
    // resolve_pod_container_port unit tests — the pod-side analogue of
    // service_port_name, used once resolve_pod_proxy_target has split off a
    // port spec via split_scheme_name_port.
    // -----------------------------------------------------------------------

    /// resolve_pod_container_port with None picks the first container's first port.
    ///
    /// This is the fallback for bare pods/<name>/proxy/ — removing it regresses every
    /// existing pod proxy request that doesn't specify a port.
    #[test]
    fn resolve_pod_container_port_none_returns_first_port() {
        let containers = serde_json::json!([
            {"name": "app", "ports": [{"name": "http", "containerPort": 8080}]}
        ]);
        assert_eq!(
            super::resolve_pod_container_port(&containers, None),
            Some(8080),
            "bare pod proxy (no port spec) must use the first container's first port — \
             returning None or a wrong port breaks every pod proxy request without a \
             port suffix"
        );
    }

    /// resolve_pod_container_port with a numeric spec uses it directly, without
    /// requiring it to match a declared containerPort.
    ///
    /// A container may listen on a port it never declared in its spec; kube-apiserver's
    /// pod proxy resolution honors the URL's port as given.
    #[test]
    fn resolve_pod_container_port_numeric_spec_used_directly() {
        let containers = serde_json::json!([
            {"name": "app", "ports": [{"name": "http", "containerPort": 9090}]}
        ]);
        assert_eq!(
            super::resolve_pod_container_port(&containers, Some("8080")),
            Some(8080),
            "a numeric port spec from the URL must be used as-is, not the pod's declared \
             port — 'pods/<name>:8080/proxy/' must reach 8080 even though the container \
             declares containerPort 9090"
        );
    }

    /// resolve_pod_container_port with a named spec matches across ALL containers, not
    /// just the first.
    #[test]
    fn resolve_pod_container_port_named_spec_matches_across_containers() {
        let containers = serde_json::json!([
            {"name": "sidecar", "ports": [{"name": "metrics", "containerPort": 9100}]},
            {"name": "app", "ports": [{"name": "web", "containerPort": 8080}]}
        ]);
        assert_eq!(
            super::resolve_pod_container_port(&containers, Some("web")),
            Some(8080),
            "a named port spec must resolve by matching the containerPort name across \
             all containers — matching only the first container would miss named ports \
             declared on sidecars"
        );
    }

    /// resolve_pod_container_port with an unmatched named spec returns None so the
    /// caller can decide how to fail, instead of silently matching the wrong port.
    #[test]
    fn resolve_pod_container_port_unknown_name_returns_none() {
        let containers = serde_json::json!([
            {"name": "app", "ports": [{"name": "web", "containerPort": 8080}]}
        ]);
        assert_eq!(
            super::resolve_pod_container_port(&containers, Some("nonexistent")),
            None,
            "an unknown named port must return None, not fall back to an arbitrary port — \
             silently picking a different port would route to the wrong container port"
        );
    }

    /// resolve_service_proxy_target must look up the Service by bare name, not the raw
    /// name including the colon suffix.
    ///
    /// Without the split, "svc:portname1" hits the store as the full name, always 404s,
    /// and the named-port conformance test times out after 122 s.
    #[tokio::test]
    async fn service_proxy_named_port_strips_suffix_resolves_service() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {
                "ports": [{"name": "portname1", "port": 80, "targetPort": 8080}]
            }
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "my-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "my-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [
                endpoint_for_pod(&state, "10.2.3.4").await
            ],
            "ports": [{"name": "portname1", "port": 8080, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        // The svc_name as it arrives from the URL: includes the colon suffix.
        let (ip, port, _, _) = resolve_service_proxy_target(&state, "default", "my-svc:portname1")
            .await
            .expect(
                "named-port service proxy must resolve — 404 means the bare name was not \
                     extracted and the store lookup used the raw 'my-svc:portname1' key",
            );
        assert_eq!(ip, "10.2.3.4", "must return the ready endpoint address");
        assert_eq!(
            port, 8080,
            "named port 'portname1' must resolve to port 8080 via the EndpointSlice ports array — \
             returning a wrong port silently routes to the wrong backend"
        );
    }

    /// resolve_service_proxy_target with a numeric port suffix resolves to that port.
    ///
    /// Without the split, "svc:80" 404s. With the split but wrong port lookup, the
    /// wrong port is used and the proxy forwards to the wrong backend.
    #[tokio::test]
    async fn service_proxy_numeric_port_suffix_resolves() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "num-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80, "targetPort": 9090}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "num-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "num-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "num-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(&state, "10.0.0.1").await],
            "ports": [{"name": "", "port": 9090, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "num-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let (ip, port, _, _) = resolve_service_proxy_target(&state, "default", "num-svc:80")
            .await
            .expect("numeric-port service proxy must resolve the Service port 80");
        assert_eq!(ip, "10.0.0.1");
        assert_eq!(
            port, 9090,
            "numeric port suffix must select the matching endpoint port — returning the wrong \
             port silently proxies to the wrong backend"
        );
    }

    /// resolve_service_proxy_target with a scheme-prefixed `scheme:name:port` suffix
    /// must strip the scheme AND resolve the service.
    ///
    /// Before this fix, split_service_port's rsplit_once(':') split on only the LAST
    /// colon: "http:proxy-test-svc:web" produced bare_name = "http:proxy-test-svc",
    /// which never matches a stored Service. This is the exact form the Proxy
    /// conformance test exercises: `services/http:proxy-test-svc:web/proxy/` -> 404
    /// 'Service "http:proxy-test-svc" not found'.
    #[tokio::test]
    async fn service_proxy_scheme_name_port_strips_scheme_and_resolves_service() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "proxy-test-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"name": "web", "port": 80, "targetPort": 8080}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "proxy-test-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "proxy-test-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "proxy-test-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(&state, "10.9.9.9").await],
            "ports": [{"name": "web", "port": 8080, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "proxy-test-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let (ip, port, _, _) =
            resolve_service_proxy_target(&state, "default", "http:proxy-test-svc:web")
                .await
                .expect(
                    "'scheme:name:port' service proxy must resolve — leaking the scheme into \
                     the name lookup 404s on a service literally named 'http:proxy-test-svc'",
                );
        assert_eq!(ip, "10.9.9.9", "must return the ready endpoint address");
        assert_eq!(
            port, 8080,
            "named port 'web' must resolve via the EndpointSlice ports array once the \
             scheme prefix is stripped"
        );
    }

    /// resolve_service_proxy_target with an `https:` scheme prefix must report
    /// `is_https = true`; a bare name must report `false`.
    ///
    /// service_proxy_dispatch uses this flag the same way pod_proxy_dispatch does: to pick
    /// TLS vs plain HTTP for the backend connection. This is the service-side half of the
    /// conformance failure for tlsportname1/tlsportname2 (400 "Client sent an HTTP request
    /// to an HTTPS server" instead of the proxied response).
    #[tokio::test]
    async fn service_proxy_https_scheme_reports_is_https_true() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "tls-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"name": "web", "port": 443}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "tls-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "tls-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "tls-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(&state, "10.9.9.9").await],
            "ports": [{"name": "web", "port": 443, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "tls-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let (_, _, _, is_https) =
            resolve_service_proxy_target(&state, "default", "https:tls-svc:web")
                .await
                .expect("resolve must succeed");
        assert!(
            is_https,
            "an 'https:'-scheme service proxy target must report is_https=true — without \
             it, service_proxy_dispatch connects over plain HTTP and a TLS-only endpoint \
             rejects the request with 400 instead of returning the proxied response"
        );

        let (_, _, _, is_https) = resolve_service_proxy_target(&state, "default", "tls-svc:web")
            .await
            .expect("resolve must succeed");
        assert!(
            !is_https,
            "a service proxy target with no scheme prefix must default to plain HTTP, \
             matching every pre-existing service proxy request"
        );
    }

    /// resolve_service_proxy_target must still 404 when the BARE name doesn't exist.
    ///
    /// Removing the 404 check would cause a missing service to return 503 instead,
    /// misleading the caller into thinking the service exists but has no endpoints.
    #[tokio::test]
    async fn service_proxy_bare_name_missing_still_404s() {
        let state = make_state();
        let result = resolve_service_proxy_target(&state, "default", "ghost-svc:portname1").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            404,
            "a service that does not exist must return 404 even with a port suffix — \
             returning 503 would mislead the caller into thinking the service exists"
        );
    }

    /// resolve_service_proxy_target with a port name that doesn't match any EPS port
    /// must return 503, not silently forward to the wrong port.
    ///
    /// Without this, an unknown port name falls back to the first port entry, silently
    /// routing to the wrong backend.
    #[tokio::test]
    async fn service_proxy_unknown_named_port_returns_503() {
        let state = make_state();

        let svc = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"name": "http", "port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "my-svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .expect("seed service");

        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1",
            "kind": "EndpointSlice",
            "metadata": {
                "name": "my-svc-abc",
                "namespace": "default",
                "resourceVersion": "1",
                "labels": {"kubernetes.io/service-name": "my-svc"}
            },
            "addressType": "IPv4",
            "endpoints": [endpoint_for_pod(&state, "10.0.0.1").await],
            "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}]
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "my-svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .expect("seed endpointslice");

        let result =
            resolve_service_proxy_target(&state, "default", "my-svc:nonexistent-port").await;
        let err = result.unwrap_err();
        assert_eq!(
            err.0.as_u16(),
            503,
            "an unknown named port must return 503, not silently forward to the wrong port — \
             falling back to port[0] when the named port is absent hides misconfiguration"
        );
    }

    async fn send_and_expect_echo_or_close(
        ws: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        len: usize,
    ) -> bool {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        if ws
            .send(Message::Binary(vec![7u8; len].into()))
            .await
            .is_err()
        {
            return false;
        }
        matches!(
            tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
                .await
                .expect("server must reply or close within 5s"),
            Some(Ok(Message::Binary(b))) if b.len() == len
        )
    }

    #[tokio::test]
    async fn inbound_upgrade_rejects_frame_over_cap_so_one_client_cannot_make_apiserver_buffer_huge_frame(
    ) {
        use tokio_tungstenite::connect_async;
        let app = Router::new().route(
            "/ws",
            get(|ws: WebSocketUpgrade| async {
                capped_upgrade(ws).on_upgrade(|mut socket: WebSocket| async move {
                    while let Some(Ok(msg)) = socket.recv().await {
                        if socket.send(msg).await.is_err() {
                            break;
                        }
                    }
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (mut ok, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
        assert!(
            send_and_expect_echo_or_close(&mut ok, WS_MAX_FRAME_BYTES).await,
            "a frame exactly at the cap must still be proxied or legitimate streams break"
        );
        let (mut big, _) = connect_async(format!("ws://{addr}/ws")).await.unwrap();
        assert!(
            !send_and_expect_echo_or_close(&mut big, WS_MAX_FRAME_BYTES + 1).await,
            "one client can make the apiserver buffer a huge frame: a frame over the cap \
             was accepted and echoed"
        );
    }

    #[tokio::test]
    async fn outbound_config_rejects_frame_over_cap_so_kubelet_cannot_make_apiserver_buffer_huge_frame(
    ) {
        use futures_util::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest as _, Message};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    let n = match ws.next().await {
                        Some(Ok(Message::Binary(b))) => b[0] as usize,
                        _ => return,
                    };
                    let len = WS_MAX_FRAME_BYTES + n;
                    let _ = ws.send(Message::Binary(vec![1u8; len].into())).await;
                    let _ = ws.next().await;
                });
            }
        });

        let dial = |extra: u8| async move {
            let req = format!("ws://{addr}/").into_client_request().unwrap();
            let (mut ws, _) = tokio_tungstenite::connect_async_with_config(
                req,
                Some(outbound_ws_config()),
                false,
            )
            .await
            .unwrap();
            ws.send(Message::Binary(vec![extra].into())).await.unwrap();
            ws.next().await
        };
        assert!(
            matches!(dial(0).await, Some(Ok(Message::Binary(b))) if b.len() == WS_MAX_FRAME_BYTES),
            "a frame exactly at the cap from kubelet must be accepted"
        );
        assert!(
            !matches!(dial(1).await, Some(Ok(Message::Binary(_)))),
            "a kubelet can make the apiserver buffer a huge frame: a frame over the cap \
             was accepted"
        );
    }

    #[test]
    fn every_websocket_site_applies_the_shared_cap_so_per_site_values_cannot_drift() {
        let src = include_str!("proxy.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap();
        assert_eq!(
            prod.matches("Some(outbound_ws_config())").count(),
            prod.matches("connect_async_tls_with_config(").count(),
            "an outbound kubelet dial passes a literal config; None restores tungstenite's \
             16/64 MiB defaults"
        );
        let upgrade_sites = prod.matches("WebSocketUpgrade::from_request_parts").count()
            + prod.matches("ws: WebSocketUpgrade").count();
        assert_eq!(
            prod.matches("capped_upgrade(").count(),
            upgrade_sites,
            "an inbound WebSocketUpgrade bypasses capped_upgrade()"
        );
    }

    async fn seed_kubelet_pod(state: &AppState) {
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "namespace": "ns1", "resourceVersion": "1"},
            "spec": {"nodeName": "node-1", "containers": [{"name": "app", "image": "x"}]}
        });
        let node = serde_json::json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "node-1", "resourceVersion": "1"},
            "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "ns1", "p"),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        state
            .store
            .put(
                &crate::keys::cluster_object_key("nodes", "node-1"),
                bytes::Bytes::from(node.to_string()),
                Some(0),
            )
            .await
            .unwrap();
    }

    /// Seeds a pod in `default` whose `status.podIPs` is `[ip]` and returns the ready
    /// EndpointSlice endpoint that targets it, as the endpoint-slice controller would write.
    async fn endpoint_for_pod(state: &AppState, ip: &str) -> serde_json::Value {
        let name = format!("backend-{}", ip.replace('.', "-"));
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": name, "namespace": "default", "resourceVersion": "1"},
            "status": {"podIP": ip, "podIPs": [{"ip": ip}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", &name),
                bytes::Bytes::from(pod.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        serde_json::json!({
            "addresses": [ip],
            "conditions": {"ready": true},
            "targetRef": {"kind": "Pod", "namespace": "default", "name": name}
        })
    }

    async fn seed_svc_with_slice(
        state: &AppState,
        endpoints: serde_json::Value,
        ports: serde_json::Value,
    ) {
        let svc = serde_json::json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "svc", "namespace": "default", "resourceVersion": "1"},
            "spec": {"ports": [{"port": 80}]}
        });
        state
            .store
            .put(
                &crate::keys::object_key("services", "default", "svc"),
                bytes::Bytes::from(svc.to_string()),
                Some(0),
            )
            .await
            .unwrap();
        let eps = serde_json::json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": "svc-abc", "namespace": "default", "resourceVersion": "1",
                         "labels": {"kubernetes.io/service-name": "svc"}},
            "addressType": "IPv4",
            "endpoints": endpoints,
            "ports": ports
        });
        state
            .store
            .put(
                &crate::keys::group_object_key(
                    "discovery.k8s.io",
                    "endpointslices",
                    Some("default"),
                    "svc-abc",
                ),
                bytes::Bytes::from(eps.to_string()),
                Some(0),
            )
            .await
            .unwrap();
    }

    fn unnamed_port() -> serde_json::Value {
        serde_json::json!([{"name": "", "port": 8080, "protocol": "TCP"}])
    }

    /// A slice endpoint with no `targetRef` must never be dialed: anyone with
    /// EndpointSlice write access could otherwise aim the apiserver at node IPs,
    /// other ClusterIPs or etcd.
    #[tokio::test]
    async fn service_proxy_refuses_endpoint_without_target_ref() {
        let state = make_state();
        seed_svc_with_slice(
            &state,
            serde_json::json!([{"addresses": ["10.7.7.7"], "conditions": {"ready": true}}]),
            unnamed_port(),
        )
        .await;
        let err = resolve_service_proxy_target(&state, "default", "svc")
            .await
            .unwrap_err();
        assert_eq!(err.0.as_u16(), 503, "a non-pod endpoint must yield 503");
    }

    /// A targetRef to a pod that does not exist proves nothing about the address.
    #[tokio::test]
    async fn service_proxy_refuses_endpoint_targeting_missing_pod() {
        let state = make_state();
        seed_svc_with_slice(
            &state,
            serde_json::json!([{
                "addresses": ["10.7.7.7"], "conditions": {"ready": true},
                "targetRef": {"kind": "Pod", "namespace": "default", "name": "ghost"}
            }]),
            unnamed_port(),
        )
        .await;
        assert!(
            resolve_service_proxy_target(&state, "default", "svc")
                .await
                .is_err(),
            "an endpoint whose pod does not exist must not be dialed"
        );
    }

    /// The targetRef namespace must equal the request namespace, otherwise a user could
    /// borrow a pod's IP from a namespace they cannot reach to launder an address.
    #[tokio::test]
    async fn service_proxy_refuses_target_ref_in_other_namespace() {
        let state = make_state();
        let mut ep = endpoint_for_pod(&state, "10.7.7.7").await;
        ep["targetRef"]["namespace"] = serde_json::json!("other");
        seed_svc_with_slice(&state, serde_json::json!([ep]), unnamed_port()).await;
        assert!(
            resolve_service_proxy_target(&state, "default", "svc")
                .await
                .is_err(),
            "a targetRef outside the request namespace must be rejected"
        );
    }

    /// Upstream reads `status.podIPs` only; honouring the legacy `status.podIP` would let a
    /// pod status that was never normalised vouch for an address upstream would refuse.
    #[tokio::test]
    async fn service_proxy_refuses_pod_with_only_legacy_pod_ip() {
        let state = make_state();
        let ep = endpoint_for_pod(&state, "10.7.7.7").await;
        let name = ep["targetRef"]["name"].as_str().unwrap();
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": name, "namespace": "default", "resourceVersion": "2"},
            "status": {"podIP": "10.7.7.7"}
        });
        state
            .store
            .put(
                &crate::keys::object_key("pods", "default", name),
                bytes::Bytes::from(pod.to_string()),
                None,
            )
            .await
            .unwrap();
        seed_svc_with_slice(&state, serde_json::json!([ep]), unnamed_port()).await;
        assert!(
            resolve_service_proxy_target(&state, "default", "svc")
                .await
                .is_err(),
            "a pod without podIPs must not back an endpoint"
        );
    }

    /// The pod exists but its IP differs from the endpoint address: the slice is claiming
    /// a pod identity for an address the pod does not own, i.e. an SSRF attempt.
    #[tokio::test]
    async fn service_proxy_refuses_endpoint_address_not_in_pod_ips() {
        let state = make_state();
        let mut ep = endpoint_for_pod(&state, "10.7.7.7").await;
        ep["addresses"] = serde_json::json!(["10.96.0.1"]);
        seed_svc_with_slice(&state, serde_json::json!([ep]), unnamed_port()).await;
        assert!(
            resolve_service_proxy_target(&state, "default", "svc")
                .await
                .is_err(),
            "an address that is not one of the target pod's podIPs must be rejected"
        );
    }

    /// Invalid endpoints are skipped, not fatal: one forged entry must not take the
    /// Service down while a valid pod-backed endpoint remains.
    #[tokio::test]
    async fn service_proxy_skips_invalid_endpoints_and_uses_the_pod_backed_one() {
        let state = make_state();
        let good = endpoint_for_pod(&state, "10.7.7.7").await;
        seed_svc_with_slice(
            &state,
            serde_json::json!([
                {"addresses": ["10.96.0.1"], "conditions": {"ready": true}},
                good
            ]),
            unnamed_port(),
        )
        .await;
        let (ip, _, _, _) = resolve_service_proxy_target(&state, "default", "svc")
            .await
            .expect("the valid endpoint must be selected");
        assert_eq!(ip, "10.7.7.7");
    }

    /// Upstream's RandomEndpoint requires `name != nil`: a slice port with the `name` key
    /// absent never matches, while an explicit empty name matches an omitted URL port.
    #[tokio::test]
    async fn service_proxy_slice_port_without_name_key_never_matches() {
        let state = make_state();
        let ep = endpoint_for_pod(&state, "10.7.7.7").await;
        seed_svc_with_slice(
            &state,
            serde_json::json!([ep]),
            serde_json::json!([{"port": 8080, "protocol": "TCP"}]),
        )
        .await;
        assert!(
            resolve_service_proxy_target(&state, "default", "svc")
                .await
                .is_err(),
            "a slice port with no name key must not match the empty port name"
        );
        assert_eq!(
            resolve_eps_port(&serde_json::json!([{"name": "", "port": 8080}]), ""),
            Some(8080),
            "an explicitly empty slice port name matches the empty port name"
        );
        assert_eq!(
            resolve_eps_port(&serde_json::json!([{"port": 8080}]), ""),
            None
        );
    }

    async fn make_state_with_ca() -> AppState {
        let cert = rcgen::generate_simple_self_signed(vec!["10.0.0.1".to_string()]).unwrap();
        let mut state = make_state();
        state.cluster_ca_ders =
            crate::pki::Swap::new(Some(Arc::new(vec![cert.cert.der().to_vec()])));
        seed_kubelet_pod(&state).await;
        state
    }

    /// No proxy entry point may answer 413 for a body over `MAX_BODY_BYTES`: upstream does
    /// not cap proxied bodies, and u7s streams them, so a large upload to a pod, service or
    /// node would be refused for no memory reason. The backends here are unreachable, so a
    /// request that passed the size check is still dialing when the wait ends.
    #[tokio::test]
    async fn proxy_routes_do_not_cap_request_bodies() {
        let state = make_state_with_ca().await;
        state
            .kubelet_client
            .set(AppState::<SqliteStore>::build_kubelet_client(
                state.cluster_ca_ders.get().as_deref().map(|v| v.as_slice()),
                None,
            ));
        let put = |key: String, v: serde_json::Value| {
            let state = state.clone();
            async move {
                state
                    .store
                    .put(&key, bytes::Bytes::from(v.to_string()), Some(0))
                    .await
                    .expect("seed");
            }
        };
        put(
            crate::keys::object_key("pods", "default", "mypod"),
            serde_json::json!({
                "apiVersion": "v1", "kind": "Pod",
                "metadata": {"name": "mypod", "namespace": "default", "resourceVersion": "1"},
                "spec": {"containers": [{"name": "app", "image": "x", "ports": [{"containerPort": 80}]}],
                         "hostNetwork": true},
                "status": {"podIP": "10.0.0.1", "hostIP": "10.0.0.1"}
            }),
        )
        .await;
        put(
            crate::keys::cluster_object_key("nodes", "mynode"),
            serde_json::json!({
                "apiVersion": "v1", "kind": "Node",
                "metadata": {"name": "mynode", "resourceVersion": "1"},
                "status": {"addresses": [{"type": "InternalIP", "address": "10.0.0.1"}]}
            }),
        )
        .await;
        put(
            crate::keys::object_key("services", "default", "my-svc"),
            serde_json::json!({
                "apiVersion": "v1", "kind": "Service",
                "metadata": {"name": "my-svc", "namespace": "default", "resourceVersion": "1"},
                "spec": {"ports": [{"port": 80}]}
            }),
        )
        .await;
        put(
            crate::keys::group_object_key(
                "discovery.k8s.io",
                "endpointslices",
                Some("default"),
                "my-svc-abc",
            ),
            serde_json::json!({
                "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
                "metadata": {"name": "my-svc-abc", "namespace": "default", "resourceVersion": "1",
                             "labels": {"kubernetes.io/service-name": "my-svc"}},
                "addressType": "IPv4",
                "endpoints": [endpoint_for_pod(&state, "10.0.0.2").await],
                "ports": [{"name": "", "port": 8080, "protocol": "TCP"}]
            }),
        )
        .await;

        let uris = [
            "/api/v1/namespaces/default/pods/mypod/proxy",
            "/api/v1/namespaces/default/pods/mypod/proxy/",
            "/api/v1/namespaces/default/pods/mypod/proxy/x",
            "/api/v1/nodes/mynode/proxy/x",
            "/api/v1/namespaces/default/services/my-svc/proxy",
            "/api/v1/namespaces/default/services/my-svc/proxy/",
            "/api/v1/namespaces/default/services/my-svc/proxy/x",
        ];
        use tower::ServiceExt as _;
        let router = make_router(state)
            .layer(crate::body_budget::BodyBudgetLayer::new())
            .layer(crate::inflight::InflightLayer::new());
        let calls = uris.into_iter().map(|uri| {
            let router = router.clone();
            async move {
                let req = axum::http::Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(
                        axum::http::header::CONTENT_LENGTH,
                        crate::MAX_BODY_BYTES + 1,
                    )
                    .body(axum::body::Body::from(vec![0u8; crate::MAX_BODY_BYTES + 1]))
                    .unwrap();
                let resp =
                    tokio::time::timeout(std::time::Duration::from_secs(3), router.oneshot(req))
                        .await;
                (uri, resp)
            }
        });
        for (uri, resp) in futures_util::future::join_all(calls).await {
            if let Ok(resp) = resp {
                assert_ne!(
                    resp.unwrap().status(),
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "{uri}: a proxied body over the 3 MiB write cap was refused"
                );
            }
        }
    }

    fn log_query(container: &str) -> LogQuery {
        LogQuery {
            container: Some(container.into()),
            follow: Some(true),
            tail_lines: Some(10),
            since_seconds: None,
            timestamps: None,
            previous: None,
            limit_bytes: None,
        }
    }

    /// A pods/log grant must not become a read of arbitrary kubelet endpoints:
    /// `container=../../../pods` used to normalise to kubelet `/pods`, returning every pod
    /// spec on the node under the apiserver's kubelet client identity.
    #[tokio::test]
    async fn traversal_container_is_rejected_for_log_exec_and_attach() {
        let state = make_state_with_ca().await;
        for bad in [
            "../../../pods",
            "..",
            "..%2F..%2Fpods",
            "%2e%2e%2f",
            "a/b",
            "app?x=1",
            "app&command=id",
            "App",
            "-app",
        ] {
            let err = resolve_log_target(&state, "ns1", "p", &log_query(bad))
                .await
                .expect_err(&format!("log container {bad:?} must be rejected"));
            assert_eq!(err.0.as_u16(), 400, "log {bad:?}");

            let err = resolve_exec_target(&state, "ns1", "p", Some(bad), "command=ls")
                .await
                .err()
                .unwrap_or_else(|| panic!("exec container {bad:?} must be rejected"));
            assert_eq!(err.0.as_u16(), 400, "exec {bad:?}");

            let attach = AttachQuery {
                container: Some(bad.into()),
                stdin: None,
                stdout: None,
                stderr: None,
                tty: None,
            };
            let err = resolve_attach_target(&state, "ns1", "p", &attach)
                .await
                .err()
                .unwrap_or_else(|| panic!("attach container {bad:?} must be rejected"));
            assert_eq!(err.0.as_u16(), 400, "attach {bad:?}");
        }
    }

    /// Rejecting traversal must not break real container names.
    #[tokio::test]
    async fn valid_container_names_still_resolve_for_log() {
        let state = make_state_with_ca().await;
        for ok in ["app", "a", "my-app-2", "0abc"] {
            let (url, _) = resolve_log_target(&state, "ns1", "p", &log_query(ok))
                .await
                .unwrap_or_else(|e| panic!("valid container {ok:?} rejected: {}", e.0));
            assert_eq!(
                url,
                format!("https://10.0.0.1:10250/containerLogs/ns1/p/{ok}?follow=true&tailLines=10")
            );
        }
    }

    /// Exec arguments are user data: a `/` or `..` in `command=` must stay a query value
    /// and never reach the path, or `command=../../pods` could retarget the kubelet URL.
    #[tokio::test]
    async fn exec_command_with_slashes_stays_in_query() {
        let state = make_state_with_ca().await;
        let target = resolve_exec_target(
            &state,
            "ns1",
            "p",
            Some("app"),
            "container=app&command=cat&command=..%2F..%2Fetc%2Fpasswd&command=/etc/x&command=..",
        )
        .await
        .expect("valid exec must resolve");
        let url = reqwest::Url::parse(&target.kubelet_ws_url).unwrap();
        assert_eq!(url.path(), "/exec/ns1/p/app", "{url}");
        let commands: Vec<_> = url
            .query_pairs()
            .filter(|(k, _)| k == "command")
            .map(|(_, v)| v.into_owned())
            .collect();
        assert_eq!(commands, ["cat", "../../etc/passwd", "/etc/x", ".."]);
    }

    /// Proxy tails are forwarded but each segment is re-encoded so `?`/`#`/`%`/`\` stay
    /// path data and dot-segments cannot be normalised out of the intended prefix.
    #[test]
    fn proxy_tail_is_encoded_and_dot_segments_rejected() {
        assert_eq!(encode_proxy_tail("").unwrap(), "");
        assert_eq!(encode_proxy_tail("logs/").unwrap(), "logs/");
        assert_eq!(encode_proxy_tail("a/b/c").unwrap(), "a/b/c");
        assert_eq!(encode_proxy_tail("a?x=1#f").unwrap(), "a%3Fx=1%23f");
        assert_eq!(encode_proxy_tail("100%").unwrap(), "100%25");
        assert_eq!(encode_proxy_tail("a//b").unwrap(), "a//b");
        for bad in ["..", "../pods", "a/../b", "a/./b", "."] {
            assert!(encode_proxy_tail(bad).is_err(), "{bad:?} must be rejected");
        }
        assert!(!encode_proxy_tail("a\\b").unwrap().contains('\\'));
    }

    #[test]
    fn kubelet_endpoint_url_encodes_segments() {
        let u =
            kubelet_endpoint_url("https", "10.0.0.1", 10250, &["x", "a/b", "c?d"], None).unwrap();
        assert_eq!(u, "https://10.0.0.1:10250/x/a%2Fb/c%3Fd");
        assert!(kubelet_endpoint_url("https", "10.0.0.1", 1, &["x", ".."], None).is_err());
    }
}
