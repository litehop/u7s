use axum::http::{HeaderMap, StatusCode};
use bytes::Bytes;
use u7s_store::StoreError;

use crate::{
    proto,
    status::{Status, StatusError},
};

/// Validates a filesystem path supplied at the CLI boundary.
/// Rejects paths containing `..` components to prevent traversal.
/// Returns the path unchanged if valid.
pub fn validate_cli_path(path: &std::path::Path) -> anyhow::Result<&std::path::Path> {
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            return Err(anyhow::anyhow!(
                "path '{}' contains '..' which is not allowed",
                path.display()
            ));
        }
    }
    Ok(path)
}

/// Map a `StoreError` to the corresponding HTTP `StatusCode`.
///
/// Handlers that need a richer error message (including resource name/kind) call
/// the local `store_err(err, name, kind)` wrapper in their own module.  This
/// function covers the status-code portion and is shared via `util`.
pub(crate) fn store_err_to_status(e: &StoreError) -> StatusCode {
    match e {
        StoreError::NotFound { .. } => StatusCode::NOT_FOUND,
        StoreError::AlreadyExists { .. } => StatusCode::CONFLICT,
        StoreError::RevisionMismatch { .. } => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Extract the `Content-Type` header value as a `&str`.
/// Returns `""` when the header is absent or not valid UTF-8.
pub(crate) fn content_type(headers: &HeaderMap) -> &str {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Build the precise 4xx error for a request body that was detected as k8s protobuf (either
/// the magic prefix was present, or an inner decode step had already committed to treating the
/// body as protobuf) but could not be decoded. When `warn` is true, also logs the same details
/// at `warn` — the request's `request_id` is attached automatically via the enclosing tracing
/// span set up in `content_type.rs`.
///
/// `warn` must be false for callers that discard the returned `Err` on purpose (DeleteOptions
/// parsing, the Scale decoder — see `extract_body_quiet`): logging there would fire on every
/// real client's protobuf DELETE and bury the signal from bodies where this error actually
/// reaches the client.
///
/// Returning this instead of the original bytes is the whole point: previously, undecodable
/// bytes flowed straight into `Object::from_bytes`, which reported the generic and misleading
/// `invalid JSON: expected value at line 1 column 1` — indistinguishable from a dozen unrelated
/// failure modes and useless for finding out *why* the decode failed.
fn undecodable_proto_body(
    stage: &str,
    detail: &str,
    bytes: &Bytes,
    content_type: &str,
    warn: bool,
) -> StatusError {
    let body_len = bytes.len();
    let prefix_len = body_len.min(16);
    let first_16_bytes = bytes[..prefix_len]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if warn {
        tracing::warn!(
            stage = %stage,
            detail = %detail,
            content_type = %content_type,
            body_len,
            first_16_bytes = %first_16_bytes,
            "undecodable protobuf request body"
        );
    }
    Status::bad_request(format!(
        "cannot decode protobuf-encoded request body: {stage} decode failed: {detail}; \
         content-type={content_type:?}; body_len={body_len}; first_16_bytes={first_16_bytes}"
    ))
}

/// If the request body uses the Kubernetes protobuf encoding, decode it and return the embedded
/// raw payload as JSON bytes. Otherwise return the bytes unchanged.
///
/// kubectl sends core types (Namespace, ConfigMap, …) with contentType="" in the proto envelope
/// and a proto-encoded object in Unknown.raw. We decode those using type-specific decoders keyed
/// on the Kind from the envelope TypeMeta. For non-core types (CRDs, CRs), kubectl sends JSON
/// inside the envelope (or as plain JSON), which passes through unchanged.
///
/// This allows all write handlers to support both `application/json` and
/// `application/vnd.kubernetes.protobuf` without duplicating decode logic.
///
/// This is the strict, first-decode entry point: it errors on a protobuf Content-Type body with
/// no k8s magic prefix at all, not just on a body that has the prefix but fails a later decode
/// step. Upstream's request-body codec negotiation (`NegotiateInputSerializer` in
/// k8s.io/apiserver/pkg/endpoints/handlers/negotiation) picks the decoder strictly by
/// Content-Type and never sniffs the body; the protobuf `Serializer.Decode` it dispatches to
/// (k8s.io/apimachinery pkg/runtime/serializer/protobuf) requires the magic prefix
/// unconditionally, even when the bytes would otherwise parse as JSON. Matching that here means
/// a front-truncated or otherwise magic-prefix-less protobuf body gets the same precise 400 as
/// every other decode-failure stage, instead of silently falling through to the generic and
/// misleading `invalid JSON: expected value at line 1 column 1`.
///
/// Callers that re-check a body `extract_body` already decoded once (the CR-fallback
/// create/replace handlers) must use `extract_body_recheck` instead — see its doc comment.
/// Callers that discard the `Err` on purpose (DeleteOptions parsing, the Scale decoder) should
/// use `extract_body_quiet` so a body they don't care about doesn't warn on every request.
pub fn extract_body(bytes: &Bytes, content_type: &str) -> Result<Bytes, StatusError> {
    extract_body_impl(bytes, content_type, true, true)
}

/// Re-runs `extract_body`'s decode against a body that was already decoded once by an earlier
/// `extract_body` call in the same request.
///
/// `create_resource`/`replace_resource`/… (built-in kinds) call `extract_body` on the raw
/// request body first; when `lookup` misses (the kind is actually a CRD/CR), they forward the
/// *already-extracted* body — now plain JSON — to `create_cr`/`replace_cr`/… under the original
/// (still protobuf) Content-Type header, which calls `extract_body` again. That body never has
/// the k8s magic prefix (it's JSON now), so the strict `extract_body` would reject perfectly
/// good bytes a moment after accepting them. `extract_body_recheck` treats `NoMagicPrefix` as
/// the expected "already decoded" case instead of an error; every other failure mode is a real
/// decode failure and still returns the precise, loud error.
pub fn extract_body_recheck(bytes: &Bytes, content_type: &str) -> Result<Bytes, StatusError> {
    extract_body_impl(bytes, content_type, false, true)
}

/// Like `extract_body`, but never logs on failure.
///
/// For callers that discard the returned `Err` on purpose: DeleteOptions parsing across the
/// DELETE-family handlers (a malformed/undecodable body must never block a DELETE) and the
/// Scale subresource's decoder (Scale has no registered proto decoder of its own, so
/// `extract_body` legitimately cannot decode it and `decode_scale_body`/`scale_patch_impl` fall
/// back to their own proto decoder). Every real client's protobuf DELETE hits this path — the
/// loud `extract_body` would `warn!` on every one of them and bury the signal from bodies where
/// this error is actually surfaced to a client.
pub fn extract_body_quiet(bytes: &Bytes, content_type: &str) -> Result<Bytes, StatusError> {
    extract_body_impl(bytes, content_type, true, false)
}

fn extract_body_impl(
    bytes: &Bytes,
    content_type: &str,
    strict_no_magic: bool,
    warn: bool,
) -> Result<Bytes, StatusError> {
    if !content_type.starts_with("application/vnd.kubernetes.protobuf") {
        return Ok(bytes.clone());
    }
    let env = match proto::decode_k8s_proto_envelope_detailed(bytes) {
        Ok(e) => e,
        // No magic prefix on a re-check means this was never detected as protobuf in the first
        // place — a handler that already ran extract_body once and is re-checking the now-JSON
        // result against the original (still protobuf) Content-Type header. Not an error there;
        // see extract_body_recheck. On the strict (first-decode) path it is an error — see
        // extract_body's doc comment for why upstream treats it as one too.
        Err(proto::EnvelopeDecodeError::NoMagicPrefix) if !strict_no_magic => {
            return Ok(bytes.clone())
        }
        Err(e) => {
            let stage = if matches!(e, proto::EnvelopeDecodeError::NoMagicPrefix) {
                "no-magic-prefix"
            } else {
                "envelope"
            };
            return Err(undecodable_proto_body(
                stage,
                &e.to_string(),
                bytes,
                content_type,
                warn,
            ));
        }
    };
    // When contentType is explicitly JSON, raw is JSON — return as-is.
    if env.content_type == "application/json" {
        // A nested envelope is never legitimate: no handler decodes twice with strict
        // semantics, so the next (recheck) decode would unwrap it after the namespace guard
        // already judged the outer body.
        if proto::has_k8s_magic_prefix(&env.raw) {
            return Err(undecodable_proto_body(
                "nested-envelope",
                "JSON-typed Unknown.raw is itself a k8s protobuf envelope",
                bytes,
                content_type,
                warn,
            ));
        }
        return Ok(Bytes::from(env.raw));
    }
    // For all other cases (empty or explicit protobuf contentType), raw bytes are proto-encoded.
    // Try type-specific decoders first, using apiVersion to disambiguate kinds like "Event"
    // that exist in multiple API groups (core/v1 vs events.k8s.io/v1).
    if !env.kind.is_empty() {
        if let Some(json_val) =
            proto::decode_proto_by_kind_and_version(&env.kind, &env.api_version, &env.raw)
        {
            if let Ok(json_bytes) = serde_json::to_vec(&json_val) {
                return Ok(Bytes::from(json_bytes));
            }
        }
    }
    // Fallback: if raw bytes look like JSON (start with '{'), return them directly.
    // This handles non-core types that send JSON with empty contentType.
    // Reject if the JSON kind field contradicts the envelope kind (both non-empty and differ) —
    // a proto envelope whose TypeMeta says one kind but whose JSON payload claims another is a
    // spoofing attempt, not a legitimate body; rejecting it precisely (rather than returning the
    // original enveloped bytes for the JSON parser to choke on) still refuses the request, it
    // just says why.
    if env.raw.first() == Some(&b'{') {
        if !env.kind.is_empty() {
            if let Ok(obj) = serde_json::from_slice::<serde_json::Value>(&env.raw) {
                if let Some(json_kind) = obj["kind"].as_str() {
                    if !json_kind.is_empty() && json_kind != env.kind {
                        return Err(undecodable_proto_body(
                            "kind-mismatch",
                            &format!(
                                "envelope TypeMeta.kind={:?} but embedded JSON kind={:?}",
                                env.kind, json_kind
                            ),
                            bytes,
                            content_type,
                            warn,
                        ));
                    }
                }
            }
        }
        return Ok(Bytes::from(env.raw));
    }
    // Cannot decode: kind-specific decode failed (or the envelope carried no Kind at all) and
    // the raw payload is not JSON either.
    let detail = if env.kind.is_empty() {
        "envelope TypeMeta.kind is empty and the raw payload is not JSON".to_string()
    } else if proto::has_registered_decoder(&env.kind) {
        format!(
            "registered decoder for kind={:?} rejected the payload",
            env.kind
        )
    } else {
        format!(
            "no decoder registered for kind={:?} (apiVersion={:?})",
            env.kind, env.api_version
        )
    };
    Err(undecodable_proto_body(
        "kind-specific",
        &detail,
        bytes,
        content_type,
        warn,
    ))
}

/// Parse an optional `resourceVersion` string into an optional `u64`.
///
/// - `None`, `""`, or `"0"` → `Ok(None)` (unconditional write)
/// - any other              → parse as `u64`, error on failure
///
/// Only ever called from update/replace/patch handlers (create paths pass a hardcoded
/// `Some(0)` to `Store::put` directly, bypassing this function entirely). That split
/// matters: `Store::put`'s `Some(0)` means "create-only, must not exist", but a client
/// submitting `resourceVersion: "0"` on an Update means the opposite — real kube-apiserver
/// treats resourceVersion 0 on Update as "unconditional write", used by controllers/tests
/// that hold a possibly-stale object and want to force the write through regardless of the
/// current stored revision (e.g. sig-scheduling's node-status BeforeEach/AfterEach, which
/// sets `nodeCopy.ResourceVersion = "0"` before `UpdateStatus` specifically to bypass
/// conflict detection). So "0" must map to the same `None` (unconditional) as an absent
/// resourceVersion, not to `Some(0)` — mapping it to `Some(0)` made every such update
/// against an already-existing object fail with a spurious 409 AlreadyExists.
pub fn parse_resource_version(rv: Option<&str>) -> Result<Option<u64>, crate::status::StatusError> {
    match rv {
        None | Some("") | Some("0") => Ok(None),
        Some(s) => s
            .parse::<u64>()
            .map(Some)
            .map_err(|_| Status::bad_request(format!("invalid resourceVersion: {s}"))),
    }
}

const QUERY_REJECTION_PREFIX: &str = "Failed to deserialize query string: ";

/// Turns axum's plain-text 400 for an undecodable query string into a Status body, so clients
/// see a code and reason they can act on. A malformed `resourceVersion` becomes 422 Invalid
/// (upstream's `InterpretWatchError` of the storage versioner's `InvalidError`); any other
/// malformed parameter stays 400 BadRequest.
///
/// Called from the field-manager middleware rather than a layer of its own: every extra
/// middleware future adds frames to every request, and worker stacks are small. Callers
/// should `Box::pin` it so its body-buffering locals stay off the hot path.
pub async fn rewrite_query_rejection(
    query: &[(String, String)],
    resp: axum::response::Response,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let is_text = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/plain"));
    if !is_text {
        return resp;
    }
    let Ok(bytes) = axum::body::to_bytes(resp.into_body(), 4096).await else {
        return Status::bad_request("invalid query string".into()).into_response();
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some(err) = text.strip_prefix(QUERY_REJECTION_PREFIX) else {
        return (StatusCode::BAD_REQUEST, text.into_owned()).into_response();
    };
    if err.starts_with("resourceVersion") {
        let raw = query
            .iter()
            .find_map(|(k, v)| (k == "resourceVersion").then_some(v.as_str()))
            .unwrap_or_default();
        let reason = err.rsplit(": ").next().unwrap_or(err);
        return Status::unprocessable_entity(format!(
            "resourceVersion: Invalid value: \"{raw}\": {reason}"
        ))
        .into_response();
    }
    Status::bad_request(err.to_string()).into_response()
}

/// Deserializes a `watch` query parameter, accepting `1`/`0` as aliases for `true`/`false`.
///
/// kubectl and client-go historically send `?watch=1` in some code paths, and it's a
/// documented Kubernetes API accept form alongside `watch=true`. A plain `Option<bool>`
/// field only parses `"true"`/`"false"` (Rust's `bool::from_str`), so `?watch=1` fails
/// query-string deserialization and the request gets rejected with HTTP 400 before the
/// handler ever runs — even though `watch=true` for the exact same intent works fine.
///
/// Must be paired with `#[serde(default)]` on the field: serde's derive macro only
/// auto-defaults a missing `Option<T>` key to `None` when there's no `deserialize_with`;
/// adding `deserialize_with` alone would turn an absent `?watch` param into a hard error.
pub(crate) fn deserialize_watch_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct WatchBoolVisitor;

    impl serde::de::Visitor<'_> for WatchBoolVisitor {
        type Value = Option<bool>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("`true`, `false`, `1`, or `0`")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            parse_watch_value(v)
                .map(Some)
                .ok_or_else(|| E::invalid_value(serde::de::Unexpected::Str(v), &self))
        }
    }

    deserializer.deserialize_str(WatchBoolVisitor)
}

/// `?resourceVersion=` on list/watch/deletecollection: an empty value is unset, as upstream's
/// `ListOptions` treats `""`. A plain `Option<u64>` rejects it, and some clients send it empty.
/// Pair with `#[serde(default)]`.
pub(crate) fn deserialize_query_rv<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    match Option::<String>::deserialize(deserializer)?.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

/// The values the list/watch handlers accept for `?watch=`. The single definition shared
/// with the authorizer, so the verb RBAC checks is the verb the handler runs.
pub(crate) fn parse_watch_value(v: &str) -> Option<bool> {
    match v {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Gives a server-written object the identity every stored object carries: a fresh
/// `metadata.uid` and a `creationTimestamp`, each only when absent or empty so an existing
/// object keeps its identity across rewrites. Boot-time seeders write straight to the store,
/// bypassing create defaulting, so they must call this before `put`.
pub(crate) fn ensure_identity(body: &mut serde_json::Value, creation_timestamp: &str) {
    let meta = &mut body["metadata"];
    for (field, default) in [
        ("uid", uuid::Uuid::new_v4().to_string()),
        ("creationTimestamp", creation_timestamp.to_owned()),
    ] {
        if meta[field].as_str().is_none_or(str::is_empty) {
            meta[field] = serde_json::Value::String(default);
        }
    }
}

/// Returns the current UTC time formatted as RFC3339 (`YYYY-MM-DDThh:mm:ssZ`).
/// Uses only `std::time` — no chrono dependency.
pub fn utc_now_rfc3339() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    secs_to_rfc3339(secs as i64)
}

/// Convert a Unix timestamp (seconds since epoch, may be negative for pre-1970 dates) to an
/// RFC3339 string (`YYYY-MM-DDThh:mm:ssZ`). Uses only `std::time` — no chrono dependency.
///
/// The Kubernetes `metav1.Time`/`MicroTime` wire format allows any date from
/// `0001-01-01T00:00:00Z` onward (see proto comment), which is a negative Unix timestamp.
/// Must use `div_euclid`/`rem_euclid` rather than `/`/`%` — those truncate toward zero and
/// produce the wrong calendar day for negative `secs` (e.g. -1 would wrongly land on
/// 1970-01-01 instead of 1969-12-31).
pub fn secs_to_rfc3339(secs: i64) -> String {
    let secs_of_day = secs.rem_euclid(86400);
    let s = secs_of_day % 60;
    let m = (secs_of_day / 60) % 60;
    let h = (secs_of_day / 3600) % 24;
    let days = secs.div_euclid(86400); // days since 1970-01-01, may be negative

    let (year, month, day) = days_to_ymd(days);

    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Convert a Unix timestamp (seconds + nanoseconds) to an RFC3339 string with microsecond
/// precision (`YYYY-MM-DDThh:mm:ss.ffffffZ`).
///
/// Used for MicroTime fields (acquireTime, renewTime on Lease; eventTime on Event).
/// MicroTime carries nanoseconds in the proto wire but the Kubernetes API truncates to
/// microseconds — nanos / 1000. `secs` may be negative (pre-1970 dates are valid per the
/// MicroTime wire format).
pub fn secs_nanos_to_rfc3339_micro(secs: i64, nanos: i32) -> String {
    let date_time = secs_to_rfc3339(secs);
    // Truncate nanos to microseconds (6 decimal digits). nanos is 0..=999_999_999.
    let micros = nanos.max(0) / 1000;
    // date_time ends with 'Z'; insert the fractional part before it.
    let base = &date_time[..date_time.len() - 1]; // strip trailing 'Z'
    format!("{base}.{micros:06}Z")
}

/// Normalize an RFC3339 timestamp string to include microsecond precision.
///
/// client-go's `metav1.MicroTime` (used for `Event.eventTime`) and some Event
/// time field codecs require the fractional-seconds component to be present, e.g.
/// `2017-09-20T13:49:16.000000Z`.  Timestamps produced without sub-second parts
/// (`2017-09-20T13:49:16Z`) cause a parse error in client-go:
///   `parsing time "…Z" as "…000000Z07:00": cannot parse "Z" as ".000000"`.
///
/// This function appends `.000000` when the string is a bare RFC3339 timestamp
/// (19-char date-time part ending with `Z` or `+HH:MM`/`-HH:MM`) with no
/// fractional-seconds component already present.  Already-precise strings are
/// returned unchanged.  Non-timestamp strings (null, empty) are returned as-is.
pub fn normalize_rfc3339_to_micro(s: &str) -> String {
    // A bare second-precision RFC3339 with Z suffix looks like:
    //   "2017-09-20T13:49:16Z"  (20 chars, ends with 'Z', 'T' at index 10)
    // With +HH:MM offset:
    //   "2017-09-20T13:49:16+00:00"  (25 chars)
    // Already has fractional seconds if a '.' appears after the 'T'.
    if let Some(t_pos) = s.find('T') {
        let after_t = &s[t_pos + 1..];
        if !after_t.contains('.') {
            // No fractional seconds — insert `.000000` before the timezone suffix.
            // Find where the timezone starts: 'Z' or '+'/'-' after the time digits.
            if let Some(tz_pos) = after_t.find(['Z', '+', '-']) {
                let (date_time, tz) = s.split_at(t_pos + 1 + tz_pos);
                return format!("{date_time}.000000{tz}");
            }
        }
    }
    s.to_string()
}

/// Parse an RFC 3339 timestamp into Unix seconds, as Go's `time.Parse(time.RFC3339, ..)`
/// does: `YYYY-MM-DDThh:mm:ss[.f+](Z|z|±hh:mm)` with a calendar-valid date and in-range
/// time fields; anything else is `None`. Fractional seconds are dropped. Uses only `std`
/// — no chrono dependency, mirroring `secs_to_rfc3339`.
pub fn rfc3339_to_unix_secs(s: &str) -> Option<i64> {
    fn digits(b: &[u8]) -> Option<i64> {
        b.iter()
            .all(u8::is_ascii_digit)
            .then(|| b.iter().fold(0i64, |acc, d| acc * 10 + i64::from(d - b'0')))
    }
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = digits(&b[0..4])?;
    let month = digits(&b[5..7])?;
    let day = digits(&b[8..10])?;
    let hour = digits(&b[11..13])?;
    let minute = digits(&b[14..16])?;
    let second = digits(&b[17..19])?;
    let mut rest = &b[19..];
    if rest.first() == Some(&b'.') {
        let n = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        rest = &rest[1 + n..];
    }
    let offset_secs = match rest {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] => {
            let oh = digits(&[*h0, *h1])?;
            let om = digits(&[*m0, *m1])?;
            if oh > 23 || om > 59 {
                return None;
            }
            let off = oh * 3600 + om * 60;
            if *sign == b'+' {
                off
            } else {
                -off
            }
        }
        _ => return None,
    };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day < 1 || day > days_in_month || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = ymd_to_days(year, month, day);
    Some(days * 86400 + hour * 3600 + minute * 60 + second - offset_secs)
}

/// Inverse of `days_to_ymd`: proleptic-Gregorian year/month/day to days since 1970-01-01.
/// Howard Hinnant's `days_from_civil` (public domain) — see `days_to_ymd` for the matching
/// forward transform and the shared March-based-year rationale.
fn ymd_to_days(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400; // [0, 399]
    let mp = if month > 2 { month - 3 } else { month + 9 }; // [0, 11]
    let doy = (153 * mp + 2) / 5 + day - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

fn days_to_ymd(days: i64) -> (i64, i64, i64) {
    // Shift epoch from 1970-01-01 to 0000-03-01 so that the leap day (Feb 29)
    // falls at the end of each year in the shifted representation, eliminating
    // off-by-one errors when the leap year is not the first year of a 4-year block.
    // Algorithm: Howard Hinnant's civil_from_days (public domain).
    //
    // Days from 0000-03-01 proleptic Gregorian to 1970-01-01:
    //   = 719468
    let z = days + 719468;
    // `era` uses floor division (not `/`, which truncates toward zero) so dates before
    // 0000-03-01 proleptic Gregorian still resolve to the correct 400-year block. Not
    // reachable via the Kubernetes Time/MicroTime wire format (min year is 0001), but
    // keeping the canonical algorithm's negative-z branch avoids a silent trap door.
    let era = if z >= 0 {
        z / 146097
    } else {
        (z - 146096) / 146097
    };
    let doe = z - era * 146097; // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // year of era [0, 399]
    let y = yoe + era * 400; // year in proleptic calendar (March-based)
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year [0, 365]
    let mp = (5 * doy + 2) / 153; // month of year [0, 11] (March=0 .. February=11)
    let day = doy - (153 * mp + 2) / 5 + 1; // day of month [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 }; // convert to Jan=1..Dec=12
    let year = if month <= 2 { y + 1 } else { y }; // adjust year for Jan/Feb
    (year, month, day)
}

/// Resolves the dhat allocation-profiler backtrace depth from
/// `U7S_DHAT_BACKTRACE_DEPTH`, defaulting to 10 (dhat's own crate default) when
/// unset or unparsable. Depth 50 (this codebase's prior hardcoded default)
/// measured +82% wall-clock and +318% peak apiserver RSS on a full-suite
/// Conformance run versus un-profiled — almost entirely profiler overhead, not
/// real allocation growth — so deep-stack profiling for a focused
/// investigation is now an explicit operator opt-in via the env var rather
/// than a cost every profiled run pays by default.
pub fn resolve_dhat_backtrace_depth(raw: Option<&str>) -> usize {
    const DEFAULT_DEPTH: usize = 10;
    match raw {
        Some(raw) => raw.parse::<usize>().unwrap_or_else(|_| {
            eprintln!(
                "warning: U7S_DHAT_BACKTRACE_DEPTH={raw:?} is not a valid depth (usize) — using default of {DEFAULT_DEPTH}"
            );
            DEFAULT_DEPTH
        }),
        None => DEFAULT_DEPTH,
    }
}

/// Shared helpers for the Sentinel protobuf-decode completeness tests duplicated across every
/// `*_gen_adapter.rs` module: each one builds a message with every field set to a value no
/// zero/empty-elision check in a `gen_*_to_json`/`decode_*_proto_gen` function could mistake for
/// "unset" (see `u7s_sentinel::Sentinel`), decodes it through the real entry point, and asserts
/// every field name shows up somewhere in the resulting JSON. A name that never appears means
/// some function never reads that field from the decoded protobuf struct at all.
#[cfg(test)]
pub(crate) mod sentinel_test_util {
    use std::collections::BTreeSet;

    /// Recursively collects every leaf key path in a JSON value tree, joining nested object
    /// keys with '.'. Arrays contribute their elements' own leaf paths without an index: an
    /// array's length and content depend on how many synthetic elements a sentinel produced,
    /// so indexing would make the expected path set depend on that count instead of just on
    /// which fields exist.
    pub(crate) fn collect_leaf_paths(
        value: &serde_json::Value,
        prefix: &str,
        out: &mut BTreeSet<String>,
    ) {
        match value {
            serde_json::Value::Object(map) if !map.is_empty() => {
                for (k, v) in map {
                    let path = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    collect_leaf_paths(v, &path, out);
                }
            }
            serde_json::Value::Array(items) if !items.is_empty() => {
                for item in items {
                    collect_leaf_paths(item, prefix, out);
                }
            }
            _ => {
                out.insert(prefix.to_string());
            }
        }
    }

    /// True if `field` matches a leaf path exactly, or is the trailing (dotted) suffix of one —
    /// i.e. `field` names a real decoded *leaf*, not merely some struct's field name occurring
    /// anywhere in the tree. This is deliberately stricter than "any path segment matches
    /// anywhere": a bare `"mountPropagation"` used to pass the moment ANY leaf anywhere in the
    /// tree had that segment, even a same-named field on a completely unrelated struct several
    /// levels away — a dropped `VolumeMount.mountPropagation` was once masked by an unrelated
    /// struct's own field of the same name surviving decode, which is exactly the class of bug
    /// this tightening closes. Suffix matching still lets a bare field name stand in for its own
    /// full path when it happens to be unambiguous, but a caller that needs to pin a field to a
    /// specific nested struct (there are same-named leaves at different depths, e.g.
    /// `NetworkPolicySpec.podSelector` vs. nested `NetworkPolicyPeer.podSelector`) must spell out
    /// enough of the dotted path to disambiguate.
    fn has_field(leaf_paths: &BTreeSet<String>, field: &str) -> bool {
        let suffix = format!(".{field}");
        leaf_paths
            .iter()
            .any(|p| p == field || p.ends_with(&suffix))
    }

    /// Descriptor-derived expected keys for `roots`, with each of `blanked` (a dotted path from
    /// the root, e.g. `"spec.template"`) collapsed to just that path. A test that blanks a nested
    /// subtree after decode (because its own completeness is covered elsewhere) must collapse the
    /// same subtree here, so the key's presence is still demanded but its children are not.
    pub(crate) fn derived_expected_with_blanked(roots: &[&str], blanked: &[&str]) -> Vec<String> {
        let mut keys: BTreeSet<String> = crate::proto_descriptor::expected_json_keys_for(roots)
            .into_iter()
            .filter(|k| {
                !blanked
                    .iter()
                    .any(|b| k.strip_prefix(b).is_some_and(|rest| rest.starts_with('.')))
            })
            .collect();
        keys.extend(blanked.iter().map(|b| b.to_string()));
        keys.into_iter().collect()
    }

    /// Convention going forward: new sentinel-completeness tests should build `expected` from
    /// `proto_descriptor::expected_json_keys_for` (the descriptor-derived oracle) rather than
    /// hand-typing a list — a hand-written list is a second, independent transcription of the
    /// same `gen_*_to_json` function it is meant to check, so a field forgotten in both places
    /// passes silently. Hand-written lists remaining in the codebase are legacy; migrate them to
    /// the oracle opportunistically rather than adding new ones.
    pub(crate) fn assert_fields_present(leaf_paths: &BTreeSet<String>, expected: &[&str]) {
        let missing: Vec<&str> = expected
            .iter()
            .filter(|f| !has_field(leaf_paths, f))
            .copied()
            .collect();
        assert!(
            missing.is_empty(),
            "sentinel completeness: field(s) {missing:?} never appear in the decoded JSON — \
             add handling in the corresponding gen_*_to_json/decode_*_proto_gen function (or, if \
             the omission is deliberate, document why and drop the field from this test's \
             `expected` list)"
        );
    }

    /// Recursively collects the dotted key path of every object key whose value is a bare JSON
    /// `null`, skipping any key named in `allowed`. Kubernetes clients (and CRD schema
    /// validators) treat `"field": null` as semantically distinct from the key being absent —
    /// `null` means "explicitly cleared", absence means "not set". A `gen_*_to_json` function
    /// that unconditionally inserts a key instead of gating on `Option::is_some()` before
    /// insertion produces exactly this bug: the field never round-trips as "unset" again once a
    /// controller re-reads it.
    pub(crate) fn collect_null_paths(
        value: &serde_json::Value,
        prefix: &str,
        allowed: &[&str],
        out: &mut Vec<String>,
    ) {
        match value {
            serde_json::Value::Object(map) => {
                for (k, v) in map {
                    let path = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    if v.is_null() {
                        if !allowed.contains(&k.as_str()) {
                            out.push(path);
                        }
                    } else {
                        collect_null_paths(v, &path, allowed, out);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_null_paths(item, prefix, allowed, out);
                }
            }
            _ => {}
        }
    }

    /// Asserts a decoded object contains no stray explicit-`null` fields other than the
    /// caller's known/deliberate exceptions (e.g. ObjectMeta's `creationTimestamp`, which upstream
    /// `metav1.Time` always marshals as `null` rather than omitting when zero). Pair with a
    /// message built from `Default::default()` protobuf (every optional field unset) — any null
    /// found this way means a `gen_*_to_json` function inserts a key unconditionally instead of
    /// gating on the source `Option` being `Some`.
    pub(crate) fn assert_no_stray_nulls(decoded: &serde_json::Value, allowed_null_fields: &[&str]) {
        let mut offenders = Vec::new();
        collect_null_paths(decoded, "", allowed_null_fields, &mut offenders);
        assert!(
            offenders.is_empty(),
            "field(s) {offenders:?} serialize as explicit JSON null instead of being omitted \
             when unset — kube clients treat `field: null` as \"explicitly cleared\", not \"never \
             set\", so this corrupts round-tripped objects for any controller that distinguishes \
             the two; fix the gen_*_to_json function to skip inserting the key when the source \
             Option is None"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- resolve_dhat_backtrace_depth --

    /// Unset env var must fall back to dhat's own crate default (10), not the
    /// prior hardcoded 50 whose +82% wall-clock / +318% RSS tax on a
    /// full-suite Conformance run motivated making this an opt-in.
    #[test]
    fn resolve_dhat_backtrace_depth_defaults_to_ten_when_unset() {
        assert_eq!(resolve_dhat_backtrace_depth(None), 10);
    }

    /// An operator's explicit depth request (e.g. a focused deep-stack
    /// investigation) must be honored exactly, not silently clamped or
    /// re-defaulted.
    #[test]
    fn resolve_dhat_backtrace_depth_honors_explicit_value() {
        assert_eq!(resolve_dhat_backtrace_depth(Some("50")), 50);
    }

    /// A garbage value (typo, stray whitespace, negative number) must
    /// degrade to the safe default instead of panicking the apiserver at
    /// startup — a malformed env var should never be worse than not setting
    /// it at all.
    #[test]
    fn resolve_dhat_backtrace_depth_falls_back_to_default_on_garbage_input() {
        assert_eq!(resolve_dhat_backtrace_depth(Some("not-a-number")), 10);
        assert_eq!(resolve_dhat_backtrace_depth(Some("-5")), 10);
        assert_eq!(resolve_dhat_backtrace_depth(Some("")), 10);
    }

    // -- store_err_to_status --

    /// NotFound → 404. Any handler mapping StoreError to an HTTP status must use this
    /// so the code is in one place and cannot drift between handlers.
    #[test]
    fn store_err_to_status_not_found_is_404() {
        let e = StoreError::NotFound { key: "k".into() };
        assert_eq!(store_err_to_status(&e), StatusCode::NOT_FOUND);
    }

    #[test]
    fn store_err_to_status_already_exists_is_409() {
        let e = StoreError::AlreadyExists { key: "k".into() };
        assert_eq!(store_err_to_status(&e), StatusCode::CONFLICT);
    }

    #[test]
    fn store_err_to_status_revision_mismatch_is_409() {
        let e = StoreError::RevisionMismatch {
            expected: 1,
            current: 2,
        };
        assert_eq!(store_err_to_status(&e), StatusCode::CONFLICT);
    }

    // -- parse_resource_version --

    /// Explicit resourceVersion: "0" on an update must mean "unconditional write",
    /// the same as an absent resourceVersion — NOT `Some(0)`.
    ///
    /// `Store::put`'s `Some(0)` sentinel means "create-only, key must not exist". If
    /// this function mapped "0" to `Some(0)`, then a client update carrying an existing
    /// node's status with `resourceVersion: "0"` (the real-world pattern used by
    /// sig-scheduling's node-status e2e test to force a write past a possibly-stale
    /// local copy) would be rejected with a spurious 409 AlreadyExists against the node
    /// that plainly already exists.
    #[test]
    fn parse_resource_version_zero_is_unconditional_not_create_only() {
        assert_eq!(
            parse_resource_version(Some("0")).unwrap(),
            None,
            "resourceVersion \"0\" must parse the same as absent (unconditional update), \
             not as Some(0) (create-only) — else updates to existing objects wrongly 409"
        );
        assert_eq!(
            parse_resource_version(Some("0")).unwrap(),
            parse_resource_version(None).unwrap(),
            "\"0\" and absent resourceVersion must produce identical Store::put semantics"
        );
    }

    /// A real (non-zero) resourceVersion still enforces optimistic concurrency.
    #[test]
    fn parse_resource_version_nonzero_is_conditional() {
        assert_eq!(parse_resource_version(Some("42")).unwrap(), Some(42));
    }

    /// StoreError::NotFound must NOT expose the internal registry key path to clients.
    ///
    /// The internal key format ("/registry/pods/default/nginx") is an implementation
    /// detail that must not appear in client-facing error messages. Exposing it would
    /// help attackers understand the internal key structure and could aid path
    /// traversal or enumeration attacks.
    ///
    /// Handlers must use Status::not_found(group, resource, name) which produces the Kubernetes-
    /// standard format `pods "nginx" not found` instead of forwarding e.to_string().
    #[test]
    fn store_not_found_to_string_contains_internal_key() {
        // Confirm the raw StoreError message does contain the internal key — this is
        // intentional for logging. The test below verifies the handler-layer translation.
        let internal_key = "/registry/pods/default/nginx";
        let e = StoreError::NotFound {
            key: internal_key.to_owned(),
        };
        assert!(
            e.to_string().contains(internal_key),
            "StoreError::NotFound must include key for internal logging: {e}"
        );
    }

    /// The Kubernetes-compatible 404 message must NOT include the internal store key.
    ///
    /// This test enforces the conversion contract: handlers must call
    /// `Status::not_found(group, resource, name)` to produce the standard
    /// `pods "nginx" not found` format, not forward `e.to_string()`.
    #[test]
    fn status_not_found_does_not_leak_internal_key() {
        let internal_key = "/registry/pods/default/nginx";
        let resource_name = "nginx";

        let status_error = Status::not_found("", "pods", resource_name);
        let message = &status_error.1.message;

        // Must produce the Kubernetes-standard format.
        assert_eq!(
            message, "pods \"nginx\" not found",
            "not_found message must match Kubernetes format"
        );
        // Must NOT contain the internal store key path.
        assert!(
            !message.contains(internal_key),
            "client-facing 404 message must not expose internal store key '{internal_key}', got: {message}"
        );
        assert!(
            !message.contains("/registry/"),
            "client-facing 404 must not expose /registry/ prefix, got: {message}"
        );
    }

    // -- content_type --

    /// content_type returns the header value as a &str when present.
    /// All write handlers call this; if the header is missing an empty str must be returned
    /// (not a panic) so extract_body and detect_patch_type get a safe default.
    #[test]
    fn content_type_present() {
        let mut h = HeaderMap::new();
        h.insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        assert_eq!(content_type(&h), "application/json");
    }

    #[test]
    fn content_type_absent_returns_empty() {
        let h = HeaderMap::new();
        assert_eq!(content_type(&h), "");
    }

    /// secs_to_rfc3339 must produce correct date for a known epoch offset.
    /// 2024-01-01T00:00:00Z = 1704067200 seconds since epoch.
    #[test]
    fn rfc3339_known_date() {
        assert_eq!(secs_to_rfc3339(1_704_067_200), "2024-01-01T00:00:00Z");
    }

    /// secs_to_rfc3339 must handle the Unix epoch itself.
    #[test]
    fn rfc3339_epoch() {
        assert_eq!(secs_to_rfc3339(0), "1970-01-01T00:00:00Z");
    }

    /// secs_to_rfc3339 must handle a leap year correctly (2000 is a leap year).
    /// 2000-02-29T00:00:00Z = 951782400 seconds since epoch.
    #[test]
    fn rfc3339_leap_year_feb29() {
        assert_eq!(secs_to_rfc3339(951_782_400), "2000-02-29T00:00:00Z");
    }

    /// rfc3339_to_unix_secs must invert secs_to_rfc3339 exactly — the SA-token bound-object
    /// liveness check (auth.rs) parses a stored `deletionTimestamp` this way to compute how
    /// long ago an object was deleted; a wrong offset would make the 60s grace-period leeway
    /// either reject a token too early (breaking graceful pod shutdown) or accept a token
    /// long after it should have been invalidated.
    #[test]
    fn rfc3339_to_unix_secs_round_trips_with_secs_to_rfc3339() {
        for secs in [0i64, 1, 59, 3600, 86_399, 1_704_067_200, 951_782_400] {
            let s = secs_to_rfc3339(secs);
            assert_eq!(
                rfc3339_to_unix_secs(&s),
                Some(secs),
                "round-trip through secs_to_rfc3339({secs}) = {s:?} must recover {secs}"
            );
        }
    }

    /// rfc3339_to_unix_secs must reject strings that don't match the expected shape rather
    /// than panicking or silently returning a wrong value — a malformed or corrupted
    /// deletionTimestamp must not crash the auth path for every request.
    #[test]
    fn rfc3339_to_unix_secs_rejects_malformed_input() {
        assert_eq!(rfc3339_to_unix_secs(""), None);
        assert_eq!(rfc3339_to_unix_secs("not-a-timestamp"), None);
        assert_eq!(rfc3339_to_unix_secs("2024-01-01T00:00:00"), None); // missing 'Z'
    }

    /// Shared by the SA-liveness check, CSR expiry/duration math and pod deletion math, all of
    /// which previously rejected any non-`Z` timestamp a client sent; offsets must convert to
    /// the same instant as the UTC form, and impossible dates must not silently normalize.
    #[test]
    fn rfc3339_to_unix_secs_handles_offsets_fractions_and_range() {
        let utc = rfc3339_to_unix_secs("2027-01-15T08:00:00Z").unwrap();
        assert_eq!(rfc3339_to_unix_secs("2027-01-15T08:00:00z"), Some(utc));
        assert_eq!(rfc3339_to_unix_secs("2027-01-15T17:00:00+09:00"), Some(utc));
        assert_eq!(rfc3339_to_unix_secs("2027-01-15T02:30:00-05:30"), Some(utc));
        assert_eq!(
            rfc3339_to_unix_secs("2027-01-15T17:00:00.123456789+09:00"),
            Some(utc)
        );
        for bad in [
            "2027-13-15T08:00:00Z",
            "2027-00-15T08:00:00Z",
            "2027-01-32T08:00:00Z",
            "2027-02-29T08:00:00Z",
            "2027-01-15T24:00:00Z",
            "2027-01-15T08:60:00Z",
            "2027-01-15T08:00:60Z",
            "2027-01-15T08:00:00.Z",
            "2027-01-15T08:00:00+0900",
            "2027-01-15T08:00:00+24:00",
            "2027-01-15 08:00:00Z",
        ] {
            assert_eq!(rfc3339_to_unix_secs(bad), None, "{bad:?} must be rejected");
        }
        assert!(rfc3339_to_unix_secs("2028-02-29T00:00:00Z").is_some());
    }

    /// secs_to_rfc3339 must render pre-1970 (negative Unix seconds) dates correctly instead
    /// of dropping or corrupting them.
    ///
    /// Lease acquire/renew times and Job/CronJob condition times are legitimately any instant,
    /// including instants before the Unix epoch (e.g. the Go zero-value time.Time{} used by
    /// [sig-node] Lease conformance is year 0001, which is a large negative Unix timestamp).
    /// A naive `secs / 86400` / `secs % 86400` truncates toward zero and lands on the wrong
    /// calendar day for negative `secs` — this test fails if that regression is reintroduced.
    #[test]
    fn secs_to_rfc3339_negative_seconds_render_correct_pre_1970_date() {
        // -1 second is 1969-12-31T23:59:59Z, not 1970-01-01T00:00:00Z (which truncating
        // division toward zero would incorrectly produce).
        assert_eq!(
            secs_to_rfc3339(-1),
            "1969-12-31T23:59:59Z",
            "seconds=-1 must be one second before the epoch, not the epoch itself"
        );
        // Go's time.Time{}.Add(2s) (used by Lease conformance) is 0001-01-01T00:00:02Z,
        // which is -62135596798 as a Unix timestamp.
        assert_eq!(
            secs_to_rfc3339(-62_135_596_798),
            "0001-01-01T00:00:02Z",
            "pre-1970 MicroTime seconds must decode to the real calendar date, not be dropped \
             or wrap around to a nonsensical year"
        );
    }

    /// secs_to_rfc3339 must produce the correct calendar date across all leap-year boundary
    /// cases so that every emitted timestamp (creationTimestamp, lastTransitionTime, token expiry,
    /// table cells) is correct. Before the fix, dates in non-leap years that follow a leap year
    /// within a 4-year block were off by one day: e.g. 2001-09-09 was emitted as 2001-09-10,
    /// corrupting client-side timestamp comparisons and validation.
    #[test]
    fn secs_to_rfc3339_correct_across_leap_year_boundaries_so_emitted_timestamps_are_valid() {
        let cases: &[(&str, i64)] = &[
            // Unix epoch
            ("1970-01-01T00:00:00Z", 0),
            // Normal year mid-date (1970 is not a leap year)
            ("1970-06-15T00:00:00Z", 14_256_000),
            // Leap day: 2000-02-29 (2000 is a 400-yr leap year)
            ("2000-02-29T00:00:00Z", 951_782_400),
            // Mar 1 of a leap year (day after the leap day)
            ("2000-03-01T00:00:00Z", 951_868_800),
            // Jan 1 immediately after a leap year
            ("2001-01-01T00:00:00Z", 978_307_200),
            // The known-failing case: 2001-09-09 was decoded as 2001-09-10 before the fix.
            // Any timestamp emitted after a leap year within a 4-year block was wrong.
            ("2001-09-09T00:00:00Z", 999_993_600),
            // Another post-leap-year date (2001-12-31, last day of the year after 2000)
            ("2001-12-31T00:00:00Z", 1_009_756_800),
            // Leap day in a common-era century year (2024 is a regular leap year)
            ("2024-02-29T00:00:00Z", 1_709_164_800),
            // Mar 1 after 2024 leap day
            ("2024-03-01T00:00:00Z", 1_709_251_200),
            // Jan 1 of the year after 2024 leap year
            ("2025-01-01T00:00:00Z", 1_735_689_600),
            // 2024-01-01 (existing test value, kept for non-regression)
            ("2024-01-01T00:00:00Z", 1_704_067_200),
            // Far-future date: 2100-01-01 (2100 is NOT a leap year — divisible by 100 but not 400)
            ("2100-01-01T00:00:00Z", 4_102_444_800),
        ];
        for &(expected, secs) in cases {
            let got = secs_to_rfc3339(secs);
            assert_eq!(
                got, expected,
                "secs_to_rfc3339({secs}) = {got:?}, want {expected:?} — wrong date corrupts \
                 all apiserver-emitted timestamps (creationTimestamp/lastTransitionTime/token-expiry)"
            );
        }
    }

    // -- validate_cli_path --

    /// A normal absolute path without any `..` must be accepted unchanged.
    /// This is the common case: operator supplies a concrete path at startup.
    #[test]
    fn validate_cli_path_accepts_absolute() {
        let p = std::path::Path::new("/var/lib/u7s/ca.key");
        let result = validate_cli_path(p);
        assert!(
            result.is_ok(),
            "absolute path without '..' must be accepted"
        );
        assert_eq!(result.unwrap(), p);
    }

    /// A relative path without `..` must be accepted unchanged.
    /// Operators commonly supply relative paths like `./sa.key`.
    #[test]
    fn validate_cli_path_accepts_relative_without_dotdot() {
        let p = std::path::Path::new("./sa.key");
        let result = validate_cli_path(p);
        assert!(
            result.is_ok(),
            "relative path without '..' must be accepted"
        );
        assert_eq!(result.unwrap(), p);
    }

    /// A path with a `..` component must be rejected.
    /// This is the path-traversal attack vector CodeQL flagged: an operator (or
    /// attacker who controls CLI args) could supply `../../etc/passwd` to read
    /// outside the intended directory.
    #[test]
    fn validate_cli_path_rejects_dotdot() {
        let p = std::path::Path::new("/var/lib/u7s/../../etc/passwd");
        let result = validate_cli_path(p);
        assert!(
            result.is_err(),
            "path with '..' component must be rejected to prevent traversal"
        );
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains(".."),
            "error message must mention the traversal component, got: {msg}"
        );
    }

    /// utc_now_rfc3339 must return a plausible timestamp (after 2024-01-01).
    #[test]
    fn utc_now_is_recent() {
        let now = utc_now_rfc3339();
        // Must start with "20" for any year 2000+.
        assert!(now.starts_with("20"), "unexpected prefix: {now}");
        // Must be after 2024.
        assert!(
            now.as_str() >= "2024-01-01T00:00:00Z",
            "implausibly old: {now}"
        );
    }

    // -- normalize_rfc3339_to_micro --

    /// Bare RFC3339 (no fractional seconds) must gain `.000000` suffix.
    ///
    /// client-go's MicroTime codec requires the fractional part; without it,
    /// Event lifecycle conformance tests fail with "cannot parse Z as .000000".
    #[test]
    fn normalize_rfc3339_to_micro_appends_zeros_for_bare_z() {
        assert_eq!(
            normalize_rfc3339_to_micro("2017-09-20T13:49:16Z"),
            "2017-09-20T13:49:16.000000Z",
            "bare RFC3339 with Z suffix must gain .000000"
        );
    }

    /// Already-precise timestamps must be returned unchanged.
    ///
    /// Sub-microsecond precision from client-go must not be silently truncated.
    #[test]
    fn normalize_rfc3339_to_micro_leaves_precise_unchanged() {
        assert_eq!(
            normalize_rfc3339_to_micro("2017-09-20T13:49:16.123456Z"),
            "2017-09-20T13:49:16.123456Z",
            "timestamp with fractional seconds must not be modified"
        );
    }

    /// Zero-precision suffix (`.000000`) must be left unchanged (idempotent).
    #[test]
    fn normalize_rfc3339_to_micro_idempotent_on_zeros() {
        assert_eq!(
            normalize_rfc3339_to_micro("2017-09-20T13:49:16.000000Z"),
            "2017-09-20T13:49:16.000000Z",
            "already-normalized timestamp must not be double-suffixed"
        );
    }

    /// Timezone-offset variant must also gain `.000000` before the offset.
    #[test]
    fn normalize_rfc3339_to_micro_handles_tz_offset() {
        assert_eq!(
            normalize_rfc3339_to_micro("2017-09-20T13:49:16+05:30"),
            "2017-09-20T13:49:16.000000+05:30",
            "bare RFC3339 with numeric TZ offset must gain .000000 before offset"
        );
    }

    // -- secs_nanos_to_rfc3339_micro --

    /// secs_nanos_to_rfc3339_micro must produce microsecond precision from nanos.
    ///
    /// MicroTime carries nanoseconds in the proto wire; if nanos are discarded the
    /// Lease renewTime comparison in the conformance test fails because the stored
    /// timestamp has .000000 while the kubelet's value has actual sub-second precision.
    #[test]
    fn secs_nanos_to_rfc3339_micro_includes_nanos_as_microseconds() {
        assert_eq!(
            secs_nanos_to_rfc3339_micro(1_704_067_215, 123_456_000),
            "2024-01-01T00:00:15.123456Z",
            "nanos must be truncated to microseconds and included in the timestamp; \
             if absent, Lease renewTime precision is lost and conformance comparison fails"
        );
    }

    /// Zero nanos must produce .000000 suffix (not be dropped).
    #[test]
    fn secs_nanos_to_rfc3339_micro_zero_nanos_produces_zeros() {
        assert_eq!(
            secs_nanos_to_rfc3339_micro(1_704_067_200, 0),
            "2024-01-01T00:00:00.000000Z",
            "zero nanos must produce .000000 suffix — required by client-go MicroTime codec"
        );
    }

    /// A MicroTime with negative Unix seconds must decode to the correct pre-1970 RFC3339
    /// string, not be dropped (returning None/empty) and not silently truncated.
    ///
    /// [sig-node] Lease conformance sets AcquireTime/RenewTime using Go's zero-value
    /// time.Time{}.Add(2s), which is year 0001 — a large negative Unix timestamp. Dropping
    /// non-positive MicroTime seconds makes leader-election/heartbeat leases look never
    /// acquired, which is exactly the bug this guards against.
    #[test]
    fn secs_nanos_to_rfc3339_micro_negative_seconds_decode_not_drop() {
        assert_eq!(
            secs_nanos_to_rfc3339_micro(-62_135_596_798, 0),
            "0001-01-01T00:00:02.000000Z",
            "negative MicroTime seconds must produce the real pre-1970 timestamp; dropping it \
             makes the Lease look never-acquired"
        );
    }

    // ---------------------------------------------------------------------------
    // Wire-level integration tests — extract_body against kubectl wire fixtures
    //
    // These tests replicate the exact byte layout kubectl sends over the wire so
    // that the class of proto-decode bug that broke the smoke test (empty
    // contentType field in the Unknown envelope, raw bytes being proto-encoded
    // rather than JSON) cannot regress silently through unit tests.
    //
    // Fixture construction follows the documented wire format in proto.rs:
    //   magic[4] | Unknown{ field1=TypeMeta, field2=raw, field4=contentType }
    //
    // The helpers below duplicate the varint/length-delimited encoder that lives
    // in proto::tests so that these tests are self-contained with no non-test
    // code changes.
    // ---------------------------------------------------------------------------

    fn encode_varint(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
        out
    }

    fn encode_ld(field_number: u64, payload: &[u8]) -> Vec<u8> {
        let tag = (field_number << 3) | 2;
        let mut out = encode_varint(tag);
        out.extend_from_slice(&encode_varint(payload.len() as u64));
        out.extend_from_slice(payload);
        out
    }

    /// Encode a wire-type-0 (varint) field: bools and int32s in proto2 (e.g.
    /// APIServiceSpec.insecureSkipTLSVerify, .groupPriorityMinimum, .versionPriority).
    fn encode_varint_field(field_number: u64, value: u64) -> Vec<u8> {
        let tag = field_number << 3; // wire type 0
        let mut out = encode_varint(tag);
        out.extend_from_slice(&encode_varint(value));
        out
    }

    /// Build a k8s Unknown envelope with TypeMeta (field 1), raw (field 2), and optional
    /// contentType (field 4). Pass `content_type=None` to omit field 4, which is what kubectl
    /// does for core types like Namespace and ConfigMap (the smoke-test bug scenario).
    fn build_kubectl_proto_body(
        api_version: &[u8],
        kind: &[u8],
        raw: &[u8],
        content_type: Option<&[u8]>,
    ) -> Vec<u8> {
        const MAGIC: &[u8; 4] = &[0x6b, 0x38, 0x73, 0x00];

        let mut type_meta = encode_ld(1, api_version); // field 1 = apiVersion
        type_meta.extend_from_slice(&encode_ld(2, kind)); // field 2 = kind

        let mut unknown = encode_ld(1, &type_meta); // TypeMeta
        unknown.extend_from_slice(&encode_ld(2, raw)); // raw
        if let Some(ct) = content_type {
            unknown.extend_from_slice(&encode_ld(4, ct)); // contentType
        }

        let mut body = MAGIC.to_vec();
        body.extend_from_slice(&unknown);
        body
    }

    /// Build a proto-encoded ObjectMeta with name and optional namespace.
    fn build_object_meta(name: &[u8], namespace: Option<&[u8]>) -> Vec<u8> {
        let mut meta = encode_ld(1, name); // field 1 = name
        if let Some(ns) = namespace {
            meta.extend_from_slice(&encode_ld(3, ns)); // field 3 = namespace
        }
        meta.extend_from_slice(&encode_ld(8, &[])); // field 8 = creationTimestamp (empty Time{})
        meta
    }

    /// test_namespace_create_kubectl_wire_format
    ///
    /// kubectl create namespace test-ns sends:
    ///   Content-Type: application/vnd.kubernetes.protobuf
    ///   Body: magic + Unknown{ TypeMeta{v1/Namespace}, raw=proto(Namespace), contentType="" (absent) }
    ///
    /// extract_body must decode the nested proto-encoded Namespace and return JSON with the correct
    /// name. This is the exact wire pattern that caused the smoke CI failure — the server previously
    /// tried to JSON-parse the proto bytes (starting with 0x0a) and got "invalid JSON".
    #[test]
    fn test_namespace_create_kubectl_wire_format() {
        let obj_meta = build_object_meta(b"test-ns", None);
        let namespace_proto = encode_ld(1, &obj_meta); // Namespace.metadata = ObjectMeta

        // kubectl omits field 4 (contentType) for core types
        let body = build_kubectl_proto_body(b"v1", b"Namespace", &namespace_proto, None);
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&decoded).expect("extract_body must produce valid JSON");

        assert_eq!(json["kind"], "Namespace", "kind must be Namespace");
        assert_eq!(json["apiVersion"], "v1", "apiVersion must be v1");
        assert_eq!(
            json["metadata"]["name"], "test-ns",
            "name must survive proto decode — regression for smoke-test 'invalid JSON' failure"
        );
        assert!(
            json["metadata"]["creationTimestamp"].is_null(),
            "creationTimestamp must be null for kubectl compatibility"
        );
    }

    /// test_configmap_create_kubectl_wire_format
    ///
    /// kubectl create configmap test-cm --from-literal=key=value --namespace=test-ns sends:
    ///   Content-Type: application/vnd.kubernetes.protobuf
    ///   Body: magic + Unknown{ TypeMeta{v1/ConfigMap}, raw=proto(ConfigMap), contentType="" (absent) }
    ///
    /// extract_body must decode the nested proto-encoded ConfigMap and return JSON with name,
    /// namespace, and data intact. This exercises the same empty-contentType path as the Namespace
    /// test — a regression guard for the smoke CI failure on configmap creation.
    #[test]
    fn test_configmap_create_kubectl_wire_format() {
        let obj_meta = build_object_meta(b"test-cm", Some(b"test-ns"));

        // ConfigMap.data map entry: { key="key", value="value" }
        let mut data_entry = encode_ld(1, b"key");
        data_entry.extend_from_slice(&encode_ld(2, b"value"));

        let mut configmap_proto = encode_ld(1, &obj_meta); // field 1 = ObjectMeta
        configmap_proto.extend_from_slice(&encode_ld(2, &data_entry)); // field 2 = data entry

        // kubectl omits field 4 (contentType) for core types
        let body = build_kubectl_proto_body(b"v1", b"ConfigMap", &configmap_proto, None);
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&decoded).expect("extract_body must produce valid JSON");

        assert_eq!(json["kind"], "ConfigMap", "kind must be ConfigMap");
        assert_eq!(json["apiVersion"], "v1", "apiVersion must be v1");
        assert_eq!(
            json["metadata"]["name"], "test-cm",
            "name must survive proto decode"
        );
        assert_eq!(
            json["metadata"]["namespace"], "test-ns",
            "namespace must survive proto decode"
        );
        assert_eq!(
            json["data"]["key"], "value",
            "configmap data must survive proto decode"
        );
    }

    /// test_crd_apply_kubectl_wire_format
    ///
    /// kubectl apply --validate=false -f crd.yaml sends:
    ///   Content-Type: application/json
    ///   Body: plain JSON (kubectl uses JSON for apply, not proto)
    ///
    /// extract_body must pass the JSON body through unchanged when Content-Type is not protobuf.
    /// This verifies the apply path does not accidentally strip or corrupt CRD JSON.
    #[test]
    fn test_crd_apply_kubectl_wire_format() {
        let crd_json = serde_json::json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "CustomResourceDefinition",
            "metadata": { "name": "widgets.example.com" },
            "spec": {
                "group": "example.com",
                "names": { "kind": "Widget", "plural": "widgets" },
                "scope": "Namespaced",
                "versions": [{ "name": "v1", "served": true, "storage": true }]
            }
        });
        let body_bytes = serde_json::to_vec(&crd_json).unwrap();
        let bytes = Bytes::from(body_bytes.clone());

        let decoded = extract_body(&bytes, "application/json").unwrap();
        assert_eq!(
            decoded.as_ref(),
            body_bytes.as_slice(),
            "CRD JSON body must pass through extract_body unchanged"
        );

        // Confirm the JSON is still parseable and correct
        let parsed: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(parsed["kind"], "CustomResourceDefinition");
        assert_eq!(parsed["metadata"]["name"], "widgets.example.com");
    }

    /// test_cr_apply_kubectl_wire_format
    ///
    /// kubectl apply --validate=false -f cr.yaml sends:
    ///   Content-Type: application/json
    ///   Body: plain JSON (kubectl uses JSON for apply of custom resources, not proto)
    ///
    /// extract_body must pass the CR JSON through unchanged. This verifies that custom resource
    /// instances — which have no registered proto decoder — are handled correctly via the JSON
    /// passthrough path, not corrupted by a proto decode attempt.
    #[test]
    fn test_cr_apply_kubectl_wire_format() {
        let cr_json = serde_json::json!({
            "apiVersion": "example.com/v1",
            "kind": "Widget",
            "metadata": { "name": "my-widget", "namespace": "default" },
            "spec": { "color": "blue", "count": 3 }
        });
        let body_bytes = serde_json::to_vec(&cr_json).unwrap();
        let bytes = Bytes::from(body_bytes.clone());

        let decoded = extract_body(&bytes, "application/json").unwrap();
        assert_eq!(
            decoded.as_ref(),
            body_bytes.as_slice(),
            "CR JSON body must pass through extract_body unchanged"
        );

        let parsed: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(parsed["kind"], "Widget");
        assert_eq!(parsed["spec"]["color"], "blue");
    }

    /// test_extract_body_proto_with_explicit_json_content_type
    ///
    /// When kubectl sends a protobuf envelope but Unknown.contentType is "application/json",
    /// extract_body must return the raw bytes directly (they are already JSON). This path is
    /// taken for non-core types sent via protobuf where the inner encoding is JSON.
    #[test]
    fn test_extract_body_proto_with_explicit_json_content_type() {
        let inner_json =
            br#"{"apiVersion":"v1","kind":"Namespace","metadata":{"name":"ns-via-json"}}"#;

        // Build envelope with explicit contentType=application/json
        let body =
            build_kubectl_proto_body(b"v1", b"Namespace", inner_json, Some(b"application/json"));
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();
        let json: serde_json::Value = serde_json::from_slice(&decoded).expect("must be valid JSON");
        assert_eq!(
            json["metadata"]["name"], "ns-via-json",
            "inner JSON must be returned as-is when contentType=application/json"
        );
    }

    /// test_pod_create_kubectl_wire_format
    ///
    /// kubectl run nginx --image=nginx sends a proto-encoded Pod in the k8s protobuf envelope
    /// with empty contentType (no field 4 in the Unknown). The Pod proto uses k8s field numbers:
    ///   PodSpec.containers = field 2 (NOT field 3 as was incorrectly assumed)
    ///   PodSpec.restartPolicy = field 3 (NOT field 4)
    ///
    /// With the wrong field numbers, prost tried to decode the restartPolicy string "Always" as
    /// a repeated Container sub-message, hit an invalid wire type in the string bytes, returned
    /// DecodeError, decode_pod_proto returned None, extract_body returned raw proto bytes, and
    /// Object::from_bytes failed with "invalid JSON: expected value at line 1 column 1".
    /// This caused ~175 pod creation failures in sonobuoy e2e.
    #[test]
    fn test_pod_create_kubectl_wire_format() {
        // Build ObjectMeta { name: "nginx", namespace: "default" }
        let obj_meta = build_object_meta(b"nginx", Some(b"default"));

        // Build Container { name: "nginx", image: "nginx:latest" }
        let mut container = encode_ld(1, b"nginx"); // name
        container.extend_from_slice(&encode_ld(2, b"nginx:latest")); // image

        // PodSpec { containers (field 2) = [container], restartPolicy (field 3) = "Always" }
        let mut pod_spec = encode_ld(2, &container); // containers = field 2 in k8s proto
        pod_spec.extend_from_slice(&encode_ld(3, b"Always")); // restartPolicy = field 3

        // Pod { metadata (field 1), spec (field 2) }
        let mut pod_proto = encode_ld(1, &obj_meta); // metadata
        pod_proto.extend_from_slice(&encode_ld(2, &pod_spec)); // spec

        // kubectl omits contentType field 4 for core types
        let body = build_kubectl_proto_body(b"v1", b"Pod", &pod_proto, None);
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();
        let json: serde_json::Value = serde_json::from_slice(&decoded).expect(
            "extract_body must produce valid JSON for a kubectl pod proto — \
             before the fix, PodSpec used wrong field numbers (containers at field 3 instead \
             of 2, restartPolicy at field 4 instead of 3), causing decode_pod_proto to return \
             None when restartPolicy 'Always' was misinterpreted as Container bytes, \
             triggering 'invalid JSON' on all Pod creations (sonobuoy: ~175 failures)",
        );

        assert_eq!(json["kind"], "Pod", "kind must be Pod");
        assert_eq!(json["apiVersion"], "v1", "apiVersion must be v1");
        assert_eq!(
            json["metadata"]["name"], "nginx",
            "name must survive proto decode"
        );
        assert_eq!(
            json["metadata"]["namespace"], "default",
            "namespace must survive proto decode"
        );
        assert_eq!(
            json["spec"]["restartPolicy"], "Always",
            "restartPolicy must be decoded from field 3 in PodSpec"
        );
        let containers = json["spec"]["containers"]
            .as_array()
            .expect("spec.containers must be an array");
        assert_eq!(containers.len(), 1, "one container must be decoded");
        assert_eq!(
            containers[0]["name"], "nginx",
            "container name must survive"
        );
        assert_eq!(
            containers[0]["image"], "nginx:latest",
            "container image must survive"
        );
    }

    /// test_extract_body_kind_mismatch_rejects_json_fallback
    ///
    /// When the proto envelope declares kind="Foo" but the raw JSON body contains kind="Secret",
    /// extract_body must reject the body with a precise error, not silently accept the
    /// mismatched JSON and not hand the caller bytes that will fail JSON parsing with a
    /// misleading "invalid JSON" message.
    ///
    /// This prevents a spoofing vector where a client crafts a proto envelope whose TypeMeta says
    /// one kind but whose JSON payload claims another. Without this check, the JSON would be
    /// accepted and the wrong kind would be persisted under the Foo resource endpoint.
    #[test]
    fn test_extract_body_kind_mismatch_rejects_json_fallback() {
        // Inner JSON claims kind="Secret" but the envelope says kind="Foo"
        let inner_json = br#"{"apiVersion":"v1","kind":"Secret","metadata":{"name":"tricky"}}"#;

        // No contentType in envelope (empty), so we fall through to the JSON fallback path
        let body = build_kubectl_proto_body(b"v1", b"Foo", inner_json, None);
        let bytes = Bytes::from(body);

        let err = extract_body(&bytes, "application/vnd.kubernetes.protobuf").expect_err(
            "proto envelope with kind='Foo' but JSON body kind='Secret' must be rejected — \
             accepting it would let a client persist the wrong kind under the Foo endpoint",
        );
        let message = format!("{err:?}");
        assert!(
            message.contains("kind-mismatch")
                && message.contains("Foo")
                && message.contains("Secret"),
            "rejection must name the mismatched kinds so the failure is diagnosable, not just \
             'invalid JSON': got {message:?}"
        );
    }

    /// test_extract_body_kind_match_allows_json_fallback
    ///
    /// When the proto envelope kind and the JSON body kind match, the JSON fallback path must
    /// still work correctly (non-core types send JSON with empty contentType and matching kind).
    #[test]
    fn test_extract_body_kind_match_allows_json_fallback() {
        let inner_json =
            br#"{"apiVersion":"example.com/v1","kind":"Widget","metadata":{"name":"w1"}}"#;
        let body = build_kubectl_proto_body(b"example.com/v1", b"Widget", inner_json, None);
        let bytes = Bytes::from(body);

        let result = extract_body(&bytes, "application/vnd.kubernetes.protobuf")
            .expect("matching kind must allow JSON fallback, not an error");
        let json: serde_json::Value =
            serde_json::from_slice(&result).expect("matching kind must allow JSON fallback");
        assert_eq!(
            json["kind"], "Widget",
            "JSON with matching kind must pass through the fallback path"
        );
    }

    /// test_extract_body_envelope_decode_failure_is_precise_not_invalid_json
    ///
    /// A csi-hostpath e2e run saw one PVC-create POST out of five near-simultaneous
    /// protobuf requests fail with the generic, misleading "invalid JSON: expected value at
    /// line 1 column 1" — the wording extract_body's old silent fallback produced whenever it
    /// gave up and returned undecoded protobuf bytes to the JSON parser. If this envelope-decode
    /// failure path regresses to that old fallback, the next occurrence of this class of bug is
    /// once again undiagnosable from the error message alone.
    ///
    /// Body: magic prefix + a truncated Unknown message (a length-delimited field 1 tag claiming
    /// more bytes than are present) — genuinely detected as protobuf (magic prefix present) but
    /// the envelope itself does not parse.
    #[test]
    fn test_extract_body_envelope_decode_failure_is_precise_not_invalid_json() {
        let mut body = vec![0x6b, 0x38, 0x73, 0x00]; // k8s magic prefix
                                                     // field 1 (TypeMeta), wire type 2 (length-delimited), claims a 10-byte payload but
                                                     // supplies none — prost must fail to decode this, not silently accept it.
        body.push(0x0a);
        body.push(0x0a);
        let bytes = Bytes::from(body);

        let err = extract_body(&bytes, "application/vnd.kubernetes.protobuf")
            .expect_err("a body with the k8s magic prefix but a corrupt envelope must be rejected");
        let message = format!("{err:?}");
        assert!(
            message.contains("envelope"),
            "error must name the envelope stage so the next occurrence is diagnosable \
             without a live repro: got {message:?}"
        );
        assert!(
            !message.contains("invalid JSON"),
            "must never fall through to the generic serde 'invalid JSON' message — that's \
             indistinguishable from a dozen unrelated failure modes: got {message:?}"
        );
    }

    /// test_extract_body_kind_decode_failure_is_precise_not_invalid_json
    ///
    /// Same bug class as the envelope-decode test above, but for the *other*
    /// undiagnosed fallback — the envelope decodes fine (magic prefix, TypeMeta, raw all
    /// present) but the kind-specific decoder rejects the payload. Uses kind=
    /// "PersistentVolumeClaim", the exact kind involved in the observed conformance flake, so a
    /// regression here reproduces the diagnostic gap for that specific bug rather than an
    /// unrelated kind.
    #[test]
    fn test_extract_body_kind_decode_failure_is_precise_not_invalid_json() {
        // Not valid protobuf for PersistentVolumeClaimSpec, and does not start with '{' so the
        // JSON fallback cannot mistake it for JSON either.
        let garbage_raw: &[u8] = &[0xff, 0xff, 0xff, 0xff];
        let body = build_kubectl_proto_body(b"v1", b"PersistentVolumeClaim", garbage_raw, None);
        let bytes = Bytes::from(body);

        let err = extract_body(&bytes, "application/vnd.kubernetes.protobuf").expect_err(
            "a well-formed envelope wrapping a payload the PVC decoder rejects must be \
             rejected, not silently handed to the JSON parser as raw protobuf bytes",
        );
        let message = format!("{err:?}");
        assert!(
            message.contains("kind-specific") && message.contains("PersistentVolumeClaim"),
            "error must name the kind-specific stage and the kind so the next occurrence of \
             this PVC flake is diagnosable without a live repro: got {message:?}"
        );
        assert!(
            !message.contains("invalid JSON"),
            "must never fall through to the generic serde 'invalid JSON' message: got {message:?}"
        );
    }

    /// test_extract_body_front_truncated_pvc_no_magic_prefix_is_precise_not_invalid_json
    ///
    /// Regression for the csi-hostpath conformance flake this fix targets: a front-truncated
    /// protobuf PVC body (the leading magic prefix dropped, e.g. by a proxy or transport bug)
    /// is a genuine protobuf create with none of the k8s envelope bytes left to recognize it
    /// by. Before this fix, `extract_body`'s `NoMagicPrefix` branch was an unconditional silent
    /// pass-through, so these bytes went straight to `serde_json` and reproduced the exact
    /// undiagnosable `invalid JSON: expected value at line 1 column 1` this bug report is about.
    /// On the strict first-decode path (what `create_resource` uses for a built-in kind like
    /// PVC), this must now be a precise, named "no-magic-prefix" 400 instead.
    #[test]
    fn test_extract_body_front_truncated_pvc_no_magic_prefix_is_precise_not_invalid_json() {
        let obj_meta = build_object_meta(b"my-pvc", Some(b"default"));
        let pvc_proto = encode_ld(1, &obj_meta); // PersistentVolumeClaim.metadata
        let full_body = build_kubectl_proto_body(b"v1", b"PersistentVolumeClaim", &pvc_proto, None);
        // Drop the 4-byte magic prefix — simulates the front-truncation this bug class produces.
        let truncated = Bytes::from(full_body[4..].to_vec());

        let err = extract_body(&truncated, "application/vnd.kubernetes.protobuf").expect_err(
            "a protobuf Content-Type body with no magic prefix must be rejected on the strict \
             first-decode path — silently passing it through reproduces the original \
             undiagnosable 'invalid JSON' bug",
        );
        let message = format!("{err:?}");
        assert!(
            message.contains("no-magic-prefix"),
            "error must name the no-magic-prefix stage so the next occurrence of this class of \
             bug is diagnosable without a live repro: got {message:?}"
        );
        assert!(
            !message.contains("invalid JSON"),
            "must never fall through to the generic serde 'invalid JSON' message that made \
             this bug class undiagnosable in the first place: got {message:?}"
        );
    }

    /// test_extract_body_no_magic_prefix_valid_json_is_still_rejected_on_first_decode
    ///
    /// Upstream's request-body codec negotiation (`NegotiateInputSerializer` in
    /// k8s.io/apiserver/pkg/endpoints/handlers/negotiation) selects the decoder strictly by
    /// Content-Type and never sniffs the body; the protobuf `Serializer.Decode` it dispatches
    /// to (k8s.io/apimachinery pkg/runtime/serializer/protobuf) requires the magic prefix
    /// unconditionally and errors without ever attempting a JSON parse, even when the bytes
    /// happen to be valid JSON. `extract_body` must match that on the first-decode path: a
    /// protobuf Content-Type with no magic prefix is rejected regardless of what the bytes
    /// contain, not silently accepted just because they happen to parse as JSON.
    #[test]
    fn test_extract_body_no_magic_prefix_valid_json_is_still_rejected_on_first_decode() {
        let bytes = Bytes::from_static(
            br#"{"apiVersion":"v1","kind":"PersistentVolumeClaim","metadata":{"name":"x"}}"#,
        );

        let err = extract_body(&bytes, "application/vnd.kubernetes.protobuf").expect_err(
            "a protobuf Content-Type body with no magic prefix must be rejected even when the \
             bytes happen to be valid JSON — upstream's codec negotiation never sniffs the \
             body, it dispatches strictly by Content-Type",
        );
        assert!(
            format!("{err:?}").contains("no-magic-prefix"),
            "must reject via the no-magic-prefix stage, not silently accept the JSON"
        );
    }

    /// A JSON-typed envelope whose raw bytes are another k8s envelope would be unwrapped by the
    /// second (recheck) decode after the namespace guard (which decodes once) judged the
    /// outer body, letting a PUT in namespace `a` smuggle `metadata.namespace=kube-system`.
    #[test]
    fn nested_json_typed_envelope_is_rejected_by_every_decode_variant() {
        let inner = build_kubectl_proto_body(
            b"example.io/v1",
            b"Widget",
            br#"{"metadata":{"name":"w","namespace":"kube-system"}}"#,
            Some(b"application/json"),
        );
        let outer = Bytes::from(build_kubectl_proto_body(
            b"example.io/v1",
            b"Widget",
            &inner,
            Some(b"application/json"),
        ));
        let ct = "application/vnd.kubernetes.protobuf";
        for (name, result) in [
            ("extract_body", extract_body(&outer, ct)),
            ("extract_body_recheck", extract_body_recheck(&outer, ct)),
            ("extract_body_quiet", extract_body_quiet(&outer, ct)),
        ] {
            let err = result.expect_err("nested envelope must not decode");
            assert!(
                format!("{err:?}").contains("nested-envelope"),
                "{name}: wrong rejection: {err:?}"
            );
        }
    }

    /// test_extract_body_recheck_allows_already_decoded_json_under_stale_protobuf_content_type
    ///
    /// The CR-fallback create/replace handlers (`create_cr`, `replace_cr`, …) receive a body
    /// `extract_body` already decoded once — now plain JSON — under the original (still
    /// protobuf) Content-Type header `create_resource`/`replace_resource` forwarded unchanged.
    /// `extract_body_recheck` must treat that as the expected "already decoded" case (unlike
    /// the strict `extract_body`, which would reject it as a missing magic prefix), or every
    /// CRD/CR create routed through that fallback would incorrectly 400.
    #[test]
    fn test_extract_body_recheck_allows_already_decoded_json_under_stale_protobuf_content_type() {
        let already_decoded =
            Bytes::from_static(br#"{"apiVersion":"example.com/v1","kind":"Widget"}"#);

        let result = extract_body_recheck(&already_decoded, "application/vnd.kubernetes.protobuf")
            .expect(
                "extract_body_recheck must pass through a body with no magic prefix — it's \
                     the already-decoded result of an earlier extract_body call, not a fresh \
                     decode failure",
            );
        assert_eq!(
            result, already_decoded,
            "extract_body_recheck must return the already-decoded bytes unchanged"
        );
    }

    /// test_extract_body_quiet_undecodable_body_does_not_warn
    ///
    /// DeleteOptions parsing across the DELETE-family handlers and the Scale decoder discard
    /// `extract_body`'s `Err` on purpose (a malformed/undecodable body must never block a
    /// DELETE, and Scale has no registered proto decoder of its own). Before this fix, the
    /// `warn!` inside `undecodable_proto_body` fired unconditionally, so every real client's
    /// protobuf DELETE logged a spurious WARN and buried the signal from bodies where this
    /// error is actually surfaced to a client. `extract_body_quiet` must produce the identical
    /// `Err` (so callers that do check it still work) without ever logging.
    #[test]
    fn test_extract_body_quiet_undecodable_body_does_not_warn() {
        crate::test_utils::tracing_capture::install_global_test_subscriber();
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let _guard = crate::test_utils::tracing_capture::TestBufferGuard::new(buf.clone());

        // Genuine protobuf envelope for DeleteOptions with a payload the registered decoder
        // rejects — exactly what a real client's malformed protobuf DELETE body looks like.
        let garbage_raw: &[u8] = &[0xff, 0xff, 0xff, 0xff];
        let body = build_kubectl_proto_body(b"v1", b"DeleteOptions", garbage_raw, None);
        let bytes = Bytes::from(body);

        let err = extract_body_quiet(&bytes, "application/vnd.kubernetes.protobuf")
            .expect_err("a payload the DeleteOptions decoder rejects must still return Err");
        assert!(
            format!("{err:?}").contains("kind-specific"),
            "extract_body_quiet must still classify the failure precisely, it just must not warn"
        );

        let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            log.is_empty(),
            "extract_body_quiet must never log — every real client's protobuf DELETE hits this \
             path, and warning here would bury genuine undecodable-body signals under a WARN \
             line on every one of them: got {log:?}"
        );
    }

    /// test_crd_create_proto_envelope_json_body
    ///
    /// kubectl create -f crd.yaml with Content-Type: application/vnd.kubernetes.protobuf sends
    /// a k8s proto envelope with contentType="application/json" and the CRD JSON as raw bytes.
    /// kubectl does this because CustomResourceDefinition is not a core type — it has no
    /// registered proto codec in client-go, so it falls back to JSON-inside-proto-envelope.
    ///
    /// extract_body must return the inner JSON unchanged via the contentType="application/json"
    /// path. Previously there was no test for this path with CRDs, so the sonobuoy failures
    /// (~18 cases with "invalid JSON") were invisible until e2e.
    #[test]
    fn test_crd_create_proto_envelope_json_body() {
        let crd_json = serde_json::json!({
            "apiVersion": "apiextensions.k8s.io/v1",
            "kind": "CustomResourceDefinition",
            "metadata": { "name": "widgets.example.com" },
            "spec": {
                "group": "example.com",
                "names": { "kind": "Widget", "plural": "widgets", "singular": "widget" },
                "scope": "Namespaced",
                "versions": [{ "name": "v1", "served": true, "storage": true, "schema": {
                    "openAPIV3Schema": { "type": "object" }
                }}]
            }
        });
        let crd_json_bytes = serde_json::to_vec(&crd_json).unwrap();

        // kubectl sends CRDs as JSON inside the protobuf envelope with contentType=application/json
        let body = build_kubectl_proto_body(
            b"apiextensions.k8s.io/v1",
            b"CustomResourceDefinition",
            &crd_json_bytes,
            Some(b"application/json"),
        );
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();
        let json: serde_json::Value = serde_json::from_slice(&decoded).expect(
            "extract_body must return the inner JSON for CRD proto envelope — \
             CRD has no proto codec so kubectl wraps JSON in the proto envelope with \
             contentType=application/json; extract_body must return it via the \
             env.content_type == 'application/json' path",
        );

        assert_eq!(json["kind"], "CustomResourceDefinition");
        assert_eq!(json["apiVersion"], "apiextensions.k8s.io/v1");
        assert_eq!(json["metadata"]["name"], "widgets.example.com");
        assert_eq!(json["spec"]["group"], "example.com");
    }

    /// test_storageclass_create_kubectl_wire_format
    ///
    /// kubectl create storageclass fast-ssd --provisioner=kubernetes.io/no-provisioner sends:
    ///   Content-Type: application/vnd.kubernetes.protobuf
    ///   Body: magic + Unknown{ TypeMeta{storage.k8s.io/v1/StorageClass}, raw=proto(StorageClass), contentType="" (absent) }
    ///
    /// extract_body must produce valid JSON from the proto-encoded body. Previously,
    /// decode_core_proto_by_kind returned None for "StorageClass" because no decoder was registered.
    /// extract_body then returned the original proto bytes, Object::from_bytes failed with
    /// "invalid JSON: expected value at line 1 column 1", and the apiserver returned HTTP 400
    /// causing e2e StorageClasses lifecycle tests to fail.
    ///
    /// This test fails if the StorageClass decoder is removed from decode_core_proto_by_kind.
    #[test]
    fn test_storageclass_create_kubectl_wire_format() {
        // Build ObjectMeta { name: "fast-ssd" }
        let obj_meta = build_object_meta(b"fast-ssd", None);

        // StorageClass { metadata (field 1) = ObjectMeta }
        let storageclass_proto = encode_ld(1, &obj_meta);

        // kubectl sends with empty contentType (absent field 4) — native proto encoding
        let body = build_kubectl_proto_body(
            b"storage.k8s.io/v1",
            b"StorageClass",
            &storageclass_proto,
            None,
        );
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();

        // The key assertion: response must be non-empty valid JSON.
        // If the StorageClass decoder is removed, extract_body returns the raw proto bytes,
        // serde_json::from_slice fails with "expected value at line 1 column 1", and the
        // handler returns HTTP 400 instead of HTTP 201.
        assert!(
            !decoded.is_empty(),
            "extract_body must NOT return empty bytes for proto-encoded StorageClass — \
             empty bytes cause Object::from_bytes to fail with 'invalid JSON: expected value \
             at line 1 column 1', making the apiserver return HTTP 400 instead of 201"
        );

        let json: serde_json::Value = serde_json::from_slice(&decoded).expect(
            "extract_body must produce valid JSON for proto-encoded StorageClass — \
             before the fix, decode_core_proto_by_kind returned None for 'StorageClass', \
             extract_body returned raw proto bytes, and the handler returned HTTP 400 \
             'invalid JSON: expected value at line 1 column 1'",
        );

        assert_eq!(
            json["kind"], "StorageClass",
            "kind must be StorageClass so the handler routes and stores the object correctly"
        );
        assert_eq!(json["apiVersion"], "storage.k8s.io/v1");
        assert_eq!(
            json["metadata"]["name"], "fast-ssd",
            "name must survive proto decode — used for store key and uniqueness check"
        );
    }

    /// test_resourcequota_create_kubectl_wire_format
    ///
    /// kubectl create quota compute-quota --hard=pods=10 sends proto-encoded ResourceQuota.
    /// Without a decoder, the server returns HTTP 400 causing e2e ResourceQuota tests to fail.
    ///
    /// This test fails if the ResourceQuota decoder is removed from decode_core_proto_by_kind.
    #[test]
    fn test_resourcequota_create_kubectl_wire_format() {
        // Build ObjectMeta { name: "compute-quota", namespace: "default" }
        let obj_meta = build_object_meta(b"compute-quota", Some(b"default"));

        // ResourceQuota { metadata (field 1) = ObjectMeta }
        let resourcequota_proto = encode_ld(1, &obj_meta);

        let body = build_kubectl_proto_body(b"v1", b"ResourceQuota", &resourcequota_proto, None);
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();

        assert!(
            !decoded.is_empty(),
            "extract_body must NOT return empty bytes for proto-encoded ResourceQuota"
        );

        let json: serde_json::Value = serde_json::from_slice(&decoded).expect(
            "extract_body must produce valid JSON for proto-encoded ResourceQuota — \
             without the decoder, proto creates return HTTP 400 'invalid JSON'",
        );

        assert_eq!(json["kind"], "ResourceQuota");
        assert_eq!(json["apiVersion"], "v1");
        assert_eq!(json["metadata"]["name"], "compute-quota");
        assert_eq!(json["metadata"]["namespace"], "default");
    }

    /// test_limitrange_create_kubectl_wire_format
    ///
    /// kubectl create limitrange limits sends proto-encoded LimitRange.
    /// Without a decoder, the server returns HTTP 400 causing e2e LimitRange tests to fail.
    ///
    /// This test fails if the LimitRange decoder is removed from decode_core_proto_by_kind.
    #[test]
    fn test_limitrange_create_kubectl_wire_format() {
        let obj_meta = build_object_meta(b"limits", Some(b"default"));
        let limitrange_proto = encode_ld(1, &obj_meta);
        let body = build_kubectl_proto_body(b"v1", b"LimitRange", &limitrange_proto, None);
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();

        assert!(
            !decoded.is_empty(),
            "extract_body must NOT return empty bytes for proto-encoded LimitRange"
        );

        let json: serde_json::Value = serde_json::from_slice(&decoded)
            .expect("extract_body must produce valid JSON for proto-encoded LimitRange");

        assert_eq!(json["kind"], "LimitRange");
        assert_eq!(json["apiVersion"], "v1");
        assert_eq!(json["metadata"]["name"], "limits");
    }

    /// test_poddisruptionbudget_create_kubectl_wire_format
    ///
    /// kubectl create pdb my-pdb sends proto-encoded PodDisruptionBudget.
    /// Without a decoder, the server returns HTTP 400 causing e2e DisruptionController tests to fail.
    ///
    /// This test fails if the PodDisruptionBudget decoder is removed from decode_core_proto_by_kind.
    #[test]
    fn test_poddisruptionbudget_create_kubectl_wire_format() {
        let obj_meta = build_object_meta(b"my-pdb", Some(b"default"));
        let pdb_proto = encode_ld(1, &obj_meta);
        let body = build_kubectl_proto_body(b"policy/v1", b"PodDisruptionBudget", &pdb_proto, None);
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();

        assert!(
            !decoded.is_empty(),
            "extract_body must NOT return empty bytes for proto-encoded PodDisruptionBudget"
        );

        let json: serde_json::Value = serde_json::from_slice(&decoded).expect(
            "extract_body must produce valid JSON for proto-encoded PodDisruptionBudget — \
             without the decoder, proto creates return HTTP 400, causing DisruptionController \
             e2e tests to fail",
        );

        assert_eq!(json["kind"], "PodDisruptionBudget");
        assert_eq!(json["apiVersion"], "policy/v1");
        assert_eq!(json["metadata"]["name"], "my-pdb");
    }

    /// test_apiservice_create_kubectl_wire_format
    ///
    /// The aggregator's client-go clientset (used by the sig-api-machinery "1.17 Sample API
    /// Server" conformance test, and any real client registering an APIService) sends:
    ///   Content-Type: application/vnd.kubernetes.protobuf
    ///   Body: magic + Unknown{ TypeMeta{apiregistration.k8s.io/v1/APIService},
    ///                          raw=proto(APIService), contentType="" (absent) }
    ///
    /// Before decode_proto_by_kind_and_version registered "APIService", extract_body fell
    /// through every branch (raw bytes are proto, not JSON, so the '{' fallback doesn't match
    /// either) and returned the original magic-prefixed bytes unchanged. The generic create
    /// handler then tried to serde_json::from_slice those bytes and failed with exactly
    /// "invalid JSON: expected value at line 1 column 1", the observed conformance failure
    /// (POST /apis/apiregistration.k8s.io/v1/apiservices -> 400).
    #[test]
    fn test_apiservice_create_kubectl_wire_format() {
        let obj_meta = build_object_meta(b"v1alpha1.wardle.example.com", None);

        let mut service_ref = encode_ld(1, b"wardle"); // ServiceReference.namespace = field 1
        service_ref.extend_from_slice(&encode_ld(2, b"api")); // .name = field 2
        service_ref.extend_from_slice(&encode_varint_field(3, 443)); // .port = field 3

        let mut spec_proto = encode_ld(1, &service_ref); // APIServiceSpec.service = field 1
        spec_proto.extend_from_slice(&encode_ld(2, b"wardle.example.com")); // .group = field 2
        spec_proto.extend_from_slice(&encode_ld(3, b"v1alpha1")); // .version = field 3
        spec_proto.extend_from_slice(&encode_varint_field(4, 1)); // .insecureSkipTLSVerify = field 4
        spec_proto.extend_from_slice(&encode_varint_field(7, 1000)); // .groupPriorityMinimum = field 7
        spec_proto.extend_from_slice(&encode_varint_field(8, 15)); // .versionPriority = field 8

        let mut apiservice_proto = encode_ld(1, &obj_meta); // APIService.metadata = field 1
        apiservice_proto.extend_from_slice(&encode_ld(2, &spec_proto)); // .spec = field 2

        // client-go omits contentType (field 4) for types with a registered proto codec.
        let body = build_kubectl_proto_body(
            b"apiregistration.k8s.io/v1",
            b"APIService",
            &apiservice_proto,
            None,
        );
        let bytes = Bytes::from(body);

        let decoded = extract_body(&bytes, "application/vnd.kubernetes.protobuf").unwrap();

        assert!(
            !decoded.is_empty(),
            "extract_body must NOT return empty bytes for proto-encoded APIService"
        );

        let json: serde_json::Value = serde_json::from_slice(&decoded).expect(
            "extract_body must produce valid JSON for a proto-encoded APIService — before the \
             fix, kind=\"APIService\" had no registered decoder, extract_body returned the raw \
             magic-prefixed envelope, and the handler returned HTTP 400 'invalid JSON: expected \
             value at line 1 column 1', blocking the sig-api-machinery aggregator conformance test",
        );

        assert_eq!(json["kind"], "APIService");
        assert_eq!(json["apiVersion"], "apiregistration.k8s.io/v1");
        assert_eq!(
            json["metadata"]["name"], "v1alpha1.wardle.example.com",
            "name must survive proto decode — apiregistration's registry keys off this name"
        );
        assert_eq!(json["spec"]["service"]["namespace"], "wardle");
        assert_eq!(json["spec"]["service"]["name"], "api");
        assert_eq!(json["spec"]["service"]["port"], 443);
        assert_eq!(json["spec"]["group"], "wardle.example.com");
        assert_eq!(json["spec"]["version"], "v1alpha1");
        assert_eq!(
            json["spec"]["groupPriorityMinimum"], 1000,
            "groupPriorityMinimum must survive: the aggregator uses it to order competing groups"
        );
        assert_eq!(json["spec"]["versionPriority"], 15);
    }

    // -- sentinel_test_util::assert_fields_present --

    /// The matcher must distinguish "this field is a real decoded leaf" from "this name occurs
    /// as *some* segment of *some* leaf path" — the latter is the any-segment bug that let a
    /// dropped `VolumeMount.mountPropagation` hide behind an unrelated struct's same-named field
    /// surviving decode. A leaf genuinely at `a.b.c` must satisfy both the full
    /// path and a disambiguating suffix (`"b.c"`), a path that matches nothing must fail, and —
    /// the case any-segment matching got wrong — a name that only ever occurs as an
    /// *intermediate* segment of an unrelated leaf (`unrelated.foo.bar`, where `foo` is a
    /// structural segment, not the field actually decoded) must NOT satisfy `expected: ["foo"]`.
    /// Under the old any-segment matcher this last case passed; if it starts passing again, the
    /// exact same class of decode-drop can hide behind an unrelated field again.
    #[test]
    fn sentinel_test_util_assert_fields_present_denies_any_segment_matching() {
        use super::sentinel_test_util::{assert_fields_present, collect_leaf_paths};

        let value = serde_json::json!({
            "a": { "b": { "c": "leaf-value" } },
            "unrelated": { "foo": { "bar": "other-leaf" } }
        });
        let mut paths = std::collections::BTreeSet::new();
        collect_leaf_paths(&value, "", &mut paths);

        // Full dotted leaf path matches exactly.
        assert_fields_present(&paths, &["a.b.c"]);
        // A disambiguating suffix of a real leaf path matches too.
        assert_fields_present(&paths, &["b.c"]);

        // A path that is not a suffix of any real leaf must fail.
        let result = std::panic::catch_unwind(|| assert_fields_present(&paths, &["x.y"]));
        assert!(
            result.is_err(),
            "\"x.y\" matches no leaf path in the tree — assert_fields_present must fail, not \
             silently pass"
        );

        // "foo" is only ever an intermediate segment of "unrelated.foo.bar" — under any-segment
        // matching this would incorrectly pass. It must fail here: "foo" is not itself the
        // decoded leaf, "bar" is.
        let result = std::panic::catch_unwind(|| assert_fields_present(&paths, &["foo"]));
        assert!(
            result.is_err(),
            "\"foo\" only occurs as a structural (non-leaf) segment of \"unrelated.foo.bar\" — \
             matching it would resurrect the any-segment bug that hid a dropped \
             VolumeMount.mountPropagation behind an unrelated field of the same name"
        );
    }
}
