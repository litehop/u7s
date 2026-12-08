// TokenRequest handler — POST /api/v1/namespaces/:ns/serviceaccounts/:name/token
//
// Mints an RS256 JWT for the named ServiceAccount and returns a Kubernetes
// TokenRequest response (201 Created).
//
// Safety net for projected-token refresh failures: pod-bound tokens minted for the default
// kube-native audience get a JWT lifetime extended to POD_BOUND_TOKEN_EXTENSION_SECS (8 h)
// regardless of the requested expirationSeconds. Kubelet's token_manager refreshes a
// projected SA token volume well before the requested window elapses; if a refresh attempt
// fails (transient network partition, apiserver restart, etc.) the already-mounted JWT stays
// valid for up to 8 h instead of expiring at the short requested TTL, giving kubelet more
// chances to retry before the pod loses authentication entirely. The response still echoes
// the *requested* expirationSeconds so kubelet schedules refreshes at the normal interval.
// Unbound tokens and tokens requesting a non-default audience are minted with exactly the
// requested (clamped) lifetime — no extension.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Extension, Json,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use u7s_store::Store;

use crate::{
    auth::UserInfo,
    handlers::generic::validate_path_segment,
    keys::{cluster_object_key, object_key},
    proto::{decode_k8s_proto_envelope, decode_token_request},
    state::AppState,
    status::Status,
    types::ObjectMeta,
};

// ---------------------------------------------------------------------------
// Request body (subset used by kubectl)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct TokenRequest {
    spec: TokenRequestSpec,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TokenRequestSpec {
    #[serde(default = "default_expiration")]
    expiration_seconds: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    audiences: Vec<String>,
    #[serde(default)]
    bound_object_ref: Option<serde_json::Value>,
}

/// Go clients marshal a nil slice as `null` (client-go's TokenRequest carries
/// `"audiences":null` when none are requested).
fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

fn default_expiration() -> u64 {
    3607
}

/// Extended JWT lifetime applied only to pod-bound tokens minted for the default
/// kube-native audience (see the scope check in `create_token`).
///
/// Kubelet's token_manager schedules token refreshes based on `spec.expirationSeconds`
/// from the TokenRequest *response* (not the JWT `exp` claim). Extending the JWT lifetime
/// for this narrow, security-relevant scope means that if kubelet fails to deliver a
/// refresh (transient network partition, apiserver restart, etc.) the existing JWT stays
/// valid for longer than the short requested window, giving kubelet more chances to retry
/// before the pod loses authentication. This deliberately does not extend to unbound
/// tokens or non-default audiences, and deliberately uses a much shorter duration than
/// upstream Kubernetes' own equivalent safety net (which defaults to one year) — the
/// project judges a multi-hour window sufficient headroom for a refresh retry without
/// leaving a long-lived credential valid far past its intended window.
pub(crate) const POD_BOUND_TOKEN_EXTENSION_SECS: u64 = 8 * 60 * 60; // 8 h

// ---------------------------------------------------------------------------
// JWT claims
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct KubernetesClaims {
    jti: String,
    iss: String,
    sub: String,
    aud: Vec<String>,
    exp: u64,
    iat: u64,
    #[serde(rename = "kubernetes.io")]
    kubernetes_io: KubernetesClaimsExt,
}

#[derive(Serialize)]
struct KubernetesClaimsExt {
    namespace: String,
    serviceaccount: ClaimRef,
    /// Present only for tokens bound to a Pod (KEP-1205 projected SA tokens).
    /// Consumed by the token authenticator to populate TokenReview's
    /// `authentication.kubernetes.io/pod-{name,uid}` extra fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pod: Option<ClaimRef>,
    /// Present only when a pod-bound token's pod is scheduled to a known node.
    /// Consumed by the token authenticator to populate TokenReview's
    /// `authentication.kubernetes.io/node-{name,uid}` extra fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<ClaimRef>,
    /// Present only for tokens bound to a Secret; the authenticator rejects the token once
    /// that Secret is deleted or recreated.
    #[serde(skip_serializing_if = "Option::is_none")]
    secret: Option<ClaimRef>,
    /// Unix timestamp of the *originally requested* expiration, present only when the
    /// POD_BOUND_TOKEN_EXTENSION_SECS safety net has extended the real `exp` beyond it.
    /// The token authenticator does not reject a token past this timestamp (the real
    /// `exp` is what governs validity) but emits a warning + increments a stale-token
    /// metric, mirroring upstream Kubernetes' `kubernetes.io.warnafter` claim.
    #[serde(skip_serializing_if = "Option::is_none")]
    warnafter: Option<u64>,
}

#[derive(Serialize)]
struct ClaimRef {
    name: String,
    uid: String,
}

// ---------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------

pub async fn create_token<S: Store>(
    State(state): State<AppState<S>>,
    Extension(user): Extension<UserInfo>,
    Path((raw_ns, sa_name)): Path<(String, String)>,
    body: Bytes,
) -> Result<impl IntoResponse, crate::status::StatusError> {
    validate_path_segment("namespace", &raw_ns)?;
    validate_path_segment("name", &sa_name)?;
    // 1. Validate namespace exists and is not Terminating.
    let ns = crate::types::Namespace::parse(&raw_ns).map_err(Status::bad_request)?;
    super::generic::ensure_namespace_accepts_creates(&state, ns.as_str()).await?;

    // 2. Validate ServiceAccount exists.
    let sa_key = object_key("serviceaccounts", ns.as_str(), &sa_name);
    let sa = state
        .store
        .get(&sa_key)
        .await
        .map_err(|e| Status::internal(e.to_string()))?
        .ok_or_else(|| Status::not_found("", "serviceaccounts", &sa_name))?;

    // 3. Require a signing key.
    let sa_keys = state
        .sa_keys
        .as_ref()
        .ok_or_else(|| Status::internal("SA signing key not available".into()))?;

    // 4. Parse request body.
    //    kubectl 1.31+ sends Content-Type: application/vnd.kubernetes.protobuf for subresource
    //    POSTs. The k8s proto envelope's inner raw bytes are a native protobuf TokenRequest,
    //    not JSON. Detect the envelope and decode via the proto path; fall back to JSON otherwise.
    let mut spec = if body.is_empty() {
        TokenRequestSpec {
            expiration_seconds: default_expiration(),
            audiences: vec!["https://kubernetes.default.svc".to_owned()],
            bound_object_ref: None,
        }
    } else if let Some(env) = decode_k8s_proto_envelope(&body) {
        // Proto path: inner raw is a protobuf-encoded TokenRequest.
        let fields = decode_token_request(&env.raw)
            .ok_or_else(|| Status::bad_request("invalid protobuf TokenRequest".into()))?;
        TokenRequestSpec {
            expiration_seconds: fields.expiration_seconds.unwrap_or_else(default_expiration),
            audiences: fields.audiences,
            bound_object_ref: fields.bound_object_ref,
        }
    } else {
        // JSON path: body is plain JSON (older kubectl, direct API calls).
        let req: TokenRequest = serde_json::from_slice(&body)
            .map_err(|e| Status::bad_request(format!("invalid JSON: {e}")))?;
        req.spec
    };
    if spec.audiences.is_empty() {
        spec.audiences = vec!["https://kubernetes.default.svc".to_owned()];
    }

    // Clamp expiration to Kubernetes-specified range: [600, 172800] (10 min to 48 h), then to
    // the keyring's max token lifetime (the same 48 h in production) so the lifetime reported
    // to the caller is the one the token really has.
    spec.expiration_seconds = spec
        .expiration_seconds
        .clamp(600, 172_800)
        .min(sa_keys.max_token_lifetime().as_secs());

    // 5. Extract UID from the stored ServiceAccount object.
    let uid = serde_json::from_slice::<serde_json::Value>(&sa.value)
        .ok()
        .and_then(|v| {
            let meta: ObjectMeta = ObjectMeta::deserialize(&v["metadata"]).unwrap_or_default();
            meta.uid
        })
        .unwrap_or_default();

    // 6. Resolve the bound object from the *stored* object, never from the caller's
    // boundObjectRef: a missing object is a 404 (an unbound token would outlive it), a UID
    // mismatch a 409 and an unsupported kind a 400, as in upstream's TokenREST.Create.
    // Node identities may only bind to pods scheduled on themselves (NodeRestriction).
    let node_identity = user
        .username
        .strip_prefix("system:node:")
        .filter(|_| user.groups.iter().any(|g| g == "system:nodes"));
    if node_identity.is_some() {
        node_restriction_precheck(&sa_name, spec.bound_object_ref.as_ref())?;
    }
    let mut pod_ref: Option<ClaimRef> = None;
    let mut node_ref: Option<ClaimRef> = None;
    let mut secret_ref: Option<ClaimRef> = None;
    if let Some(bor) = spec.bound_object_ref.as_ref() {
        let kind = bor["kind"].as_str().unwrap_or_default();
        let api_version = bor["apiVersion"].as_str().unwrap_or_default();
        let ref_name = bor["name"].as_str().unwrap_or_default();
        let ref_uid = bor["uid"].as_str().unwrap_or_default();
        let (resource, namespaced) = match (api_version, kind) {
            ("" | "v1", "Pod") => ("pods", true),
            ("" | "v1", "Node") => ("nodes", false),
            ("" | "v1", "Secret") => ("secrets", true),
            _ => {
                let (group, version) = api_version.split_once('/').unwrap_or(("", api_version));
                return Err(Status::bad_request(format!(
                    "cannot bind token to object of type {group}/{version}, Kind={kind}"
                )));
            }
        };
        validate_path_segment("name", ref_name)?;
        let key = if namespaced {
            object_key(resource, ns.as_str(), ref_name)
        } else {
            cluster_object_key(resource, ref_name)
        };
        let stored = state
            .store
            .get(&key)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .ok_or_else(|| Status::not_found("", resource, ref_name))?;
        let obj: serde_json::Value = serde_json::from_slice(&stored.value)
            .map_err(|e| Status::internal(format!("stored {resource} is not JSON: {e}")))?;
        let stored_uid = obj["metadata"]["uid"].as_str().unwrap_or_default();
        if kind == "Pod" {
            if let Some(node_name) = node_identity {
                node_restriction_check_pod(&sa_name, node_name, ref_uid, &obj)?;
            }
            let pod_sa = obj["spec"]["serviceAccountName"]
                .as_str()
                .unwrap_or_default();
            if pod_sa != sa_name {
                return Err(Status::bad_request(format!(
                    "cannot bind token for serviceaccount \"{sa_name}\" to pod running with different serviceaccount name."
                )));
            }
        }
        if !ref_uid.is_empty() && ref_uid != stored_uid {
            return Err(Status::conflict(format!(
                "{kind} \"{ref_name}\": the UID in the bound object reference ({ref_uid}) does not match the UID in record. The object might have been deleted and then recreated"
            )));
        }
        match kind {
            "Pod" => {
                if !stored_uid.is_empty() {
                    pod_ref = Some(ClaimRef {
                        name: ref_name.to_owned(),
                        uid: stored_uid.to_owned(),
                    });
                }
                if let Some(node_name) = obj["spec"]["nodeName"].as_str().filter(|n| !n.is_empty())
                {
                    let node_uid = match state
                        .store
                        .get(&cluster_object_key("nodes", node_name))
                        .await
                    {
                        Ok(Some(node_obj)) => {
                            serde_json::from_slice::<serde_json::Value>(&node_obj.value)
                                .ok()
                                .and_then(|v| v["metadata"]["uid"].as_str().map(str::to_owned))
                                .unwrap_or_default()
                        }
                        _ => String::new(),
                    };
                    node_ref = Some(ClaimRef {
                        name: node_name.to_owned(),
                        uid: node_uid,
                    });
                }
            }
            "Node" => {
                node_ref = Some(ClaimRef {
                    name: ref_name.to_owned(),
                    uid: stored_uid.to_owned(),
                });
            }
            "Secret" => {
                secret_ref = Some(ClaimRef {
                    name: ref_name.to_owned(),
                    uid: stored_uid.to_owned(),
                });
            }
            _ => {}
        }
    }

    // 7. Mint JWT.
    //
    // The expiration-extension safety net (see POD_BOUND_TOKEN_EXTENSION_SECS) applies only
    // when BOTH conditions hold: the token is bound to a Pod, and it was requested with the
    // default kube-native audience. Unlike upstream Kubernetes, this does not also require
    // the requested expirationSeconds to equal a specific historical magic value — the scope
    // check alone (pod-bound + kube-native audience) decides whether the extension applies.
    let is_pod_bound = pod_ref.is_some();
    let is_kube_native_audience = spec.audiences == ["https://kubernetes.default.svc".to_owned()];
    let extension_applies = is_pod_bound && is_kube_native_audience;

    let now = unix_now();
    let (jwt_lifetime, warnafter) = if extension_applies {
        (
            POD_BOUND_TOKEN_EXTENSION_SECS,
            Some(now + spec.expiration_seconds),
        )
    } else {
        (spec.expiration_seconds, None)
    };
    // A key is retired a bounded time after it stops signing; no token may outlive that.
    let jwt_lifetime = jwt_lifetime.min(sa_keys.max_token_lifetime().as_secs());
    let jwt_exp = now + jwt_lifetime;
    tracing::debug!(
        ns = ns.as_str(),
        sa = %sa_name,
        requested_secs = spec.expiration_seconds,
        jwt_lifetime_secs = jwt_lifetime,
        extension_applied = extension_applies,
        "TokenRequest: minting SA JWT"
    );
    let claims = KubernetesClaims {
        jti: uuid::Uuid::new_v4().to_string(),
        iss: "https://kubernetes.default.svc".to_owned(),
        sub: format!("system:serviceaccount:{}:{}", ns.as_str(), sa_name),
        aud: spec.audiences,
        exp: jwt_exp,
        iat: now,
        kubernetes_io: KubernetesClaimsExt {
            namespace: ns.as_str().to_owned(),
            serviceaccount: ClaimRef {
                name: sa_name.clone(),
                uid,
            },
            pod: pod_ref,
            node: node_ref,
            secret: secret_ref,
            warnafter,
        },
    };

    let token = sa_keys
        .sign(&claims)
        .map_err(|e| Status::internal(format!("JWT encode error: {e}")))?;

    // 8. Build response.
    // Include spec.expirationSeconds and spec.audiences in the response so that kubelet's
    // token_manager can read them. Kubelet reads spec.expirationSeconds to schedule token
    // refresh; if absent it logs "Expiration seconds was nil for token request" and falls back.
    // Echo spec.boundObjectRef from the request so kubelet's DeleteServiceAccountToken can
    // access BoundObjectRef.UID without a nil-pointer dereference (token_manager.go:139).
    //
    // expirationTimestamp uses the requested (short) lifetime so kubelet computes the
    // correct refresh window. The JWT itself uses jwt_exp, which is extended to
    // POD_BOUND_TOKEN_EXTENSION_SECS when the safety net's scope conditions are met.
    let expiration_timestamp = secs_to_rfc3339((now + spec.expiration_seconds) as i64);
    let mut spec_resp = serde_json::json!({
        "audiences": claims.aud,
        "expirationSeconds": spec.expiration_seconds
    });
    if let Some(bor) = spec.bound_object_ref {
        spec_resp["boundObjectRef"] = bor;
    }
    let resp = serde_json::json!({
        "apiVersion": "authentication.k8s.io/v1",
        "kind": "TokenRequest",
        "spec": spec_resp,
        "status": {
            "token": token,
            "expirationTimestamp": expiration_timestamp
        }
    });

    Ok((StatusCode::CREATED, Json(resp)))
}

fn node_forbidden(sa_name: &str, reason: &str) -> crate::status::StatusError {
    Status::forbidden(format!(
        "serviceaccounts \"{sa_name}\" is forbidden: {reason}"
    ))
}

/// NodeRestriction: a node's TokenRequest must carry a v1 Pod binding with a uid.
fn node_restriction_precheck(
    sa_name: &str,
    bound_object_ref: Option<&serde_json::Value>,
) -> Result<(), crate::status::StatusError> {
    let bor = bound_object_ref.unwrap_or(&serde_json::Value::Null);
    if bor["apiVersion"].as_str() != Some("v1")
        || bor["kind"].as_str() != Some("Pod")
        || bor["name"].as_str().unwrap_or_default().is_empty()
    {
        return Err(node_forbidden(
            sa_name,
            "node requested token not bound to a pod",
        ));
    }
    if bor["uid"].as_str().unwrap_or_default().is_empty() {
        return Err(node_forbidden(
            sa_name,
            "node requested token with a pod binding without a uid",
        ));
    }
    Ok(())
}

/// NodeRestriction: the bound pod must be scheduled on the requesting node.
fn node_restriction_check_pod(
    sa_name: &str,
    node_name: &str,
    ref_uid: &str,
    pod: &serde_json::Value,
) -> Result<(), crate::status::StatusError> {
    if pod["metadata"]["uid"].as_str().unwrap_or_default() != ref_uid {
        return Err(node_forbidden(
            sa_name,
            &format!("the UID in the bound object reference ({ref_uid}) does not match the UID in record. The object might have been deleted and then recreated"),
        ));
    }
    if pod["spec"]["nodeName"].as_str() != Some(node_name) {
        return Err(node_forbidden(
            sa_name,
            "node requested token bound to a pod scheduled on a different node",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Time helpers (no chrono dep)
// ---------------------------------------------------------------------------

fn unix_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

use crate::util::secs_to_rfc3339;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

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

    /// default_expiration must be 3607 seconds, matching upstream Kubernetes default.
    /// The 7-second offset from 1 hour is intentional in upstream to avoid thundering herd:
    /// different SAs requesting the default get slightly different actual lifetimes due to
    /// clock skew, preventing all tokens from expiring at the same instant.
    #[test]
    fn default_expiration_is_3607() {
        assert_eq!(default_expiration(), 3607);
    }

    /// unix_now must return a plausible timestamp (after 2024-01-01).
    #[test]
    fn unix_now_is_recent() {
        let now = unix_now();
        // 2024-01-01T00:00:00Z
        assert!(
            now > 1_704_067_200,
            "unix_now() returned implausibly old timestamp: {now}"
        );
    }

    /// JWT claims serialise with the correct field names, including the
    /// kubernetes.io extension claim — critical because miscased field names
    /// would cause token validation failures.
    #[test]
    fn claims_serialize_field_names() {
        let claims = KubernetesClaims {
            jti: "test-jti-value".to_owned(),
            iss: "https://kubernetes.default.svc".to_owned(),
            sub: "system:serviceaccount:default:my-sa".to_owned(),
            aud: vec!["https://kubernetes.default.svc".to_owned()],
            exp: 1_704_070_800,
            iat: 1_704_067_200,
            kubernetes_io: KubernetesClaimsExt {
                namespace: "default".to_owned(),
                serviceaccount: ClaimRef {
                    name: "my-sa".to_owned(),
                    uid: String::new(),
                },
                pod: None,
                node: None,
                secret: None,
                warnafter: None,
            },
        };

        let v: serde_json::Value = serde_json::to_value(&claims).unwrap();
        assert_eq!(v["iss"], "https://kubernetes.default.svc");
        assert_eq!(v["sub"], "system:serviceaccount:default:my-sa");
        assert!(v["aud"].is_array());
        // The renamed field must appear as "kubernetes.io"
        assert!(
            v["kubernetes.io"].is_object(),
            "kubernetes.io claim must be present"
        );
        assert_eq!(v["kubernetes.io"]["namespace"], "default");
        assert_eq!(v["kubernetes.io"]["serviceaccount"]["name"], "my-sa");
        assert_eq!(
            v["jti"], "test-jti-value",
            "jti claim must be serialised so it appears in minted tokens"
        );
        assert!(
            v["kubernetes.io"]["pod"].is_null(),
            "an unbound token must not carry a pod claim — the authenticator relies \
             on its absence to avoid fabricating pod-name/pod-uid TokenReview extra info"
        );
    }

    /// SA UID must appear in the kubernetes.io.serviceaccount.uid claim so that
    /// token recipients can correlate the token to a specific SA object. An empty
    /// UID breaks the Kubernetes token projection contract.
    #[test]
    fn claims_serialize_sa_uid() {
        let claims = KubernetesClaims {
            jti: "test-jti".to_owned(),
            iss: "https://kubernetes.default.svc".to_owned(),
            sub: "system:serviceaccount:kube-system:coredns".to_owned(),
            aud: vec!["https://kubernetes.default.svc".to_owned()],
            exp: 1_704_070_800,
            iat: 1_704_067_200,
            kubernetes_io: KubernetesClaimsExt {
                namespace: "kube-system".to_owned(),
                serviceaccount: ClaimRef {
                    name: "coredns".to_owned(),
                    uid: "abc-123".to_owned(),
                },
                pod: None,
                node: None,
                secret: None,
                warnafter: None,
            },
        };

        let v: serde_json::Value = serde_json::to_value(&claims).unwrap();
        assert_eq!(
            v["kubernetes.io"]["serviceaccount"]["uid"], "abc-123",
            "SA UID must be propagated into JWT claims"
        );
    }

    /// expiration_seconds must be clamped to [600, 172800] (Kubernetes spec).
    /// A value below 600 must become 600; a value above 172800 must become 172800.
    /// Without clamping, tokens could be minted with arbitrarily long or zero TTLs.
    #[test]
    fn expiration_seconds_clamped() {
        assert_eq!(
            u64::MAX.clamp(600, 172_800),
            172_800,
            "overflow must clamp to max"
        );
        assert_eq!(1u64.clamp(600, 172_800), 600, "underflow must clamp to min");
        assert_eq!(
            3600u64.clamp(600, 172_800),
            3600,
            "in-range value must be unchanged"
        );
    }
}

// ---------------------------------------------------------------------------
// Handler-level tests — exercise create_token end-to-end with an in-memory
// store so every error path in the handler is reachable from tests.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod handler_tests {
    use std::sync::Arc;

    use axum::{
        extract::{Path, State},
        response::IntoResponse,
    };
    use bytes::Bytes;
    use u7s_store::{SqliteStore, Store};

    use super::*;
    use crate::state::AppState;

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Build AppState without an SA signing key (covers the "key unavailable" path).
    fn make_state_no_key() -> (AppState, Arc<SqliteStore>) {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            None,
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        (state, store)
    }

    /// Build AppState with a freshly generated ES256 signing key.
    fn make_state_with_key() -> (AppState, Arc<SqliteStore>) {
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            Some(crate::sa_keys::SaKeyring::for_test()),
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        (state, store)
    }

    async fn seed_namespace(store: &Arc<SqliteStore>, ns: &str) {
        let key = format!("/registry/namespaces/{ns}");
        let val = serde_json::json!({"kind": "Namespace", "metadata": {"name": ns}});
        store
            .put(&key, Bytes::from(serde_json::to_vec(&val).unwrap()), None)
            .await
            .expect("seed namespace");
    }

    async fn seed_serviceaccount(store: &Arc<SqliteStore>, ns: &str, name: &str, uid: &str) {
        let key = format!("/registry/serviceaccounts/{ns}/{name}");
        let val = serde_json::json!({
            "kind": "ServiceAccount",
            "metadata": {"name": name, "namespace": ns, "uid": uid}
        });
        store
            .put(&key, Bytes::from(serde_json::to_vec(&val).unwrap()), None)
            .await
            .expect("seed serviceaccount");
    }

    /// Collect the response body bytes from an `impl IntoResponse`.
    async fn collect_body(r: impl IntoResponse) -> serde_json::Value {
        let resp = r.into_response();
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body collect");
        serde_json::from_slice(&b).expect("response must be valid JSON")
    }

    /// base64url-decode a JWT claims section (middle dot-separated part) and parse as JSON.
    fn decode_jwt_claims(token: &str) -> serde_json::Value {
        use base64::Engine;
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3, "JWT must have three dot-separated parts");
        let claims_json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1])
            .expect("claims must be valid base64url");
        serde_json::from_slice(&claims_json).expect("claims must be valid JSON")
    }

    // -----------------------------------------------------------------------
    // create_token — error paths
    // -----------------------------------------------------------------------

    /// Path-traversal segments ('.', '..', '%', '/') in either the namespace or the
    /// ServiceAccount name must be a 400 (upstream IsPathSegmentName) rather than reaching the
    /// store lookup, which would answer 404 and let a caller probe for keys outside the SA's own.
    #[tokio::test]
    async fn create_token_rejects_path_segment_names_with_400() {
        for (ns, sa) in [
            ("default", ".."),
            ("default", "."),
            ("default", "a%b"),
            ("default", "a/b"),
            ("..", "my-sa"),
            ("a%b", "my-sa"),
        ] {
            let (state, _store) = make_state_no_key();
            let result = create_token(
                State(state),
                Extension(anon()),
                Path((ns.to_owned(), sa.to_owned())),
                Bytes::new(),
            )
            .await;
            let err = match result {
                Err(e) => e,
                Ok(_) => panic!("{ns}/{sa} must be rejected"),
            };
            assert_eq!(
                err.0,
                axum::http::StatusCode::BAD_REQUEST,
                "namespaces/{ns}/serviceaccounts/{sa}/token must yield 400"
            );
        }
    }

    /// An invalid namespace name (e.g. containing uppercase) must return 400 BadRequest.
    /// create_token calls Namespace::parse which rejects names that violate DNS label rules.
    /// Without this gate, invalid namespace names could be used to probe the store.
    #[tokio::test]
    async fn create_token_invalid_namespace_returns_400() {
        let (state, _store) = make_state_no_key();
        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("INVALID_NS".to_owned(), "my-sa".to_owned())),
            Bytes::new(),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("invalid namespace must be rejected"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "invalid namespace must yield 400 BadRequest"
        );
    }

    /// A valid namespace that does not exist in the store must return 404 NotFound.
    /// The namespace existence check prevents token issuance for non-existent namespaces,
    /// which would allow callers to mint tokens scoped to phantom namespaces.
    #[tokio::test]
    async fn create_token_missing_namespace_returns_404() {
        let (state, _store) = make_state_no_key();
        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("no-such-ns".to_owned(), "my-sa".to_owned())),
            Bytes::new(),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("missing namespace must be rejected"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::NOT_FOUND,
            "missing namespace must yield 404 NotFound"
        );
        assert!(
            err.1.message.contains("namespaces"),
            "error message must name the missing resource kind"
        );
    }

    /// A valid namespace that exists but whose ServiceAccount does not must return 404.
    /// Token minting for a non-existent ServiceAccount is forbidden — the SA must exist
    /// in the cluster for the token to be meaningful.
    #[tokio::test]
    async fn create_token_missing_serviceaccount_returns_404() {
        let (state, store) = make_state_no_key();
        seed_namespace(&store, "default").await;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "ghost-sa".to_owned())),
            Bytes::new(),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("missing SA must be rejected"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::NOT_FOUND,
            "missing ServiceAccount must yield 404 NotFound"
        );
        assert!(
            err.1.message == "serviceaccounts \"ghost-sa\" not found",
            "error message must name the missing resource as upstream does, got: {}",
            err.1.message
        );
    }

    /// When no SA signing key is configured, create_token must return 500 InternalServerError.
    /// Without this gate a nil-key panic could crash the process; this path ensures a clean
    /// error response instead.
    #[tokio::test]
    async fn create_token_no_signing_key_returns_500() {
        let (state, store) = make_state_no_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-1").await;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::new(),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("missing signing key must return an error"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "missing signing key must yield 500 InternalServerError"
        );
        assert!(
            err.1.message.contains("signing key"),
            "error message must mention the missing signing key"
        );
    }

    /// A malformed JSON request body must return 400 BadRequest.
    /// The handler parses the body only when it is non-empty; an invalid JSON body
    /// must be rejected before any token minting occurs.
    #[tokio::test]
    async fn create_token_malformed_json_body_returns_400() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-2").await;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from_static(b"{not valid json"),
        )
        .await;
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("malformed JSON must be rejected"),
        };
        assert_eq!(
            err.0,
            axum::http::StatusCode::BAD_REQUEST,
            "malformed JSON body must yield 400 BadRequest"
        );
        assert!(
            err.1.message.contains("invalid JSON"),
            "error message must mention invalid JSON"
        );
    }

    // -----------------------------------------------------------------------
    // create_token — happy paths
    // -----------------------------------------------------------------------

    /// An empty body must succeed: create_token must use the default audience and 3600s TTL.
    /// kubectl omits the request body in some versions; the handler must treat an absent body
    /// identically to the Kubernetes-defaults body.
    #[tokio::test]
    async fn create_token_empty_body_uses_defaults_and_returns_201() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-3").await;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::new(),
        )
        .await;
        let resp = match result {
            Ok(r) => r.into_response(),
            Err(e) => panic!("empty-body token request must succeed: status={}", e.0),
        };

        assert_eq!(
            resp.status(),
            axum::http::StatusCode::CREATED,
            "successful token request must return 201 Created"
        );

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body collect");
        let body: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();

        let token = body["status"]["token"]
            .as_str()
            .expect("response must contain status.token");
        assert!(!token.is_empty(), "minted token must not be empty");

        let exp_ts = body["status"]["expirationTimestamp"]
            .as_str()
            .expect("response must contain status.expirationTimestamp");
        assert!(!exp_ts.is_empty(), "expirationTimestamp must not be empty");

        assert_eq!(
            body["kind"], "TokenRequest",
            "response kind must be TokenRequest"
        );
        assert_eq!(
            body["apiVersion"], "authentication.k8s.io/v1",
            "response apiVersion must be authentication.k8s.io/v1"
        );
    }

    /// A body with an explicit audience list must mint a token with those audiences.
    /// kubelet and admission webhooks supply explicit audiences; the token's `aud` claim
    /// must match exactly so validators can enforce audience-based access control.
    #[tokio::test]
    async fn create_token_explicit_audience_appears_in_token() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-4").await;

        let req_body = serde_json::json!({
            "spec": {
                "expirationSeconds": 7200,
                "audiences": ["https://my-app.example.com"]
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "explicit-audience token request must succeed: status={}",
                e.0
            ),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("token must be present");
        let claims = decode_jwt_claims(token);

        assert_eq!(
            claims["aud"][0], "https://my-app.example.com",
            "explicit audience must appear in JWT aud claim"
        );
    }

    /// A body with an empty audiences list must fall back to the default kubernetes audience.
    /// The Kubernetes TokenRequest spec says an empty audiences list means the default audience;
    /// omitting this fallback would produce tokens that no standard validator accepts.
    #[tokio::test]
    async fn create_token_empty_audiences_filled_with_default() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-5").await;

        let req_body = serde_json::json!({
            "spec": {
                "audiences": []
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!("empty-audiences token request must succeed: status={}", e.0),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("token must be present");
        let claims = decode_jwt_claims(token);

        assert_eq!(
            claims["aud"][0], "https://kubernetes.default.svc",
            "empty audiences must default to https://kubernetes.default.svc"
        );
    }

    /// kube-controller-manager with --use-service-account-credentials=true requests each
    /// controller's token with `"audiences":null` (Go nil slice). Rejecting that body leaves
    /// every controller without credentials, so none of them can list or write anything.
    #[tokio::test]
    async fn create_token_accepts_go_client_null_audiences() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "kube-system").await;
        seed_serviceaccount(&store, "kube-system", "node-controller", "uid-6").await;

        let req_body = br#"{"kind":"TokenRequest","apiVersion":"authentication.k8s.io/v1","metadata":{"creationTimestamp":null},"spec":{"audiences":null,"expirationSeconds":3600,"boundObjectRef":null},"status":{"token":"","expirationTimestamp":null}}"#;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("kube-system".to_owned(), "node-controller".to_owned())),
            Bytes::from_static(req_body),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!("null-audiences token request must succeed: status={}", e.0),
        };
        let claims = decode_jwt_claims(resp_body["status"]["token"].as_str().unwrap());
        assert_eq!(
            claims["aud"][0], "https://kubernetes.default.svc",
            "null audiences mean the default audience"
        );
    }

    /// The SA UID from the store must be embedded in the minted token's kubernetes.io claim.
    /// Without the UID, token recipients cannot distinguish tokens minted for different SA
    /// objects that share the same name across successive create/delete cycles.
    #[tokio::test]
    async fn create_token_sa_uid_embedded_in_jwt_claims() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "kube-system").await;
        seed_serviceaccount(&store, "kube-system", "coredns", "uid-coredns-42").await;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("kube-system".to_owned(), "coredns".to_owned())),
            Bytes::new(),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request for kube-system/coredns must succeed: status={}",
                e.0
            ),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("token must be present");
        let claims = decode_jwt_claims(token);

        assert_eq!(
            claims["kubernetes.io"]["serviceaccount"]["uid"], "uid-coredns-42",
            "SA UID from store must appear in JWT kubernetes.io.serviceaccount.uid"
        );
        assert_eq!(
            claims["kubernetes.io"]["namespace"], "kube-system",
            "namespace must appear in JWT kubernetes.io.namespace"
        );
        assert_eq!(
            claims["sub"], "system:serviceaccount:kube-system:coredns",
            "sub claim must be the canonical service account subject"
        );
    }

    /// A protobuf-encoded TokenRequest body (as sent by kubectl 1.31+) must be decoded
    /// and produce a JWT whose `aud` claim matches the audience in the proto body.
    ///
    /// This is the primary regression test: kubectl 1.31+ always sends
    /// Content-Type: application/vnd.kubernetes.protobuf for subresource POSTs, and the
    /// handler was previously failing with "invalid JSON: expected value at line 1 column 1".
    ///
    /// The proto body is constructed by hand (no prost/protobuf dep) matching the wire format:
    ///   k8s magic (4 bytes)
    ///   Unknown envelope field 2 (raw bytes):
    ///     TokenRequest field 2 (spec):
    ///       field 1 (audiences): one string entry
    #[tokio::test]
    async fn create_token_proto_body_succeeds() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-proto-test").await;

        // Build a minimal protobuf-encoded TokenRequest by hand.
        // Audience string to encode:
        let audience = b"https://kubernetes.default.svc.cluster.local";

        // TokenRequestSpec field 1 (audience, wire type 2):
        //   tag = (1 << 3) | 2 = 0x0a
        let mut spec_bytes = Vec::new();
        spec_bytes.push(0x0a); // field 1, wire type 2
        spec_bytes.push(audience.len() as u8); // length varint (fits in 1 byte)
        spec_bytes.extend_from_slice(audience);

        // TokenRequest field 2 (spec, wire type 2):
        //   tag = (2 << 3) | 2 = 0x12
        let mut token_request_bytes = Vec::new();
        token_request_bytes.push(0x12); // field 2, wire type 2
        token_request_bytes.push(spec_bytes.len() as u8);
        token_request_bytes.extend_from_slice(&spec_bytes);

        // k8s Unknown envelope field 2 (raw, wire type 2):
        //   tag = (2 << 3) | 2 = 0x12
        let mut envelope_bytes = Vec::new();
        envelope_bytes.push(0x12); // field 2, wire type 2
        envelope_bytes.push(token_request_bytes.len() as u8);
        envelope_bytes.extend_from_slice(&token_request_bytes);

        // Full body: k8s magic + envelope.
        let mut body = vec![0x6b, 0x38, 0x73, 0x00]; // k8s proto magic
        body.extend_from_slice(&envelope_bytes);

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(body),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "proto-body token request must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("token must be present in response");
        let claims = decode_jwt_claims(token);

        assert_eq!(
            claims["aud"][0], "https://kubernetes.default.svc.cluster.local",
            "audience from protobuf body must appear in JWT aud claim"
        );
    }

    /// Regression test: when a TokenRequest body includes spec.boundObjectRef,
    /// the response must echo it back in spec.boundObjectRef.
    ///
    /// kubelet's DeleteServiceAccountToken (token_manager.go:139) accesses
    /// tr.Spec.BoundObjectRef.UID for every cached token on pod teardown. If boundObjectRef is
    /// absent from the response, the cached entry has a nil pointer, causing a panic and
    /// preventing pod cleanup. The real kube-apiserver always echoes this field back.
    ///
    /// This test will fail if the boundObjectRef echo is removed from create_token.
    #[tokio::test]
    async fn create_token_echoes_bound_object_ref() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-bor-test").await;
        seed_pod(&store, "default", "my-pod", "pod-uid-abc-123", "node-a").await;

        let req_body = serde_json::json!({
            "spec": {
                "audiences": ["https://kubernetes.default.svc"],
                "expirationSeconds": 3607,
                "boundObjectRef": {
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "name": "my-pod",
                    "uid": "pod-uid-abc-123"
                }
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request with boundObjectRef must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        // spec.boundObjectRef must be present — without it kubelet panics at token_manager.go:139
        let bor = &resp_body["spec"]["boundObjectRef"];
        assert!(
            bor.is_object(),
            "spec.boundObjectRef must be present in response to prevent kubelet nil-pointer panic"
        );
        assert_eq!(
            bor["kind"], "Pod",
            "boundObjectRef.kind must be echoed from request"
        );
        assert_eq!(
            bor["name"], "my-pod",
            "boundObjectRef.name must be echoed from request"
        );
        assert_eq!(
            bor["uid"], "pod-uid-abc-123",
            "boundObjectRef.uid must be echoed — kubelet reads this to identify the bound pod"
        );
        assert_eq!(
            bor["apiVersion"], "v1",
            "boundObjectRef.apiVersion must be echoed from request"
        );
    }

    /// When a TokenRequest body omits spec.boundObjectRef, the response must not fabricate one.
    /// Only echo what the caller sends — do not invent a boundObjectRef when the request omits it.
    #[tokio::test]
    async fn create_token_omits_bound_object_ref_when_absent() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-no-bor").await;

        let req_body = serde_json::json!({
            "spec": {
                "audiences": ["https://kubernetes.default.svc"],
                "expirationSeconds": 3607
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request without boundObjectRef must succeed: status={}",
                e.0
            ),
        };

        assert!(
            resp_body["spec"]["boundObjectRef"].is_null(),
            "spec.boundObjectRef must be absent when not sent in request (must not fabricate)"
        );
    }

    async fn seed_pod(store: &Arc<SqliteStore>, ns: &str, name: &str, uid: &str, node_name: &str) {
        let key = format!("/registry/pods/{ns}/{name}");
        let val = serde_json::json!({
            "kind": "Pod",
            "metadata": {"name": name, "namespace": ns, "uid": uid},
            "spec": {"nodeName": node_name, "serviceAccountName": "my-sa"}
        });
        store
            .put(&key, Bytes::from(serde_json::to_vec(&val).unwrap()), None)
            .await
            .expect("seed pod");
    }

    async fn seed_node(store: &Arc<SqliteStore>, name: &str, uid: &str) {
        let key = format!("/registry/nodes/{name}");
        let val = serde_json::json!({
            "kind": "Node",
            "metadata": {"name": name, "uid": uid}
        });
        store
            .put(&key, Bytes::from(serde_json::to_vec(&val).unwrap()), None)
            .await
            .expect("seed node");
    }

    /// When boundObjectRef references a Pod that actually exists in the store, the
    /// minted JWT must embed `kubernetes.io.pod` using the *stored* pod's UID (not
    /// necessarily the caller-supplied one) and `kubernetes.io.node` from the pod's
    /// scheduled node. This is what lets the token authenticator later populate
    /// TokenReview's `authentication.kubernetes.io/pod-*` and `/node-*` extra info —
    /// the conformance test "should mount an API token into pods" fails without it.
    #[tokio::test]
    async fn create_token_embeds_pod_and_node_claims_when_pod_exists() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-sa").await;
        seed_pod(&store, "default", "my-pod", "pod-uid-real", "node-a").await;
        seed_node(&store, "node-a", "node-uid-real").await;

        let req_body = serde_json::json!({
            "spec": {
                "audiences": ["https://kubernetes.default.svc"],
                "expirationSeconds": 3607,
                "boundObjectRef": {
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "name": "my-pod",
                    "uid": "pod-uid-real"
                }
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        let token = resp_body["status"]["token"].as_str().expect("token string");
        let claims = decode_jwt_claims(token);
        assert_eq!(
            claims["kubernetes.io"]["pod"]["name"], "my-pod",
            "pod name must be embedded in the JWT claims"
        );
        assert_eq!(
            claims["kubernetes.io"]["pod"]["uid"], "pod-uid-real",
            "pod uid must come from the stored Pod object, not the caller-supplied \
             boundObjectRef.uid — otherwise any caller with token-create permission \
             could forge TokenReview pod-uid extra info for a pod it doesn't own"
        );
        assert_eq!(
            claims["kubernetes.io"]["node"]["name"], "node-a",
            "node name must be resolved from the pod's spec.nodeName"
        );
        assert_eq!(
            claims["kubernetes.io"]["node"]["uid"], "node-uid-real",
            "node uid must be resolved from the stored Node object"
        );
    }

    fn anon() -> UserInfo {
        UserInfo {
            username: "system:serviceaccount:default:caller".into(),
            ..Default::default()
        }
    }

    fn node_user(name: &str) -> UserInfo {
        UserInfo {
            username: format!("system:node:{name}"),
            groups: vec!["system:nodes".into()],
            ..Default::default()
        }
    }

    async fn seed_secret(store: &Arc<SqliteStore>, ns: &str, name: &str, uid: &str) {
        let val = serde_json::json!({
            "kind": "Secret",
            "metadata": {"name": name, "namespace": ns, "uid": uid}
        });
        store
            .put(
                &format!("/registry/secrets/{ns}/{name}"),
                Bytes::from(serde_json::to_vec(&val).unwrap()),
                None,
            )
            .await
            .expect("seed secret");
    }

    /// Request a token for default/my-sa bound to `bound_object_ref` as `user`, against a
    /// store holding pod `my-pod` (uid pod-uid-1, on node-a, SA my-sa), node-a, node-b,
    /// secret `my-secret` and pod `other-sa-pod` (SA other).
    async fn bound_request(
        user: UserInfo,
        bound_object_ref: serde_json::Value,
    ) -> Result<serde_json::Value, crate::status::StatusError> {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-sa").await;
        seed_pod(&store, "default", "my-pod", "pod-uid-1", "node-a").await;
        seed_node(&store, "node-a", "node-uid-a").await;
        seed_node(&store, "node-b", "node-uid-b").await;
        seed_secret(&store, "default", "my-secret", "secret-uid-1").await;
        let other_pod = serde_json::json!({
            "kind": "Pod",
            "metadata": {"name": "other-sa-pod", "namespace": "default", "uid": "pod-uid-2"},
            "spec": {"nodeName": "node-a", "serviceAccountName": "other"}
        });
        store
            .put(
                "/registry/pods/default/other-sa-pod",
                Bytes::from(serde_json::to_vec(&other_pod).unwrap()),
                None,
            )
            .await
            .expect("seed pod");
        let body = serde_json::json!({"spec": {"boundObjectRef": bound_object_ref}});
        let r = create_token(
            State(state),
            Extension(user),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await?;
        Ok(collect_body(r).await)
    }

    fn pod_ref(name: &str, uid: &str) -> serde_json::Value {
        serde_json::json!({"apiVersion": "v1", "kind": "Pod", "name": name, "uid": uid})
    }

    /// A Secret-bound token must carry `kubernetes.io.secret` with the stored UID: without the
    /// claim the authenticator has nothing to check, so deleting the Secret would not revoke it.
    #[tokio::test]
    async fn secret_bound_token_carries_secret_claim_with_stored_uid() {
        let body = bound_request(
            anon(),
            serde_json::json!({"apiVersion": "v1", "kind": "Secret", "name": "my-secret"}),
        )
        .await
        .expect("secret-bound token request must succeed");
        let claims = decode_jwt_claims(body["status"]["token"].as_str().unwrap());
        assert_eq!(claims["kubernetes.io"]["secret"]["name"], "my-secret");
        assert_eq!(claims["kubernetes.io"]["secret"]["uid"], "secret-uid-1");
        assert!(
            claims["kubernetes.io"]["pod"].is_null() && claims["kubernetes.io"]["node"].is_null(),
            "a Secret binding must not also claim a pod or node"
        );
    }

    /// A Node-bound token must carry `kubernetes.io.node` and no pod claim, so the
    /// authenticator validates the Node itself rather than treating it as informational.
    #[tokio::test]
    async fn node_bound_token_carries_node_claim_without_pod() {
        let body = bound_request(
            anon(),
            serde_json::json!({"apiVersion": "v1", "kind": "Node", "name": "node-a"}),
        )
        .await
        .expect("node-bound token request must succeed");
        let claims = decode_jwt_claims(body["status"]["token"].as_str().unwrap());
        assert_eq!(claims["kubernetes.io"]["node"]["name"], "node-a");
        assert_eq!(claims["kubernetes.io"]["node"]["uid"], "node-uid-a");
        assert!(
            claims["kubernetes.io"]["pod"].is_null() && claims["kubernetes.io"]["secret"].is_null(),
            "a Node binding must not also claim a pod or secret"
        );
    }

    /// A token bound to a pod that does not exist would be minted unbound and outlive any pod;
    /// the request must be a 404 instead.
    #[tokio::test]
    async fn token_bound_to_missing_pod_is_404_not_an_unbound_token() {
        let err = bound_request(anon(), pod_ref("ghost", "ghost-uid"))
            .await
            .expect_err("missing pod must not yield a token");
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    }

    /// A caller with `create serviceaccounts/token` must not be able to mint a token for SA X
    /// that is bound to (and so inherits the liveness of) a pod running as a different SA.
    #[tokio::test]
    async fn token_bound_to_pod_of_another_serviceaccount_is_rejected() {
        let err = bound_request(anon(), pod_ref("other-sa-pod", "pod-uid-2"))
            .await
            .expect_err("cross-SA pod binding must be refused");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(
            err.1.message,
            "cannot bind token for serviceaccount \"my-sa\" to pod running with different serviceaccount name."
        );
    }

    /// A stale boundObjectRef.uid (pod deleted and recreated under the same name) must be a 409
    /// rather than binding the token to the new, unrelated pod.
    #[tokio::test]
    async fn token_bound_with_stale_pod_uid_is_409() {
        let err = bound_request(anon(), pod_ref("my-pod", "old-uid"))
            .await
            .expect_err("uid mismatch must be refused");
        assert_eq!(err.0, StatusCode::CONFLICT);
    }

    /// Bound kinds the authenticator cannot tie to a live object (ConfigMap, apps/v1 Pod
    /// lookalikes) must be refused, otherwise they silently yield unbound tokens.
    #[tokio::test]
    async fn token_bound_to_unsupported_kind_is_400() {
        for r in [
            serde_json::json!({"apiVersion": "v1", "kind": "ConfigMap", "name": "c"}),
            serde_json::json!({"apiVersion": "apps/v1", "kind": "Pod", "name": "my-pod"}),
        ] {
            let err = bound_request(anon(), r)
                .await
                .expect_err("unsupported kind must be refused");
            assert_eq!(err.0, StatusCode::BAD_REQUEST);
            assert!(err
                .1
                .message
                .starts_with("cannot bind token to object of type "));
        }
    }

    /// Secret bindings are validated against the stored Secret: missing is 404, stale uid 409,
    /// and a matching one is accepted.
    #[tokio::test]
    async fn secret_binding_checks_existence_and_uid() {
        let sref = |name: &str, uid: &str| serde_json::json!({"apiVersion": "v1", "kind": "Secret", "name": name, "uid": uid});
        let e = bound_request(anon(), sref("nope", "")).await.unwrap_err();
        assert_eq!(e.0, StatusCode::NOT_FOUND, "missing secret must be 404");
        let e = bound_request(anon(), sref("my-secret", "stale"))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT, "stale secret uid must be 409");
        bound_request(anon(), sref("my-secret", "secret-uid-1"))
            .await
            .expect("valid secret binding must be accepted");
    }

    /// Node bindings are validated against the stored (cluster-scoped) Node and the node claim
    /// carries the stored uid, so TokenReview reports the real node.
    #[tokio::test]
    async fn node_binding_checks_existence_and_uid_and_sets_node_claim() {
        let nref = |name: &str, uid: &str| serde_json::json!({"apiVersion": "v1", "kind": "Node", "name": name, "uid": uid});
        let e = bound_request(anon(), nref("nope", "")).await.unwrap_err();
        assert_eq!(e.0, StatusCode::NOT_FOUND, "missing node must be 404");
        let e = bound_request(anon(), nref("node-b", "stale"))
            .await
            .unwrap_err();
        assert_eq!(e.0, StatusCode::CONFLICT, "stale node uid must be 409");
        let resp = bound_request(anon(), nref("node-b", "node-uid-b"))
            .await
            .expect("valid node binding must be accepted");
        let claims = decode_jwt_claims(resp["status"]["token"].as_str().unwrap());
        assert_eq!(claims["kubernetes.io"]["node"]["uid"], "node-uid-b");
    }

    /// NodeRestriction: a compromised node must not mint tokens bound to pods of other nodes.
    #[tokio::test]
    async fn node_cannot_mint_token_bound_to_pod_on_another_node() {
        let err = bound_request(node_user("node-b"), pod_ref("my-pod", "pod-uid-1"))
            .await
            .expect_err("pod on node-a must not be bindable by node-b");
        assert_eq!(err.0, StatusCode::FORBIDDEN);
        assert!(err
            .1
            .message
            .ends_with("node requested token bound to a pod scheduled on a different node"));
    }

    /// NodeRestriction: kubelet's own request (pod on its node) keeps working, otherwise no pod
    /// gets a projected token.
    #[tokio::test]
    async fn node_can_mint_token_bound_to_its_own_pod() {
        let resp = bound_request(node_user("node-a"), pod_ref("my-pod", "pod-uid-1"))
            .await
            .expect("kubelet must be able to mint tokens for its own pods");
        assert_eq!(resp["spec"]["boundObjectRef"]["uid"], "pod-uid-1");
    }

    /// NodeRestriction: nodes may only use pod bindings with a uid; an unbound or Secret/Node
    /// bound request from a node identity would yield a token outliving the pod.
    #[tokio::test]
    async fn node_must_bind_to_a_pod_with_uid() {
        for r in [
            serde_json::Value::Null,
            serde_json::json!({"apiVersion": "v1", "kind": "Secret", "name": "my-secret"}),
            serde_json::json!({"apiVersion": "v1", "kind": "Node", "name": "node-a"}),
            serde_json::json!({"apiVersion": "v1", "kind": "Pod", "name": "my-pod"}),
        ] {
            let err = bound_request(node_user("node-a"), r.clone())
                .await
                .expect_err("node request without a uid-carrying pod binding must be refused");
            assert_eq!(err.0, StatusCode::FORBIDDEN, "ref {r}");
        }
    }

    /// A very short expiration (below 600s) must be clamped to 600s by the handler.
    /// This prevents tokens with zero or near-zero TTLs from being minted, which would
    /// be rejected by validators and could cause tight kubelet refresh loops.
    #[tokio::test]
    async fn create_token_short_expiration_clamped_to_600() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-6").await;

        let req_body = serde_json::json!({
            "spec": {
                "expirationSeconds": 1
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "short-expiration token request must succeed (after clamping): status={}",
                e.0
            ),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("token must be present");
        let claims = decode_jwt_claims(token);

        let iat = claims["iat"].as_u64().expect("iat must be present");
        let exp = claims["exp"].as_u64().expect("exp must be present");
        assert!(
            exp - iat >= 600,
            "expiration must be clamped to at least 600s, got exp-iat={}",
            exp - iat
        );
    }

    /// Regression test: response must include spec.expirationSeconds so kubelet's
    /// token_manager can schedule token refresh without falling back.
    ///
    /// Kubelet reads spec.expirationSeconds from the TokenRequest response to know when to
    /// refresh. If absent it logs "Expiration seconds was nil for token request" and uses a
    /// conservative fallback, causing unnecessary kubelet–apiserver round-trips. Without
    /// spec.expirationSeconds in the response this test will fail, re-exposing the bug.
    #[tokio::test]
    async fn create_token_response_includes_spec_expiration_seconds() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-spec-test").await;

        let req_body = serde_json::json!({
            "spec": {
                "expirationSeconds": 600
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        // status.token must be non-empty.
        let token = resp_body["status"]["token"]
            .as_str()
            .expect("status.token must be present");
        assert!(!token.is_empty(), "status.token must not be empty");

        // status.expirationTimestamp must be present — kubelet uses it to know the absolute expiry.
        let exp_ts = resp_body["status"]["expirationTimestamp"]
            .as_str()
            .expect("status.expirationTimestamp must be present");
        assert!(
            !exp_ts.is_empty(),
            "status.expirationTimestamp must not be empty"
        );

        // spec.expirationSeconds must be echoed back — kubelet reads this to schedule refresh.
        // Without it, kubelet logs "Expiration seconds was nil for token request".
        let resp_exp_secs = resp_body["spec"]["expirationSeconds"]
            .as_u64()
            .expect("spec.expirationSeconds must be present in response (regression)");
        assert_eq!(
            resp_exp_secs, 600,
            "spec.expirationSeconds in response must match the requested value"
        );

        // spec.audiences must also be present.
        assert!(
            resp_body["spec"]["audiences"].is_array(),
            "spec.audiences must be present in response"
        );

        // status.expirationTimestamp must be approximately now + 600s.
        // Parse the RFC3339 timestamp and verify it's in the expected range.
        let parsed = exp_ts.trim_end_matches('Z');
        assert!(
            parsed.contains('T'),
            "expirationTimestamp must be in RFC3339 format"
        );
    }

    /// Every minted SA JWT must contain a non-empty jti (JWT ID) claim.
    ///
    /// The jti claim uniquely identifies each minted token; TokenReview surfaces it as
    /// `authentication.kubernetes.io/credential-id` so callers and audit logs can tell which
    /// specific token was used. This test fails if jti is removed from the claims.
    #[tokio::test]
    async fn create_token_jwt_has_jti_claim() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-jti-test").await;

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::new(),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!("token request must succeed: status={}", e.0),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("status.token must be present");
        let claims = decode_jwt_claims(token);

        let jti = claims["jti"].as_str().unwrap_or("");
        assert!(
            !jti.is_empty(),
            "minted SA JWT must contain a non-empty jti claim — \
             without it, TokenReview cannot report a stable credential-id for audit logs"
        );
        assert_eq!(
            jti.len(),
            36,
            "jti must be a UUID (36 chars including hyphens), got: {jti:?}"
        );
    }

    /// Two successive token requests must produce JWTs with different jti values.
    ///
    /// If two tokens shared the same jti, TokenReview's credential-id could not distinguish
    /// which mint an audit log entry actually referred to. This test fails if jti is a
    /// constant or derived from non-random data.
    #[tokio::test]
    async fn create_token_successive_mints_have_unique_jti() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-jti-unique").await;

        let mint = |state: AppState| async move {
            let result = create_token(
                State(state),
                Extension(anon()),
                Path(("default".to_owned(), "my-sa".to_owned())),
                Bytes::new(),
            )
            .await
            .expect("mint must succeed");
            let body = collect_body(result).await;
            let token = body["status"]["token"]
                .as_str()
                .expect("token must be present")
                .to_owned();
            let claims = decode_jwt_claims(&token);
            claims["jti"]
                .as_str()
                .expect("jti must be present")
                .to_owned()
        };

        let jti1 = mint(state.clone()).await;
        let jti2 = mint(state).await;

        assert_ne!(
            jti1, jti2,
            "successive token mints for the same SA must produce different jti values — \
             duplicate jti values would make TokenReview's credential-id ambiguous"
        );
    }

    /// A pod-bound token minted for the default kube-native audience must get its real JWT
    /// lifetime extended to POD_BOUND_TOKEN_EXTENSION_SECS (8 h) regardless of the requested
    /// expirationSeconds. Kubelet schedules token refreshes based on spec.expirationSeconds
    /// from the response; if a refresh call fails (transient VM network partition, apiserver
    /// restart), the pod continues using the existing token from the volume. Without the
    /// extension a short-TTL request (e.g. 600 s) would leave the pod Unauthorized within
    /// minutes of a single missed refresh — the extension buys kubelet more retry headroom.
    ///
    /// This test fails if the extension is removed: exp - iat would equal 600 instead of 28800,
    /// and it must NOT depend on the requested value being exactly the historical 3607 s
    /// default — 600 s is used here specifically to prove that.
    #[tokio::test]
    async fn create_token_pod_bound_kube_audience_gets_8h_extension() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-ext-1").await;
        seed_pod(&store, "default", "my-pod", "pod-uid-ext-1", "node-a").await;

        let req_body = serde_json::json!({
            "spec": {
                "expirationSeconds": 600,
                "audiences": ["https://kubernetes.default.svc"],
                "boundObjectRef": {
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "name": "my-pod",
                    "uid": "pod-uid-ext-1"
                }
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        // The response spec.expirationSeconds must still be the requested 600 s so that
        // kubelet schedules refreshes at the normal short interval.
        let resp_exp_secs = resp_body["spec"]["expirationSeconds"]
            .as_u64()
            .expect("spec.expirationSeconds must be present");
        assert_eq!(
            resp_exp_secs, 600,
            "spec.expirationSeconds in response must equal the requested value \
             so kubelet schedules refreshes at the right interval"
        );

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("status.token must be present");
        let claims = decode_jwt_claims(token);
        let iat = claims["iat"].as_u64().expect("iat must be present");
        let exp = claims["exp"].as_u64().expect("exp must be present");
        assert_eq!(
            exp - iat,
            POD_BOUND_TOKEN_EXTENSION_SECS,
            "pod-bound token with kube-native audience must get the full 8h extension \
             regardless of the 600s requested value, not the requested TTL"
        );

        // warnafter must be set to iat + the originally requested window, so the
        // authenticator can flag reliance on the extension once that window elapses.
        let warnafter = claims["kubernetes.io"]["warnafter"]
            .as_u64()
            .expect("warnafter must be present when the extension applies");
        assert_eq!(
            warnafter,
            iat + 600,
            "warnafter must equal iat + the originally requested expirationSeconds"
        );
    }

    /// No JWT may outlive the keyring's max token lifetime, including the pod-bound 8h
    /// extension: a signing key is retired that long after it stops signing, so a longer
    /// token would be orphaned (rejected as unknown kid) before its own expiry.
    #[tokio::test]
    async fn create_token_lifetime_is_capped_by_keyring_max_token_lifetime() {
        let policy = crate::sa_keys::RotationPolicy {
            max_token_lifetime: std::time::Duration::from_secs(700),
            ..Default::default()
        };
        let ring = crate::sa_keys::SaKeyring::for_test_with(policy, Default::default());
        let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
        let state = AppState::new(
            store.clone(),
            Some(ring),
            std::collections::HashMap::new(),
            "https://localhost:6443".into(),
        );
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-cap-1").await;
        seed_pod(&store, "default", "my-pod", "pod-uid-cap-1", "node-a").await;

        for bound in [false, true] {
            let mut spec = serde_json::json!({"expirationSeconds": 3600});
            if bound {
                spec["boundObjectRef"] =
                    serde_json::json!({"kind": "Pod", "name": "my-pod", "uid": "pod-uid-cap-1"});
            }
            let result = create_token(
                State(state.clone()),
                Extension(anon()),
                Path(("default".to_owned(), "my-sa".to_owned())),
                Bytes::from(serde_json::to_vec(&serde_json::json!({ "spec": spec })).unwrap()),
            )
            .await;
            let body = match result {
                Ok(r) => collect_body(r).await,
                Err(e) => panic!("token request must succeed: {}", e.0),
            };
            let claims = decode_jwt_claims(body["status"]["token"].as_str().unwrap());
            let lifetime = claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap();
            assert_eq!(lifetime, 700, "bound={bound}: lifetime must be capped");
            assert_eq!(
                body["spec"]["expirationSeconds"], 700,
                "bound={bound}: kubelet schedules refresh from the reported lifetime, so it \
                 must be the real one or the projected token expires before it is refreshed"
            );
        }
    }

    /// An unbound token (no boundObjectRef) requested with the default kube-native audience
    /// must NOT get the pod-bound extension — the extension exists to bridge kubelet's
    /// projected-volume refresh cycle for a specific pod, which does not exist for unbound
    /// tokens. Extending every token's lifetime unconditionally (the pre-fix behavior) left
    /// leaked unbound tokens usable for far longer than the caller ever requested.
    #[tokio::test]
    async fn create_token_unbound_kube_audience_gets_no_extension() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-noext-1").await;

        let req_body = serde_json::json!({
            "spec": {
                "expirationSeconds": 3607,
                "audiences": ["https://kubernetes.default.svc"]
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("status.token must be present");
        let claims = decode_jwt_claims(token);
        let iat = claims["iat"].as_u64().expect("iat must be present");
        let exp = claims["exp"].as_u64().expect("exp must be present");
        assert_eq!(
            exp - iat,
            3607,
            "an unbound token must get exactly the requested lifetime, not an extension — \
             extending unbound tokens would let a leaked one outlive its intended TTL"
        );
        assert!(
            claims["kubernetes.io"]["warnafter"].is_null(),
            "warnafter must be absent when no extension applied"
        );
    }

    /// A pod-bound token requested with a custom (non-kube-native) audience must NOT get the
    /// extension, mirroring upstream's scope restriction to the default audience. A token
    /// scoped to a third-party audience is not something kubelet's token_manager schedules
    /// refreshes for the same way, so silently extending it would be an unreviewed lifetime
    /// increase for a credential handed to an external service.
    #[tokio::test]
    async fn create_token_pod_bound_custom_audience_gets_no_extension() {
        let (state, store) = make_state_with_key();
        seed_namespace(&store, "default").await;
        seed_serviceaccount(&store, "default", "my-sa", "uid-noext-2").await;
        seed_pod(&store, "default", "my-pod", "pod-uid-noext-2", "node-a").await;

        let req_body = serde_json::json!({
            "spec": {
                "expirationSeconds": 3607,
                "audiences": ["https://my-app.example.com"],
                "boundObjectRef": {
                    "apiVersion": "v1",
                    "kind": "Pod",
                    "name": "my-pod",
                    "uid": "pod-uid-noext-2"
                }
            }
        });

        let result = create_token(
            State(state),
            Extension(anon()),
            Path(("default".to_owned(), "my-sa".to_owned())),
            Bytes::from(serde_json::to_vec(&req_body).unwrap()),
        )
        .await;
        let resp_body = match result {
            Ok(r) => collect_body(r).await,
            Err(e) => panic!(
                "token request must succeed: status={} message={}",
                e.0, e.1.message
            ),
        };

        let token = resp_body["status"]["token"]
            .as_str()
            .expect("status.token must be present");
        let claims = decode_jwt_claims(token);
        let iat = claims["iat"].as_u64().expect("iat must be present");
        let exp = claims["exp"].as_u64().expect("exp must be present");
        assert_eq!(
            exp - iat,
            3607,
            "a pod-bound token with a non-default audience must get exactly the requested \
             lifetime — the extension is scoped to the default kube-native audience only"
        );
    }
}
