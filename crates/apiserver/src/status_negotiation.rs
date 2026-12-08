//! Content negotiation for error `Status` bodies, mirroring upstream's
//! `responsewriters.ErrorNegotiated` / `WriteObjectNegotiated`.
//!
//! Handlers, the auth layer and the 404 fallback all build error responses as JSON. This
//! outermost layer re-encodes those `Status` bodies according to the request's `Accept` header,
//! so every error path is negotiated in one place instead of per handler. Only responses
//! carrying the `status::ApiError` marker qualify; proxied backend bodies pass through verbatim:
//!
//! * the first acceptable clause (by `q`, then specificity) among JSON, YAML and protobuf wins;
//!   `*/*` and `application/*` pick JSON, the first serializer upstream registers;
//! * clauses carrying `as=`/`g=`/`v=` (Table, PartialObjectMetadata) are skipped, as
//!   `DefaultEndpointRestrictions` does not allow media-type transforms;
//! * when no clause is acceptable the original status code is kept and the Status is written
//!   as indented JSON, like upstream's `WriteRawJSON` fallback.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use u7s_proto_generated::k8s::io::apimachinery::pkg::apis::meta::v1 as meta_v1;

const PROTOBUF: &str = "application/vnd.kubernetes.protobuf";
const MAX_ERROR_BODY: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Negotiated {
    Json,
    Protobuf,
    Yaml,
    Unsatisfiable,
}

struct Clause<'a> {
    media: &'a str,
    q: f32,
    specificity: u8,
}

fn negotiate(accept: &str) -> Negotiated {
    if accept.trim().is_empty() {
        return Negotiated::Json;
    }
    let mut clauses: Vec<Clause> = Vec::new();
    for raw in accept.split(',') {
        let mut parts = raw.split(';');
        let media = parts.next().unwrap_or("").trim();
        let mut q = 1.0_f32;
        let mut transform = false;
        for p in parts {
            let Some((k, v)) = p.split_once('=') else {
                continue;
            };
            match k.trim() {
                "q" => q = v.trim().parse().unwrap_or(1.0),
                "as" | "g" | "v" => transform = true,
                _ => {}
            }
        }
        if transform || q <= 0.0 {
            continue;
        }
        let specificity = match media {
            "*/*" => 0,
            m if m.ends_with("/*") => 1,
            _ => 2,
        };
        clauses.push(Clause {
            media,
            q,
            specificity,
        });
    }
    clauses.sort_by(|a, b| {
        b.q.partial_cmp(&a.q)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.specificity.cmp(&a.specificity))
    });
    for c in clauses {
        match c.media {
            PROTOBUF => return Negotiated::Protobuf,
            "application/yaml" => return Negotiated::Yaml,
            "application/json" | "application/*" | "*/*" => return Negotiated::Json,
            _ => {}
        }
    }
    Negotiated::Unsatisfiable
}

fn jstr(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn ji32(v: &serde_json::Value, key: &str) -> Option<i32> {
    v.get(key)
        .and_then(|x| x.as_i64())
        .and_then(|n| i32::try_from(n).ok())
}

fn encode_status_proto(v: &serde_json::Value) -> Vec<u8> {
    use prost::Message;
    let metadata = v.get("metadata").map(|m| meta_v1::ListMeta {
        resource_version: jstr(m, "resourceVersion"),
        r#continue: jstr(m, "continue"),
        remaining_item_count: m.get("remainingItemCount").and_then(|x| x.as_i64()),
        ..Default::default()
    });
    let details = v.get("details").map(|d| meta_v1::StatusDetails {
        name: jstr(d, "name"),
        group: jstr(d, "group"),
        kind: jstr(d, "kind"),
        uid: jstr(d, "uid"),
        causes: d
            .get("causes")
            .and_then(|c| c.as_array())
            .map(|a| {
                a.iter()
                    .map(|c| meta_v1::StatusCause {
                        reason: jstr(c, "reason"),
                        message: jstr(c, "message"),
                        field: jstr(c, "field"),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        retry_after_seconds: ji32(d, "retryAfterSeconds"),
    });
    let status = meta_v1::Status {
        metadata,
        status: jstr(v, "status"),
        message: jstr(v, "message"),
        reason: jstr(v, "reason"),
        details,
        code: ji32(v, "code"),
    };
    crate::proto::encode_k8s_envelope("Status", "v1", status.encode_to_vec())
}

fn yaml_scalar(s: &str, indent: usize, out: &mut String) {
    let lower = s.to_ascii_lowercase();
    let non_string = matches!(
        lower.as_str(),
        "" | "~" | "null" | "true" | "false" | "yes" | "no" | "on" | "off" | "y" | "n"
    ) || s.parse::<f64>().is_ok()
        || lower.starts_with("0x")
        || s.starts_with('.');
    let has_control = s.chars().any(|c| c.is_control() && c != '\n');
    if non_string || has_control || s.ends_with('\n') {
        out.push_str(&serde_json::to_string(s).expect("a string serializes"));
    } else if s.contains('\n') && !s.starts_with([' ', '\n']) {
        out.push_str("|-");
        for line in s.split('\n') {
            out.push('\n');
            if !line.is_empty() {
                out.push_str(&" ".repeat(indent + 2));
                out.push_str(line);
            }
        }
    } else if s.starts_with(|c: char| " -?:,[]{}#&*!|>'\"%@`".contains(c))
        || s.ends_with(' ')
        || s.ends_with(':')
        || s.contains(": ")
        || s.contains(" #")
        || s.contains('\n')
    {
        out.push('\'');
        out.push_str(&s.replace('\'', "''"));
        out.push('\'');
    } else {
        out.push_str(s);
    }
}

fn yaml_inline(v: &serde_json::Value, indent: usize, out: &mut String) {
    use serde_json::Value;
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(&b.to_string()),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => yaml_scalar(s, indent, out),
        Value::Array(_) => out.push_str("[]"),
        Value::Object(_) => out.push_str("{}"),
    }
}

fn yaml_block(v: &serde_json::Value, indent: usize, out: &mut String) {
    use serde_json::Value;
    let pad = " ".repeat(indent);
    match v {
        Value::Object(m) if !m.is_empty() => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            for k in keys {
                out.push_str(&pad);
                yaml_scalar(k, indent, out);
                out.push(':');
                match &m[k] {
                    Value::Object(c) if !c.is_empty() => {
                        out.push('\n');
                        yaml_block(&m[k], indent + 2, out);
                    }
                    Value::Array(c) if !c.is_empty() => {
                        out.push('\n');
                        yaml_block(&m[k], indent, out);
                    }
                    scalar => {
                        out.push(' ');
                        yaml_inline(scalar, indent, out);
                        out.push('\n');
                    }
                }
            }
        }
        Value::Array(a) if !a.is_empty() => {
            for item in a {
                out.push_str(&pad);
                out.push_str("- ");
                match item {
                    Value::Object(m) if !m.is_empty() => {
                        let mut buf = String::new();
                        yaml_block(item, indent + 2, &mut buf);
                        out.push_str(&buf[indent + 2..]);
                    }
                    _ => {
                        yaml_inline(item, indent, out);
                        out.push('\n');
                    }
                }
            }
        }
        _ => {
            out.push_str(&pad);
            yaml_inline(v, indent, out);
            out.push('\n');
        }
    }
}

/// Mirrors sigs.k8s.io/yaml `JSONToYAML`: sorted keys, 2-space maps, unindented sequences.
fn encode_status_yaml(v: &serde_json::Value) -> Vec<u8> {
    let mut out = String::new();
    yaml_block(v, 0, &mut out);
    out.into_bytes()
}

pub(crate) async fn negotiate_errors(req: Request, next: Next) -> Response {
    let accept = req
        .headers()
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    let negotiated = negotiate(&accept);
    let resp = next.run(req).await;
    if negotiated == Negotiated::Json
        || !resp.status().is_client_error() && !resp.status().is_server_error()
        || resp.extensions().get::<crate::status::ApiError>().is_none()
    {
        return resp;
    }
    if hyper::body::Body::size_hint(resp.body())
        .upper()
        .is_none_or(|n| n > MAX_ERROR_BODY as u64)
    {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_ERROR_BODY)
        .await
        .expect("body size was bounded by its size hint");
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let (content_type, out) = match negotiated {
        Negotiated::Protobuf => (PROTOBUF, encode_status_proto(&status)),
        Negotiated::Yaml => ("application/yaml", encode_status_yaml(&status)),
        _ => (
            "application/json",
            serde_json::to_vec_pretty(&status).expect("a parsed JSON value serializes"),
        ),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    Response::from_parts(parts, Body::from(out))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::status::Status;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use prost::Message;
    use tower::ServiceExt as _;

    async fn missing() -> crate::status::StatusError {
        Status::not_found("", "pods", "web")
    }

    async fn throttled() -> crate::status::StatusError {
        Status::too_many_requests_retry_after("slow down".into(), 7)
    }

    fn app() -> Router {
        Router::new()
            .route("/missing", get(missing))
            .route("/throttled", get(throttled))
            .layer(axum::middleware::from_fn(negotiate_errors))
    }

    async fn call(
        path: &str,
        accept: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut b = HttpRequest::builder().uri(path);
        if let Some(a) = accept {
            b = b.header("accept", a);
        }
        let resp = app().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = resp.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (parts.status, parts.headers, bytes.to_vec())
    }

    fn decode_status(body: &[u8]) -> meta_v1::Status {
        assert_eq!(
            &body[..4],
            &[0x6b, 0x38, 0x73, 0x00],
            "k8s protobuf magic prefix"
        );
        #[derive(prost::Message)]
        struct TypeMeta {
            #[prost(string, optional, tag = "1")]
            api_version: Option<String>,
            #[prost(string, optional, tag = "2")]
            kind: Option<String>,
        }
        #[derive(prost::Message)]
        struct Unknown {
            #[prost(message, optional, tag = "1")]
            type_meta: Option<TypeMeta>,
            #[prost(bytes = "vec", optional, tag = "2")]
            raw: Option<Vec<u8>>,
        }
        let u = Unknown::decode(&body[4..]).expect("Unknown envelope decodes");
        let tm = u.type_meta.unwrap();
        assert_eq!(tm.kind.as_deref(), Some("Status"));
        assert_eq!(tm.api_version.as_deref(), Some("v1"));
        meta_v1::Status::decode(u.raw.unwrap().as_slice()).expect("Status decodes")
    }

    pub(crate) async fn assert_oversize_status_is_protobuf(resp: Response) {
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            PROTOBUF,
            "a protobuf client must get a protobuf Status, not an empty body"
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let s = decode_status(&body);
        assert_eq!(s.reason.as_deref(), Some("RequestEntityTooLarge"));
        assert_eq!(s.code, Some(413));
        assert_eq!(
            s.message.as_deref(),
            Some(
                format!(
                    "Request entity too large: limit is {}",
                    crate::MAX_BODY_BYTES
                )
                .as_str()
            )
        );
    }

    // A protobuf-only client (client-go configured for protobuf, no JSON fallback) cannot
    // decode a JSON error: it would see a decode failure instead of the NotFound it must match.
    #[tokio::test]
    async fn protobuf_only_client_gets_a_decodable_protobuf_status() {
        let (code, headers, body) =
            call("/missing", Some("application/vnd.kubernetes.protobuf")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
        let s = decode_status(&body);
        assert_eq!(s.reason.as_deref(), Some("NotFound"));
        assert_eq!(s.status.as_deref(), Some("Failure"));
        assert_eq!(s.code, Some(404));
        assert_eq!(s.message.as_deref(), Some("pods \"web\" not found"));
        let d = s.details.unwrap();
        assert_eq!(d.name.as_deref(), Some("web"));
        assert_eq!(d.kind.as_deref(), Some("pods"));
    }

    // The kubelet/client-go default lists protobuf first; the error must follow that preference.
    #[tokio::test]
    async fn protobuf_preferred_over_json_in_accept_list() {
        let (_, headers, body) = call(
            "/missing",
            Some("application/vnd.kubernetes.protobuf, application/json"),
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
        decode_status(&body);
    }

    // q-values rank clauses: a client that prefers JSON must not get protobuf.
    #[tokio::test]
    async fn json_with_higher_q_wins_over_protobuf() {
        let (_, headers, body) = call(
            "/missing",
            Some("application/vnd.kubernetes.protobuf;q=0.5, application/json;q=0.9"),
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["reason"], "NotFound");
    }

    // Retry-After and the retryAfterSeconds field must survive re-encoding, or client-go's
    // rate-limit backoff loses its hint.
    #[tokio::test]
    async fn protobuf_status_keeps_retry_after_header_and_field() {
        let (code, headers, body) =
            call("/throttled", Some("application/vnd.kubernetes.protobuf")).await;
        assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers[header::RETRY_AFTER], "7");
        assert_eq!(
            decode_status(&body).details.unwrap().retry_after_seconds,
            Some(7)
        );
    }

    // Wildcards and absent Accept pick JSON, the first serializer upstream registers.
    #[tokio::test]
    async fn wildcard_and_missing_accept_stay_json() {
        for accept in [
            None,
            Some("*/*"),
            Some("application/*"),
            Some("application/json"),
        ] {
            let (_, headers, body) = call("/missing", accept).await;
            assert_eq!(
                headers[header::CONTENT_TYPE],
                "application/json",
                "{accept:?}"
            );
            serde_json::from_slice::<serde_json::Value>(&body).unwrap();
        }
    }

    // Table clauses (`as=`) are not honoured for errors; the next clause decides.
    #[tokio::test]
    async fn transform_clauses_are_skipped_for_errors() {
        let (_, headers, _) = call(
            "/missing",
            Some(
                "application/json;as=Table;g=meta.k8s.io;v=v1, application/vnd.kubernetes.protobuf",
            ),
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
    }

    // Upstream falls back to indented JSON with the original status code when nothing is
    // acceptable, so the client still sees why the request failed rather than a bare 406.
    #[tokio::test]
    async fn unsatisfiable_accept_keeps_status_and_writes_indented_json() {
        let (code, headers, body) = call("/missing", Some("text/plain")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let text = String::from_utf8(body).unwrap();
        assert!(
            text.contains("\n  \"reason\""),
            "indented like WriteRawJSON: {text}"
        );
    }

    const BACKEND_STATUS: &str =
        r#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404}"#;

    async fn proxied_backend_status() -> axum::response::Response {
        axum::response::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(BACKEND_STATUS))
            .unwrap()
    }

    async fn oversize_error() -> axum::response::Response {
        let body = format!(
            r#"{{"kind":"Status","message":"{}"}}"#,
            "x".repeat(MAX_ERROR_BODY)
        );
        crate::status::mark_api_error(
            axum::response::Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    }

    async fn get_protobuf(app: Router, path: &str) -> axum::response::Response {
        app.oneshot(
            HttpRequest::builder()
                .uri(path)
                .header("accept", "application/vnd.kubernetes.protobuf")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    // A backend behind the aggregation/pod/service/node proxy owns its error body; re-encoding
    // it would hand a protobuf client bytes the backend never sent.
    #[tokio::test]
    async fn proxied_backend_status_is_passed_through_verbatim_under_protobuf_accept() {
        let app = Router::new()
            .route("/proxied", get(proxied_backend_status))
            .layer(axum::middleware::from_fn(negotiate_errors));
        let resp = get_protobuf(app, "/proxied").await;
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], BACKEND_STATUS.as_bytes());
    }

    // The marker must survive the error constructors, or negotiation silently stops working.
    #[tokio::test]
    async fn apiserver_generated_404_stays_protobuf_under_protobuf_accept() {
        let resp = get_protobuf(app(), "/missing").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], PROTOBUF);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        decode_status(&bytes);
    }

    // An error body over the cap must reach the client as the original JSON, not an empty 500
    // that hides why the request failed.
    #[tokio::test]
    async fn oversize_error_body_passes_through_unchanged() {
        let app = Router::new()
            .route("/huge", get(oversize_error))
            .layer(axum::middleware::from_fn(negotiate_errors));
        let resp = get_protobuf(app, "/huge").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.len() > MAX_ERROR_BODY);
    }

    // `kubectl get -o yaml`-style clients asking for application/yaml must get a YAML Status
    // (sorted keys, unindented sequences) they can parse, not JSON labelled application/json.
    #[tokio::test]
    async fn yaml_client_gets_a_yaml_status_with_yaml_content_type() {
        let (code, headers, body) = call("/missing", Some("application/yaml")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], "application/yaml");
        let text = String::from_utf8(body).unwrap();
        assert!(
            text.starts_with("apiVersion: v1\ncode: 404\ndetails:\n  kind: pods\n  name: web\n"),
            "{text}"
        );
        assert!(
            text.contains("\nmessage: pods \"web\" not found\n"),
            "{text}"
        );
        assert!(
            text.ends_with("reason: NotFound\nstatus: Failure\n"),
            "{text}"
        );
    }

    #[test]
    fn yaml_encoding_matches_jsontoyaml_shapes() {
        let v = serde_json::json!({
            "kind": "Status",
            "metadata": {},
            "message": "a: b",
            "details": {"causes": [{"reason": "FieldValueInvalid", "field": "x", "message": "true"}]},
            "code": 422,
        });
        assert_eq!(
            String::from_utf8(encode_status_yaml(&v)).unwrap(),
            "code: 422\ndetails:\n  causes:\n  - field: x\n    message: \"true\"\n    reason: FieldValueInvalid\nkind: Status\nmessage: 'a: b'\nmetadata: {}\n"
        );
    }

    #[test]
    fn negotiation_table() {
        assert_eq!(negotiate(""), Negotiated::Json);
        assert_eq!(negotiate("application/yaml"), Negotiated::Yaml);
        assert_eq!(negotiate("application/yaml, */*;q=0.1"), Negotiated::Yaml);
        assert_eq!(
            negotiate("application/yaml;q=0.5, application/json"),
            Negotiated::Json
        );
        assert_eq!(negotiate("text/plain"), Negotiated::Unsatisfiable);
        assert_eq!(
            negotiate("*/*, application/vnd.kubernetes.protobuf"),
            Negotiated::Protobuf,
            "an exact match outranks a wildcard at equal q"
        );
    }
}
