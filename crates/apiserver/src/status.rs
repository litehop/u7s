use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub kind: &'static str,
    pub api_version: &'static str,
    pub status: &'static str,
    pub message: String,
    pub reason: &'static str,
    pub code: u16,
    /// Optional metadata attached to the Status response.
    ///
    /// Used to carry `metadata.continue` in 410 Expired responses so clients
    /// can restart pagination from the beginning without a separate list call.
    /// Boxed to keep the `Status` struct small and avoid `clippy::result_large_err`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Box<serde_json::Value>>,
    /// Optional `status.details` (e.g. `causes`), used by callers that must set a
    /// machine-readable cause client-go can match on (e.g. `errors.HasStatusCause`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<serde_json::Value>>,
}

pub struct StatusError(pub StatusCode, pub Status);

impl std::fmt::Debug for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "StatusError({}: {})", self.0, self.1.message)
    }
}

/// Private marker in `details`, set only by `Status::internal_actionable` and stripped
/// before the response is serialized.
const ACTIONABLE_KEY: &str = "u7sActionable";

fn is_actionable(status: &Status) -> bool {
    status
        .details
        .as_ref()
        .is_some_and(|d| d.get(ACTIONABLE_KEY).is_some())
}

/// Generic client-facing body for a 500/502 `Status`, or `None` when the status carries a
/// message meant for the client. Internal errors embed store keys, sqlite and TLS/dial
/// errors with internal addresses; those go to the server log, never the response.
/// Only a 500 built by `Status::internal_actionable` (which sets `ACTIONABLE_KEY`) is exempt.
fn redacted_message(status: &Status) -> Option<&'static str> {
    match (status.code, status.reason) {
        (500, "InternalError") if is_actionable(status) => None,
        (500, "InternalError") => Some("Internal error occurred"),
        (502, "BadGateway") => Some("Bad Gateway"),
        _ => None,
    }
}

/// Response extension set on every apiserver-generated error body. Only marked responses are
/// re-encoded per `Accept`; a proxied backend's own Status is passed through verbatim, as upstream does.
#[derive(Clone, Copy)]
pub(crate) struct ApiError;

pub(crate) fn mark_api_error<B>(mut resp: Response<B>) -> Response<B> {
    resp.extensions_mut().insert(ApiError);
    resp
}

impl IntoResponse for StatusError {
    fn into_response(mut self) -> Response {
        if let Some(generic) = redacted_message(&self.1) {
            // Logged inside the request span, so `request_id` (echoed as x-request-id) is attached.
            tracing::error!(
                code = self.1.code,
                reason = self.1.reason,
                detail = %self.1.message,
                "request failed with a server error"
            );
            self.1.message = generic.to_owned();
        } else if let Some(d) = self.1.details.as_mut().and_then(|d| d.as_object_mut()) {
            d.remove(ACTIONABLE_KEY);
        }
        let retry_after = self
            .1
            .details
            .as_ref()
            .and_then(|d| d.get("retryAfterSeconds"))
            .and_then(|v| v.as_u64());
        let mut resp = mark_api_error((self.0, axum::Json(self.1)).into_response());
        if let Some(secs) = retry_after {
            resp.headers_mut()
                .insert(axum::http::header::RETRY_AFTER, secs.into());
        }
        resp
    }
}

/// One `field.Error`: `reason` is the `StatusCause` type (`FieldValueInvalid`, ...) and
/// `message` is `ErrorBody()`, e.g. `Invalid value: 3: field is immutable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    pub field: String,
    pub reason: &'static str,
    pub message: String,
}

impl std::fmt::Display for FieldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl FieldError {
    pub fn invalid(
        field: &str,
        value: impl std::fmt::Display,
        detail: impl std::fmt::Display,
    ) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueInvalid",
            message: format!("Invalid value: {value}: {detail}"),
        }
    }

    /// `field.Invalid(path, field.OmitValueType{}, detail)`: the value is not echoed.
    pub fn invalid_omit_value(field: &str, detail: impl std::fmt::Display) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueInvalid",
            message: format!("Invalid value: {detail}"),
        }
    }

    pub fn required(field: &str, detail: &str) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueRequired",
            message: if detail.is_empty() {
                "Required value".to_owned()
            } else {
                format!("Required value: {detail}")
            },
        }
    }

    pub fn not_supported(field: &str, value: impl std::fmt::Display, supported: &str) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueNotSupported",
            message: format!("Unsupported value: {value}: supported values: {supported}"),
        }
    }

    pub fn forbidden(field: &str, detail: &str) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueForbidden",
            message: format!("Forbidden: {detail}"),
        }
    }

    /// `field.TooLong(path, _, max)`: the value is never echoed.
    pub fn too_long(field: &str, max_bytes: usize) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueTooLong",
            message: format!("Too long: may not be more than {max_bytes} bytes"),
        }
    }

    pub fn too_many(field: &str, actual: usize, max: usize) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueTooMany",
            message: format!("Too many: {actual}: must have at most {max} items"),
        }
    }

    pub fn duplicate(field: &str, value: impl std::fmt::Display) -> Self {
        Self {
            field: field.to_owned(),
            reason: "FieldValueDuplicate",
            message: format!("Duplicate value: {value}"),
        }
    }
}

impl Status {
    /// Mirrors upstream `NewNotFound(GroupResource{group, resource}, name)`: message is
    /// `<resource>[.<group>] "<name>" not found`; `details.kind` is the lowercase plural
    /// resource (not the object Kind) and `details.group` is omitted for the core group.
    pub fn not_found(group: &str, resource: &str, name: &str) -> StatusError {
        let qualified = if group.is_empty() {
            resource.to_string()
        } else {
            format!("{resource}.{group}")
        };
        let mut details = serde_json::json!({ "name": name, "kind": resource });
        if !group.is_empty() {
            details["group"] = group.into();
        }
        StatusError(
            StatusCode::NOT_FOUND,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: format!("{qualified} \"{name}\" not found"),
                reason: "NotFound",
                code: 404,
                metadata: None,
                details: Some(Box::new(details)),
            },
        )
    }

    /// Upstream's response for a request path that names no served resource (no qualified
    /// resource), built by `NewGenericServerResponse(404, ...)`, whose non-nil empty
    /// `Details` serializes as `"details":{}`.
    pub fn route_not_found() -> StatusError {
        StatusError(
            StatusCode::NOT_FOUND,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: "the server could not find the requested resource".into(),
                reason: "NotFound",
                code: 404,
                metadata: None,
                details: Some(Box::new(serde_json::json!({}))),
            },
        )
    }

    /// Mirrors upstream `NewAlreadyExists(GroupResource{group, resource}, name)`: message is
    /// `<resource>[.<group>] "<name>" already exists`; `details.kind` is the lowercase plural
    /// resource and `details.group` is omitted for the core group.
    pub fn already_exists(group: &str, resource: &str, name: &str) -> StatusError {
        let qualified = if group.is_empty() {
            resource.to_string()
        } else {
            format!("{resource}.{group}")
        };
        let mut details = serde_json::json!({ "name": name, "kind": resource });
        if !group.is_empty() {
            details["group"] = group.into();
        }
        StatusError(
            StatusCode::CONFLICT,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: format!("{qualified} \"{name}\" already exists"),
                reason: "AlreadyExists",
                code: 409,
                metadata: None,
                details: Some(Box::new(details)),
            },
        )
    }

    pub fn conflict(message: String) -> StatusError {
        StatusError(
            StatusCode::CONFLICT,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Conflict",
                code: 409,
                metadata: None,
                details: None,
            },
        )
    }

    /// Optimistic-lock failure as upstream's `NewConflict(resource, name, OptimisticLockError)`;
    /// client-go's `IsConflict` retry loops and e2e text matches key off this shape.
    pub fn modified_conflict(group: &str, resource: &str, name: &str) -> StatusError {
        let qualified = if group.is_empty() {
            resource.to_string()
        } else {
            format!("{resource}.{group}")
        };
        let mut details = serde_json::json!({ "name": name, "kind": resource });
        if !group.is_empty() {
            details["group"] = group.into();
        }
        StatusError(
            StatusCode::CONFLICT,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: format!(
                    "Operation cannot be fulfilled on {qualified} \"{name}\": the object has been modified; please apply your changes to the latest version and try again"
                ),
                reason: "Conflict",
                code: 409,
                metadata: None,
                details: Some(Box::new(details)),
            },
        )
    }

    /// A 409 whose `details.causes` carry machine-readable reasons, as server-side apply's
    /// field-manager conflicts do (`FieldManagerConflict`).
    pub fn conflict_with_causes(message: String, causes: Vec<serde_json::Value>) -> StatusError {
        StatusError(
            StatusCode::CONFLICT,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Conflict",
                code: 409,
                metadata: None,
                details: Some(Box::new(serde_json::json!({ "causes": causes }))),
            },
        )
    }

    pub fn bad_request(message: String) -> StatusError {
        StatusError(
            StatusCode::BAD_REQUEST,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "BadRequest",
                code: 400,
                metadata: None,
                details: None,
            },
        )
    }

    pub fn unsupported_media_type(message: String) -> StatusError {
        StatusError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "UnsupportedMediaType",
                code: 415,
                metadata: None,
                details: None,
            },
        )
    }

    /// A rejected strategic merge patch: 422 when the patch is well-formed but exceeds the
    /// work budget, 400 for a malformed patch.
    pub fn patch_error(e: crate::patch::PatchError) -> StatusError {
        match e {
            crate::patch::PatchError::TooComplex(_) => Status::unprocessable_entity(e.to_string()),
            _ => Status::bad_request(e.to_string()),
        }
    }

    pub fn unprocessable_entity(message: String) -> StatusError {
        StatusError(
            StatusCode::UNPROCESSABLE_ENTITY,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Invalid",
                code: 422,
                metadata: None,
                details: None,
            },
        )
    }

    /// Upstream's `NewInvalid`: one 422 aggregating every field error as
    /// `<Kind>.<group> "<name>" is invalid: [a, b]`, with a `details.causes` entry per error.
    pub fn invalid_fields(group: &str, kind: &str, name: &str, errs: &[FieldError]) -> StatusError {
        let lines: Vec<String> = errs.iter().map(ToString::to_string).collect();
        let agg = if lines.len() == 1 {
            lines[0].clone()
        } else {
            format!("[{}]", lines.join(", "))
        };
        let qualified = if group.is_empty() {
            kind.to_owned()
        } else {
            format!("{kind}.{group}")
        };
        let mut e =
            Status::unprocessable_entity(format!("{qualified} \"{name}\" is invalid: {agg}"));
        let causes: Vec<_> = errs
            .iter()
            .map(
                |f| serde_json::json!({"reason": f.reason, "message": f.message, "field": f.field}),
            )
            .collect();
        e.1.details = Some(Box::new(serde_json::json!({
            "name": name,
            "group": group,
            "kind": kind,
            "causes": causes
        })));
        e
    }

    /// Upstream's 422 for failed `Validate{Create,Update,Patch}Options` (`kind` is e.g.
    /// `CreateOptions`): one `(field, reason, body)` per error, aggregated as `[a, b]` when
    /// there are several.
    pub fn invalid_options(
        kind: &'static str,
        errs: &[(String, &'static str, String)],
    ) -> StatusError {
        let lines: Vec<String> = errs.iter().map(|(f, _, b)| format!("{f}: {b}")).collect();
        let agg = if lines.len() == 1 {
            lines[0].clone()
        } else {
            format!("[{}]", lines.join(", "))
        };
        let mut e =
            Status::unprocessable_entity(format!("{kind}.meta.k8s.io \"\" is invalid: {agg}"));
        let causes: Vec<_> = errs
            .iter()
            .map(|(field, reason, body)| {
                serde_json::json!({"reason": reason, "message": body, "field": field})
            })
            .collect();
        e.1.details = Some(Box::new(serde_json::json!({
            "group": "meta.k8s.io",
            "kind": kind,
            "causes": causes
        })));
        e
    }

    pub fn expired(message: String) -> StatusError {
        StatusError(
            StatusCode::GONE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Expired",
                code: 410,
                metadata: None,
                details: None,
            },
        )
    }

    /// Build a 410 Gone / Expired error that includes a new continue token in
    /// `metadata.continue`.  Clients (client-go) use this token to restart the
    /// paginated list from the beginning without issuing an additional request.
    pub fn expired_with_continue(message: String, continue_token: String) -> StatusError {
        StatusError(
            StatusCode::GONE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Expired",
                code: 410,
                metadata: Some(Box::new(serde_json::json!({ "continue": continue_token }))),
                details: None,
            },
        )
    }

    /// A plain error rendered by upstream `ErrorToAPIStatus`: 500, reason `Unknown`, the
    /// error text as the message.
    pub fn unknown(message: String) -> StatusError {
        StatusError(
            StatusCode::INTERNAL_SERVER_ERROR,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Unknown",
                code: 500,
                metadata: None,
                details: None,
            },
        )
    }

    pub fn internal(message: String) -> StatusError {
        StatusError(
            StatusCode::INTERNAL_SERVER_ERROR,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "InternalError",
                code: 500,
                metadata: None,
                details: None,
            },
        )
    }

    /// Upstream `NewInternalError` shape (`Internal error occurred: <cause>` plus
    /// `details.causes`) whose message reaches the client unredacted. Only for text that is
    /// actionable and built from user-supplied config (webhook name, CRD content), never from
    /// store, sqlite, TLS or dial errors.
    pub fn internal_actionable(cause: String) -> StatusError {
        let mut err = Status::internal(format!("Internal error occurred: {cause}"));
        err.1.details = Some(Box::new(serde_json::json!({
            "causes": [{"message": cause}],
            ACTIONABLE_KEY: true
        })));
        err
    }

    pub fn request_entity_too_large(message: String) -> StatusError {
        StatusError(
            StatusCode::PAYLOAD_TOO_LARGE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "RequestEntityTooLarge",
                code: 413,
                metadata: None,
                details: None,
            },
        )
    }

    pub fn too_many_requests(message: String) -> StatusError {
        StatusError(
            StatusCode::TOO_MANY_REQUESTS,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "TooManyRequests",
                code: 429,
                metadata: None,
                details: None,
            },
        )
    }

    /// 429 carrying `details.retryAfterSeconds` (also emitted as a `Retry-After` header),
    /// which client-go's rate-limit backoff honours instead of hammering a saturated server.
    pub fn too_many_requests_retry_after(message: String, retry_after_seconds: u64) -> StatusError {
        let mut err = Self::too_many_requests(message);
        err.1.details = Some(Box::new(
            serde_json::json!({ "retryAfterSeconds": retry_after_seconds }),
        ));
        err
    }

    /// 429 with a `status.details.causes[]` entry, so client-go's
    /// `apierrors.HasStatusCause(err, cause_reason)` can match on it. Used by pod eviction
    /// to signal `DisruptionBudget` as the cause (matches upstream's eviction REST handler) —
    /// `kubectl drain` and the conformance suite both check this cause, not just the HTTP code.
    pub fn too_many_requests_with_cause(
        message: String,
        cause_reason: &str,
        cause_message: String,
    ) -> StatusError {
        StatusError(
            StatusCode::TOO_MANY_REQUESTS,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "TooManyRequests",
                code: 429,
                metadata: None,
                details: Some(Box::new(serde_json::json!({
                    "causes": [{"reason": cause_reason, "message": cause_message}]
                }))),
            },
        )
    }

    pub fn not_acceptable(message: String) -> StatusError {
        StatusError(
            StatusCode::NOT_ACCEPTABLE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "NotAcceptable",
                code: 406,
                metadata: None,
                details: None,
            },
        )
    }

    /// NamespaceLifecycle rejection of a create: 404 for a missing namespace, 403 with the
    /// `NamespaceTerminating` cause for one being deleted — the same responses upstream's
    /// admission plugin returns.
    pub fn namespace_create_rejected(
        ns: &str,
        err: &u7s_store::CreateNamespacedError,
    ) -> StatusError {
        if matches!(err, u7s_store::CreateNamespacedError::NamespaceNotFound) {
            return Status::not_found("", "namespaces", ns);
        }
        let mut e = Status::forbidden(format!(
            "unable to create new content in namespace {ns} because it is being terminated"
        ));
        e.1.details = Some(Box::new(serde_json::json!({
            "causes": [{
                "reason": "NamespaceTerminating",
                "message": format!("namespace {ns} is being terminated"),
                "field": "metadata.namespace"
            }]
        })));
        e
    }

    pub fn forbidden(message: String) -> StatusError {
        StatusError(
            StatusCode::FORBIDDEN,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Forbidden",
                code: 403,
                metadata: None,
                details: None,
            },
        )
    }

    pub fn service_unavailable(message: String) -> StatusError {
        StatusError(
            StatusCode::SERVICE_UNAVAILABLE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "ServiceUnavailable",
                code: 503,
                metadata: None,
                details: None,
            },
        )
    }

    /// Maps a failed store LIST. A scan that ran out of its time budget is upstream's
    /// request-timeout response (504, reason `Timeout`); anything else is an internal error.
    pub fn list_failure(e: &u7s_store::StoreError) -> StatusError {
        match e {
            u7s_store::StoreError::ScanBudgetExceeded => Status::gateway_timeout(
                "Timeout: request did not complete within the allotted timeout".to_string(),
            ),
            other => Status::internal(other.to_string()),
        }
    }

    pub fn gateway_timeout(message: String) -> StatusError {
        StatusError(
            StatusCode::GATEWAY_TIMEOUT,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Timeout",
                code: 504,
                metadata: None,
                details: None,
            },
        )
    }

    /// Upstream's `NewTooLargeResourceVersionError`: 504 Timeout with a
    /// `ResourceVersionTooLarge` cause and a retry hint, for a request that needs data at a
    /// resourceVersion this server has not reached.
    pub fn too_large_resource_version(requested: u64, current: u64) -> StatusError {
        StatusError(
            StatusCode::GATEWAY_TIMEOUT,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: format!(
                    "Timeout: Too large resource version: {requested}, current: {current}"
                ),
                reason: "Timeout",
                code: 504,
                metadata: None,
                details: Some(Box::new(serde_json::json!({
                    "retryAfterSeconds": 1,
                    "causes": [{
                        "reason": "ResourceVersionTooLarge",
                        "message": "Too large resource version"
                    }]
                }))),
            },
        )
    }

    /// 410 Gone — the resource existed but was permanently deleted.
    ///
    /// Informers (client-go reflector) distinguish 410 Gone from 404 Not Found:
    /// 410 means "stop retrying, this endpoint is gone"; 404 is treated as a
    /// transient error and retried with exponential backoff indefinitely.
    pub fn gone(message: String) -> StatusError {
        StatusError(
            StatusCode::GONE,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message,
                reason: "Gone",
                code: 410,
                metadata: None,
                details: None,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    async fn body_message(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        v["message"].as_str().unwrap().to_owned()
    }

    // A LIST that exhausted its scan budget must surface as upstream's 504 Timeout so clients
    // retry/back off, not as a 500 that looks like an apiserver bug.
    #[test]
    fn list_failure_maps_scan_budget_to_504_timeout() {
        let e = Status::list_failure(&u7s_store::StoreError::ScanBudgetExceeded);
        assert_eq!(e.0, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(e.1.reason, "Timeout");
        assert_eq!(e.1.code, 504);
        assert_eq!(
            e.1.message, "Timeout: request did not complete within the allotted timeout",
            "clients match upstream's request-timeout filter text"
        );
    }

    // Only a budget overrun is retryable; any other store failure is a real server fault and
    // must stay a 500 so it is not retried away.
    #[test]
    fn list_failure_keeps_non_budget_store_errors_as_500() {
        let io = std::io::Error::other("disk gone");
        let e = Status::list_failure(&u7s_store::StoreError::Io(io));
        assert_eq!(e.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(e.1.reason, "InternalError");
    }

    // A 500 built from a store/sqlite error must not reach the client (key layout, SQL
    // messages) but must reach the server log, or operators cannot diagnose it.
    #[tokio::test]
    async fn internal_error_body_is_generic_and_detail_is_logged() {
        crate::test_utils::tracing_capture::install_global_test_subscriber();
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let _guard = crate::test_utils::tracing_capture::TestBufferGuard::new(buf.clone());

        let resp = {
            let span = tracing::info_span!("request", request_id = "req-redact-1");
            let _entered = span.enter();
            Status::internal(
                "sqlite error: no such table; key not found: /registry/secrets/x".into(),
            )
            .into_response()
        };
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let msg = body_message(resp).await;
        assert_eq!(msg, "Internal error occurred");

        let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            log.contains("sqlite error: no such table; key not found: /registry/secrets/x"),
            "the redacted detail must be logged server-side: {log}"
        );
        assert!(
            log.contains("request_id=\"req-redact-1\""),
            "the log line must carry the request_id echoed as x-request-id, or an operator \
             cannot find the detail behind a client-reported failure: {log}"
        );
    }

    // An operator debugging a failing failurePolicy=Fail webhook must see which webhook
    // failed; the generic body would leave them guessing across every configured webhook.
    #[tokio::test]
    async fn internal_actionable_keeps_message_and_causes_for_the_client() {
        let resp = Status::internal_actionable(
            "failed calling webhook \"deny.example.com\": failed to call webhook".into(),
        )
        .into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v["reason"], "InternalError",
            "clients match IsInternalError"
        );
        assert_eq!(
            v["message"],
            "Internal error occurred: failed calling webhook \"deny.example.com\": failed to call webhook"
        );
        assert_eq!(
            v["details"]["causes"][0]["message"],
            "failed calling webhook \"deny.example.com\": failed to call webhook"
        );
        assert!(
            v["details"].get(ACTIONABLE_KEY).is_none(),
            "the internal marker must not leak into the response"
        );
    }

    // A future 500 that merely carries details.causes (e.g. built from a store error) must
    // stay redacted; only the explicit constructor opts out.
    #[tokio::test]
    async fn internal_error_with_causes_built_otherwise_stays_redacted() {
        let mut err = Status::internal("sqlite: disk I/O error at /var/lib/u7s/db".into());
        err.1.details = Some(Box::new(serde_json::json!({
            "causes": [{"message": "sqlite: disk I/O error at /var/lib/u7s/db"}]
        })));
        assert_eq!(
            body_message(err.into_response()).await,
            "Internal error occurred"
        );
    }

    // The pod-log proxy's 502 embeds the kubelet dial/TLS error with internal addresses.
    #[tokio::test]
    async fn bad_gateway_body_is_generic() {
        let resp = StatusError(
            StatusCode::BAD_GATEWAY,
            Status {
                kind: "Status",
                api_version: "v1",
                status: "Failure",
                message: "kubelet request failed: tls handshake with 10.0.0.7:10250".into(),
                reason: "BadGateway",
                code: 502,
                metadata: None,
                details: None,
            },
        )
        .into_response();
        assert_eq!(body_message(resp).await, "Bad Gateway");
    }

    // 4xx messages are for the client (validation errors etc.) and must stay intact.
    #[tokio::test]
    async fn client_error_messages_are_not_redacted() {
        let resp = Status::bad_request("spec.replicas: Invalid value".into()).into_response();
        assert_eq!(body_message(resp).await, "spec.replicas: Invalid value");
    }

    // Upstream's NotFound carries details{name, group, kind=lowercase plural resource};
    // clients (kubectl, client-go retries keyed on the missing object) read them instead of
    // parsing the message, so a Kind there ("Widget") would mis-identify the resource.
    #[test]
    fn not_found_carries_name_group_and_plural_kind_details() {
        let StatusError(_, status) = Status::not_found("example.com", "widgets", "web");
        let details = status.details.expect("NotFound must carry details");
        assert_eq!(details["name"], "web");
        assert_eq!(details["kind"], "widgets");
        assert_eq!(details["group"], "example.com");
        assert_eq!(status.message, "widgets.example.com \"web\" not found");
    }

    // Upstream's StatusDetails.Group is `omitempty` and GroupResource.String() drops the dot
    // for the core group: `pods "x" not found`, not `pods. "x" not found`.
    #[test]
    fn not_found_core_group_omits_group_and_dot() {
        let StatusError(_, status) = Status::not_found("", "pods", "x");
        assert_eq!(status.message, "pods \"x\" not found");
        let details = status.details.expect("NotFound must carry details");
        assert!(details.get("group").is_none(), "core group must be omitted");
    }

    // not_acceptable must produce HTTP 406 with reason "NotAcceptable" so client-go's
    // errors.IsNotAcceptable() returns true and the conformance test for Table 406 passes.
    #[test]
    fn not_acceptable_produces_406_with_correct_reason() {
        let StatusError(http_code, status) = Status::not_acceptable("test message".into());
        assert_eq!(
            http_code,
            StatusCode::NOT_ACCEPTABLE,
            "HTTP status must be 406 so client-go recognises Not Acceptable"
        );
        assert_eq!(
            status.code, 406,
            "Status.code must be 406 so Status().Code in conformance test equals int32(406)"
        );
        assert_eq!(
            status.reason, "NotAcceptable",
            "reason must be NotAcceptable so errors.IsNotAcceptable() returns true"
        );
    }

    // client-go's errors.IsAlreadyExists keys on reason, and callers read details.name /
    // details.kind / details.group to say which object collided.
    #[test]
    fn already_exists_matches_upstream_shape_for_core_and_grouped_resources() {
        let core = serde_json::to_value(Status::already_exists("", "configmaps", "cm").1).unwrap();
        assert_eq!(core["reason"], "AlreadyExists");
        assert_eq!(core["code"], 409);
        assert_eq!(core["message"], "configmaps \"cm\" already exists");
        assert_eq!(
            core["details"],
            serde_json::json!({"name": "cm", "kind": "configmaps"}),
            "core group must omit details.group"
        );

        let grouped =
            serde_json::to_value(Status::already_exists("apps", "deployments", "d").1).unwrap();
        assert_eq!(grouped["message"], "deployments.apps \"d\" already exists");
        assert_eq!(
            grouped["details"],
            serde_json::json!({"name": "d", "kind": "deployments", "group": "apps"})
        );
    }
}
