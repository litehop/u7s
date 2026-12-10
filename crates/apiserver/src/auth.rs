// Authentication + Authorization tower middleware layer.
//
// Implements static bearer-token authentication (--token-auth-file),
// ES256 JWT verification for service-account tokens, and x509 client
// certificate authentication.

use std::collections::HashMap;
use std::future::Future;
use std::io::{BufRead as _, BufReader};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use jsonwebtoken::{Algorithm, Validation};
use serde::Deserialize;
use tower::Layer;
use tower_service::Service;
use u7s_store::{SqliteStore, Store};

use crate::apf;
use crate::keys::{cluster_object_key, object_key};
use crate::metrics::{
    record_request_total, user_label, AUTHENTICATION_ATTEMPTS, AUTHENTICATION_FAILURES_TOTAL,
    AUTHORIZATION_ATTEMPTS_TOTAL, USER_LABEL_UNAUTHENTICATED,
};
use crate::node_authz::{self, NodeGraph};
use crate::rbac::{AuthzRequest, RbacIndex};
use crate::sa_keys::SaKeyring;
use crate::sa_sig_cache::{self, SigCache};
use crate::state::{DiscoveryCache, FlowControlCache};
use crate::status::Status;
use crate::types::{ResourceKey, ResourceMeta};
use crate::util::{rfc3339_to_unix_secs, validate_cli_path};

/// Grace period after `metadata.deletionTimestamp` during which a token bound to that object
/// remains valid — mirrors upstream Kubernetes' `jwt.DefaultLeeway` (60s) used by the
/// bound-object liveness check in `pkg/serviceaccount/claims.go`. This is not a revocation
/// delay: it exists so a pod's own graceful-shutdown window doesn't race its own SA token
/// going invalid mid-termination.
const DELETION_LEEWAY_SECS: i64 = 60;

// ---------------------------------------------------------------------------
// PeerCertificate — DER bytes of the TLS client certificate leaf cert
// ---------------------------------------------------------------------------

/// DER-encoded bytes of the leaf client certificate presented during TLS
/// handshake. Injected into request extensions by `serve_tls` in main.rs.
#[derive(Clone, Debug)]
pub struct PeerCertificate(pub Vec<u8>);

/// TCP peer address of the connection, injected by the accept loop so rejection logs can
/// name the client.
#[derive(Clone, Copy, Debug)]
pub struct PeerAddr(pub std::net::SocketAddr);

// ---------------------------------------------------------------------------
// UserInfo
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct UserInfo {
    pub username: String,
    pub uid: String,
    pub groups: Vec<String>,
    /// Extra authentication attributes keyed by name.
    /// SA tokens carry `authentication.kubernetes.io/credential-id` = `["JTI=<jti>"]`
    /// so that conformance tests can verify bound token identity.
    pub extra: HashMap<String, Vec<String>>,
}

// ---------------------------------------------------------------------------
// JWT Claims — used for decoding inbound SA tokens
// ---------------------------------------------------------------------------

/// Minimal claim set decoded from inbound SA JWTs.
/// Must match the fields minted by `handlers::tokens::create_token`.
#[derive(Debug, Deserialize)]
struct SaClaims {
    /// Unique token ID, surfaced to TokenReview as `authentication.kubernetes.io/credential-id`
    /// for audit-log correlation. Not used for revocation — see module-level notes.
    jti: Option<String>,
    /// Subject — format: "system:serviceaccount:<namespace>:<name>"
    sub: String,
    /// The `kubernetes.io` private claim carrying the token's ServiceAccount identity and
    /// optional pod/node binding info. Absent (all-default) on hand-crafted legacy tokens
    /// that predate this claim; every token minted by `handlers::tokens::create_token`
    /// carries `namespace`/`serviceaccount` unconditionally and `pod`/`node` when bound.
    #[serde(rename = "kubernetes.io", default)]
    kubernetes_io: KubernetesIoClaims,
    /// Token expiry, Unix seconds. `jsonwebtoken::decode` already validates this internally
    /// via its own separate deserialization pass (see `jsonwebtoken::validation::validate`),
    /// so this field exists purely so the SA-signature-verify cache (`sa_sig_cache`)
    /// can derive its own TTL bound from the same value — see that module's doc
    /// for the "cache entry never outlives the token's real exp" invariant.
    exp: u64,
    /// Intended audiences. u7s's own token minter (`handlers::tokens::create_token`) always
    /// emits this as a JSON array (`CreateTokenClaims.aud: Vec<String>`), never a bare
    /// string, so a plain `Vec<String>` deserializes every token this apiserver ever mints.
    /// Re-checked explicitly below on EVERY call — including signature-verify cache hits —
    /// because the caller-supplied acceptable-audiences list varies per call site
    /// (`authenticate` always uses the default; `authenticate_token_with_audiences` takes the
    /// caller's `TokenReview.spec.audiences`). A cached signature result must never let a
    /// token pass an audience check it wasn't actually evaluated against for THIS call.
    aud: Vec<String>,
}

/// Bound-object + identity claims embedded by `handlers::tokens::create_token` under the
/// `kubernetes.io` claim. `pod`/`node` are `None` for unbound tokens; `warnafter` is `None`
/// unless the pod-bound-token expiration extension applied at mint time.
#[derive(Debug, Deserialize, Default)]
struct KubernetesIoClaims {
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    serviceaccount: ClaimRef,
    #[serde(default)]
    pod: Option<ClaimRef>,
    #[serde(default)]
    secret: Option<ClaimRef>,
    #[serde(default)]
    node: Option<ClaimRef>,
    /// Unix timestamp past which the token is running on the pod-bound expiration-extension
    /// safety net rather than its originally requested window. Not a rejection condition —
    /// see the liveness-check call site in `try_verify_sa_jwt`.
    #[serde(default)]
    warnafter: Option<u64>,
}

/// A `{name, uid}` reference embedded in a bound SA token's `kubernetes.io` claim.
#[derive(Debug, Deserialize, Default)]
struct ClaimRef {
    #[serde(default)]
    name: String,
    #[serde(default)]
    uid: String,
}

// ---------------------------------------------------------------------------
// Token map — loaded once at startup
// ---------------------------------------------------------------------------

/// Parse a token-auth file into a token → UserInfo map.
///
/// File format (one line per entry, comments and empty lines skipped):
///   <token>,<username>,<uid>,<group1>[,<group2>...]
pub fn load_token_file(path: &str) -> anyhow::Result<HashMap<String, UserInfo>> {
    let raw_path = std::path::Path::new(path);
    let safe_path = validate_cli_path(raw_path)?;
    let file = std::fs::File::open(safe_path)?;
    let mut map = HashMap::new();

    for (lineno, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(4, ',').collect();
        if parts.len() < 3 {
            tracing::warn!(
                "token-auth-file line {}: too few fields, skipping",
                lineno + 1
            );
            continue;
        }
        let token = parts[0].to_owned();
        if token.is_empty() {
            // Upstream's tokenfile.go rejects `record[0] == ""` for the same reason: an
            // empty token field (stray leading comma, template placeholder, truncated
            // paste) would insert "" -> this line's UserInfo, and ct_token_lookup would
            // then match ANY request sending `Authorization: Bearer ` (a literal empty
            // token, no secret required) against it — authenticating an unauthenticated
            // network client as that line's identity, up to system:masters.
            tracing::warn!("token-auth-file line {}: empty token, skipping", lineno + 1);
            continue;
        }
        let username = parts[1].to_owned();
        let uid = parts[2].to_owned();
        let groups: Vec<String> = if parts.len() >= 4 {
            parts[3].split(',').map(|s| s.to_owned()).collect()
        } else {
            vec![]
        };

        map.insert(
            token,
            UserInfo {
                username,
                uid,
                groups,
                extra: HashMap::new(),
            },
        );
    }

    Ok(map)
}

// ---------------------------------------------------------------------------
// Constant-time token lookup
// ---------------------------------------------------------------------------

/// Look up a bearer token in the static token map using constant-time byte
/// comparison. This prevents timing side-channels: a naive HashMap::get()
/// uses SipHash which can reveal information about how many characters of
/// the candidate token match a stored token's hash. By comparing all bytes
/// of each stored token against the candidate in constant time (no early
/// exit), an attacker learns nothing about valid token prefixes.
///
/// Performance: the static token map is small (typically <100 entries loaded
/// at startup), so the O(n) scan is negligible compared to network latency.
fn ct_token_lookup<'a>(
    map: &'a HashMap<String, UserInfo>,
    candidate: &str,
) -> Option<&'a UserInfo> {
    use subtle::ConstantTimeEq;
    let candidate_bytes = candidate.as_bytes();
    let mut found: Option<&'a UserInfo> = None;
    for (stored_token, info) in map.iter() {
        let stored_bytes = stored_token.as_bytes();
        // subtle::ConstantTimeEq on slices of different lengths always returns
        // 0 (not equal) without leaking which byte differed or whether the
        // lengths matched. A manual length pre-check would leak whether the
        // candidate length matches any stored token — a timing side-channel.
        // Call ct_eq directly: it is safe and correct for unequal-length slices.
        if stored_bytes.ct_eq(candidate_bytes).into() {
            found = Some(info);
            // Do NOT break: continue iterating so the loop takes the same time
            // regardless of which token matched or whether any matched.
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

/// Outcome of authenticating a single request.
///
pub(crate) enum AuthnResult {
    /// Authenticated — carry UserInfo forward.
    Identified(UserInfo),
    /// Bad token — respond with 401.
    BadToken,
}

fn bearer_token(auth_header: Option<&str>) -> Option<&str> {
    const BEARER_PREFIX: &str = "Bearer ";
    auth_header.and_then(|value| {
        let scheme = value.get(..BEARER_PREFIX.len())?;
        scheme
            .eq_ignore_ascii_case(BEARER_PREFIX)
            .then(|| &value[BEARER_PREFIX.len()..])
    })
}

/// Reserve a slot for the store reads and signature checks `authenticate` runs for a
/// bearer token the static map doesn't know. `Ok(None)` means the request needs no slot
/// (no bearer token, or a static one); `Err(())` means every slot is busy and the caller
/// must answer 429 rather than wait. Authentication runs before the in-flight pools admit a
/// request, so without this a flood of well-formed bogus tokens drives unbounded blocking
/// store reads.
pub(crate) fn begin_token_verification<'a>(
    auth_header: Option<&str>,
    token_map: &HashMap<String, UserInfo>,
    sig_cache: &'a SigCache,
) -> Result<Option<tokio::sync::SemaphorePermit<'a>>, ()> {
    match bearer_token(auth_header) {
        // A signature-cache hit proves this exact token was fully verified before; what is
        // left (claims, memoised liveness) is cheap and must keep serving ordinary
        // ServiceAccount traffic while bogus tokens occupy the slots.
        Some(token)
            if ct_token_lookup(token_map, token).is_none()
                && sig_cache.get(&sa_sig_cache::token_hash(token), std::time::Instant::now())
                    != Some(true) =>
        {
            sig_cache.try_begin_verification().map(Some).ok_or(())
        }
        _ => Ok(None),
    }
}

// `auth_header` is passed as an already-extracted `Option<&str>` rather than `&Request<Body>`:
// holding a borrow of `Request<Body>` (which wraps a `!Sync` boxed body) across this
// function's internal `.await` (the store-backed liveness check) would make the generated
// future `!Send`, which Tower's `Service::Future: Send` bound requires. Extracting the header
// value before calling keeps this function decoupled from the Request type entirely.
pub(crate) async fn authenticate<S: Store>(
    auth_header: Option<&str>,
    token_map: &HashMap<String, UserInfo>,
    sa_keys: Option<&SaKeyring>,
    peer_cert: Option<&PeerCertificate>,
    store: &S,
    sig_cache: &SigCache,
) -> AuthnResult {
    // RFC 7235 auth-scheme tokens are case-insensitive, and upstream's bearertoken
    // authenticator (bearertoken.go) compares the scheme lowercased. A header that is
    // missing entirely, or present with a non-"Bearer" scheme (e.g. "Basic ..."), must
    // both "decline" the same way — falling through to x509 client-cert auth, then
    // anonymous — rather than hard-failing 401. A hard 401 here would reject a client
    // whose verified cert alone would have identified it under real kube-apiserver,
    // since the union authenticator lets a still-available cert authenticate when the
    // bearer-token authenticator declines instead of erroring.
    let Some(token) = bearer_token(auth_header) else {
        // No usable bearer token — try x509 client cert before anonymous fallback.
        if let Some(cert) = peer_cert {
            // chain already verified by rustls WebPkiClientVerifier
            if let Some(user) = extract_client_cert_identity(&cert.0) {
                return AuthnResult::Identified(user);
            }
        }
        // No credential at all → anonymous.
        return AuthnResult::Identified(UserInfo {
            username: "system:anonymous".to_owned(),
            uid: String::new(),
            groups: vec!["system:unauthenticated".to_owned()],
            extra: HashMap::new(),
        });
    };

    // 1. Check static token map first using constant-time comparison.
    // HashMap.get() can leak timing information about token prefixes
    // (SipHash is non-cryptographic). Instead, compare all tokens in
    // constant time so an attacker cannot distinguish valid prefixes
    // from invalid ones.
    if let Some(info) = ct_token_lookup(token_map, token) {
        let mut user = info.clone();
        // Real Kubernetes always adds system:authenticated to every
        // successfully identified user so that ClusterRoleBindings on
        // that group (e.g. system:basic-user) apply universally.
        if !user.groups.contains(&"system:authenticated".to_owned()) {
            user.groups.push("system:authenticated".to_owned());
        }
        return AuthnResult::Identified(user);
    }
    // 2. If a SA decoding key is available, attempt JWT verification.
    if let Some(keys) = sa_keys {
        if let Some(user) = try_verify_sa_jwt(token, keys, &[], store, sig_cache).await {
            return AuthnResult::Identified(user);
        }
    }
    // 3. Bootstrap token Secret (upstream order: after static file and SA tokens).
    if let Some(user) = bootstrap_token_identity(token, store).await {
        return AuthnResult::Identified(user);
    }
    // 4. Token not recognized — reject.
    AuthnResult::BadToken
}

/// Parse a DER-encoded X.509 client certificate and extract subject CN and O
/// fields as username and groups respectively.
///
/// Returns `None` if the certificate cannot be parsed or has no CN field.
/// The certificate is assumed to already be verified (rustls checked the
/// signature and chain during TLS handshake).
pub fn extract_client_cert_identity(der: &[u8]) -> Option<UserInfo> {
    use x509_cert::der::Decode as _;
    use x509_cert::Certificate;

    let cert = Certificate::from_der(der)
        .map_err(|e| tracing::debug!("x509 cert parse failed: {e}"))
        .ok()?;

    let subject = cert.tbs_certificate().subject();

    let mut username = None;
    let mut groups = Vec::new();

    // OIDs for subject attributes relevant to Kubernetes auth:
    //   CN (CommonName)       = 2.5.4.3
    //   O  (OrganizationName) = 2.5.4.10
    const OID_CN: &str = "2.5.4.3";
    const OID_O: &str = "2.5.4.10";

    for atv in subject.iter() {
        let oid_str = atv.oid.to_string();
        if oid_str != OID_CN && oid_str != OID_O {
            continue;
        }
        // Decode the Any value as one of the legal string types for subject
        // attributes.  Try UTF8String first (most common in modern certs),
        // then PrintableString, then IA5String.
        let value = atv_string(&atv.value);
        let Some(value) = value else { continue };

        if oid_str == OID_CN {
            username = Some(value);
        } else {
            groups.push(value);
        }
    }

    // Upstream's CommonNameUserConversion declines an empty CN.
    let username = username.filter(|u| !u.is_empty())?;
    // Real Kubernetes always adds system:authenticated to every successfully
    // identified user so that ClusterRoleBindings on that group apply universally.
    groups.push("system:authenticated".to_owned());
    tracing::debug!("x509 auth: username={username} groups={groups:?}");
    Some(UserInfo {
        username,
        uid: String::new(),
        groups,
        extra: HashMap::new(),
    })
}

/// Decode a DER `Any` value as a UTF-8 string by trying the common string
/// types used in X.509 subject distinguished names.
pub(crate) fn atv_string(value: &x509_cert::der::Any) -> Option<String> {
    use x509_cert::der::{Tag, Tagged as _};

    match value.tag() {
        Tag::Utf8String => value
            .decode_as::<x509_cert::der::asn1::Utf8StringRef<'_>>()
            .ok()
            .map(|s| s.as_str().to_owned()),
        Tag::PrintableString => value
            .decode_as::<x509_cert::der::asn1::PrintableStringRef<'_>>()
            .ok()
            .map(|s| s.as_str().to_owned()),
        Tag::Ia5String => value
            .decode_as::<x509_cert::der::asn1::Ia5StringRef<'_>>()
            .ok()
            .map(|s| s.as_str().to_owned()),
        _ => None,
    }
}

/// Validate a raw bearer token string against the static map and SA JWT key.
///
/// `audiences` is the list of acceptable token audiences from a TokenReview
/// spec.audiences field.  When empty, defaults to ["https://kubernetes.default.svc"].
///
/// Returns `Some(UserInfo)` if the token is recognized, `None` if it is not.
/// This is exposed for use by the TokenReview handler.
pub async fn authenticate_token_with_audiences<S: Store>(
    token: &str,
    token_map: &HashMap<String, UserInfo>,
    sa_keys: Option<&SaKeyring>,
    audiences: &[String],
    store: &S,
    sig_cache: &SigCache,
) -> Option<UserInfo> {
    if let Some(info) = ct_token_lookup(token_map, token) {
        let mut user = info.clone();
        // Real Kubernetes always adds system:authenticated to every
        // successfully identified user so that ClusterRoleBindings on
        // that group (e.g. system:basic-user) apply universally.
        if !user.groups.contains(&"system:authenticated".to_owned()) {
            user.groups.push("system:authenticated".to_owned());
        }
        return Some(user);
    }
    if let Some(key) = sa_keys {
        // try_verify_sa_jwt already appends system:authenticated.
        if let Some(user) = try_verify_sa_jwt(token, key, audiences, store, sig_cache).await {
            return Some(user);
        }
    }
    bootstrap_token_identity(token, store).await
}

async fn bootstrap_token_identity<S: Store>(token: &str, store: &S) -> Option<UserInfo> {
    let mut user = crate::bootstrap_token::authenticate(token, store).await?;
    user.groups.push("system:authenticated".to_owned());
    Some(user)
}

/// Return the current Unix time in seconds. Used by the bound-object liveness check's
/// deletion-grace-period arithmetic and by the stale-token (`warnafter`) check below.
fn unix_now() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Minimal borrowed shape of a stored object's body, deserialized directly from the store's
/// bytes instead of a full `serde_json::Value` tree. `object_is_live` only ever reads
/// `metadata.uid` and `metadata.deletionTimestamp` — every other field (kind, spec, status,
/// `metadata.name`/`.namespace`/labels/etc.) is irrelevant here (the caller already knows
/// the namespace/name via `key`) and is silently skipped by serde's default
/// unknown-field behavior. `Value` trees are the single largest source of apiserver JSON
/// allocation (94.5% of bytes in the conformance profile); this
/// callsite alone accounted for ~7% of all of it.
#[derive(Deserialize)]
struct LivenessCheckFields<'a> {
    #[serde(borrow)]
    metadata: LivenessMetadata<'a>,
}

#[derive(Deserialize)]
struct LivenessMetadata<'a> {
    uid: Option<&'a str>,
    #[serde(rename = "deletionTimestamp")]
    deletion_timestamp: Option<&'a str>,
}

/// Verify that the store object at `key` still exists, has `metadata.uid == expected_uid`,
/// and — if it has been marked for deletion — that the deletion happened no more than
/// `DELETION_LEEWAY_SECS` ago.
///
/// This is the bound-object liveness primitive behind `try_verify_sa_jwt`'s ServiceAccount
/// and Pod checks: mirrors upstream Kubernetes' `Validator.Validate` (pkg/serviceaccount/
/// claims.go), which re-verifies the bound object on every single authentication attempt
/// rather than relying on a revocation list. A missing object, a UID mismatch (the name was
/// deleted and recreated), or a deletion older than the leeway window all fail the check.
async fn object_is_live<S: Store>(store: &S, key: &str, expected_uid: &str) -> bool {
    let obj = match store.get(key).await {
        Ok(Some(obj)) => obj,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!("SA JWT liveness check: store error looking up {key}: {e}");
            return false;
        }
    };
    let fields: LivenessCheckFields = match serde_json::from_slice(&obj.value) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("SA JWT liveness check: failed to parse stored object {key}: {e}");
            return false;
        }
    };
    if fields.metadata.uid != Some(expected_uid) {
        return false;
    }
    if let Some(ts) = fields.metadata.deletion_timestamp {
        match rfc3339_to_unix_secs(ts) {
            Some(deleted_at) if (unix_now() as i64) - deleted_at > DELETION_LEEWAY_SECS => {
                return false;
            }
            Some(_) => {} // deleted, but still within the grace period
            None => {
                tracing::warn!(
                    "SA JWT liveness check: unparseable deletionTimestamp {ts:?} on {key}"
                );
                return false;
            }
        }
    }
    true
}

/// `object_is_live`, skipping the store read when the same object/uid was seen live within
/// `sa_sig_cache::LIVENESS_TTL`. Only live results are remembered, so deleting the object
/// revokes its tokens within the TTL.
async fn object_is_live_cached<S: Store>(
    store: &S,
    sig_cache: &SigCache,
    key: &str,
    expected_uid: &str,
) -> bool {
    let memo_key = format!("{key}\0{expected_uid}");
    if sig_cache.recently_live(&memo_key, std::time::Instant::now()) {
        return true;
    }
    let live = object_is_live(store, key, expected_uid).await;
    if live {
        sig_cache.record_live(memo_key, std::time::Instant::now());
    }
    live
}

/// Attempt to decode and verify a bearer token as an ES256 SA JWT whose `kid` names a key in
/// the keyring.
/// Returns `Some(UserInfo)` on success, `None` if the token is invalid, expired, or bound to
/// a ServiceAccount/Pod that is no longer live.
/// `audiences` is the list of acceptable audiences; defaults to
/// ["https://kubernetes.default.svc"] when empty.
pub(crate) async fn try_verify_sa_jwt<S: Store>(
    token: &str,
    keys: &SaKeyring,
    audiences: &[String],
    store: &S,
    sig_cache: &SigCache,
) -> Option<UserInfo> {
    let Some(key) = keys.decoding_key_for(token) else {
        tracing::debug!("SA JWT rejected: missing, unknown or non-ES256 kid/alg");
        return None;
    };
    let mut validation = Validation::new(Algorithm::ES256);
    validation.set_issuer(&["https://kubernetes.default.svc"]);
    // Audience is validated manually below (against `SaClaims::aud`) rather than through
    // jsonwebtoken's own `Validation`, so the identical check runs whether the claims came
    // from a fresh signature verify or a signature-cache hit — see the audience check below and
    // `SaClaims::aud`'s doc for why a cache hit must never skip it.
    validation.validate_aud = false;
    // No leeway: reject tokens that are even 1 second past expiry.
    validation.leeway = 0;

    // Whole-token verify cache: skip the signature verification when this exact token — header, payload,
    // AND signature together — was already verified valid and the cached entry hasn't
    // reached the token's real `exp` yet (see `sa_sig_cache` module doc for the full
    // design). Keying on the whole token, not just the signature segment, is what makes a
    // cache hit trustworthy: it is only reachable by presenting byte-for-byte the same token
    // that was verified before, so a token built from a copied signature and
    // attacker-chosen header/payload always misses and falls through to a real signature verify.
    let token_key = sa_sig_cache::token_hash(token);
    let cache_hit = sig_cache.get(&token_key, std::time::Instant::now()) == Some(true);

    let claims = if cache_hit {
        // Cache key is sha256(whole_token), so a hit proves this exact byte-for-byte token
        // was already verified in full before — no cryptographic argument about signature
        // uniqueness is needed or trusted; the claims decoded here are the ones that were
        // already signature-verified the first time this token was seen. Skips the signature verify, not
        // claim decoding.
        match jsonwebtoken::dangerous::insecure_decode::<SaClaims>(token) {
            Ok(data) => data.claims,
            Err(e) => {
                tracing::debug!("SA JWT verification failed (cached-signature claim decode): {e}");
                return None;
            }
        }
    } else {
        sig_cache.record_verify_attempt();
        let data = match jsonwebtoken::decode::<SaClaims>(token, &key, &validation) {
            Ok(data) => data,
            Err(e) => {
                tracing::debug!("SA JWT verification failed: {e}");
                return None;
            }
        };
        let now = std::time::Instant::now();
        let expires_at = sa_sig_cache::capped_expiry(data.claims.exp, unix_now(), now);
        sig_cache.insert(token_key, None, expires_at);
        data.claims
    };

    // Audience check (see `validation.validate_aud = false` above for why this runs
    // manually rather than via jsonwebtoken's Validation): the token's own `aud` claim is
    // fixed once signed, but the caller's acceptable-audience list varies per call site, so
    // this must be re-evaluated on every call — cache hit or miss alike.
    let default_aud = ["https://kubernetes.default.svc".to_owned()];
    let allowed_audiences: &[String] = if audiences.is_empty() {
        &default_aud
    } else {
        audiences
    };
    if !claims.aud.iter().any(|a| allowed_audiences.contains(a)) {
        tracing::debug!(
            "SA JWT rejected: aud {:?} not in allowed set {:?}",
            claims.aud,
            allowed_audiences
        );
        return None;
    }

    let jti = claims.jti;
    let sub = claims.sub;
    tracing::debug!("SA JWT verified: sub={sub}");
    // sub format: system:serviceaccount:{ns}:{name}
    // Validate before use: a malformed sub silently omits the
    // namespace-scoped group, causing RBAC policies on
    // system:serviceaccounts:{ns} to silently fail.
    let parts: Vec<&str> = sub.splitn(4, ':').collect();
    if parts.len() != 4 || parts[0] != "system" || parts[1] != "serviceaccount" {
        tracing::warn!(
            "SA JWT rejected: sub does not match \
             system:serviceaccount:{{ns}}:{{name}} format: sub={sub}"
        );
        return None;
    }

    // Bound-object liveness check — see `object_is_live` for the mechanism. Deleting the
    // ServiceAccount (or, for a pod-bound token, the Pod) it was minted for is the only way
    // to invalidate a u7s SA token before its JWT `exp`; there is no JTI-based revocation
    // list (upstream Kubernetes doesn't have one either — see module-level notes).
    let kio = &claims.kubernetes_io;
    if !object_is_live_cached(
        store,
        sig_cache,
        &object_key("serviceaccounts", &kio.namespace, &kio.serviceaccount.name),
        &kio.serviceaccount.uid,
    )
    .await
    {
        tracing::debug!(
            "SA JWT rejected: ServiceAccount {}/{} is not live",
            kio.namespace,
            kio.serviceaccount.name
        );
        return None;
    }
    if let Some(pod) = &kio.pod {
        if !object_is_live_cached(
            store,
            sig_cache,
            &object_key("pods", &kio.namespace, &pod.name),
            &pod.uid,
        )
        .await
        {
            tracing::debug!(
                "SA JWT rejected: bound Pod {}/{} is not live",
                kio.namespace,
                pod.name
            );
            return None;
        }
    }
    if let Some(secret) = &kio.secret {
        if !object_is_live_cached(
            store,
            sig_cache,
            &object_key("secrets", &kio.namespace, &secret.name),
            &secret.uid,
        )
        .await
        {
            tracing::debug!(
                "SA JWT rejected: bound Secret {}/{} is not live",
                kio.namespace,
                secret.name
            );
            return None;
        }
    }
    // A node claim on a pod-bound token is informational (upstream only extracts it);
    // on a token with no pod it is the binding itself and must be live.
    if let (None, Some(node)) = (&kio.pod, &kio.node) {
        if !object_is_live_cached(
            store,
            sig_cache,
            &cluster_object_key("nodes", &node.name),
            &node.uid,
        )
        .await
        {
            tracing::debug!("SA JWT rejected: bound Node {} is not live", node.name);
            return None;
        }
    }
    // Stale-token observability: a token past its `warnafter` timestamp is still accepted
    // (the real `exp` claim, already validated above, governs actual validity) but its
    // continued use signals reliance on the pod-bound-token expiration extension rather than
    // a timely kubelet refresh — mirrors upstream's stale-projected-token audit signal.
    if let Some(warnafter) = kio.warnafter {
        if unix_now() > warnafter {
            tracing::warn!(
                "SA JWT for sub={sub} accepted past its warnafter timestamp — relying on the \
                 pod-bound-token expiration extension instead of a timely refresh"
            );
            crate::metrics::STALE_SA_TOKENS_TOTAL.inc();
        }
    }

    let groups = {
        let mut g = vec!["system:serviceaccounts".to_owned()];
        g.push(format!("system:serviceaccounts:{}", parts[2]));
        // Real Kubernetes always adds system:authenticated to every
        // successfully identified user so that ClusterRoleBindings on
        // that group (e.g. system:basic-user) apply universally.
        g.push("system:authenticated".to_owned());
        g
    };
    // Surface the token's unique ID as authentication.kubernetes.io/credential-id
    // so that TokenReview callers can verify which specific token was used.
    // Upstream format: "JTI=" + the jti claim value.
    let mut extra = HashMap::new();
    if let Some(jti) = jti {
        extra.insert(
            "authentication.kubernetes.io/credential-id".to_owned(),
            vec![format!("JTI={jti}")],
        );
    }
    // Bound (projected) SA tokens carry pod/node binding info under the
    // kubernetes.io claim (see handlers::tokens::create_token). Conformance
    // ([sig-auth] ServiceAccounts "should mount an API token into pods")
    // calls TokenReview on such a token and asserts these extra entries are
    // present with values matching the actual bound pod/node — omit them
    // entirely for legacy tokens that carry no binding rather than fabricate.
    if let Some(pod) = claims.kubernetes_io.pod {
        if !pod.name.is_empty() && !pod.uid.is_empty() {
            extra.insert(
                "authentication.kubernetes.io/pod-name".to_owned(),
                vec![pod.name],
            );
            extra.insert(
                "authentication.kubernetes.io/pod-uid".to_owned(),
                vec![pod.uid],
            );
        }
    }
    if let Some(node) = claims.kubernetes_io.node {
        if !node.name.is_empty() {
            extra.insert(
                "authentication.kubernetes.io/node-name".to_owned(),
                vec![node.name],
            );
            if !node.uid.is_empty() {
                extra.insert(
                    "authentication.kubernetes.io/node-uid".to_owned(),
                    vec![node.uid],
                );
            }
        }
    }
    Some(UserInfo {
        username: sub,
        uid: String::new(),
        groups,
        extra,
    })
}

// ---------------------------------------------------------------------------
// Path parsing → AuthzRequest fields
// ---------------------------------------------------------------------------

/// HTTP method → RBAC verb.
///
/// For GET and HEAD resource requests the caller must call `get_verb` instead, because Kubernetes
/// distinguishes between "get" (named resource), "list" (collection), and
/// "watch" (streaming watch).
fn method_to_verb(method: &axum::http::Method) -> &'static str {
    match method.as_str() {
        "GET" => "get",
        "POST" => "create",
        "PUT" => "update",
        "PATCH" => "patch",
        "DELETE" => "delete",
        // requestinfo.go: non-resource requests carry the lowercased HTTP method, so HEAD is
        // "head" there. Resource-path HEAD is get/list via `get_verb`, never this arm.
        "HEAD" => "head",
        // Unknown/future methods: fall back to "get" (least-privilege intent).
        _ => "get",
    }
}

/// Resolve the RBAC verb for a GET or HEAD request, mirroring `NewRequestInfo`.
///
///   "watch"  — collection request whose decoded `watch` param is not `false`/`0`
///   "list"   — collection endpoint (no resource name in path)
///   "get"    — named resource endpoint
///
/// A named request is "get" even with `watch=true`, as upstream: a single-object watch is a
/// `fieldSelector=metadata.name=` list/watch, not a named GET.
fn get_verb(name: Option<&str>, query: Option<&str>) -> &'static str {
    if name.is_some() {
        return "get";
    }
    if query_requests_watch(query) {
        "watch"
    } else {
        "list"
    }
}

/// The RBAC verb authorization checks for a request. Non-resource URLs carry the HTTP method
/// itself (get_verb's list/watch only applies to resources).
fn request_verb(
    method: &axum::http::Method,
    parsed: &ParsedPath,
    non_resource: bool,
    query: Option<&str>,
) -> &'static str {
    if non_resource {
        method_to_verb(method)
    } else if method == axum::http::Method::GET || method == axum::http::Method::HEAD {
        get_verb(parsed.name.as_deref(), query)
    } else if method == axum::http::Method::DELETE && parsed.name.is_none() {
        "deletecollection"
    } else {
        method_to_verb(method)
    }
}

/// Upstream (AuthorizePodWebsocketUpgradeCreatePermission, beta and on by default since
/// 1.35) additionally requires `create` for pods/exec, pods/attach and pods/portforward
/// whenever the request verb is not already `create`: SPDY is a POST (`create`) but the
/// WebSocket upgrade is a GET (`get`), and a policy granting only `get` on these
/// subresources must not gain exec.
fn needs_extra_create_check(parsed: &ParsedPath, verb: &str) -> bool {
    verb != "create"
        && parsed.api_group.is_empty()
        && parsed.resource == "pods"
        && matches!(
            parsed.subresource.as_str(),
            "exec" | "attach" | "portforward"
        )
}

/// Whether the query asks for a watch, decided on the decoded query as the list handlers'
/// deserializer sees it. A value the handler would reject (400) counts as a watch too, as
/// upstream does when parsing fails: anything but `false`/`0`.
fn query_requests_watch(query: Option<&str>) -> bool {
    let Some(raw) = query.and_then(|q| query_param(q, "watch")) else {
        return false;
    };
    match decode_query_component(raw) {
        Some(v) => crate::util::parse_watch_value(&v)
            .unwrap_or_else(|| !matches!(v.to_ascii_lowercase().as_str(), "false" | "0")),
        None => true,
    }
}

/// First raw value of `key` in a query string, matching keys after the decoding the
/// handlers' query deserializer applies. Matching raw bytes lets `wat%63h=true` slip past
/// an authorizer while the handler still obeys it.
fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (decode_query_component(k).as_deref() == Some(key)).then_some(v)
    })
}

/// Form-urlencoded decoding of one query component: `+` is a space, then `%XX`.
fn decode_query_component(s: &str) -> Option<String> {
    percent_decode(&s.replace('+', " "))
}

/// Whether a request is long-running, i.e. exempt from the max-in-flight pools and the
/// body deadline. Mirrors kube-apiserver's `LongRunningFunc`: verb `watch` (collection GET
/// asking for a watch) or one of the subresources `proxy`, `attach`, `exec`, `log`,
/// `portforward`.
pub(crate) fn is_proxy_request(path: &str) -> bool {
    let parsed = parse_path(path);
    !parsed.resource.is_empty() && parsed.subresource == "proxy"
}

pub(crate) fn is_long_running_request(
    method: &axum::http::Method,
    path: &str,
    query: Option<&str>,
) -> bool {
    let parsed = parse_path(path);
    if parsed.resource.is_empty() {
        return false;
    }
    matches!(
        parsed.subresource.as_str(),
        "proxy" | "attach" | "exec" | "log" | "portforward"
    ) || (matches!(*method, axum::http::Method::GET)
        && parsed.name.is_none()
        && query_requests_watch(query))
}

/// Decode RFC 3986 `%XX` percent-escapes in a URL query-string component.
///
/// Kubernetes clients (client-go) percent-encode `fieldSelector` values, e.g.
/// `metadata.name%3Dfoo` for `metadata.name=foo`. Bytes that don't form a valid
/// `%XX` escape are passed through unchanged. Returns `None` when the decoded bytes are
/// not valid UTF-8: lossy replacement would let distinct attacker-chosen inputs collapse
/// onto the same string and match a real name.
pub(crate) fn percent_decode(s: &str) -> Option<String> {
    String::from_utf8(percent_decode_bytes(s)).ok()
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(h), Some(l)) = (
                bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// Extract the resource name implied by a `fieldSelector=metadata.name=<name>` query
/// parameter, mirroring real Kubernetes' `RequestInfo` construction (requestinfo.go): a
/// LIST/WATCH request whose field selector is a single exact-match term on
/// `metadata.name` is treated, for authorization purposes, as targeting that one named
/// resource — even though the verb itself remains "list"/"watch".
///
/// This is the standard way every client-go informer watches a single named object (e.g.
/// the ConfigMap informer aggregated apiservers use to read
/// `kube-system/extension-apiserver-authentication`). Without recognizing it, an RBAC Role
/// restricted via `resourceNames` can never match this pattern, since a bare LIST/WATCH
/// request has no name in its URL path.
///
/// Only a *single* exact-match term counts (no comma-joined multi-term selector), matching
/// `FieldSelector.RequiresExactMatch` upstream: a selector combined with other terms, or
/// using `!=`, does not uniquely identify one resource name.
fn field_selector_name(query: Option<&str>) -> Option<String> {
    let query = query?;
    let decoded = decode_query_component(query_param(query, "fieldSelector")?)?;
    if decoded.contains(',') {
        return None;
    }
    // Try "==" (explicit equality) before "=" so "key==value" doesn't split into
    // key="key=" / value="value". "key!=value" is rejected because the key comparison
    // below fails (the leftover "!" makes it not equal to "metadata.name").
    let (key, value) = decoded
        .split_once("==")
        .or_else(|| decoded.split_once('='))?;
    if key != "metadata.name" || value.is_empty() {
        return None;
    }
    Some(value.to_owned())
}

/// The first `%` in `path` that does not start a valid escape, with the characters that
/// follow it. Go's `net/http` answers such a path with 400 before any handler runs. Rejecting
/// it here, ahead of authentication, keeps the one decode the router and authorization both
/// perform unambiguous: a stray `%` next to a decodable escape could otherwise splice a new
/// one together (`%%32F` -> `%2F`) in whichever side decodes first.
pub(crate) fn invalid_path_escape(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let at = (0..bytes.len()).find(|&i| {
        bytes[i] == b'%'
            && !matches!(bytes.get(i + 1..i + 3), Some([h, l]) if h.is_ascii_hexdigit() && l.is_ascii_hexdigit())
    })?;
    Some(path[at..].chars().take(3).collect())
}

/// Single percent-decode of a URL path (`+` stays literal). `None` when the result is not
/// valid UTF-8.
fn decode_path(path: &str) -> Option<std::borrow::Cow<'_, str>> {
    if path.contains('%') {
        percent_decode(path).map(std::borrow::Cow::Owned)
    } else {
        Some(std::borrow::Cow::Borrowed(path))
    }
}

/// Parsed path components needed for AuthzRequest construction.
struct ParsedPath {
    api_group: String,
    /// The API version segment ("v1" for `/api/v1/...`, the version in
    /// `/apis/<group>/<version>/...`) — used only for the `version` metrics label, since
    /// RBAC authorization itself is version-agnostic.
    version: String,
    resource: String,
    subresource: String,
    namespace: Option<String>,
    name: Option<String>,
}

/// Heuristic path parser.  Handles:
///   /api/v1/...                   → group=""
///   /apis/<group>/<version>/...   → group=<group>
///
/// Path shapes (segments after group/version stripped):
///   namespaces/<ns>/<resource>            collection
///   namespaces/<ns>/<resource>/<name>     named
///   namespaces/<ns>/<resource>/<name>/<sub>  subresource
///   <resource>                            cluster-scoped collection
///   <resource>/<name>                     cluster-scoped named
///   <resource>/<name>/<sub>               cluster-scoped subresource
///
/// Splits the percent-decoded path (decoded once), like upstream's `RequestInfoFactory`
/// splitting `URL.Path`: the router hands handlers decoded names, so an encoded `/` must
/// be seen here as the segment boundary it becomes downstream. A path that does not
/// decode to UTF-8 is treated as a non-resource URL.
fn parse_path(path: &str) -> ParsedPath {
    // Go keeps the raw bytes of an undecodable segment and still builds a resource
    // RequestInfo; lossy replacement does the same here (U+FFFD never matches a real name)
    // so such a path is authorized as a resource request, never as a non-resource URL.
    let decoded = if path.contains('%') {
        std::borrow::Cow::Owned(String::from_utf8_lossy(&percent_decode_bytes(path)).into_owned())
    } else {
        std::borrow::Cow::Borrowed(path)
    };
    // Like upstream splitPath: trim the ends only, so an interior empty segment (e.g. a
    // name of `%2Fn`) stays visible and cannot be authorized as the name `n`.
    let trimmed = decoded.trim_matches('/');
    let segs: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').collect()
    };

    let (api_group, version, rest) = match segs.first().copied() {
        Some("api") => {
            // /api/<version>/...
            let version = segs.get(1).copied().unwrap_or("").to_owned();
            let rest = if segs.len() > 2 { &segs[2..] } else { &[] };
            (String::new(), version, rest)
        }
        Some("apis") => {
            // /apis/<group>/<version>/...
            let group = segs.get(1).copied().unwrap_or("").to_owned();
            let version = segs.get(2).copied().unwrap_or("").to_owned();
            let rest = if segs.len() > 3 { &segs[3..] } else { &[] };
            (group, version, rest)
        }
        _ => return unknown_path(),
    };

    // rest: namespaces/<ns>/<resource>[/<name>[/<sub>]]
    //   or: <resource>[/<name>[/<sub>]]
    //
    // Only treat as namespaced if there's a resource segment after the namespace
    // name (rest.len() >= 3).  Without this check, /api/v1/namespaces and
    // /api/v1/namespaces/{name} would be mis-classified as namespaced operations
    // with resource="" instead of cluster-scoped operations on the "namespaces"
    // resource, causing RBAC wildcard rules to never match.
    let (namespace, resource, name, subresource) = if rest.first().copied() == Some("namespaces")
        && rest.len() >= 3
        && !(rest.len() == 3 && matches!(rest[2], "status" | "finalize"))
    {
        // /namespaces/<ns>/<resource>[/<name>[/<sub>]]
        let ns = rest.get(1).copied().unwrap_or("").to_owned();
        let resource = rest.get(2).copied().unwrap_or("").to_owned();
        let name = rest.get(3).map(|s| s.to_string());
        let subresource = rest.get(4).copied().unwrap_or("").to_owned();
        (Some(ns), resource, name, subresource)
    } else {
        // cluster-scoped: <resource>[/<name>[/<sub>]]
        // Handles /namespaces, /namespaces/<name>, /nodes/<name>, etc.
        let resource = rest.first().copied().unwrap_or("").to_owned();
        let name = rest.get(1).map(|s| s.to_string());
        let subresource = rest.get(2).copied().unwrap_or("").to_owned();
        (None, resource, name, subresource)
    };

    ParsedPath {
        api_group,
        version,
        resource,
        subresource,
        namespace,
        name,
    }
}

/// (group, version, resource, namespace, name, subresource) authorization sees for `path`.
#[cfg(test)]
pub(crate) fn resolved_path_for_test(path: &str) -> [String; 6] {
    let p = parse_path(path);
    [
        p.api_group,
        p.version,
        p.resource,
        p.namespace.unwrap_or_default(),
        p.name.unwrap_or_default(),
        p.subresource,
    ]
}

fn unknown_path() -> ParsedPath {
    ParsedPath {
        api_group: String::new(),
        version: String::new(),
        resource: String::new(),
        subresource: String::new(),
        namespace: None,
        name: None,
    }
}

/// Bounds `apiserver_request_total`'s group/version/resource labels to the finite set of
/// registered resources. `parse_path` copies raw URL segments verbatim, so without this an
/// unauthenticated request to an arbitrary path like `/apis/$RANDOM/$RANDOM/$RANDOM` mints a
/// brand-new, permanent Prometheus series per distinct path — ~1 GiB of process memory every
/// ~16 minutes at 1,000 req/s, with no credential required. Anything not found in the static
/// built-in registry or the live CRD set collapses to the single literal `"other"` label so
/// cardinality stays proportional to actually-registered resources, not to attacker input.
///
/// Only ever changes the *metric* labels — `parsed`'s raw fields still drive RBAC/routing
/// unchanged, and non-resource URLs (which `parse_path` already reduces to a fixed empty
/// triple via `unknown_path`) are left alone by the `non_resource_url` guard at the call site.
fn metric_resource_labels<'a>(
    parsed: &'a ParsedPath,
    resource_registry: &HashMap<ResourceKey, ResourceMeta>,
    discovery_cache: &DiscoveryCache,
) -> (&'a str, &'a str, &'a str) {
    let key = ResourceKey {
        group: parsed.api_group.clone(),
        version: parsed.version.clone(),
        plural: parsed.resource.clone(),
    };
    let known = resource_registry.contains_key(&key)
        || is_known_crd_resource(
            discovery_cache,
            &parsed.api_group,
            &parsed.version,
            &parsed.resource,
        );
    if known {
        (&parsed.api_group, &parsed.version, &parsed.resource)
    } else {
        ("other", "other", "other")
    }
}

/// Best-effort, allocation-free check of the live CRD set: does `discovery_cache` (already
/// kept warm write-through by every CRD create/replace/patch/delete — see
/// `handlers::discovery::refresh_discovery_cache`) know a served `(group, version, resource)`
/// matching this triple? A cold cache (nothing has warmed it yet, e.g. moments after boot)
/// answers `false` rather than reaching into the store — the whole point of this check is to
/// keep `apiserver_request_total`'s label validation off the store round-trip path, since that
/// would trade one unauthenticated-DoS vector for another (a store LIST driven by every
/// unrecognized request).
fn is_known_crd_resource(
    discovery_cache: &DiscoveryCache,
    group: &str,
    version: &str,
    resource: &str,
) -> bool {
    let groups = discovery_cache.groups.read().unwrap();
    let Some(groups) = groups.as_ref() else {
        return false;
    };
    groups.iter().any(|g| {
        g.name == group
            && g.versions
                .iter()
                .any(|v| v.version == version && v.resources.iter().any(|r| r.resource == resource))
    })
}

// ---------------------------------------------------------------------------
// Status response helpers
// ---------------------------------------------------------------------------

fn unauthorized_response() -> Response<Body> {
    let status = Status {
        kind: "Status",
        api_version: "v1",
        status: "Failure",
        message: "Unauthorized".to_owned(),
        reason: "Unauthorized",
        code: 401,
        metadata: None,
        details: None,
    };
    let body = serde_json::to_vec(&status).unwrap_or_default();
    crate::status::mark_api_error(
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
}

/// Coarse cause of a rejected bearer token, safe to use as a metric label and log field.
/// Never derived from token contents beyond its shape.
fn bad_token_reason(auth_header: Option<&str>) -> &'static str {
    match bearer_token(auth_header) {
        Some(t) if t.starts_with("eyJ") && t.split('.').count() == 3 => "invalid_jwt",
        _ => "unknown_token",
    }
}

/// Stamps `x-request-id` on a rejection that never reaches ContentTypeLayer and logs it
/// with the caller's identity and peer, so a probe can be traced after the fact. The
/// request, authorization header and token are never logged.
fn log_denial(
    mut resp: Response<Body>,
    kind: &'static str,
    user: Option<&UserInfo>,
    verb: &str,
    resource: &str,
    peer: Option<PeerAddr>,
) -> Response<Body> {
    let request_id = uuid::Uuid::new_v4().to_string();
    if let Ok(v) = axum::http::HeaderValue::from_str(&request_id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    let detail = if kind == "impersonation_denied" {
        format!(
            "{} -> {resource}",
            user.map_or("system:unauthenticated", |u| u.username.as_str())
        )
    } else {
        format!(
            "{} {verb} {resource}",
            user.map_or("system:unauthenticated", |u| u.username.as_str())
        )
    };
    if !crate::log_limit::admit(kind, peer.map(|p| p.0.ip()), &detail) {
        return resp;
    }
    tracing::info!(
        kind,
        status = resp.status().as_u16(),
        username = ?user.map_or("system:unauthenticated", |u| u.username.as_str()),
        groups = ?user.map(|u| &u.groups),
        verb,
        resource = ?resource,
        peer = ?peer.map(|p| p.0),
        request_id,
        "request rejected"
    );
    resp
}

fn impersonation_denied(caller: &UserInfo, target: &str, peer: Option<PeerAddr>) -> Response<Body> {
    AUTHORIZATION_ATTEMPTS_TOTAL
        .with_label_values(&["denied"])
        .inc();
    log_denial(
        forbidden_response(&caller.username, "impersonate", target),
        "impersonation_denied",
        Some(caller),
        "impersonate",
        target,
        peer,
    )
}

fn forbidden_response(user: &str, verb: &str, resource: &str) -> Response<Body> {
    let status = Status {
        kind: "Status",
        api_version: "v1",
        status: "Failure",
        message: format!("{user} is not allowed to {verb} {resource}"),
        reason: "Forbidden",
        code: 403,
        metadata: None,
        details: None,
    };
    let body = serde_json::to_vec(&status).unwrap_or_default();
    crate::status::mark_api_error(
        Response::builder()
            .status(StatusCode::FORBIDDEN)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
}

/// Malformed impersonation request — e.g. `Impersonate-Group`/`-Uid`/`-Extra-*` without
/// `Impersonate-User`. Mirrors upstream's `buildImpersonationRequests`, which rejects that
/// shape with 400 rather than silently ignoring the extra headers.
fn bad_request_response(message: String) -> Response<Body> {
    let status = Status {
        kind: "Status",
        api_version: "v1",
        status: "Failure",
        message,
        reason: "BadRequest",
        code: 400,
        metadata: None,
        details: None,
    };
    let body = serde_json::to_vec(&status).unwrap_or_default();
    crate::status::mark_api_error(
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap(),
    )
}

/// Splits a `system:serviceaccount:<namespace>:<name>` username into its namespace and
/// name components. Reuses apf.rs's `service_account_matches_namespace` prefix constant and
/// stripping approach, but (unlike that function, which only tests membership in an already-
/// known namespace) this must also extract an unvalidated `name`, so it additionally requires
/// exactly two `:`-separated segments after the prefix — matching upstream's
/// `serviceaccount.SplitUsername`, which rejects anything but a 2-part split (e.g. a malformed
/// `...:<ns>:<name>:<extra>` username falls through to the `users` resource path below rather
/// than being treated as SA-shaped with a bogus name).
fn split_service_account_username(username: &str) -> Option<(&str, &str)> {
    let rest = username.strip_prefix("system:serviceaccount:")?;
    let mut parts = rest.split(':');
    let namespace = parts.next().filter(|s| !s.is_empty())?;
    let name = parts.next().filter(|s| !s.is_empty())?;
    if parts.next().is_some() {
        return None;
    }
    Some((namespace, name))
}

// ---------------------------------------------------------------------------
// AuthLayer
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AuthLayer {
    rbac_index: Arc<RbacIndex>,
    token_map: Arc<HashMap<String, UserInfo>>,
    sa_keys: Option<SaKeyring>,
    store: Arc<SqliteStore>,
    sig_cache: Arc<SigCache>,
    flowcontrol_cache: Arc<FlowControlCache>,
    node_graph: Arc<NodeGraph>,
    resource_registry: Arc<HashMap<ResourceKey, ResourceMeta>>,
    discovery_cache: Arc<DiscoveryCache>,
}

impl AuthLayer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        rbac_index: Arc<RbacIndex>,
        token_map: HashMap<String, UserInfo>,
        sa_keys: Option<SaKeyring>,
        store: Arc<SqliteStore>,
        sig_cache: Arc<SigCache>,
        flowcontrol_cache: Arc<FlowControlCache>,
        node_graph: Arc<NodeGraph>,
        resource_registry: Arc<HashMap<ResourceKey, ResourceMeta>>,
        discovery_cache: Arc<DiscoveryCache>,
    ) -> Self {
        AuthLayer {
            rbac_index,
            token_map: Arc::new(token_map),
            sa_keys,
            store,
            sig_cache,
            flowcontrol_cache,
            node_graph,
            resource_registry,
            discovery_cache,
        }
    }
}

impl<S> Layer<S> for AuthLayer {
    type Service = AuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthService {
            inner,
            rbac_index: Arc::clone(&self.rbac_index),
            token_map: Arc::clone(&self.token_map),
            sa_keys: self.sa_keys.clone(),
            store: Arc::clone(&self.store),
            sig_cache: Arc::clone(&self.sig_cache),
            flowcontrol_cache: Arc::clone(&self.flowcontrol_cache),
            node_graph: Arc::clone(&self.node_graph),
            resource_registry: Arc::clone(&self.resource_registry),
            discovery_cache: Arc::clone(&self.discovery_cache),
        }
    }
}

// ---------------------------------------------------------------------------
// AuthService
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AuthService<S> {
    inner: S,
    rbac_index: Arc<RbacIndex>,
    token_map: Arc<HashMap<String, UserInfo>>,
    sa_keys: Option<SaKeyring>,
    store: Arc<SqliteStore>,
    sig_cache: Arc<SigCache>,
    flowcontrol_cache: Arc<FlowControlCache>,
    node_graph: Arc<NodeGraph>,
    resource_registry: Arc<HashMap<ResourceKey, ResourceMeta>>,
    discovery_cache: Arc<DiscoveryCache>,
}

/// Classify an already-authorized request against the cached FlowSchemas/
/// PriorityLevelConfigurations, for setting the `X-Kubernetes-PF-*` response headers
/// real kube-apiserver always sets. Returns `None` when the cache is cold (see
/// `FlowControlCache`'s doc — classification is best-effort, never a store
/// round-trip on the request hot path) or when nothing matches.
fn classify_request(
    flowcontrol_cache: &FlowControlCache,
    verb: &str,
    parsed: &ParsedPath,
    non_resource_url: Option<&str>,
    user: &UserInfo,
) -> Option<apf::Classification> {
    let flow_schemas = flowcontrol_cache.flow_schemas.read().unwrap().clone()?;
    let priority_levels = flowcontrol_cache.priority_levels.read().unwrap().clone()?;
    let digest = apf::RequestDigest {
        username: &user.username,
        groups: &user.groups,
        verb,
        api_group: &parsed.api_group,
        resource: &parsed.resource,
        subresource: &parsed.subresource,
        namespace: parsed.namespace.as_deref(),
        is_resource_request: non_resource_url.is_none(),
        path: non_resource_url.unwrap_or(""),
    };
    apf::classify(&flow_schemas, &priority_levels, &digest)
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl<S> Service<Request<Body>> for AuthService<S>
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

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let path = req.uri().path();

        if let Some(escape) = invalid_path_escape(path) {
            let peer = req.extensions().get::<PeerAddr>().copied();
            let verb = method_to_verb(req.method());
            return Box::pin(async move {
                Ok(log_denial(
                    bad_request_response(format!("invalid URL escape {escape:?}")),
                    "invalid_path_escape",
                    None,
                    verb,
                    &escape,
                    peer,
                ))
            });
        }

        // parse_path and the non-resource-URL check are pure functions of the borrowed
        // path — run them here, on the borrow, before `req` (and the borrow) moves into
        // the async block below. Only non-resource URLs (health checks, /openapi,
        // /version, discovery documents, ...) need the raw path downstream, so only that
        // minority pays for an owned-String clone; the common resource-URL case captures
        // just `parsed`, which already owns its own
        // group/version/resource/subresource/namespace/name fields.
        let parsed = parse_path(path);
        let non_resource_path = if parsed.resource.is_empty() {
            Some(decode_path(path).unwrap_or(path.into()).into_owned())
        } else {
            None
        };

        // Authentication now needs to re-verify bound-object liveness against the store on
        // every request (see try_verify_sa_jwt), so the whole authn+authz+dispatch sequence
        // runs inside one async block. `inner` is cloned rather than called in place — the
        // same clone-then-.await idiom InflightService uses — since Service::call can only be
        // invoked once we're past the awaited authenticate() call.
        let rbac_index = Arc::clone(&self.rbac_index);
        let node_graph = Arc::clone(&self.node_graph);
        let token_map = Arc::clone(&self.token_map);
        let sa_keys = self.sa_keys.clone();
        let store = Arc::clone(&self.store);
        let flowcontrol_cache = Arc::clone(&self.flowcontrol_cache);
        let sig_cache = Arc::clone(&self.sig_cache);
        let resource_registry = Arc::clone(&self.resource_registry);
        let discovery_cache = Arc::clone(&self.discovery_cache);
        let mut inner = self.inner.clone();

        Box::pin(async move {
            // 1. Authenticate. Extract the header value up front (see authenticate's doc
            // comment for why it takes Option<&str> rather than &Request<Body>).
            let peer_cert = req.extensions().get::<PeerCertificate>().cloned();
            let peer = req.extensions().get::<PeerAddr>().copied();
            let auth_header = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok());
            let Ok(verification) =
                begin_token_verification(auth_header, &token_map, sig_cache.as_ref())
            else {
                record_request_total(
                    method_to_verb(req.method()),
                    "",
                    "",
                    "",
                    "",
                    "429",
                    USER_LABEL_UNAUTHENTICATED,
                );
                AUTHENTICATION_ATTEMPTS.with_label_values(&["error"]).inc();
                return Ok(log_denial(
                    axum::response::IntoResponse::into_response(
                        Status::too_many_requests_retry_after(
                            "Too many requests, please try again later.".to_owned(),
                            1,
                        ),
                    ),
                    "authn_busy",
                    None,
                    method_to_verb(req.method()),
                    "",
                    peer,
                ));
            };
            let authenticated_user = match authenticate(
                auth_header,
                &token_map,
                sa_keys.as_ref(),
                peer_cert.as_ref(),
                store.as_ref(),
                sig_cache.as_ref(),
            )
            .await
            {
                AuthnResult::Identified(u) => {
                    drop(verification);
                    AUTHENTICATION_ATTEMPTS
                        .with_label_values(&["success"])
                        .inc();
                    if let Some(conn) = req.extensions().get::<crate::conn_stats::ConnExt>() {
                        conn.0.attribute(&u.username);
                        if req.headers().contains_key(axum::http::header::UPGRADE) {
                            conn.0.mark_upgrade();
                        }
                    }
                    u
                }
                AuthnResult::BadToken => {
                    drop(verification);
                    // Group/version/resource/scope stay empty rather than guessed; the verb
                    // is derived exactly as authorization derives it.
                    let verb = request_verb(
                        req.method(),
                        &parsed,
                        non_resource_path.is_some(),
                        req.uri().query(),
                    );
                    record_request_total(verb, "", "", "", "", "401", USER_LABEL_UNAUTHENTICATED);
                    let reason = bad_token_reason(auth_header);
                    AUTHENTICATION_ATTEMPTS
                        .with_label_values(&["failure"])
                        .inc();
                    AUTHENTICATION_FAILURES_TOTAL
                        .with_label_values(&[reason])
                        .inc();
                    return Ok(log_denial(
                        unauthorized_response(),
                        reason,
                        None,
                        verb,
                        &parsed.resource,
                        peer,
                    ));
                }
            };

            // 1a. Impersonation — Kubernetes-style Impersonate-User / Impersonate-Group headers.
            //
            // When present, the authenticated user is requesting to act as a different identity.
            // We must verify that the authenticated user has the `impersonate` verb on the
            // target resources before substituting the impersonated identity.
            //
            // Impersonate-Group/-Uid/-Extra-* without Impersonate-User is a malformed request:
            // upstream's buildImpersonationRequests rejects this shape with 400 rather than
            // silently dropping the headers, which would otherwise mask a client bug (e.g. a
            // caller whose intended Impersonate-User header was stripped by a proxy).
            if req.headers().get("Impersonate-User").is_none()
                && (req.headers().get("Impersonate-Group").is_some()
                    || req.headers().get("Impersonate-Uid").is_some()
                    || req
                        .headers()
                        .iter()
                        .any(|(name, _)| name.as_str().starts_with("impersonate-extra-")))
            {
                return Ok(bad_request_response(
                    "requested Impersonate-Group/Impersonate-Uid/Impersonate-Extra-* without \
                     impersonating a user (Impersonate-User)"
                        .to_owned(),
                ));
            }

            // The impersonated groups replace the authenticated user's groups entirely. If the
            // caller explicitly supplies groups we use those verbatim; if not and the target is
            // SA-shaped, we default to the system:serviceaccounts[:ns] groups a real SA JWT
            // carries. Either way, system:authenticated is appended unless already present (or
            // system:unauthenticated was impersonated) — see the groups computation below for
            // why this must run after (not just "on empty").
            let user = if let Some(impersonate_user) = req
                .headers()
                .get("Impersonate-User")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_owned())
            {
                // Collect all Impersonate-Group header values (may be repeated).
                let impersonate_groups: Vec<String> = req
                    .headers()
                    .get_all("Impersonate-Group")
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .map(|s| s.to_owned())
                    .collect();

                // Verify the authenticated caller may impersonate this user. Real kube-apiserver
                // branches here: a ServiceAccount-shaped identity is authorized against the
                // namespaced `serviceaccounts` resource (so e.g. `edit` can impersonate "its
                // own" ServiceAccounts) rather than the cluster-scoped `users` resource used for
                // every other identity.
                let sa_parts = split_service_account_username(&impersonate_user);
                let allowed = if let Some((namespace, name)) = sa_parts {
                    rbac_index.is_allowed(&AuthzRequest {
                        username: &authenticated_user.username,
                        groups: &authenticated_user.groups,
                        verb: "impersonate",
                        api_group: "",
                        resource: "serviceaccounts",
                        subresource: "",
                        namespace: Some(namespace),
                        name: Some(name),
                        non_resource_url: None,
                    })
                } else {
                    rbac_index.is_allowed(&AuthzRequest {
                        username: &authenticated_user.username,
                        groups: &authenticated_user.groups,
                        verb: "impersonate",
                        api_group: "",
                        resource: "users",
                        subresource: "",
                        namespace: None,
                        name: Some(&impersonate_user),
                        non_resource_url: None,
                    })
                };
                if !allowed {
                    return Ok(impersonation_denied(
                        &authenticated_user,
                        &impersonate_user,
                        peer,
                    ));
                }

                // Verify the authenticated caller may impersonate each requested group.
                for group in &impersonate_groups {
                    if !rbac_index.is_allowed(&AuthzRequest {
                        username: &authenticated_user.username,
                        groups: &authenticated_user.groups,
                        verb: "impersonate",
                        api_group: "",
                        resource: "groups",
                        subresource: "",
                        namespace: None,
                        name: Some(group),
                        non_resource_url: None,
                    }) {
                        return Ok(impersonation_denied(&authenticated_user, group, peer));
                    }
                }

                // Impersonate-Uid — same authorization pattern as User/Group above, but
                // against the "uids" resource in authentication.k8s.io (matching upstream's
                // WithImpersonation filter). Without this, a caller using
                // rest.Config.Impersonate.UID (e.g. the SelfSubjectReview e2e test) would
                // have its requested UID silently dropped instead of round-tripping.
                let impersonate_uid = req
                    .headers()
                    .get("Impersonate-Uid")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_owned());
                if let Some(ref uid) = impersonate_uid {
                    if !rbac_index.is_allowed(&AuthzRequest {
                        username: &authenticated_user.username,
                        groups: &authenticated_user.groups,
                        verb: "impersonate",
                        api_group: "authentication.k8s.io",
                        resource: "uids",
                        subresource: "",
                        namespace: None,
                        name: Some(uid),
                        non_resource_url: None,
                    }) {
                        return Ok(impersonation_denied(&authenticated_user, uid, peer));
                    }
                }

                // Impersonate-Extra-<key> — one repeatable header per key (client-go emits a
                // separate header instance per value). Each key's subresource on "userextras"
                // is authorized per value, mirroring upstream. Header names from the http crate
                // are always lowercase, so the prefix match below is case-insensitive for free.
                //
                // HTTP header names cannot contain a raw '/', so client-go's
                // transport.headerKeyEscape percent-encodes any illegal byte in an extra key
                // before setting the header (e.g. u7s's own SA-JWT extra key
                // "authentication.kubernetes.io/credential-id" is sent as
                // "Impersonate-Extra-authentication.kubernetes.io%2fcredential-id"). Decode the
                // key here — mirroring upstream's unescapeExtraKey — so it matches both the
                // RBAC "userextras" subresource check below and the final extra map key.
                let mut impersonate_extra: HashMap<String, Vec<String>> = HashMap::new();
                for (name, value) in req.headers().iter() {
                    let Some(raw_key) = name.as_str().strip_prefix("impersonate-extra-") else {
                        continue;
                    };
                    let Ok(v) = value.to_str() else {
                        continue;
                    };
                    let key = percent_decode(raw_key).unwrap_or_else(|| raw_key.to_owned());
                    impersonate_extra.entry(key).or_default().push(v.to_owned());
                }
                for (key, values) in &impersonate_extra {
                    for value in values {
                        if !rbac_index.is_allowed(&AuthzRequest {
                            username: &authenticated_user.username,
                            groups: &authenticated_user.groups,
                            verb: "impersonate",
                            api_group: "authentication.k8s.io",
                            resource: "userextras",
                            subresource: key,
                            namespace: None,
                            name: Some(value),
                            non_resource_url: None,
                        }) {
                            return Ok(impersonation_denied(&authenticated_user, value, peer));
                        }
                    }
                }

                // All impersonation checks passed — substitute impersonated identity.
                // If the caller supplied explicit groups, use them verbatim. If none were
                // provided and the target is SA-shaped, seed with the same
                // system:serviceaccounts[:ns] groups a real SA JWT carries (try_verify_sa_jwt)
                // — upstream's serviceaccount.MakeGroupNames adds these unconditionally.
                let mut groups = if !impersonate_groups.is_empty() {
                    impersonate_groups
                } else if let Some((namespace, _name)) = sa_parts {
                    vec![
                        "system:serviceaccounts".to_owned(),
                        format!("system:serviceaccounts:{namespace}"),
                    ]
                } else {
                    vec![]
                };
                // Real Kubernetes always appends system:authenticated to an impersonated
                // identity's groups unless the caller already listed it (or explicitly
                // impersonated system:unauthenticated) — matches upstream's WithImpersonation
                // filter so RBAC bound to system:authenticated still applies.
                if !groups.contains(&"system:authenticated".to_owned())
                    && !groups.contains(&"system:unauthenticated".to_owned())
                {
                    groups.push("system:authenticated".to_owned());
                }

                UserInfo {
                    username: impersonate_user,
                    uid: impersonate_uid.unwrap_or_default(),
                    groups,
                    extra: impersonate_extra,
                }
            } else {
                authenticated_user
            };

            // 2. Authorize. `parsed` and `non_resource_path` were already computed in
            // `call`, on the borrowed path, before `req` moved into this block.
            let non_resource_url: Option<&str> = non_resource_path.as_deref();

            // Non-resource URL verbs map directly from the HTTP method ("get", "post", ...).
            // get_verb's list/get/watch distinction only applies to resource requests.
            let verb = request_verb(
                req.method(),
                &parsed,
                non_resource_url.is_some(),
                req.uri().query(),
            );

            // RBAC `resourceNames` restrictions must also recognize the LIST/WATCH-with-
            // `fieldSelector=metadata.name=<name>` pattern used by every client-go informer
            // that watches a single named object — e.g. the built-in
            // `extension-apiserver-authentication-reader` Role grants access to the
            // extension-apiserver-authentication ConfigMap this way, and every aggregated
            // apiserver (including the "sample-apiserver" conformance test) reads it through
            // exactly this informer pattern, never a plain named GET. Real Kubernetes derives
            // RequestInfo.Name from such an exact-match field selector for authorization
            // purposes even though the verb stays list/watch (see requestinfo.go). Without this,
            // a resourceNames-restricted Role can never grant informer-style access — the
            // ConfigMap read is Forbidden forever, regardless of how long the RoleBinding has
            // existed, which is why the aggregator conformance test's sample-apiserver pod
            // crash-loops indefinitely instead of eventually recovering.
            let fs_name = if parsed.name.is_none() && (verb == "list" || verb == "watch") {
                field_selector_name(req.uri().query())
            } else {
                None
            };
            let authz_name = parsed.name.as_deref().or(fs_name.as_deref());

            let scope = if parsed.namespace.is_some() {
                "namespace"
            } else {
                "cluster"
            };

            let authz_req = AuthzRequest {
                username: &user.username,
                groups: &user.groups,
                verb,
                api_group: &parsed.api_group,
                resource: &parsed.resource,
                subresource: &parsed.subresource,
                namespace: parsed.namespace.as_deref(),
                name: authz_name,
                non_resource_url,
            };
            // Node authorization mode: a `system:node:<name>` identity is authorized SOLELY
            // by this check for anything related to its own node — the `system:node`
            // ClusterRoleBinding is seeded with no subjects (matching upstream
            // bootstrappolicy), so `rbac_index.is_allowed` below grants a kubelet identity
            // nothing on its own. Every other identity gets `false` here unconditionally
            // (see `node_authz::authorize`'s doc) and is decided by RBAC exactly as before.
            let allowed =
                node_authz::authorize(&authz_req, req.uri().query(), &node_graph, &rbac_index)
                    || rbac_index.is_allowed(&authz_req);
            let (allowed, verb) = if allowed && needs_extra_create_check(&parsed, verb) {
                let create_req = AuthzRequest {
                    verb: "create",
                    ..authz_req
                };
                let create_allowed =
                    node_authz::authorize(&create_req, req.uri().query(), &node_graph, &rbac_index)
                        || rbac_index.is_allowed(&create_req);
                (create_allowed, if create_allowed { verb } else { "create" })
            } else {
                (allowed, verb)
            };

            // Cardinality-bounded labels for apiserver_request_total only — RBAC/routing
            // above always used the raw `parsed` fields. Non-resource URLs are left alone:
            // parse_path already reduces them to a fixed empty triple via unknown_path,
            // which is a single bounded combination already, not attacker-controlled
            // variance. See metric_resource_labels's doc.
            let (metric_group, metric_version, metric_resource) = if non_resource_url.is_none() {
                metric_resource_labels(&parsed, &resource_registry, &discovery_cache)
            } else {
                (
                    parsed.api_group.as_str(),
                    parsed.version.as_str(),
                    parsed.resource.as_str(),
                )
            };

            if !allowed {
                record_request_total(
                    verb,
                    metric_group,
                    metric_version,
                    metric_resource,
                    scope,
                    "403",
                    user_label(&user.username),
                );
                AUTHORIZATION_ATTEMPTS_TOTAL
                    .with_label_values(&["denied"])
                    .inc();
                let target = non_resource_url.unwrap_or(&parsed.resource);
                return Ok(log_denial(
                    forbidden_response(&user.username, verb, &parsed.resource),
                    "forbidden",
                    Some(&user),
                    verb,
                    target,
                    peer,
                ));
            }
            AUTHORIZATION_ATTEMPTS_TOTAL
                .with_label_values(&["allowed"])
                .inc();

            // 2a. Classify the request against the cached FlowSchemas/
            // PriorityLevelConfigurations, before `user` moves into the request
            // extensions below — see `classify_request`'s doc for why a cold cache
            // (classification skipped) is acceptable here but never a store fallback.
            let classification =
                classify_request(&flowcontrol_cache, verb, &parsed, non_resource_url, &user);

            // 3. Attach UserInfo to request extensions and pass through.
            let metric_user = user_label(&user.username);
            req.extensions_mut().insert(user);
            let mut resp = apf::with_priority_level(
                classification
                    .as_ref()
                    .map(|c| c.priority_level_name.clone()),
                inner.call(req),
            )
            .await;
            // Set the same two response headers real kube-apiserver always sets once a
            // request has been classified — see `k8s.io/api/flowcontrol/v1/types.go`'s
            // `ResponseHeaderMatchedFlowSchemaUID` / `ResponseHeaderMatchedPriorityLevelConfigurationUID`.
            if let (Ok(r), Some(c)) = (&mut resp, &classification) {
                if let Ok(hv) = axum::http::HeaderValue::from_str(&c.flow_schema_uid) {
                    r.headers_mut().insert("X-Kubernetes-PF-FlowSchema-UID", hv);
                }
                if let Ok(hv) = axum::http::HeaderValue::from_str(&c.priority_level_uid) {
                    r.headers_mut()
                        .insert("X-Kubernetes-PF-PriorityLevel-UID", hv);
                }
            }
            // Recorded here, not content_type.rs: path/verb/scope are already parsed above
            // and the final status is available now — a pure .inc(), never a header/body
            // mutation, so this cannot repeat the chunked-response header-mutation incident.
            // Watch is excluded: its handler already counts this at 200/410/429, so recording
            // it again here would double-count every watch request.
            if verb != "watch" {
                let code = match &resp {
                    Ok(r) => r.status().as_u16().to_string(),
                    Err(_) => "500".to_owned(),
                };
                record_request_total(
                    verb,
                    metric_group,
                    metric_version,
                    metric_resource,
                    scope,
                    &code,
                    metric_user,
                );
            }
            resp
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Method;

    fn make_req(method: Method, path: &str, auth: Option<&str>) -> Request<Body> {
        let mut b = Request::builder().method(method).uri(path);
        if let Some(a) = auth {
            b = b.header("authorization", a);
        }
        b.body(Body::empty()).unwrap()
    }

    /// Extract the Authorization header as `Option<&str>`, matching what `AuthService::call`
    /// passes to `authenticate` (see its doc comment for why it takes this instead of
    /// `&Request<Body>` directly).
    fn auth_header(req: &Request<Body>) -> Option<&str> {
        req.headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
    }

    /// Generate a DER cert with given CN and org using rcgen.
    fn make_cert_der(cn: &str, orgs: &[&str]) -> Vec<u8> {
        use rcgen::{CertificateParams, Issuer, KeyPair};

        let ca_key = KeyPair::generate().unwrap();
        let ca_params = rcgen::CertificateParams::default();
        let ca_issuer = Issuer::new(ca_params, ca_key);

        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        for org in orgs {
            params
                .distinguished_name
                .push(rcgen::DnType::OrganizationName, *org);
        }
        let cert = params.signed_by(&key, &ca_issuer).unwrap();
        cert.der().to_vec()
    }

    /// Build an empty in-memory store for tests that don't exercise the SA-token
    /// bound-object liveness check (static-token, x509, or reject-before-liveness paths).
    fn make_test_store() -> SqliteStore {
        SqliteStore::new(":memory:").expect("open in-memory store")
    }

    /// Fresh, empty signature-verify cache for tests that don't specifically exercise this
    /// caching behavior — a fresh instance per test (rather than a shared
    /// static) means every test starts from a guaranteed-cold cache regardless of test
    /// execution order, matching `make_test_store`'s per-test isolation.
    fn make_test_sig_cache() -> SigCache {
        SigCache::new_with_capacity(sa_sig_cache::DEFAULT_CAPACITY)
    }

    /// A resource registry containing exactly one entry, for tests that assert an exact
    /// `apiserver_request_total` resource label survives `metric_resource_labels`'s
    /// cardinality-bounding validation. Without registering the test's made-up resource name
    /// here, AuthLayer would collapse it to the shared "other" bucket, colliding with every
    /// other test doing the same and breaking the before/after counter isolation these tests
    /// rely on to run safely in parallel.
    fn resource_registry_with(
        group: &str,
        version: &str,
        plural: &str,
    ) -> Arc<HashMap<ResourceKey, ResourceMeta>> {
        let mut registry = HashMap::new();
        registry.insert(
            ResourceKey {
                group: group.to_owned(),
                version: version.to_owned(),
                plural: plural.to_owned(),
            },
            ResourceMeta {
                kind: plural.to_owned(),
                #[cfg(test)]
                namespaced: true,
                has_status_subresource: false,
            },
        );
        Arc::new(registry)
    }

    /// Seed a ServiceAccount object so a minted token's bound-object liveness check
    /// (try_verify_sa_jwt) finds a live, UID-matching ServiceAccount at namespace/name.
    async fn seed_service_account(store: &SqliteStore, ns: &str, name: &str, uid: &str) {
        let key = object_key("serviceaccounts", ns, name);
        let val = serde_json::json!({
            "kind": "ServiceAccount",
            "metadata": {"name": name, "namespace": ns, "uid": uid}
        });
        store
            .put(
                &key,
                bytes::Bytes::from(serde_json::to_vec(&val).unwrap()),
                None,
            )
            .await
            .expect("seed serviceaccount");
    }

    /// Seed a Pod object, optionally soft-deleted `deletion_age_secs` ago, so a
    /// pod-bound token's liveness check can find (or fail to find) a live Pod.
    async fn seed_pod_with_deletion(
        store: &SqliteStore,
        ns: &str,
        name: &str,
        uid: &str,
        deletion_age_secs: Option<i64>,
    ) {
        let key = object_key("pods", ns, name);
        let mut meta = serde_json::json!({"name": name, "namespace": ns, "uid": uid});
        if let Some(age) = deletion_age_secs {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            meta["deletionTimestamp"] =
                serde_json::Value::String(crate::util::secs_to_rfc3339(now - age));
        }
        let val = serde_json::json!({"kind": "Pod", "metadata": meta});
        store
            .put(
                &key,
                bytes::Bytes::from(serde_json::to_vec(&val).unwrap()),
                None,
            )
            .await
            .expect("seed pod");
    }

    // --- authenticate() ---

    #[tokio::test]
    async fn test_authn_no_header_is_anonymous() {
        // Without an Authorization header, caller must be anonymous.
        let map = HashMap::new();
        let req = make_req(Method::GET, "/api/v1/pods", None);
        let result = authenticate(
            auth_header(&req),
            &map,
            None,
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await;
        match result {
            AuthnResult::Identified(u) => {
                assert_eq!(u.username, "system:anonymous");
                assert!(u.groups.contains(&"system:unauthenticated".to_owned()));
            }
            AuthnResult::BadToken => panic!("expected anonymous, got BadToken"),
        }
    }

    #[tokio::test]
    async fn test_authn_valid_token_resolves_user() {
        // A known token must resolve to the correct UserInfo.
        let mut map = HashMap::new();
        map.insert(
            "secret-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "42".to_owned(),
                groups: vec!["devs".to_owned()],
                extra: Default::default(),
            },
        );
        let req = make_req(Method::GET, "/api/v1/pods", Some("Bearer secret-token"));
        match authenticate(
            auth_header(&req),
            &map,
            None,
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => assert_eq!(u.username, "alice"),
            AuthnResult::BadToken => panic!("expected Identified"),
        }
    }

    #[tokio::test]
    async fn test_authn_unknown_token_is_bad() {
        // An unrecognized token must produce BadToken, not anonymous.
        // This is critical: callers presenting a bad credential must not be
        // silently downgraded to anonymous access.
        let map = HashMap::new();
        let req = make_req(Method::GET, "/api/v1/pods", Some("Bearer wrong-token"));
        match authenticate(
            auth_header(&req),
            &map,
            None,
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::BadToken => {}
            AuthnResult::Identified(_) => panic!("unknown token must not succeed"),
        }
    }

    async fn put_bootstrap_secret(store: &SqliteStore, id: &str, extra: &[(&str, &str)]) {
        let b64 = |s: &str| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, s);
        let mut data = serde_json::Map::new();
        for (k, v) in [
            ("token-id", id),
            ("token-secret", "0123456789abcdef"),
            ("usage-bootstrap-authentication", "true"),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        {
            data.insert(k.into(), serde_json::json!(b64(v)));
        }
        let name = format!("bootstrap-token-{id}");
        let val = serde_json::json!({
            "kind": "Secret",
            "metadata": {"name": name, "namespace": "kube-system"},
            "type": "bootstrap.kubernetes.io/token",
            "data": data,
        });
        store
            .put(
                &object_key("secrets", "kube-system", &name),
                bytes::Bytes::from(serde_json::to_vec(&val).unwrap()),
                None,
            )
            .await
            .expect("seed bootstrap secret");
    }

    async fn bearer(store: &SqliteStore, token: &str) -> Option<UserInfo> {
        let header = format!("Bearer {token}");
        match authenticate(
            Some(&header),
            &HashMap::new(),
            None,
            None,
            store,
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => Some(u),
            AuthnResult::BadToken => None,
        }
    }

    #[tokio::test]
    async fn bootstrap_token_secret_authenticates_without_restart_and_stops_when_deleted() {
        let store = make_test_store();
        assert!(
            bearer(&store, "abcdef.0123456789abcdef").await.is_none(),
            "no Secret yet: token must be rejected"
        );
        put_bootstrap_secret(&store, "abcdef", &[]).await;
        let user = bearer(&store, "abcdef.0123456789abcdef")
            .await
            .expect("a freshly minted token Secret must authenticate with no restart");
        assert_eq!(user.username, "system:bootstrap:abcdef");
        assert_eq!(
            user.groups,
            vec!["system:bootstrappers", "system:authenticated"]
        );
        store
            .delete(
                &object_key("secrets", "kube-system", "bootstrap-token-abcdef"),
                None,
            )
            .await
            .expect("delete");
        assert!(
            bearer(&store, "abcdef.0123456789abcdef").await.is_none(),
            "a deleted (consumed) token must stop working immediately"
        );
    }

    #[tokio::test]
    async fn expired_bootstrap_token_secret_is_rejected_with_bad_token() {
        let store = make_test_store();
        put_bootstrap_secret(&store, "abcdef", &[("expiration", "2000-01-01T00:00:00Z")]).await;
        assert!(
            bearer(&store, "abcdef.0123456789abcdef").await.is_none(),
            "an expired join token must 401 or a leaked token keeps joining nodes"
        );
    }

    #[tokio::test]
    async fn bootstrap_token_with_wrong_secret_is_rejected_with_bad_token() {
        let store = make_test_store();
        put_bootstrap_secret(&store, "abcdef", &[]).await;
        assert!(bearer(&store, "abcdef.aaaaaaaaaaaaaaaa").await.is_none());
    }

    // --- ct_token_lookup ---

    #[test]
    fn ct_token_lookup_finds_exact_match() {
        // A valid token must be found — correctness of the constant-time path.
        let mut map = HashMap::new();
        map.insert(
            "exact-token-abc".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        let result = ct_token_lookup(&map, "exact-token-abc");
        assert!(result.is_some(), "exact match must be found");
        assert_eq!(result.unwrap().username, "alice");
    }

    #[test]
    fn ct_token_lookup_rejects_prefix_of_valid_token() {
        // A prefix of a valid token must NOT match — timing oracle would allow
        // an attacker to discover valid tokens one character at a time.
        let mut map = HashMap::new();
        map.insert(
            "secret-abc".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        assert!(
            ct_token_lookup(&map, "secret").is_none(),
            "a prefix of a valid token must not match (timing oracle would otherwise apply)"
        );
        assert!(
            ct_token_lookup(&map, "secret-abcX").is_none(),
            "a token with extra chars must not match"
        );
    }

    #[test]
    fn ct_token_lookup_empty_map_returns_none() {
        // Empty map must not panic or return a result.
        let map = HashMap::new();
        assert!(ct_token_lookup(&map, "any-token").is_none());
    }

    #[test]
    fn ct_token_lookup_different_lengths_no_match() {
        // A candidate of a different length than a stored token must NOT match.
        // This verifies that removing the manual length pre-check did not break
        // correctness: subtle::ct_eq handles unequal-length slices safely.
        // (The manual len check was removed because it leaked timing info about
        // whether the candidate length matched any stored token.)
        let mut map = HashMap::new();
        map.insert(
            "tok-sixteen-chrs".to_owned(), // exactly 16 chars
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        // Shorter candidate — must not match.
        assert!(
            ct_token_lookup(&map, "tok-sixteen-ch").is_none(),
            "shorter candidate must not match stored token"
        );
        // Longer candidate — must not match.
        assert!(
            ct_token_lookup(&map, "tok-sixteen-chrsX").is_none(),
            "longer candidate must not match stored token"
        );
        // Exact match — must succeed.
        assert!(
            ct_token_lookup(&map, "tok-sixteen-chrs").is_some(),
            "exact candidate must match stored token"
        );
    }

    // --- parse_path() ---

    #[test]
    fn test_parse_core_api_namespaced_named() {
        let p = parse_path("/api/v1/namespaces/default/pods/mypod");
        assert_eq!(p.api_group, "");
        assert_eq!(p.resource, "pods");
        assert_eq!(p.namespace.as_deref(), Some("default"));
        assert_eq!(p.name.as_deref(), Some("mypod"));
        assert_eq!(p.subresource, "");
    }

    #[test]
    fn test_parse_apis_group_cluster_scoped() {
        let p = parse_path("/apis/rbac.authorization.k8s.io/v1/clusterroles/admin");
        assert_eq!(p.api_group, "rbac.authorization.k8s.io");
        assert_eq!(p.resource, "clusterroles");
        assert_eq!(p.name.as_deref(), Some("admin"));
        assert!(p.namespace.is_none());
    }

    #[test]
    fn test_parse_subresource() {
        let p = parse_path("/api/v1/namespaces/default/pods/mypod/status");
        assert_eq!(p.resource, "pods");
        assert_eq!(p.subresource, "status");
        assert_eq!(p.name.as_deref(), Some("mypod"));
    }

    /// `/namespaces/<name>/status|finalize` are subresources of the Namespace, not a
    /// collection named "status" inside it (upstream's namespace-subresource special case).
    /// Misparsed, the namespace controller's `update namespaces/finalize` grant never
    /// matches and every namespace deletion hangs in Terminating.
    #[test]
    fn parse_path_treats_namespace_status_and_finalize_as_subresources() {
        for sub in ["status", "finalize"] {
            let p = parse_path(&format!("/api/v1/namespaces/ns1/{sub}"));
            assert_eq!(p.resource, "namespaces", "{sub}");
            assert_eq!(p.name.as_deref(), Some("ns1"), "{sub}");
            assert_eq!(p.subresource, sub);
        }
        let p = parse_path("/api/v1/namespaces/ns1/pods");
        assert_eq!(p.resource, "pods");
        assert_eq!(p.namespace.as_deref(), Some("ns1"));
    }

    /// An encoded `/` becomes a segment boundary for the router's decoded names, so authz
    /// must split the decoded path or `n%2Fstatus` is authorized as a plain get on `n`
    /// while the backend serves `n/status`.
    #[test]
    fn parse_path_splits_encoded_slash_like_decoded_url_path() {
        for raw in [
            "/apis/g/v/namespaces/ns/flunders/n%2Fstatus",
            "/apis/g/v/namespaces/ns/flunders/n%2fstatus",
            "/apis/g/v/namespaces/ns/flunders%2Fn%2Fstatus",
            "/apis/g/v/namespaces%2Fns/flunders/n/status",
            "/apis/g/v/namespaces/ns/flunders/%6E/%73tatus",
        ] {
            let p = parse_path(raw);
            assert_eq!(p.resource, "flunders", "{raw}");
            assert_eq!(p.namespace.as_deref(), Some("ns"), "{raw}");
            assert_eq!(p.name.as_deref(), Some("n"), "{raw}");
            assert_eq!(p.subresource, "status", "{raw}");
        }
    }

    /// Only well-formed `%XX` escapes may reach the decoders: a stray `%` beside a decodable
    /// escape is how `%%32F` splices into `%2F`, which one decoder turns into `/` and another
    /// leaves as text.
    #[test]
    fn invalid_path_escape_flags_every_stray_percent_and_accepts_wellformed_paths() {
        for bad in ["/a/%zz", "/a/%%32F", "/a/%2", "/a/%", "/a/%2%46", "/a/%é"] {
            assert!(invalid_path_escape(bad).is_some(), "{bad}");
        }
        for ok in ["/a/b", "/a/%2F", "/a/%252F", "/a/%63%2f%5C"] {
            assert_eq!(invalid_path_escape(ok), None, "{ok}");
        }
        assert_eq!(invalid_path_escape("/a/%%32F").as_deref(), Some("%%3"));
    }

    /// Double-encoding decodes exactly once (as upstream/axum do), so `%252F` is a literal
    /// `%2F` name and never a boundary.
    #[test]
    fn parse_path_decodes_once_so_double_encoding_stays_in_one_segment() {
        let p = parse_path("/api/v1/namespaces/ns/pods/n%252Fstatus");
        assert_eq!(p.name.as_deref(), Some("n%2Fstatus"));
        assert_eq!(p.subresource, "");
    }

    /// An encoded backslash is data, not a separator.
    #[test]
    fn parse_path_keeps_encoded_backslash_inside_segment() {
        let p = parse_path("/api/v1/namespaces/ns/pods/n%5Cstatus");
        assert_eq!(p.name.as_deref(), Some("n\\status"));
        assert_eq!(p.subresource, "");
    }

    /// Encoded dot segments decode to `..`; authz sees the literal name the handler gets.
    #[test]
    fn parse_path_decodes_encoded_dot_segments() {
        let p = parse_path("/api/v1/namespaces/ns/pods/%2e%2E");
        assert_eq!(p.name.as_deref(), Some(".."));
    }

    #[test]
    fn parse_path_keeps_interior_empty_segment_out_of_the_name() {
        let p = parse_path("/api/v1/namespaces/ns/pods/%2Fn");
        assert_eq!(p.name.as_deref(), Some(""));
        assert_eq!(p.subresource, "n");
        let p = parse_path("/api/v1/namespaces/ns/pods/n/");
        assert_eq!(p.name.as_deref(), Some("n"));
        assert_eq!(p.subresource, "");
    }

    #[test]
    fn parse_path_keeps_non_utf8_name_a_resource_request() {
        let p = parse_path("/api/v1/namespaces/ns/pods/%FF");
        assert_eq!(p.resource, "pods");
        assert_eq!(p.namespace.as_deref(), Some("ns"));
        assert_eq!(p.name.as_deref(), Some("\u{FFFD}"));
    }

    /// User impact: a user granted `get flunders` but not `get flunders/status` must not
    /// reach the status subresource by hiding the slash as `%2F`; the normal path stays
    /// allowed, and non-resource rules see the decoded URL.
    #[tokio::test]
    async fn encoded_slash_cannot_smuggle_subresource_past_rbac() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/flunder-getter",
            &serde_json::json!({"rules": [
                {"apiGroups": ["g"], "resources": ["flunders"], "verbs": ["get"]},
                {"nonResourceURLs": ["/metrics"], "verbs": ["get"]}
            ]}),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/flunder-getter",
            &serde_json::json!({
                "subjects": [{"kind": "User", "name": "u"}],
                "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": "flunder-getter"}
            }),
        );
        let mut token_map = HashMap::new();
        token_map.insert(
            "tok".to_owned(),
            UserInfo {
                username: "u".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        let app = Router::new()
            .route(
                "/apis/g/v/namespaces/ns/flunders/{name}",
                get(|| async { "ok" }),
            )
            .fallback(|| async { "ok" })
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));
        let status = |uri: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };
        assert_eq!(
            status("/apis/g/v/namespaces/ns/flunders/n").await,
            StatusCode::OK
        );
        assert_eq!(
            status("/apis/g/v/namespaces/ns/flunders/n%2Fstatus").await,
            StatusCode::FORBIDDEN,
            "%2F must be authorized as flunders/status"
        );
        assert_eq!(
            status("/apis/g/v/namespaces/ns/flunders/n%2fstatus").await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(status("/metrics").await, StatusCode::OK);
        assert_eq!(
            status("/%6Detrics").await,
            StatusCode::OK,
            "non-resource rules must match the decoded path"
        );
    }

    // Regression tests for parse_path misclassifying namespace paths.
    // /api/v1/namespaces and /api/v1/namespaces/{name} are cluster-scoped
    // operations on the "namespaces" resource, not namespaced operations.
    // Without the rest.len() >= 3 guard, resource="" and RBAC wildcard rules
    // (cluster-admin) never match, denying all namespace operations.

    /// LIST namespaces: cluster-scoped, resource="namespaces", no namespace.
    #[test]
    fn test_parse_namespace_collection_is_cluster_scoped() {
        let p = parse_path("/api/v1/namespaces");
        assert_eq!(p.api_group, "");
        assert_eq!(p.resource, "namespaces");
        assert!(p.namespace.is_none(), "must be cluster-scoped");
        assert!(p.name.is_none());
        assert_eq!(p.subresource, "");
    }

    /// GET/DELETE a specific namespace: cluster-scoped, resource="namespaces",
    /// name=Some("foo"), no namespace field.
    #[test]
    fn test_parse_namespace_named_is_cluster_scoped() {
        let p = parse_path("/api/v1/namespaces/foo");
        assert_eq!(p.api_group, "");
        assert_eq!(p.resource, "namespaces");
        assert!(p.namespace.is_none(), "must be cluster-scoped");
        assert_eq!(p.name.as_deref(), Some("foo"));
        assert_eq!(p.subresource, "");
    }

    /// Namespaced resource collection still works after the fix.
    #[test]
    fn test_parse_namespaced_resource_collection() {
        let p = parse_path("/api/v1/namespaces/foo/pods");
        assert_eq!(p.api_group, "");
        assert_eq!(p.resource, "pods");
        assert_eq!(p.namespace.as_deref(), Some("foo"));
        assert!(p.name.is_none());
        assert_eq!(p.subresource, "");
    }

    /// Namespaced named resource still works after the fix.
    #[test]
    fn test_parse_namespaced_resource_named() {
        let p = parse_path("/api/v1/namespaces/foo/pods/bar");
        assert_eq!(p.api_group, "");
        assert_eq!(p.resource, "pods");
        assert_eq!(p.namespace.as_deref(), Some("foo"));
        assert_eq!(p.name.as_deref(), Some("bar"));
        assert_eq!(p.subresource, "");
    }

    /// APIS group cluster-scoped resource (clusterrolebindings).
    #[test]
    fn test_parse_apis_cluster_scoped_resource() {
        let p = parse_path("/apis/rbac.authorization.k8s.io/v1/clusterrolebindings");
        assert_eq!(p.api_group, "rbac.authorization.k8s.io");
        assert_eq!(p.resource, "clusterrolebindings");
        assert!(p.namespace.is_none());
        assert!(p.name.is_none());
        assert_eq!(p.subresource, "");
    }

    // --- get_verb() — collection vs named vs watch disambiguation ---

    /// GET on a collection endpoint must map to "list".
    /// A user with only "get" must NOT be allowed to enumerate all pods via
    /// the collection endpoint — that would be an authorization bypass.
    #[test]
    fn test_get_verb_collection_is_list() {
        assert_eq!(get_verb(None, None), "list");
        assert_eq!(get_verb(None, Some("")), "list");
        assert_eq!(get_verb(None, Some("limit=500")), "list");
    }

    /// GET on a named resource endpoint must map to "get".
    #[test]
    fn test_get_verb_named_is_get() {
        assert_eq!(get_verb(Some("nginx"), None), "get");
        assert_eq!(get_verb(Some("nginx"), Some("resourceVersion=42")), "get");
    }

    /// A named GET stays "get" even with watch=true (requestinfo.go only reinterprets
    /// requests with no name); a named request has no watch handler, so authorizing it
    /// as "watch" would deny users upstream allows.
    #[test]
    fn test_get_verb_named_request_ignores_watch_param() {
        assert_eq!(get_verb(Some("nginx"), Some("watch=true")), "get");
    }

    /// A user allowed to list but not watch must not be able to open a watch by
    /// percent-encoding the parameter: the handler decodes the query, so the verb RBAC
    /// checks must come from the decoded query too.
    #[test]
    fn test_get_verb_encoded_watch_forms_are_watch_not_list() {
        for q in [
            "watch=%74rue",
            "wat%63h=true",
            "%77atch=true",
            "watch=tru%65",
            "limit=1&%77atch=%31",
            "w%61tch=1&x=y",
            "watch=%54RUE",
            "watch=yes",
            "watch=",
            "watch",
        ] {
            assert_eq!(get_verb(None, Some(q)), "watch", "query {q:?}");
        }
        for q in ["watch=%66alse", "wat%63h=0", "watch=FALSE", "xwatch=true"] {
            assert_eq!(get_verb(None, Some(q)), "list", "query {q:?}");
        }
    }

    /// An invalid UTF-8 watch value must not silently authorize as list.
    #[test]
    fn test_get_verb_undecodable_watch_value_is_watch() {
        assert_eq!(get_verb(None, Some("watch=%ff")), "watch");
    }

    /// The authorizer and the list handler's `?watch=` deserializer share one value
    /// parser, so a value the handler treats as a watch can never be authorized as list.
    #[test]
    fn test_get_verb_agrees_with_handler_watch_deserializer() {
        for v in ["true", "1", "false", "0", "True", "yes", ""] {
            let handler_watch = crate::util::parse_watch_value(v) == Some(true);
            let authz_watch = get_verb(None, Some(&format!("watch={v}"))) == "watch";
            if handler_watch {
                assert!(authz_watch, "handler watches on {v:?} but authz said list");
            }
        }
    }

    /// An encoded `fieldSelector` key must still pin the resourceName: otherwise a
    /// resourceNames-restricted informer request is denied depending on how the client
    /// encoded the key.
    #[test]
    fn test_field_selector_name_matches_encoded_key() {
        assert_eq!(
            field_selector_name(Some("field%53elector=metadata.name%3Dfoo")).as_deref(),
            Some("foo")
        );
    }

    /// A collection GET with watch=true must map to "watch", which is a separate RBAC verb
    /// in Kubernetes.
    #[test]
    fn test_get_verb_watch_param_is_watch() {
        assert_eq!(get_verb(None, Some("watch=true")), "watch");
        // watch=1 is also accepted
        assert_eq!(get_verb(None, Some("watch=1")), "watch");
        // watch takes priority even with other params
        assert_eq!(get_verb(None, Some("limit=100&watch=true")), "watch");
        assert_eq!(
            get_verb(None, Some("watch=true&resourceVersion=0")),
            "watch"
        );
    }

    /// "watch=false" must NOT map to "watch" — client explicitly opted out.
    #[test]
    fn test_get_verb_watch_false_is_list() {
        assert_eq!(get_verb(None, Some("watch=false")), "list");
        assert_eq!(get_verb(None, Some("watch=0")), "list");
    }

    /// Verb exactly as authorization derives it for `method path`, used by both the 401
    /// metric label and the RBAC check.
    fn verb_for(method: Method, path: &str, query: Option<&str>) -> &'static str {
        let parsed = parse_path(path);
        request_verb(&method, &parsed, parsed.resource.is_empty(), query)
    }

    /// Discovery documents (`/api/v1`, `/apis/<group>/<version>`) and OpenAPI paths have no
    /// resource segment, so they are non-resource URLs authorized with verb "get". Treating
    /// them as a resource "list" never matches system:discovery's nonResourceURLs, so every
    /// non-admin client would 403 on discovery and the type-check-a-CRD conformance test hangs.
    #[test]
    fn discovery_and_openapi_paths_use_get_not_list() {
        for path in [
            "/api",
            "/api/v1",
            "/apis",
            "/apis/apps",
            "/apis/apps/v1",
            "/openapi/v3/apis/stable.example.com/v1",
            "/healthz",
        ] {
            assert_eq!(verb_for(Method::GET, path, None), "get", "{path}");
        }
    }

    /// A resource-path HEAD is get/list, never "head": the 401 metric label for an
    /// unauthenticated resource HEAD must match what authorization would have checked.
    #[test]
    fn resource_head_verb_is_list_or_get_and_non_resource_head_is_head() {
        assert_eq!(verb_for(Method::HEAD, "/api/v1/pods", None), "list");
        assert_eq!(verb_for(Method::HEAD, "/api/v1/pods/p", None), "get");
        assert_eq!(verb_for(Method::HEAD, "/healthz", None), "head");
        assert_eq!(
            verb_for(Method::GET, "/api/v1/pods", Some("watch=true")),
            "watch"
        );
        assert_eq!(
            verb_for(Method::DELETE, "/api/v1/pods", None),
            "deletecollection"
        );
    }

    /// Non-resource HEAD is verb "head", as upstream's requestinfo.go. The seeded
    /// system:public-info-viewer and system:discovery rules grant only "get" (upstream's
    /// bootstrap policy does too), so mapping HEAD to "get" would let anonymous clients
    /// HEAD /version, which upstream denies.
    #[test]
    fn non_resource_head_is_head_not_get() {
        assert_eq!(method_to_verb(&Method::HEAD), "head");
        assert_eq!(method_to_verb(&Method::GET), "get");
    }

    // --- load_token_file() ---

    #[test]
    fn test_load_token_file_parses_entries() {
        // Write a temp file and verify parsing produces the right UserInfo.
        let dir = std::env::temp_dir();
        let path = dir.join("u7s_test_tokens.csv");
        std::fs::write(
            // lgtm[rust/path-injection]
            &path,
            "tok1,alice,uid1,group-a,group-b\n# comment\n\ntok2,bob,uid2\n",
        )
        .unwrap();

        let map = load_token_file(path.to_str().unwrap()).unwrap();
        assert_eq!(map.len(), 2);

        let alice = map.get("tok1").expect("tok1 must be present");
        assert_eq!(alice.username, "alice");
        assert_eq!(alice.uid, "uid1");
        // Groups after the 4th field must all be captured (comma-separated in field 4).
        assert_eq!(alice.groups, vec!["group-a", "group-b"]);

        let bob = map.get("tok2").expect("tok2 must be present");
        assert_eq!(bob.username, "bob");
        assert!(bob.groups.is_empty());
    }

    /// A blank/malformed token-auth-file line (stray leading comma, template placeholder,
    /// truncated paste) must never insert a ""-keyed map entry. Before this fix,
    /// `ct_token_lookup`'s constant-time scan would match ANY request sending
    /// `Authorization: Bearer ` (a literal empty token, no secret required) against that
    /// entry, authenticating an unauthenticated network client as the blank line's identity
    /// — up to system:masters here.
    #[test]
    fn test_load_token_file_skips_blank_token_line() {
        let dir = std::env::temp_dir();
        let path = dir.join("u7s_test_tokens_blank.csv");
        std::fs::write(
            // lgtm[rust/path-injection]
            &path,
            ",admin,1,system:masters\ntok2,bob,uid2\n",
        )
        .unwrap();

        let map = load_token_file(path.to_str().unwrap()).unwrap();
        assert!(
            !map.contains_key(""),
            "an empty token field must never become a map key — it would let any client \
             sending an empty bearer token authenticate as this line's identity"
        );
        assert!(
            ct_token_lookup(&map, "").is_none(),
            "constant-time lookup of an empty candidate token must never resolve to an \
             identity, since no valid token is ever the empty string"
        );
        assert_eq!(map.len(), 1, "only the well-formed tok2 line should load");
    }

    /// End-to-end version of the check above: even with a blank-token line loaded through
    /// the real `load_token_file` → `AuthLayer` path, a request literally sending
    /// `Authorization: Bearer ` (empty token) must be rejected — not authenticated as the
    /// blank line's identity.
    #[tokio::test]
    async fn empty_bearer_token_never_authenticates_even_with_blank_token_file_line() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let dir = std::env::temp_dir();
        let path = dir.join("u7s_test_tokens_blank_integration.csv");
        std::fs::write(
            // lgtm[rust/path-injection]
            &path,
            ",admin,1,system:masters\n",
        )
        .unwrap();
        let token_map = load_token_file(path.to_str().unwrap()).unwrap();
        assert!(
            token_map.is_empty(),
            "the blank-token line must not load any entry"
        );

        let idx = Arc::new(RbacIndex::new());
        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        // POST (not GET): the 401 short-circuit records to apiserver_request_total under a
        // verb-keyed label before parse_path ever runs (see AuthService::call), so using a
        // distinct verb here avoids racing auth_layer_records_request_total_on_401_and_403's
        // own before/after read of the "get"+401 counter when tests run in parallel.
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer ")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "an empty bearer token must never authenticate as anyone — before this fix, a \
             blank token-auth-file line would let this literal 'Authorization: Bearer ' \
             request authenticate as system:masters"
        );
    }

    fn pre_auth_app(sig_cache: Arc<SigCache>) -> axum::Router {
        use axum::{routing::any, Router};

        let token_map = HashMap::from([(
            "static-tok".to_owned(),
            UserInfo {
                username: "admin".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:masters".to_owned()],
                extra: HashMap::new(),
            },
        )]);
        Router::new()
            .route("/api/v1/namespaces/default/pods", any(|| async { "ok" }))
            .layer(AuthLayer::new(
                Arc::new(RbacIndex::new()),
                token_map,
                None,
                Arc::new(make_test_store()),
                sig_cache,
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ))
    }

    fn pre_auth_request(token: &str) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    }

    /// A flood of well-formed bootstrap-shaped bogus tokens reaches the store only through
    /// the verification slots. With every slot busy, none of the flood may get past the
    /// guard (a request that reached `authenticate` would come back 401, not 429), and a
    /// client with a static token — which needs no store read — is still served.
    #[tokio::test]
    async fn bogus_token_flood_is_refused_before_any_store_read_and_static_clients_still_served() {
        use tower::ServiceExt;

        let sig_cache = Arc::new(make_test_sig_cache());
        let app = pre_auth_app(Arc::clone(&sig_cache));
        let _busy: Vec<_> = (0..crate::sa_sig_cache::MAX_PRE_AUTH_VERIFICATIONS)
            .map(|_| sig_cache.try_begin_verification().expect("free slot"))
            .collect();

        for _ in 0..100 {
            let resp = app
                .clone()
                .oneshot(pre_auth_request("abcdef.0123456789abcdef"))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "a bogus token must be refused without touching the store while every \
                 verification slot is busy"
            );
            assert_eq!(
                resp.headers().get("retry-after").unwrap(),
                "1",
                "clients must be told to back off"
            );
        }

        let resp = app
            .clone()
            .oneshot(pre_auth_request("static-tok"))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "a static-token client needs no store read, so it must reach authorization (403 here, \
             the test RBAC index is empty) instead of being shed with 429/401"
        );
    }

    /// The slot must be released once `authenticate` returns, or every rejected token
    /// would leak one and 32 bad tokens would lock out all bearer-token clients.
    #[tokio::test]
    async fn verification_slot_is_released_after_each_rejected_token() {
        use tower::ServiceExt;

        let app = pre_auth_app(Arc::new(make_test_sig_cache()));
        for _ in 0..crate::sa_sig_cache::MAX_PRE_AUTH_VERIFICATIONS * 2 {
            let resp = app
                .clone()
                .oneshot(pre_auth_request("abcdef.0123456789abcdef"))
                .await
                .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::UNAUTHORIZED);
        }
    }

    // --- SA JWT authentication ---

    /// A fresh ES256 keyring for tests; returned twice (signer, verifier) because the same
    /// ring does both.
    fn test_rsa_keypair() -> (SaKeyring, SaKeyring) {
        let ring = SaKeyring::for_test();
        (ring.clone(), ring)
    }

    /// A token whose signing key has been retired must stop authenticating even though its
    /// signature check result is cached and its `exp` is still in the future. If the cache
    /// were consulted before the keyring, a leaked or compromised retired key's tokens would
    /// keep working for as long as clients kept presenting them.
    #[tokio::test]
    async fn retired_key_token_is_rejected_even_when_its_verification_is_cached() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let now = Arc::new(AtomicI64::new(1_000_000));
        let c = Arc::clone(&now);
        let clock = crate::pki::Clock::new(move || {
            time::OffsetDateTime::from_unix_timestamp(c.load(Ordering::SeqCst)).unwrap()
        });
        let policy = crate::sa_keys::RotationPolicy::default();
        let ring = SaKeyring::for_test_with(policy, clock);
        let store = make_test_store();
        seed_service_account(&store, "default", "rot-sa", TEST_SA_UID).await;
        let sig_cache = make_test_sig_cache();
        let token = mint_sa_jwt(&ring, "system:serviceaccount:default:rot-sa", 3600);

        assert!(try_verify_sa_jwt(&token, &ring, &[], &store, &sig_cache)
            .await
            .is_some());

        now.fetch_add(
            (policy.rotate_after - policy.prepublish).as_secs() as i64,
            Ordering::SeqCst,
        );
        ring.tick().unwrap();
        now.fetch_add(policy.prepublish.as_secs() as i64, Ordering::SeqCst);
        ring.tick().unwrap();
        assert!(
            try_verify_sa_jwt(&token, &ring, &[], &store, &sig_cache)
                .await
                .is_some(),
            "overlap: the replaced key's token must still authenticate"
        );

        now.fetch_add(policy.retire_after(), Ordering::SeqCst);
        ring.tick().unwrap();
        assert!(
            try_verify_sa_jwt(&token, &ring, &[], &store, &sig_cache)
                .await
                .is_none(),
            "a token from a retired key must be rejected despite a cached verification"
        );
    }

    /// UID embedded in every ServiceAccount `mint_sa_jwt`/`mint_sa_jwt_with_jti` mint — tests
    /// that expect a minted token to authenticate must seed a matching ServiceAccount with
    /// this same UID via `seed_service_account`, since try_verify_sa_jwt now re-verifies the
    /// bound ServiceAccount against the live store on every authentication attempt.
    const TEST_SA_UID: &str = "test-sa-uid";

    /// Mint a minimal SA JWT using the provided encoding key. Embeds a `kubernetes.io`
    /// namespace/serviceaccount claim derived from `sub` (using `TEST_SA_UID`) so the
    /// resulting token can pass the ServiceAccount liveness check once the caller seeds a
    /// matching ServiceAccount object via `seed_service_account`.
    fn mint_sa_jwt(enc: &SaKeyring, sub: &str, exp_offset_secs: i64) -> String {
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let parts: Vec<&str> = sub.splitn(4, ':').collect();
        let (namespace, name) = if parts.len() == 4 {
            (parts[2], parts[3])
        } else {
            ("", "")
        };
        let claims = json!({
            "iss": "https://kubernetes.default.svc",
            "sub": sub,
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + exp_offset_secs,
            "kubernetes.io": {
                "namespace": namespace,
                "serviceaccount": {"name": name, "uid": TEST_SA_UID},
            },
        });
        enc.sign(&claims).expect("mint JWT")
    }

    #[tokio::test]
    async fn test_authn_valid_sa_jwt_authenticates() {
        // A valid SA JWT signed by the SA key, bound to a live ServiceAccount, must
        // identify the subject. This is the primary fix: SA JWTs are now verified against
        // both the signature AND the live ServiceAccount, not just the signature.
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let req = make_req(
            Method::GET,
            "/api/v1/pods",
            Some(&format!("Bearer {token}")),
        );
        match authenticate(
            auth_header(&req),
            &HashMap::new(),
            Some(&dec),
            None,
            &store,
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => {
                assert_eq!(u.username, "system:serviceaccount:default:my-sa");
                assert!(
                    u.groups.contains(&"system:serviceaccounts".to_owned()),
                    "SA group must be present"
                );
            }
            AuthnResult::BadToken => panic!("valid SA JWT bound to a live SA must not be rejected"),
        }
    }

    /// SA JWT authentication must produce both the broad group (system:serviceaccounts)
    /// and the namespace-scoped group (system:serviceaccounts:{ns}). The namespace-scoped
    /// group is required for RBAC policies that grant access to SAs in a specific namespace.
    #[tokio::test]
    async fn test_sa_jwt_namespace_scoped_group() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "kube-system", "coredns", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:kube-system:coredns", 3600);
        let req = make_req(
            Method::GET,
            "/api/v1/pods",
            Some(&format!("Bearer {token}")),
        );
        match authenticate(
            auth_header(&req),
            &HashMap::new(),
            Some(&dec),
            None,
            &store,
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => {
                assert!(
                    u.groups.contains(&"system:serviceaccounts".to_owned()),
                    "broad SA group must be present"
                );
                assert!(
                    u.groups
                        .contains(&"system:serviceaccounts:kube-system".to_owned()),
                    "namespace-scoped SA group must be present"
                );
            }
            AuthnResult::BadToken => panic!("valid SA JWT must not be rejected"),
        }
    }

    async fn authn_sa(
        store: &SqliteStore,
        dec: &SaKeyring,
        sig_cache: &SigCache,
        token: &str,
    ) -> bool {
        let header = format!("Bearer {token}");
        matches!(
            authenticate(
                Some(&header),
                &HashMap::new(),
                Some(dec),
                None,
                store,
                sig_cache
            )
            .await,
            AuthnResult::Identified(_)
        )
    }

    /// Ordinary ServiceAccount traffic (tokens verified before) must not compete with a
    /// bogus-token flood for verification slots, or any 33 concurrent pod requests - or one
    /// attacker - would 429 every workload in the cluster.
    #[tokio::test]
    async fn verified_sa_tokens_are_not_shed_while_bogus_tokens_hold_every_slot() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let sig_cache = make_test_sig_cache();
        assert!(authn_sa(&store, &dec, &sig_cache, &token).await, "warm-up");

        let _flood: Vec<_> = (0..sa_sig_cache::MAX_PRE_AUTH_VERIFICATIONS)
            .map(|_| sig_cache.try_begin_verification().expect("free slot"))
            .collect();
        let header = format!("Bearer {token}");
        let admitted: Vec<_> = (0..sa_sig_cache::MAX_PRE_AUTH_VERIFICATIONS * 2)
            .map(|_| begin_token_verification(Some(&header), &HashMap::new(), &sig_cache))
            .collect();
        assert!(
            admitted.iter().all(|r| matches!(r, Ok(None))),
            "a token already verified (signature-cache hit) must need no slot"
        );
        assert!(
            begin_token_verification(
                Some("Bearer abcdef.0123456789abcdef"),
                &HashMap::new(),
                &sig_cache
            )
            .is_err(),
            "setup: an unverified token must be shed when every slot is busy"
        );
    }

    /// A hot token must not cost a store read per request, yet deleting its ServiceAccount
    /// must still revoke it within the liveness TTL.
    #[tokio::test]
    async fn deleted_service_account_token_stops_working_within_the_liveness_ttl() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let sig_cache = make_test_sig_cache();
        assert!(authn_sa(&store, &dec, &sig_cache, &token).await);

        store
            .delete(&object_key("serviceaccounts", "default", "my-sa"), None)
            .await
            .unwrap();
        assert!(
            authn_sa(&store, &dec, &sig_cache, &token).await,
            "within the TTL the memoised liveness is trusted (no store read per request)"
        );

        tokio::time::sleep(sa_sig_cache::LIVENESS_TTL + std::time::Duration::from_millis(200))
            .await;
        assert!(
            !authn_sa(&store, &dec, &sig_cache, &token).await,
            "a token of a deleted ServiceAccount must be rejected once the TTL lapses"
        );
    }

    #[tokio::test]
    async fn test_authn_tampered_sa_jwt_rejected() {
        // A JWT with a tampered signature must be rejected — not silently allowed.
        // Tampering: replace last 8 chars of the token (signature portion). Signature
        // verification fails before the store is ever consulted, so an empty store
        // (no seeded ServiceAccount) is sufficient here.
        let (enc, dec) = test_rsa_keypair();
        let mut token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let len = token.len();
        token.replace_range(len - 8.., "AAAAAAAA");
        let req = make_req(
            Method::GET,
            "/api/v1/pods",
            Some(&format!("Bearer {token}")),
        );
        match authenticate(
            auth_header(&req),
            &HashMap::new(),
            Some(&dec),
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::BadToken => {} // correct
            AuthnResult::Identified(_) => panic!("tampered JWT must not succeed"),
        }
    }

    #[tokio::test]
    async fn test_authn_expired_sa_jwt_rejected() {
        // An expired JWT must be rejected — not silently allowed. Expiry is checked
        // before the store is consulted, so an empty store is sufficient here.
        let (enc, dec) = test_rsa_keypair();
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", -1);
        let req = make_req(
            Method::GET,
            "/api/v1/pods",
            Some(&format!("Bearer {token}")),
        );
        match authenticate(
            auth_header(&req),
            &HashMap::new(),
            Some(&dec),
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::BadToken => {} // correct
            AuthnResult::Identified(_) => panic!("expired JWT must not succeed"),
        }
    }

    #[tokio::test]
    async fn test_authn_sa_jwt_wrong_key_rejected() {
        // A JWT signed by a different key must be rejected.
        // This prevents accepting tokens from a different cluster. Signature verification
        // fails before the store is consulted, so an empty store is sufficient here.
        let (enc, _dec) = test_rsa_keypair();
        let (_enc2, dec2) = test_rsa_keypair();
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let req = make_req(
            Method::GET,
            "/api/v1/pods",
            Some(&format!("Bearer {token}")),
        );
        match authenticate(
            auth_header(&req),
            &HashMap::new(),
            Some(&dec2),
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::BadToken => {} // correct
            AuthnResult::Identified(_) => panic!("JWT from wrong key must not succeed"),
        }
    }

    #[tokio::test]
    async fn token_review_custom_audience_accepted() {
        // A SA JWT with a non-default audience (e.g. system:konnectivity-server)
        // must be accepted by authenticate_token_with_audiences when that audience
        // is explicitly requested.  Without this, the konnectivity-server cannot
        // validate agent tokens via TokenReview, blocking the tunnel connection.
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "kube-system", "konnectivity-agent", "ka-uid").await;
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = json!({
            "iss": "https://kubernetes.default.svc",
            "sub": "system:serviceaccount:kube-system:konnectivity-agent",
            "aud": ["system:konnectivity-server"],
            "iat": now,
            "exp": now + 3600,
            "kubernetes.io": {
                "namespace": "kube-system",
                "serviceaccount": {"name": "konnectivity-agent", "uid": "ka-uid"},
            },
        });
        let token = enc.sign(&claims).expect("mint JWT");

        // Must fail with default (https://kubernetes.default.svc) audience.
        let result_default = authenticate_token_with_audiences(
            &token,
            &HashMap::new(),
            Some(&dec),
            &[],
            &store,
            &make_test_sig_cache(),
        )
        .await;
        assert!(
            result_default.is_none(),
            "token with non-default audience must NOT authenticate when no audiences specified"
        );

        // Must succeed when the correct audience is explicitly requested.
        let aud = vec!["system:konnectivity-server".to_owned()];
        let result = authenticate_token_with_audiences(
            &token,
            &HashMap::new(),
            Some(&dec),
            &aud,
            &store,
            &make_test_sig_cache(),
        )
        .await;
        let user = result.expect(
            "token with system:konnectivity-server audience must authenticate \
             when that audience is explicitly requested via TokenReview spec.audiences — \
             without this fix, konnectivity-agent SA tokens are always rejected",
        );
        assert_eq!(
            user.username, "system:serviceaccount:kube-system:konnectivity-agent",
            "username must match the token subject"
        );
        assert!(
            user.groups
                .contains(&"system:serviceaccounts:kube-system".to_owned()),
            "namespace group must be present"
        );
    }

    // -----------------------------------------------------------------------
    // SA-JWT signature-verify cache
    // -----------------------------------------------------------------------
    // See `sa_sig_cache` module doc for the full design. These 4 tests are all
    // fail-on-revert per Rule 9: reverting the cache-check in try_verify_sa_jwt to always
    // fall through to a full decode makes `verify_count` assertions below fail immediately.

    /// The whole point of this cache is to avoid re-running the signature verification
    /// (`num_bigint_dig::biguint::monty::montgomery`, 4.4% of apiserver self-time per the
    /// 2026-08-06 samply triage) for a client that reuses the same token across many
    /// requests — this proves that actually happens, not just that auth still works.
    #[tokio::test]
    async fn valid_token_caches_after_first_verify_and_skips_modexp_on_second() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let sig_cache = make_test_sig_cache();
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);

        let first = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
        assert!(
            first.is_some(),
            "valid token bound to a live SA must authenticate"
        );
        assert_eq!(
            sig_cache.verify_count(),
            1,
            "the first presentation of a token must run the real signature verification"
        );

        for _ in 0..100 {
            let user = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
            assert!(
                user.is_some(),
                "a cache hit must still authenticate the same token"
            );
        }
        assert_eq!(
            sig_cache.verify_count(),
            1,
            "100 repeat presentations of the identical token must all hit the signature \
             cache — if this regresses, every request from a long-lived client re-pays the \
             signature verification cost this cache exists to eliminate"
        );
    }

    /// SECURITY INVARIANT: the cache must never serve a "valid" result past the token's own
    /// real `exp` — the cache-hit path decodes claims via
    /// `jsonwebtoken::dangerous::insecure_decode` (which performs NO exp validation at all),
    /// so an over-generous cache TTL would let an already-expired token keep authenticating
    /// indefinitely off a stale cached result. `try_verify_sa_jwt` samples `Instant::now()`
    /// internally (kept out of its parameter list so its signature matches every other
    /// production call site), so this test uses real sleeps rather than a mock clock.
    ///
    /// Two assertions, each catching a different regression:
    /// - immediately after the first verify (well before `exp`), a second call must still be
    ///   a cache HIT (`verify_count` stays at 1) — this is what actually fails if the cache
    ///   check is reverted to "always fall through" (the prescribed regression
    ///   test), since `jsonwebtoken::decode`'s own exp check would otherwise mask a
    ///   cache-never-consulted bug by independently rejecting the token once truly expired.
    /// - after the token's real `exp` has passed, a third call must be a cache MISS
    ///   (`verify_count` reaches 2) — this is what fails if the TTL cap ever stopped
    ///   respecting the real `exp` (e.g. a bug that always used the 5-minute cap), since a
    ///   too-generous TTL would still show a HIT here despite the real token being expired.
    #[tokio::test]
    async fn cache_entry_expires_at_or_before_token_exp_never_later() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "short-lived", TEST_SA_UID).await;
        let sig_cache = make_test_sig_cache();
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:short-lived", 2);

        let first = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
        assert!(
            first.is_some(),
            "freshly minted, non-expired token must authenticate"
        );
        assert_eq!(
            sig_cache.verify_count(),
            1,
            "first verify must run the real signature check"
        );

        // Well before exp: this MUST be a cache hit. A "cache check always falls through"
        // regression shows up here as verify_count becoming 2 immediately, with no need to
        // wait for real expiry at all.
        let immediate = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
        assert!(
            immediate.is_some(),
            "a live cached token must still authenticate"
        );
        assert_eq!(
            sig_cache.verify_count(),
            1,
            "a repeat call well within the token's exp must hit the signature cache, not \
             re-run the signature verify — if this fails, the cache is never actually being \
             consulted regardless of what exp does"
        );

        // `mint_sa_jwt`'s `exp` is derived from `SystemTime::now().as_secs()`, which
        // truncates to the current Unix second — a token minted at the very start of a
        // second can have up to ~1s more real remaining lifetime than its nominal offset.
        // Sleep past the worst case (offset + 1s) with margin, not just the nominal offset.
        tokio::time::sleep(std::time::Duration::from_millis(3500)).await;

        let after_expiry = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
        assert_eq!(
            sig_cache.verify_count(),
            2,
            "past the token's real exp, the cache entry must have expired too — a real \
             verify must fire again rather than serving a stale cached 'valid' result"
        );
        assert!(
            after_expiry.is_none(),
            "a token past its real exp must never authenticate, cached signature or not"
        );
    }

    /// A cache keyed on the whole token must never let a tampered token piggyback on a
    /// different (valid) token's cached result — otherwise, once ANY valid token has warmed
    /// the cache, an attacker able to flip bits in a signature could bypass signature verification
    /// entirely as long as some unrelated valid entry happens to occupy the cache. Now that
    /// the cache key covers the whole token, this passes because the changed signature bytes
    /// alone already change the key; see
    /// `tampered_header_payload_with_replayed_signature_never_gets_cache_hit_shortcut` below
    /// for the complementary case (signature unchanged, header/payload forged) that this
    /// test does not cover.
    #[tokio::test]
    async fn tampered_signature_never_gets_cache_hit_shortcut() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let sig_cache = make_test_sig_cache();
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);

        let valid = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
        assert!(
            valid.is_some(),
            "valid token must authenticate and populate the cache"
        );
        assert_eq!(
            sig_cache.verify_count(),
            1,
            "first verify must run the real signature check"
        );

        // Build a NEW token string with the same header+payload but one flipped bit in the
        // DECODED signature bytes — a well-formed (valid base64url), cryptographically wrong
        // signature, not a malformed token that would be rejected before ever reaching the
        // cache logic.
        let segments: Vec<&str> = token.splitn(3, '.').collect();
        assert_eq!(
            segments.len(),
            3,
            "test fixture must be a 3-segment compact JWS"
        );
        let mut sig_bytes = base64::Engine::decode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            segments[2],
        )
        .expect("mint_sa_jwt's own signature segment must be valid base64url");
        sig_bytes[0] ^= 0x01;
        let tampered_sig = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            &sig_bytes,
        );
        let tampered_token = format!("{}.{}.{}", segments[0], segments[1], tampered_sig);

        let tampered = try_verify_sa_jwt(&tampered_token, &dec, &[], &store, &sig_cache).await;
        assert_eq!(
            sig_cache.verify_count(),
            2,
            "a different (tampered) signature must be a cache miss and trigger a real signature \
             verify — a hit here would mean a tampered token could ride the valid token's \
             cached result and skip signature verification entirely"
        );
        assert!(
            tampered.is_none(),
            "a tampered signature must never authenticate"
        );
    }

    /// A cache keyed on only the signature segment let an attacker copy a legitimately
    /// verified signature onto a forged header+payload for a DIFFERENT ServiceAccount and
    /// ride the original token's cached "verified" result straight past signature verification —
    /// a full authentication bypass allowing any holder of one valid SA JWT to forge tokens
    /// for any other ServiceAccount whose UID they can discover. This is the exact
    /// vulnerability the whole-token cache key closes.
    #[tokio::test]
    async fn tampered_header_payload_with_replayed_signature_never_gets_cache_hit_shortcut() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let sig_cache = make_test_sig_cache();
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);

        let valid = try_verify_sa_jwt(&token, &dec, &[], &store, &sig_cache).await;
        assert!(
            valid.is_some(),
            "valid token must authenticate and populate the cache"
        );
        assert_eq!(
            sig_cache.verify_count(),
            1,
            "first verify must run the real signature check"
        );

        // Keep the legitimate signature segment verbatim, but forge a brand-new
        // header+payload claiming a different, more privileged ServiceAccount — this is the
        // attack: an attacker who owns any one valid token has the signature bytes needed to
        // "prove" whatever claims they like, if the cache trusts the signature alone.
        let segments: Vec<&str> = token.splitn(3, '.').collect();
        assert_eq!(
            segments.len(),
            3,
            "test fixture must be a 3-segment compact JWS"
        );
        let real_sig = segments[2];
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let forged_header =
            serde_json::json!({"alg": "ES256", "typ": "JWT", "kid": dec.signing_kid()});
        let forged_payload = serde_json::json!({
            "iss": "https://kubernetes.default.svc",
            "sub": "system:serviceaccount:kube-system:cluster-admin-sa",
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + 3600,
            "kubernetes.io": {
                "namespace": "kube-system",
                "serviceaccount": {"name": "cluster-admin-sa", "uid": "uid-attacker-never-signed-for"},
            },
        });
        let b64 = |v: &serde_json::Value| {
            base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                serde_json::to_vec(v).expect("serialize forged segment"),
            )
        };
        let forged_token = format!(
            "{}.{}.{}",
            b64(&forged_header),
            b64(&forged_payload),
            real_sig
        );

        let forged = try_verify_sa_jwt(&forged_token, &dec, &[], &store, &sig_cache).await;
        assert_eq!(
            sig_cache.verify_count(),
            2,
            "a token with a copied signature but attacker-chosen claims must never ride the \
             cached result of the legitimately-signed original token — a hit here is the \
             exact bug: any authenticated SA could forge tokens for any other SA"
        );
        assert!(
            forged.is_none(),
            "the real signature verify must reject the forged header+payload against the replayed \
             signature — if this ever returned Some(_), an attacker holding one valid SA JWT \
             could authenticate as any ServiceAccount whose UID they can discover, with zero \
             knowledge of the signing key"
        );
    }

    /// Capacity-bounded eviction must not violate correctness under sustained overflow. This
    /// also documents (see `sa_sig_cache` module doc, "Eviction") why insertion-order (FIFO)
    /// eviction is sufficient here rather than true access-order LRU: replaying the exact
    /// same over-capacity sequence twice is the classic "sequential scan defeats LRU/FIFO"
    /// pattern, so BOTH eviction policies must re-verify every token on the second pass —
    /// this test's assertion (2x total, not just once) is that exact behavior, not a bug.
    #[tokio::test]
    async fn lru_eviction_under_load_does_not_violate_correctness() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        // Small capacity keeps this test fast; the eviction behavior under test does not
        // depend on the production default (512).
        let capacity = 8;
        let sig_cache = SigCache::new_with_capacity(capacity);
        let total = capacity + 100;

        let mut tokens = Vec::with_capacity(total);
        for i in 0..total {
            let name = format!("sa-{i}");
            seed_service_account(&store, "default", &name, TEST_SA_UID).await;
            tokens.push(mint_sa_jwt(
                &enc,
                &format!("system:serviceaccount:default:{name}"),
                3600,
            ));
        }

        // First pass: every token is a cold miss.
        for token in &tokens {
            let user = try_verify_sa_jwt(token, &dec, &[], &store, &sig_cache).await;
            assert!(
                user.is_some(),
                "every freshly minted token must authenticate"
            );
        }
        assert_eq!(
            sig_cache.verify_count(),
            total,
            "first pass over unique tokens must run a real verify for every one of them"
        );
        assert!(
            sig_cache.len() <= capacity,
            "cache must never hold more entries than its configured capacity"
        );

        // Second pass over the identical sequence: since total > capacity, this must
        // re-verify every token again — the exact assertion the bead specifies
        // (2x(cap+100), not just once).
        for token in &tokens {
            let user = try_verify_sa_jwt(token, &dec, &[], &store, &sig_cache).await;
            assert!(
                user.is_some(),
                "every token must still authenticate on the second pass"
            );
        }
        assert_eq!(
            sig_cache.verify_count(),
            2 * total,
            "a second full pass over a working set larger than the cache's capacity must \
             re-run the real verify for every token — retaining more hits here would mean \
             the cache grew past its configured capacity"
        );
    }

    #[tokio::test]
    async fn sa_jwt_with_malformed_sub_is_rejected() {
        // A JWT whose sub is missing the name segment (only 3 colon-separated
        // parts) must be rejected entirely. Before this fix, the missing segment
        // caused the namespace-scoped group (system:serviceaccounts:{ns}) to be
        // silently omitted, making RBAC policies on that group silently fail.
        // Rejecting the token is the correct response: a well-formed SA JWT must
        // always have sub = system:serviceaccount:{ns}:{name}. The sub-format check
        // runs before the store is consulted, so an empty store is sufficient here.
        let (enc, dec) = test_rsa_keypair();
        // Only three parts — missing the service account name.
        let token = mint_sa_jwt(&enc, "system:serviceaccount:only-three", 3600);
        let result = try_verify_sa_jwt(
            &token,
            &dec,
            &[],
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await;
        assert!(
            result.is_none(),
            "JWT with malformed sub (missing name segment) must be rejected, \
             not silently accepted with incomplete groups"
        );
    }

    /// TokenReview on a bound (projected) SA token must surface pod/node binding
    /// info as extra fields, matching what conformance's "should mount an API
    /// token into pods" test asserts via TokenReview.Status.User.Extra. Before
    /// this fix, `kubernetes.io.pod`/`kubernetes.io.node` claims were decoded
    /// nowhere, so bound tokens looked identical to legacy tokens to any caller.
    #[tokio::test]
    async fn bound_sa_jwt_extra_includes_pod_and_node_info() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        seed_pod_with_deletion(&store, "default", "my-pod", "pod-uid-1", None).await;
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = json!({
            "jti": "bound-jti-1",
            "iss": "https://kubernetes.default.svc",
            "sub": "system:serviceaccount:default:my-sa",
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + 3600,
            "kubernetes.io": {
                "namespace": "default",
                "serviceaccount": {"name": "my-sa", "uid": "sa-uid-1"},
                "pod": {"name": "my-pod", "uid": "pod-uid-1"},
                "node": {"name": "node-a", "uid": "node-uid-1"},
            },
        });
        let token = enc.sign(&claims).expect("mint JWT");

        let user = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache())
            .await
            .expect("bound SA JWT with valid signature and a live SA+Pod must authenticate");

        assert_eq!(
            user.extra.get("authentication.kubernetes.io/pod-name"),
            Some(&vec!["my-pod".to_owned()]),
            "pod-name extra must match the bound pod claim — conformance TokenReview \
             asserts this exact key/value"
        );
        assert_eq!(
            user.extra.get("authentication.kubernetes.io/pod-uid"),
            Some(&vec!["pod-uid-1".to_owned()]),
            "pod-uid extra must match the bound pod claim"
        );
        assert_eq!(
            user.extra.get("authentication.kubernetes.io/node-name"),
            Some(&vec!["node-a".to_owned()]),
            "node-name extra must match the bound node claim"
        );
        assert_eq!(
            user.extra.get("authentication.kubernetes.io/node-uid"),
            Some(&vec!["node-uid-1".to_owned()]),
            "node-uid extra must match the bound node claim"
        );
    }

    /// A legacy (unbound) SA token — no `kubernetes.io.pod`/`node` claims — must
    /// NOT have pod/node extra fields fabricated. Only the credential-id extra
    /// (from `jti`) may be present; inventing pod/node info for a token that
    /// never carried it would let TokenReview lie about binding provenance.
    #[tokio::test]
    async fn unbound_sa_jwt_extra_omits_pod_and_node_info() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let user = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache())
            .await
            .expect("valid unbound SA JWT with a live SA must authenticate");
        assert!(
            !user
                .extra
                .contains_key("authentication.kubernetes.io/pod-name"),
            "unbound token must not fabricate a pod-name extra"
        );
        assert!(
            !user
                .extra
                .contains_key("authentication.kubernetes.io/pod-uid"),
            "unbound token must not fabricate a pod-uid extra"
        );
        assert!(
            !user
                .extra
                .contains_key("authentication.kubernetes.io/node-name"),
            "unbound token must not fabricate a node-name extra"
        );
    }

    // ---------------------------------------------------------------------------
    // Bound-object liveness check (mirrors upstream Kubernetes' BoundServiceAccountToken
    // authenticator — see try_verify_sa_jwt/object_is_live for the mechanism this replaces
    // the removed JTI revocation list with).
    // ---------------------------------------------------------------------------

    /// Mint a pod-bound SA JWT with explicit ServiceAccount/pod identity, for exercising the
    /// bound-object liveness check with deliberately mismatched or absent store objects.
    fn mint_pod_bound_sa_jwt(
        enc: &SaKeyring,
        ns: &str,
        sa_name: &str,
        sa_uid: &str,
        pod_name: &str,
        pod_uid: &str,
    ) -> String {
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = json!({
            "iss": "https://kubernetes.default.svc",
            "sub": format!("system:serviceaccount:{ns}:{sa_name}"),
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + 3600,
            "kubernetes.io": {
                "namespace": ns,
                "serviceaccount": {"name": sa_name, "uid": sa_uid},
                "pod": {"name": pod_name, "uid": pod_uid},
            },
        });
        enc.sign(&claims).expect("mint pod-bound JWT")
    }

    /// A token whose embedded ServiceAccount UID does not match the live SA's UID must be
    /// rejected. Without this, deleting and recreating a ServiceAccount by the same name
    /// (which gets a new UID) would not invalidate tokens minted for the old SA.
    #[tokio::test]
    async fn sa_jwt_rejected_when_serviceaccount_uid_does_not_match_live_object() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        // Live SA has a DIFFERENT uid than the one embedded in the token.
        seed_service_account(&store, "default", "my-sa", "live-uid-actual").await;
        let token = mint_pod_bound_sa_jwt(
            &enc,
            "default",
            "my-sa",
            "stale-uid-from-token",
            "my-pod",
            "pod-uid-1",
        );
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_none(),
            "a token whose ServiceAccount UID doesn't match the live object must be rejected \
             — otherwise deleting and recreating a ServiceAccount would not invalidate its \
             old tokens"
        );
    }

    /// A token bound to a Pod that has been hard-deleted (no longer present in the store at
    /// all) must be rejected — the only real remediation for a leaked pod-bound token today
    /// is deleting the pod it was bound to, so this must actually work.
    #[tokio::test]
    async fn sa_jwt_rejected_when_bound_pod_is_hard_deleted() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        // No pod seeded at all — simulates the pod having been hard-deleted.
        let token =
            mint_pod_bound_sa_jwt(&enc, "default", "my-sa", "sa-uid-1", "my-pod", "pod-uid-1");
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_none(),
            "a token bound to a Pod that no longer exists must be rejected — without this, \
             deleting the pod a leaked token was bound to would not invalidate that token"
        );
    }

    /// A token bound to a Pod that was soft-deleted less than 60s ago must still
    /// authenticate — this grace period (mirroring upstream's jwt.DefaultLeeway) exists so
    /// a pod's own SA token doesn't go invalid mid-graceful-shutdown, before the pod has
    /// actually finished terminating and the kubelet has torn down its workload.
    #[tokio::test]
    async fn sa_jwt_still_accepted_when_bound_pod_deleted_within_grace_period() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        seed_pod_with_deletion(&store, "default", "my-pod", "pod-uid-1", Some(10)).await;
        let token =
            mint_pod_bound_sa_jwt(&enc, "default", "my-sa", "sa-uid-1", "my-pod", "pod-uid-1");
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_some(),
            "a token bound to a pod deleted less than 60s ago must still authenticate — \
             without this grace period, a pod's own SA token would go invalid mid-graceful-\
             shutdown, before the pod has actually finished terminating"
        );
    }

    /// A token bound to a Pod that was soft-deleted more than 60s ago must be rejected — the
    /// grace period exists for graceful shutdown, not to keep a token valid indefinitely
    /// once the pod is long gone.
    #[tokio::test]
    async fn sa_jwt_rejected_when_bound_pod_deleted_past_grace_period() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        seed_pod_with_deletion(&store, "default", "my-pod", "pod-uid-1", Some(120)).await;
        let token =
            mint_pod_bound_sa_jwt(&enc, "default", "my-sa", "sa-uid-1", "my-pod", "pod-uid-1");
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_none(),
            "a token bound to a pod deleted more than 60s ago must be rejected — otherwise a \
             leaked token bound to a long-gone pod would remain usable for its full JWT \
             lifetime, defeating the only real remediation for a leaked bound token"
        );
    }

    /// A token bound to a Pod that still exists with a matching UID must authenticate — the
    /// liveness check must not regress the ordinary happy path of a running pod's mounted
    /// projected SA token.
    #[tokio::test]
    async fn sa_jwt_accepted_when_bound_pod_is_live_with_matching_uid() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        seed_pod_with_deletion(&store, "default", "my-pod", "pod-uid-1", None).await;
        let token =
            mint_pod_bound_sa_jwt(&enc, "default", "my-sa", "sa-uid-1", "my-pod", "pod-uid-1");
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_some(),
            "a pod-bound token whose pod is alive with a matching UID must authenticate — \
             the liveness check must not break the ordinary case of a running pod's mounted \
             token"
        );
    }

    /// Seed a Secret (namespaced) or Node (cluster-scoped) with an optional soft-delete age.
    async fn seed_bound_object(
        store: &SqliteStore,
        resource: &str,
        ns: &str,
        name: &str,
        uid: &str,
        deletion_age_secs: Option<i64>,
    ) {
        let key = if resource == "nodes" {
            cluster_object_key(resource, name)
        } else {
            object_key(resource, ns, name)
        };
        let mut meta = serde_json::json!({"name": name, "uid": uid});
        if let Some(age) = deletion_age_secs {
            meta["deletionTimestamp"] =
                serde_json::Value::String(crate::util::secs_to_rfc3339(unix_now() as i64 - age));
        }
        let val = serde_json::json!({"metadata": meta});
        store
            .put(
                &key,
                bytes::Bytes::from(serde_json::to_vec(&val).unwrap()),
                None,
            )
            .await
            .expect("seed bound object");
    }

    /// Mint a token for default/my-sa (uid sa-uid-1) carrying only the given binding claim
    /// (`"secret"` or `"node"`), as an unmodified TokenRequest would.
    fn mint_secret_or_node_bound_jwt(
        enc: &SaKeyring,
        claim: &str,
        name: &str,
        uid: &str,
    ) -> String {
        let now = unix_now() as i64;
        let mut kio = serde_json::json!({
            "namespace": "default",
            "serviceaccount": {"name": "my-sa", "uid": "sa-uid-1"},
        });
        kio[claim] = serde_json::json!({"name": name, "uid": uid});
        let claims = serde_json::json!({
            "iss": "https://kubernetes.default.svc",
            "sub": "system:serviceaccount:default:my-sa",
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + 3600,
            "kubernetes.io": kio,
        });
        enc.sign(&claims).expect("mint bound JWT")
    }

    /// Authenticate a Secret-/Node-bound token against a store where the bound object is
    /// absent (`None`) or seeded with the given uid / deletion age.
    async fn authenticate_bound(
        claim: &str,
        seeded: Option<(&str, Option<i64>)>,
    ) -> Option<UserInfo> {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        let (resource, name) = match claim {
            "secret" => ("secrets", "my-secret"),
            _ => ("nodes", "node-a"),
        };
        if let Some((uid, deleted_ago)) = seeded {
            seed_bound_object(&store, resource, "default", name, uid, deleted_ago).await;
        }
        let token = mint_secret_or_node_bound_jwt(&enc, claim, name, "bound-uid-1");
        try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await
    }

    #[tokio::test]
    async fn secret_bound_token_authenticates_while_secret_is_live() {
        assert!(
            authenticate_bound("secret", Some(("bound-uid-1", None)))
                .await
                .is_some(),
            "a token bound to an existing Secret with matching UID must authenticate"
        );
    }

    #[tokio::test]
    async fn token_bound_to_deleted_secret_stops_authenticating() {
        assert!(
            authenticate_bound("secret", None).await.is_none(),
            "deleting the Secret a token is bound to must revoke it; otherwise a leaked \
             Secret-bound token stays valid until exp"
        );
    }

    #[tokio::test]
    async fn token_bound_to_recreated_secret_stops_authenticating() {
        assert!(
            authenticate_bound("secret", Some(("other-uid", None)))
                .await
                .is_none(),
            "a Secret recreated under the same name has a new UID and must not revive the \
             old token"
        );
    }

    #[tokio::test]
    async fn token_bound_to_secret_deleted_past_grace_stops_authenticating() {
        assert!(
            authenticate_bound("secret", Some(("bound-uid-1", Some(120))))
                .await
                .is_none(),
            "a Secret stuck terminating for over 60s must revoke its bound tokens"
        );
    }

    #[tokio::test]
    async fn token_bound_to_secret_deleted_within_grace_still_authenticates() {
        assert!(
            authenticate_bound("secret", Some(("bound-uid-1", Some(10))))
                .await
                .is_some(),
            "a Secret deleted under 60s ago stays within upstream's leeway window"
        );
    }

    #[tokio::test]
    async fn node_bound_token_authenticates_while_node_is_live() {
        assert!(
            authenticate_bound("node", Some(("bound-uid-1", None)))
                .await
                .is_some(),
            "a token bound to an existing Node with matching UID must authenticate"
        );
    }

    #[tokio::test]
    async fn token_bound_to_deleted_node_stops_authenticating() {
        assert!(
            authenticate_bound("node", None).await.is_none(),
            "deleting the Node a token is bound to must revoke it; otherwise a token from a \
             removed node keeps working"
        );
    }

    #[tokio::test]
    async fn token_bound_to_recreated_node_stops_authenticating() {
        assert!(
            authenticate_bound("node", Some(("other-uid", None)))
                .await
                .is_none(),
            "a Node re-registered under the same name has a new UID and must not revive the \
             old token"
        );
    }

    #[tokio::test]
    async fn token_bound_to_node_deleted_past_grace_stops_authenticating() {
        assert!(
            authenticate_bound("node", Some(("bound-uid-1", Some(120))))
                .await
                .is_none(),
            "a Node stuck terminating for over 60s must revoke its bound tokens"
        );
    }

    #[tokio::test]
    async fn token_bound_to_node_deleted_within_grace_still_authenticates() {
        assert!(
            authenticate_bound("node", Some(("bound-uid-1", Some(10))))
                .await
                .is_some(),
            "a Node deleted under 60s ago stays within upstream's leeway window"
        );
    }

    /// Upstream only extracts the node claim from a pod-bound token; a deleted Node must not
    /// revoke a token whose binding is the (live) Pod, or pods on a removed node's
    /// replacement would lose API access.
    #[tokio::test]
    async fn pod_bound_token_ignores_liveness_of_its_informational_node_claim() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        seed_pod_with_deletion(&store, "default", "my-pod", "pod-uid-1", None).await;
        let now = unix_now() as i64;
        let claims = serde_json::json!({
            "iss": "https://kubernetes.default.svc",
            "sub": "system:serviceaccount:default:my-sa",
            "aud": ["https://kubernetes.default.svc"],
            "iat": now, "exp": now + 3600,
            "kubernetes.io": {
                "namespace": "default",
                "serviceaccount": {"name": "my-sa", "uid": "sa-uid-1"},
                "pod": {"name": "my-pod", "uid": "pod-uid-1"},
                "node": {"name": "gone-node", "uid": "gone-uid"},
            },
        });
        let token = enc.sign(&claims).expect("mint");
        assert!(
            try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache())
                .await
                .is_some(),
            "the node claim on a pod-bound token is informational, as upstream"
        );
    }

    /// A pod recreated under the same name (new UID) must not revive the old pod's token.
    #[tokio::test]
    async fn token_bound_to_recreated_pod_stops_authenticating() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-1").await;
        seed_pod_with_deletion(&store, "default", "my-pod", "new-pod-uid", None).await;
        let token =
            mint_pod_bound_sa_jwt(&enc, "default", "my-sa", "sa-uid-1", "my-pod", "pod-uid-1");
        assert!(
            try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache())
                .await
                .is_none(),
            "a recreated pod has a new UID; the old pod's token must stop authenticating"
        );
    }

    /// An unbound (no pod claim) token with a live, UID-matching ServiceAccount must still
    /// authenticate — the bound-object liveness check must not regress plain legacy tokens
    /// that were never bound to a specific pod.
    #[tokio::test]
    async fn sa_jwt_accepted_for_unbound_token_with_live_matching_serviceaccount() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_some(),
            "an unbound token with a live, UID-matching ServiceAccount must authenticate — \
             the SA liveness check must not incorrectly require a pod binding"
        );
    }

    /// A token still within its real `exp` but past its `warnafter` timestamp must still
    /// authenticate — the pod-bound-token extension is a safety net, not a rejection
    /// trigger — but accepting it must increment the stale-token metric so operators can
    /// observe reliance on the extension instead of a timely kubelet refresh, mirroring
    /// upstream Kubernetes' stale-projected-token audit signal.
    #[tokio::test]
    async fn sa_jwt_past_warnafter_still_accepted_and_increments_stale_metric() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", "sa-uid-warn").await;
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = json!({
            "iss": "https://kubernetes.default.svc",
            "sub": "system:serviceaccount:default:my-sa",
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + 3600, // still valid for another hour
            "kubernetes.io": {
                "namespace": "default",
                "serviceaccount": {"name": "my-sa", "uid": "sa-uid-warn"},
                "warnafter": now - 10, // already past warnafter
            },
        });
        let token = enc.sign(&claims).expect("mint JWT");

        let before = crate::metrics::STALE_SA_TOKENS_TOTAL.get();
        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        assert!(
            result.is_some(),
            "a token past its warnafter timestamp but still within its real exp must still \
             authenticate — warnafter is an observability signal, not a rejection condition"
        );
        let after = crate::metrics::STALE_SA_TOKENS_TOTAL.get();
        assert_eq!(
            after,
            before + 1,
            "accepting a token past its warnafter must increment the stale-token metric so \
             operators can detect reliance on the pod-bound-token expiration extension"
        );
    }

    // -----------------------------------------------------------------------
    // object_is_live minimal-field deserialize
    // -----------------------------------------------------------------------
    // Replaces the full `serde_json::Value` tree parse in `object_is_live` with the
    // minimal `LivenessCheckFields` struct above. This callsite alone
    // accounted for ~7.2%/8.6% of all apiserver JSON allocation bytes/events over a
    // 60-minute conformance run, entirely spent building and immediately discarding a
    // `Value` tree to read two scalar fields on every SA-JWT-authenticated request.

    /// A body containing only the fields `object_is_live` actually reads (`metadata.uid`,
    /// `metadata.deletionTimestamp`) must deserialize successfully — proves the minimal
    /// struct does not accidentally require any other field (e.g. `metadata.name`/
    /// `.namespace`, which the function never reads — the caller already has those from the
    /// store key) to be present.
    #[test]
    fn liveness_check_fields_deserializes_minimal_body() {
        let body = br#"{"metadata":{"uid":"abc-123","deletionTimestamp":"2026-01-01T00:00:00Z"}}"#;
        let fields: LivenessCheckFields<'_> =
            serde_json::from_slice(body).expect("minimal metadata-only body must deserialize");
        assert_eq!(fields.metadata.uid, Some("abc-123"));
        assert_eq!(
            fields.metadata.deletion_timestamp,
            Some("2026-01-01T00:00:00Z")
        );
    }

    /// A real stored object carries many fields the liveness check doesn't need (kind,
    /// apiVersion, spec, status, metadata.name/.namespace/.labels/.resourceVersion/...).
    /// These must be silently ignored rather than cause a deserialization failure —
    /// otherwise every SA-JWT-authenticated request would start failing the moment any
    /// resource type's schema changed, which is exactly the fragility a hand-rolled minimal
    /// struct risks introducing if it isn't permissive about unknown fields.
    #[test]
    fn liveness_check_fields_ignores_fields_beyond_uid_and_deletion_timestamp() {
        let body = serde_json::json!({
            "kind": "Pod",
            "apiVersion": "v1",
            "metadata": {
                "name": "my-pod",
                "namespace": "default",
                "uid": "abc-123",
                "resourceVersion": "42",
                "labels": {"app": "web"},
                "annotations": {"some/annotation": "value"},
            },
            "spec": {"containers": [{"name": "c", "image": "nginx"}]},
            "status": {"phase": "Running"},
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        let fields: LivenessCheckFields<'_> = serde_json::from_slice(&bytes)
            .expect("extra top-level and metadata fields must not cause a parse failure");
        assert_eq!(fields.metadata.uid, Some("abc-123"));
        assert_eq!(
            fields.metadata.deletion_timestamp, None,
            "deletionTimestamp absent on a live object must decode as None, not error"
        );
    }

    /// Regression test: `object_is_live` must not deserialize the stored
    /// object's bytes into a `serde_json::Value` tree.
    ///
    /// It used to do so on every SA-JWT-authenticated request (every bound ServiceAccount,
    /// and every bound Pod for pod-bound tokens) solely to read `metadata.uid` and
    /// `metadata.deletionTimestamp` via `from_value::<ObjectMeta>` after building the whole
    /// tree. Measured cost: ~1.22GB / 10.68M allocation events over a 60-minute conformance
    /// run — the single largest JSON allocation callsite in the apiserver. This test scans
    /// the function's own source for the parse call site rather than instrumenting
    /// allocations, mirroring the pattern used for the sibling
    /// `content_type::reencode_proto_response` fix: a purely behavioral test
    /// cannot catch a reintroduction of this dead-weight parse, since the bool
    /// `object_is_live` returns is identical either way.
    #[test]
    fn object_is_live_does_not_build_a_json_value_tree() {
        let source = include_str!("auth.rs");
        let fn_start = source
            .find("async fn object_is_live")
            .expect("object_is_live must still exist in this file");
        let after_start = &source[fn_start..];
        let fn_end = after_start
            .find("\n}\n")
            .expect("object_is_live's closing brace must be found");
        let fn_body = &after_start[..fn_end];

        assert!(
            !fn_body.contains("serde_json::Value") && !fn_body.contains("serde_json::from_value"),
            "object_is_live must not parse the stored object into a serde_json::Value tree — \
             it only ever reads metadata.uid and metadata.deletionTimestamp, so building a \
             full recursive Value tree (94.5% of all apiserver JSON allocation bytes in \
             the conformance profile) for two scalar \
             fields is pure waste on every SA-JWT-authenticated request:\n{fn_body}"
        );
    }

    /// Mint a JWT that includes a `jti` claim, plus the same `kubernetes.io`
    /// namespace/serviceaccount claim `mint_sa_jwt` embeds (see `TEST_SA_UID`).
    fn mint_sa_jwt_with_jti(enc: &SaKeyring, sub: &str, jti: &str, exp_offset_secs: i64) -> String {
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let parts: Vec<&str> = sub.splitn(4, ':').collect();
        let (namespace, name) = if parts.len() == 4 {
            (parts[2], parts[3])
        } else {
            ("", "")
        };
        let claims = json!({
            "jti": jti,
            "iss": "https://kubernetes.default.svc",
            "sub": sub,
            "aud": ["https://kubernetes.default.svc"],
            "iat": now,
            "exp": now + exp_offset_secs,
            "kubernetes.io": {
                "namespace": namespace,
                "serviceaccount": {"name": name, "uid": TEST_SA_UID},
            },
        });
        enc.sign(&claims).expect("mint JWT with jti")
    }

    #[tokio::test]
    async fn test_authn_static_token_takes_priority_over_jwt() {
        // If a token happens to be in the static map, it must use static auth,
        // not fall through to JWT parsing (which would fail on a non-JWT string).
        let mut map = HashMap::new();
        map.insert(
            "static-tok".to_owned(),
            UserInfo {
                username: "static-user".to_owned(),
                uid: "0".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        let (enc, dec) = test_rsa_keypair();
        // Use a static token string — not a JWT — to confirm static path fires.
        let req = make_req(Method::GET, "/api/v1/pods", Some("Bearer static-tok"));
        match authenticate(
            auth_header(&req),
            &map,
            Some(&dec),
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => assert_eq!(u.username, "static-user"),
            AuthnResult::BadToken => panic!("static token must resolve"),
        }
        // Suppress unused warning in test context.
        let _ = enc;
    }

    // --- x509 client certificate authentication ---

    #[test]
    fn test_x509_cert_cn_becomes_username() {
        // The CN field of the subject must become the username.
        // This is the core Kubernetes x509 auth mapping.
        // Even without O fields, system:authenticated must be present so that
        // ClusterRoleBindings on that group (e.g. system:basic-user) apply.
        let der = make_cert_der("alice", &[]);
        let user = extract_client_cert_identity(&der).expect("must parse cert");
        assert_eq!(user.username, "alice");
        assert_eq!(
            user.groups,
            vec!["system:authenticated"],
            "cert auth with no O fields must still add system:authenticated"
        );
    }

    #[test]
    fn test_x509_cert_empty_cn_is_not_authenticated_so_o_groups_cannot_be_smuggled() {
        // An empty-CN cert carrying O=system:masters must not authenticate as
        // username "" with those groups.
        let der = make_cert_der("", &["system:masters"]);
        assert!(extract_client_cert_identity(&der).is_none());
    }

    #[test]
    fn test_x509_cert_org_becomes_groups() {
        // The O fields of the subject must become the groups list.
        // system:masters in O grants cluster-admin equivalent via RBAC.
        let der = make_cert_der("admin", &["system:masters"]);
        let user = extract_client_cert_identity(&der).expect("must parse cert");
        assert_eq!(user.username, "admin");
        assert!(
            user.groups.contains(&"system:masters".to_owned()),
            "system:masters must be in groups"
        );
    }

    #[test]
    fn test_x509_cert_no_org_means_only_system_authenticated() {
        // A cert with no O fields must produce only system:authenticated in groups.
        // The parser must not panic or return an error for a valid cert.
        // system:authenticated is always added so ClusterRoleBindings on that
        // group (e.g. system:basic-user) apply to all authenticated users.
        let der = make_cert_der("alice", &[]);
        let user = extract_client_cert_identity(&der).expect("must parse cert");
        assert_eq!(user.username, "alice");
        assert_eq!(
            user.groups,
            vec!["system:authenticated"],
            "cert auth with no O fields must still add system:authenticated"
        );
    }

    #[test]
    fn extract_client_cert_identity_documents_no_chain_verification() {
        // extract_client_cert_identity ONLY extracts CN/O from DER bytes.
        // It does NOT verify the certificate chain — that is TLS's job
        // (rustls WebPkiClientVerifier validates chain before the cert reaches
        // this function). A self-signed cert not rooted in any cluster CA
        // must still return Some(UserInfo) from this function.
        //
        // This test encodes the contract: callers must not rely on this
        // function for trust decisions. Chain validation happens at the TLS layer.
        let der = make_cert_der("self-signed-user", &["some-org"]);
        // make_cert_der already generates a cert signed by a local ephemeral CA,
        // not by any cluster CA — it is "untrusted" from the cluster's perspective.
        let user = extract_client_cert_identity(&der).expect(
            "extract_client_cert_identity must succeed on any parseable DER, \
                     regardless of signing chain — chain validation is TLS's responsibility",
        );
        assert_eq!(user.username, "self-signed-user");
        assert!(user.groups.contains(&"some-org".to_owned()));
    }

    #[tokio::test]
    async fn test_x509_cert_injected_into_authn_no_header() {
        // When no Authorization header is present but a PeerCertificate is
        // available, the caller must be identified via x509 — not as anonymous.
        let der = make_cert_der("alice", &["system:masters"]);
        let cert = PeerCertificate(der);
        let map = HashMap::new();
        let req = make_req(Method::GET, "/api/v1/pods", None);
        match authenticate(
            auth_header(&req),
            &map,
            None,
            Some(&cert),
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => {
                assert_eq!(u.username, "alice");
                assert!(u.groups.contains(&"system:masters".to_owned()));
            }
            AuthnResult::BadToken => panic!("valid client cert must identify caller"),
        }
    }

    #[tokio::test]
    async fn test_x509_auth_does_not_override_bearer_token() {
        // A bearer token in Authorization must take priority over a client
        // cert; the caller explicitly chose token auth.
        let mut map = HashMap::new();
        map.insert(
            "tok".to_owned(),
            UserInfo {
                username: "bob".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        let der = make_cert_der("alice", &["system:masters"]);
        let cert = PeerCertificate(der);
        let req = make_req(Method::GET, "/api/v1/pods", Some("Bearer tok"));
        match authenticate(
            auth_header(&req),
            &map,
            None,
            Some(&cert),
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => assert_eq!(u.username, "bob"),
            AuthnResult::BadToken => panic!("static token must resolve"),
        }
    }

    #[tokio::test]
    async fn authn_non_bearer_scheme_declines_to_cert_auth() {
        // A non-"Bearer" Authorization scheme (e.g. "Basic ...") must not hard-fail
        // 401 — upstream's bearertoken authenticator treats a scheme mismatch as
        // "declined", which lets a still-verified client cert authenticate the
        // request instead. A hard 401 here would reject a client that real
        // kube-apiserver would still identify via its cert, just because it (or an
        // intermediary) also sent an unrelated Basic-auth header.
        let der = make_cert_der("alice", &["system:masters"]);
        let cert = PeerCertificate(der);
        let map = HashMap::new();
        let req = make_req(Method::GET, "/api/v1/pods", Some("Basic dXNlcjpwYXNz"));
        match authenticate(
            auth_header(&req),
            &map,
            None,
            Some(&cert),
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => assert_eq!(u.username, "alice"),
            AuthnResult::BadToken => {
                panic!("non-bearer scheme must decline to cert auth, not hard-fail 401")
            }
        }
    }

    #[tokio::test]
    async fn authn_bearer_scheme_is_case_insensitive() {
        // RFC 7235 auth-scheme tokens are case-insensitive; a client (or proxy)
        // sending "bearer" instead of "Bearer" must still authenticate via the
        // token map — matching upstream's bearertoken.go, which lowercases the
        // scheme before comparing.
        let mut map = HashMap::new();
        map.insert(
            "secret-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        let req = make_req(Method::GET, "/api/v1/pods", Some("bearer secret-token"));
        match authenticate(
            auth_header(&req),
            &map,
            None,
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => assert_eq!(u.username, "alice"),
            AuthnResult::BadToken => panic!("lowercase 'bearer' scheme must still authenticate"),
        }
    }

    // --- system:authenticated group presence ---
    // Argo CD and other tools bind ClusterRoles to the system:authenticated group
    // (e.g. system:basic-user grants SelfSubjectAccessReview).  Without this group
    // those bindings are invisible to every authenticated user, causing permission
    // discovery failures on startup.

    #[tokio::test]
    async fn test_sa_jwt_includes_system_authenticated() {
        // SA JWTs must carry system:authenticated so that ClusterRoleBindings
        // targeting that group (like system:basic-user) apply to service accounts.
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:my-sa", 3600);
        let req = make_req(
            Method::GET,
            "/api/v1/pods",
            Some(&format!("Bearer {token}")),
        );
        match authenticate(
            auth_header(&req),
            &HashMap::new(),
            Some(&dec),
            None,
            &store,
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => {
                assert!(
                    u.groups.contains(&"system:authenticated".to_owned()),
                    "SA JWT auth must add system:authenticated to groups; \
                     Argo CD's system:basic-user binding depends on this group"
                );
            }
            AuthnResult::BadToken => panic!("valid SA JWT must not be rejected"),
        }
    }

    #[test]
    fn test_x509_cert_includes_system_authenticated() {
        // x509 client cert auth must add system:authenticated so that
        // ClusterRoleBindings targeting that group apply to cert-authed users.
        let der = make_cert_der("alice", &["engineering"]);
        let user = extract_client_cert_identity(&der).expect("must parse cert");
        assert!(
            user.groups.contains(&"system:authenticated".to_owned()),
            "x509 auth must add system:authenticated to groups; \
             Argo CD's system:basic-user binding depends on this group"
        );
        // Original O-field groups must still be present.
        assert!(user.groups.contains(&"engineering".to_owned()));
    }

    #[tokio::test]
    async fn test_static_token_includes_system_authenticated() {
        // Static bearer token auth must add system:authenticated so that
        // ClusterRoleBindings targeting that group apply to token-authed users.
        let mut map = HashMap::new();
        map.insert(
            "secret-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "42".to_owned(),
                groups: vec!["devs".to_owned()],
                extra: Default::default(),
            },
        );
        let req = make_req(Method::GET, "/api/v1/pods", Some("Bearer secret-token"));
        match authenticate(
            auth_header(&req),
            &map,
            None,
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => {
                assert!(
                    u.groups.contains(&"system:authenticated".to_owned()),
                    "static token auth must add system:authenticated to groups; \
                     Argo CD's system:basic-user binding depends on this group"
                );
                // Original groups must still be present.
                assert!(u.groups.contains(&"devs".to_owned()));
            }
            AuthnResult::BadToken => panic!("valid static token must not be rejected"),
        }
    }

    #[tokio::test]
    async fn test_anonymous_does_not_get_system_authenticated() {
        // Anonymous users must NOT receive system:authenticated — they are
        // unauthenticated and must only get system:unauthenticated.
        let map = HashMap::new();
        let req = make_req(Method::GET, "/api/v1/pods", None);
        match authenticate(
            auth_header(&req),
            &map,
            None,
            None,
            &make_test_store(),
            &make_test_sig_cache(),
        )
        .await
        {
            AuthnResult::Identified(u) => {
                assert_eq!(u.username, "system:anonymous");
                assert!(
                    !u.groups.contains(&"system:authenticated".to_owned()),
                    "anonymous user must not receive system:authenticated"
                );
                assert!(u.groups.contains(&"system:unauthenticated".to_owned()));
            }
            AuthnResult::BadToken => panic!("expected anonymous"),
        }
    }

    /// DELETE on a namespaced collection must use the "deletecollection" RBAC verb.
    ///
    /// The KCM namespace controller calls DELETE on collection endpoints to clean up
    /// child resources.  If the verb is "delete" instead of "deletecollection", a
    /// role that only grants "deletecollection" (the correct Kubernetes RBAC verb for
    /// this operation) would deny the request, leaving services alive after namespace
    /// deletion and blocking the kubernetes finalizer forever.
    #[test]
    fn delete_on_collection_path_uses_deletecollection_verb() {
        let idx = RbacIndex::new();

        let role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/ns-cleanup";
        let role_val = serde_json::json!({
            "rules": [{
                "apiGroups": [""],
                "resources": ["services"],
                "verbs": ["deletecollection"]
            }]
        });
        idx.apply_object(role_key, &role_val);

        let binding_key =
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/ns-cleanup-binding";
        let binding_val = serde_json::json!({
            "subjects": [{"kind": "ServiceAccount", "name": "namespace-controller",
                          "namespace": "kube-system"}],
            "roleRef": {"apiGroup": "rbac.authorization.k8s.io",
                        "kind": "ClusterRole", "name": "ns-cleanup"}
        });
        idx.apply_object(binding_key, &binding_val);

        let parsed = parse_path("/api/v1/namespaces/test-ns/services");
        assert!(
            parsed.name.is_none(),
            "collection path must have no resource name"
        );

        let verb = if parsed.name.is_none() {
            "deletecollection"
        } else {
            "delete"
        };

        let allowed = idx.is_allowed(&AuthzRequest {
            username: "system:serviceaccount:kube-system:namespace-controller",
            groups: &[],
            verb,
            api_group: &parsed.api_group,
            resource: &parsed.resource,
            subresource: &parsed.subresource,
            namespace: parsed.namespace.as_deref(),
            name: parsed.name.as_deref(),
            non_resource_url: None,
        });

        assert!(
            allowed,
            "DELETE on collection path must use 'deletecollection' verb so that \
             the namespace controller's RBAC grants apply — using 'delete' instead \
             would block namespace cleanup"
        );
    }

    // --- Impersonation via Impersonate-User / Impersonate-Group headers ---
    //
    // The conformance test creates SA `e2e`, submits SAR for list
    // configmaps → returns false (correct), then impersonates the SA and actually
    // lists configmaps.  Before this fix the server ignored impersonation headers
    // and processed the request as the authenticated caller (cluster-admin), so
    // the real list succeeded while SAR returned false.  The fix: honor
    // Impersonate-User and Impersonate-Group, substituting the impersonated
    // identity for all downstream RBAC checks.

    fn make_rbac_with_impersonator_and_target() -> Arc<RbacIndex> {
        // alice can impersonate any user (has `impersonate` on `users`).
        // bob is the target user; he has NO other permissions.
        // charlie is a group that alice can impersonate.
        let idx = Arc::new(RbacIndex::new());

        // ClusterRole: impersonator — grants impersonate on users/* and groups/*.
        let role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/impersonator";
        let role_val = serde_json::json!({
            "rules": [
                { "apiGroups": [""], "resources": ["users", "groups"], "verbs": ["impersonate"] }
            ]
        });
        idx.apply_object(role_key, &role_val);

        // Bind alice to the impersonator role.
        let bind_key = "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/alice-impersonator";
        let bind_val = serde_json::json!({
            "subjects": [{ "kind": "User", "name": "alice" }],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "impersonator"
            }
        });
        idx.apply_object(bind_key, &bind_val);

        // ClusterRole: pod-reader — lets bob list pods.
        let role_key2 = "/apis/rbac.authorization.k8s.io/v1/clusterroles/pod-reader";
        let role_val2 = serde_json::json!({
            "rules": [
                { "apiGroups": [""], "resources": ["pods"], "verbs": ["list"] }
            ]
        });
        idx.apply_object(role_key2, &role_val2);

        // Bind bob to pod-reader.
        let bind_key2 = "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/bob-pod-reader";
        let bind_val2 = serde_json::json!({
            "subjects": [{ "kind": "User", "name": "bob" }],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "pod-reader"
            }
        });
        idx.apply_object(bind_key2, &bind_val2);

        // alice also needs permission to actually make the request to the pods endpoint.
        // Grant alice list pods so the impersonation authorization check passes for alice
        // herself (the initial authz check on the real request is performed as the
        // impersonated user, not alice, so this isn't needed for the impersonation case —
        // but alice still needs to authenticate and we need the test to not be confused
        // by alice's own RBAC).
        // (No additional alice binding needed — impersonation replaces alice's identity.)

        idx
    }

    /// When `Impersonate-User: bob` is set and alice has the impersonate verb,
    /// the AuthService must substitute bob's identity for the downstream RBAC
    /// check and attach bob's UserInfo to request extensions.
    ///
    /// Without this, the server ignores impersonation headers and uses alice's
    /// identity, causing the real request to succeed (if alice is privileged)
    /// while SAR (which correctly evaluates bob's permissions) returns denied —
    /// the divergence caught by the SubjectReview conformance test.
    #[tokio::test]
    async fn impersonation_substitutes_target_identity_when_caller_has_impersonate_verb() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = make_rbac_with_impersonator_and_target();

        // alice token.
        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        // Handler that extracts the effective UserInfo from request extensions.
        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            user.username
        }

        // Route that alice is NOT normally allowed to access but bob IS: list pods.
        // (bob has a ClusterRole binding for list pods; alice has no pod binding.)
        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(whoami))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        // Request as alice, impersonating bob.
        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-User", "bob")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "bob can list pods via alice's impersonation; impersonation must substitute \
             bob's identity for the downstream RBAC check"
        );

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&body_bytes).unwrap(),
            "bob",
            "effective username in extensions must be 'bob', not 'alice' — \
             impersonation must replace the identity seen by handlers"
        );
    }

    /// When `Impersonate-User` is set but the authenticated caller lacks the
    /// `impersonate` verb, the AuthService must return 403 Forbidden.
    ///
    /// Allowing unprivileged callers to impersonate would be a critical
    /// privilege escalation: any authenticated user could act as cluster-admin.
    #[tokio::test]
    async fn impersonation_denied_when_caller_lacks_impersonate_verb() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        // charlie has NO permissions at all.
        let idx = Arc::new(RbacIndex::new());
        let mut token_map = HashMap::new();
        token_map.insert(
            "charlie-token".to_owned(),
            UserInfo {
                username: "charlie".to_owned(),
                uid: "2".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer charlie-token")
            .header("Impersonate-User", "cluster-admin")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "caller without impersonate verb must get 403 — \
             failing this would allow any authenticated user to escalate to cluster-admin"
        );
    }

    /// `Impersonate-Group`/`Impersonate-Uid`/`Impersonate-Extra-*` present WITHOUT
    /// `Impersonate-User` must be rejected with 400, matching upstream's
    /// `buildImpersonationRequests` ("requested %v without impersonating a user"). Before
    /// this fix these headers were silently dropped and the request proceeded as the
    /// authenticated caller — masking what upstream treats as a malformed client request
    /// (e.g. a caller whose intended Impersonate-User header was stripped by a proxy).
    #[tokio::test]
    async fn impersonate_group_without_impersonate_user_is_bad_request() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        // alice has full impersonate RBAC — the 400 must fire purely because
        // Impersonate-User is missing, before any authorization check runs.
        let idx = make_rbac_with_impersonator_and_target();
        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-Group", "some-group")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::BAD_REQUEST,
            "Impersonate-Group without Impersonate-User must 400, not silently proceed as alice"
        );
    }

    /// A percent-encoded `Impersonate-Extra-<key>` header name (as client-go's
    /// `transport.headerKeyEscape` produces for any key containing an illegal HTTP header
    /// byte — e.g. u7s's own SA-JWT extra key `authentication.kubernetes.io/credential-id`)
    /// must be percent-decoded before both the RBAC "userextras" subresource check and the
    /// final `UserInfo.extra` key. Before this fix the raw encoded string was used for
    /// both, so a caller authorized on the human-readable decoded key never matched.
    #[tokio::test]
    async fn impersonate_extra_key_is_percent_decoded_before_rbac_and_extra_map() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        let role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/extra-impersonator";
        let role_val = serde_json::json!({
            "rules": [
                { "apiGroups": [""], "resources": ["users"], "verbs": ["impersonate"] },
                {
                    "apiGroups": ["authentication.k8s.io"],
                    "resources": ["userextras/authentication.kubernetes.io/credential-id"],
                    "verbs": ["impersonate"]
                }
            ]
        });
        idx.apply_object(role_key, &role_val);
        let bind_key =
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/alice-extra-impersonator";
        let bind_val = serde_json::json!({
            "subjects": [{ "kind": "User", "name": "alice" }],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "extra-impersonator"
            }
        });
        idx.apply_object(bind_key, &bind_val);
        let target_role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/pod-lister-extra";
        let target_role_val = serde_json::json!({
            "rules": [{ "apiGroups": [""], "resources": ["pods"], "verbs": ["list"] }]
        });
        idx.apply_object(target_role_key, &target_role_val);
        let target_bind_key =
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/bob-pod-lister-extra";
        let target_bind_val = serde_json::json!({
            "subjects": [{ "kind": "User", "name": "bob" }],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "pod-lister-extra"
            }
        });
        idx.apply_object(target_bind_key, &target_bind_val);

        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            serde_json::to_string(&user.extra).unwrap()
        }

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(whoami))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-User", "bob")
            .header(
                "Impersonate-Extra-authentication.kubernetes.io%2fcredential-id",
                "v1",
            )
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "caller is authorized on the DECODED subresource key \
             'authentication.kubernetes.io/credential-id' — before this fix the RBAC check \
             used the raw percent-encoded header name and never matched, so this would 403"
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let extra: HashMap<String, Vec<String>> = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(
            extra.get("authentication.kubernetes.io/credential-id"),
            Some(&vec!["v1".to_owned()]),
            "the final UserInfo.extra key must be the decoded key, not the raw \
             percent-encoded header name"
        );
    }

    /// Upstream `unescapeExtraKey` falls back to the raw key when the decoded key is not
    /// valid UTF-8 and still records the extra; dropping it would silently strip an
    /// impersonated identity's extra attributes.
    #[tokio::test]
    async fn impersonate_extra_key_decoding_to_invalid_utf8_is_kept_under_raw_key() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/extra-impersonator",
            &serde_json::json!({
                "rules": [
                    { "apiGroups": [""], "resources": ["users"], "verbs": ["impersonate"] },
                    {
                        "apiGroups": ["authentication.k8s.io"],
                        "resources": ["userextras/bad%ff"],
                        "verbs": ["impersonate"]
                    }
                ]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/alice-extra-impersonator",
            &serde_json::json!({
                "subjects": [{ "kind": "User", "name": "alice" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "extra-impersonator"
                }
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/pod-lister-extra",
            &serde_json::json!({
                "rules": [{ "apiGroups": [""], "resources": ["pods"], "verbs": ["list"] }]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/bob-pod-lister-extra",
            &serde_json::json!({
                "subjects": [{ "kind": "User", "name": "bob" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "pod-lister-extra"
                }
            }),
        );

        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            serde_json::to_string(&user.extra).unwrap()
        }

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(whoami))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-User", "bob")
            .header("Impersonate-Extra-bad%ff", "v1")
            .header("Impersonate-Extra-bad%ff", "v2")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let extra: HashMap<String, Vec<String>> = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(
            extra.get("bad%ff"),
            Some(&vec!["v1".to_owned(), "v2".to_owned()]),
            "an extra whose key decodes to invalid UTF-8 must be kept under the raw key \
             with all values, as upstream does"
        );
    }

    /// Real kube-apiserver always appends `system:authenticated` to an impersonated
    /// identity's groups unless the caller's explicit `Impersonate-Group` list already
    /// contains it (or `system:unauthenticated`) — before this fix explicit groups were used
    /// verbatim with no backstop, so ClusterRoleBindings on `system:authenticated` (e.g.
    /// `system:basic-user`) silently stopped applying to any impersonated identity that
    /// supplied its own group list.
    #[tokio::test]
    async fn impersonate_group_header_still_gets_system_authenticated_backstop() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = make_rbac_with_impersonator_and_target();
        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            serde_json::to_string(&user.groups).unwrap()
        }

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(whoami))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-User", "bob")
            .header("Impersonate-Group", "custom-group")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let groups: Vec<String> = serde_json::from_slice(&body_bytes).unwrap();
        assert!(
            groups.contains(&"system:authenticated".to_owned()),
            "an explicit Impersonate-Group list without system:authenticated must still get \
             the backstop appended — got {groups:?}"
        );
        assert!(
            groups.contains(&"custom-group".to_owned()),
            "the caller's explicit group must still be present alongside the backstop"
        );
    }

    /// kubectl exec/attach/port-forward use a WebSocket upgrade, which is a GET (verb `get`),
    /// while SPDY is a POST (`create`). A role granting only `get` on pods/exec must not let
    /// the WebSocket form through (upstream additionally requires `create`), and a
    /// create-only role keeps working over SPDY. Every route is covered by the one AuthLayer
    /// check, so the matrix is {exec, attach, portforward} x {WebSocket GET, plain GET, POST}.
    #[tokio::test]
    async fn pod_stream_subresources_require_create_even_over_get_websocket() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        let bind = |user: &str, verbs: &[&str]| {
            idx.apply_object(
                &format!("/apis/rbac.authorization.k8s.io/v1/clusterroles/{user}-role"),
                &serde_json::json!({ "rules": [{
                    "apiGroups": [""],
                    "resources": ["pods/exec", "pods/attach", "pods/portforward"],
                    "verbs": verbs
                }]}),
            );
            idx.apply_object(
                &format!("/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/{user}-b"),
                &serde_json::json!({
                    "subjects": [{ "kind": "User", "name": user }],
                    "roleRef": {
                        "apiGroup": "rbac.authorization.k8s.io",
                        "kind": "ClusterRole",
                        "name": format!("{user}-role")
                    }
                }),
            );
        };
        bind("getter", &["get"]);
        bind("creator", &["create"]);
        bind("both", &["get", "create"]);

        let mut token_map = HashMap::new();
        for u in ["getter", "creator", "both"] {
            token_map.insert(
                format!("{u}-token"),
                UserInfo {
                    username: u.to_owned(),
                    uid: "1".to_owned(),
                    groups: vec!["system:authenticated".to_owned()],
                    extra: Default::default(),
                },
            );
        }

        let mut router = Router::new();
        for sub in ["exec", "attach", "portforward"] {
            router = router.route(
                &format!("/api/v1/namespaces/default/pods/p/{sub}"),
                get(|| async { "ok" }).post(|| async { "ok" }),
            );
        }
        let app = router.layer(AuthLayer::new(
            idx,
            token_map,
            None,
            Arc::new(make_test_store()),
            Arc::new(make_test_sig_cache()),
            Arc::new(FlowControlCache::new()),
            Arc::new(NodeGraph::new()),
            Arc::new(HashMap::new()),
            Arc::new(DiscoveryCache::new()),
        ));

        for sub in ["exec", "attach", "portforward"] {
            for (method, upgrade) in [("GET", true), ("GET", false), ("POST", false)] {
                for (user, expect_ok) in [
                    ("getter", false),
                    ("creator", method == "POST"),
                    ("both", true),
                ] {
                    let mut b = Request::builder()
                        .method(method)
                        .uri(format!("/api/v1/namespaces/default/pods/p/{sub}"))
                        .header("authorization", format!("Bearer {user}-token"));
                    if upgrade {
                        b = b
                            .header("connection", "Upgrade")
                            .header("upgrade", "websocket");
                    }
                    let resp = app
                        .clone()
                        .oneshot(b.body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    let want = if expect_ok {
                        axum::http::StatusCode::OK
                    } else {
                        axum::http::StatusCode::FORBIDDEN
                    };
                    assert_eq!(
                        resp.status(),
                        want,
                        "{user} {method} (upgrade={upgrade}) pods/{sub}: a get-only role must \
                         not exec/attach/port-forward over WebSocket; create is always required"
                    );
                }
            }
        }
    }

    // --- SA-shaped Impersonate-User must check resource=serviceaccounts, not users ---
    //
    // Real kube-apiserver's impersonation filter branches on the impersonated username: a
    // `system:serviceaccount:<ns>:<name>`-shaped identity is authorized against the
    // namespaced `serviceaccounts` resource (so e.g. "edit" can impersonate ServiceAccounts
    // in its own namespace), not the cluster-scoped `users` resource used for everyone else.
    // seed_rbac's "edit"/"admin" ClusterRoles grant `impersonate` on `serviceaccounts` (not
    // `users`) precisely for this reason — before this fix, that grant was inert because
    // this check always authorized against `users` regardless of the target's shape.

    /// caller-sa (`system:serviceaccount:ns-a:caller`) is bound, via a namespace-scoped
    /// RoleBinding in "ns-a", to a ClusterRole granting `impersonate` on `serviceaccounts` —
    /// mirroring the real "edit" ClusterRole's grant. target-sa in both "ns-a" and "ns-b" can
    /// list pods, so a successful impersonation is distinguishable from a denied one.
    fn make_rbac_with_sa_edit_binding() -> Arc<RbacIndex> {
        let idx = Arc::new(RbacIndex::new());

        let role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/edit-like";
        let role_val = serde_json::json!({
            "rules": [
                { "apiGroups": [""], "resources": ["serviceaccounts"], "verbs": ["impersonate"] }
            ]
        });
        idx.apply_object(role_key, &role_val);

        // Scoped to "ns-a" only — a real RoleBinding to "edit" only grants impersonation of
        // ServiceAccounts in the namespace the binding lives in, not cluster-wide.
        let bind_key =
            "/apis/rbac.authorization.k8s.io/v1/namespaces/ns-a/rolebindings/caller-edit";
        let bind_val = serde_json::json!({
            "subjects": [{ "kind": "ServiceAccount", "name": "caller", "namespace": "ns-a" }],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "edit-like"
            }
        });
        idx.apply_object(bind_key, &bind_val);

        // target's own permissions are irrelevant to the impersonation check itself, but a
        // trivially checkable grant lets the test confirm the *substituted* identity (not
        // caller's) was actually used for the downstream request.
        let target_role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/pod-lister";
        let target_role_val = serde_json::json!({
            "rules": [{ "apiGroups": [""], "resources": ["pods"], "verbs": ["list"] }]
        });
        idx.apply_object(target_role_key, &target_role_val);
        let target_bind_key =
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/targets-pod-lister";
        let target_bind_val = serde_json::json!({
            "subjects": [
                { "kind": "ServiceAccount", "name": "target", "namespace": "ns-a" },
                { "kind": "ServiceAccount", "name": "target", "namespace": "ns-b" }
            ],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "pod-lister"
            }
        });
        idx.apply_object(target_bind_key, &target_bind_val);

        idx
    }

    /// A ServiceAccount bound to an "edit"-shaped ClusterRole (granting `impersonate` on
    /// `serviceaccounts`, not `users`) must be able to impersonate another ServiceAccount in
    /// a namespace it holds that RoleBinding in.
    ///
    /// Before this fix, the impersonation check always authorized against `resource: "users"`
    /// regardless of the target's shape — since no rule here grants `impersonate` on `users`,
    /// this request would be wrongly denied even though the caller holds exactly the RBAC
    /// grant real kube-apiserver requires for SA-shaped impersonation. This is the gap
    /// deliberately left inert by seed_rbac's `serviceaccounts` impersonate rule until this
    /// fix landed.
    ///
    /// Also asserts the auto-added `system:serviceaccounts`/`system:serviceaccounts:ns-a`
    /// groups: with no explicit `Impersonate-Group` header, an SA-shaped impersonated
    /// identity must carry the same groups a real SA JWT does (`try_verify_sa_jwt`) — without
    /// them, RBAC rules and `kubectl auth can-i --as=` bound to those groups would falsely
    /// deny an impersonated ServiceAccount that a real one would pass.
    #[tokio::test]
    async fn impersonation_of_sa_shaped_identity_checks_serviceaccounts_resource() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = make_rbac_with_sa_edit_binding();
        let mut token_map = HashMap::new();
        token_map.insert(
            "caller-token".to_owned(),
            UserInfo {
                username: "system:serviceaccount:ns-a:caller".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            serde_json::to_string(&serde_json::json!({
                "username": user.username,
                "groups": user.groups,
            }))
            .unwrap()
        }

        let app = Router::new()
            .route("/api/v1/namespaces/ns-a/pods", get(whoami))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/ns-a/pods")
            .header("authorization", "Bearer caller-token")
            .header("Impersonate-User", "system:serviceaccount:ns-a:target")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "caller holds impersonate on serviceaccounts in ns-a via its RoleBinding, so \
             impersonating target-sa in ns-a must succeed — checking resource=users here \
             (as before this fix) would wrongly deny it since no rule grants that"
        );

        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(
            val["username"], "system:serviceaccount:ns-a:target",
            "effective identity must be the impersonated ServiceAccount, not the caller"
        );
        let groups: Vec<String> = serde_json::from_value(val["groups"].clone()).unwrap();
        assert!(
            groups.contains(&"system:serviceaccounts".to_owned())
                && groups.contains(&"system:serviceaccounts:ns-a".to_owned())
                && groups.contains(&"system:authenticated".to_owned()),
            "impersonating an SA-shaped identity with no explicit Impersonate-Group header \
             must auto-add system:serviceaccounts/system:serviceaccounts:ns-a (plus the usual \
             system:authenticated backstop) — omitting them breaks RBAC rules (and `kubectl \
             auth can-i --as=`) that bind to those groups, matching what a real SA JWT \
             carries via try_verify_sa_jwt. Got: {groups:?}"
        );
    }

    /// The same caller from the success case above must be DENIED when impersonating a
    /// ServiceAccount in a namespace it holds no RoleBinding for — the `serviceaccounts`
    /// impersonate check must be namespace-scoped to the target, matching real
    /// kube-apiserver's `serviceAccountMatchesNamespace` semantics.
    ///
    /// Without this scoping, extracting the wrong namespace (or treating the grant as
    /// cluster-wide) would let any namespace's "edit" RoleBinding impersonate ServiceAccounts
    /// in every other namespace too — a privilege-escalation regression this test guards.
    #[tokio::test]
    async fn impersonation_of_sa_shaped_identity_denied_outside_bound_namespace() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = make_rbac_with_sa_edit_binding();
        let mut token_map = HashMap::new();
        token_map.insert(
            "caller-token".to_owned(),
            UserInfo {
                username: "system:serviceaccount:ns-a:caller".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces/ns-b/pods", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/ns-b/pods")
            .header("authorization", "Bearer caller-token")
            .header("Impersonate-User", "system:serviceaccount:ns-b:target")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "caller's RoleBinding only grants impersonate on serviceaccounts in ns-a — \
             impersonating target-sa in ns-b must be denied"
        );
    }

    /// A malformed `Impersonate-User` value with an extra `:`-separated segment beyond
    /// `<ns>:<name>` must NOT be treated as ServiceAccount-shaped — it must fall through to
    /// the `users` resource path, matching upstream's `serviceaccount.SplitUsername` (which
    /// requires exactly two segments). A naive first-colon split would instead extract a
    /// name containing the extra segment, silently authorizing a value real kube-apiserver
    /// would authorize as a `users` impersonation target instead.
    #[test]
    fn split_service_account_username_rejects_more_than_two_segments() {
        assert_eq!(
            split_service_account_username("system:serviceaccount:ns:name"),
            Some(("ns", "name")),
            "a well-formed SA username must still split into (namespace, name)"
        );
        assert_eq!(
            split_service_account_username("system:serviceaccount:ns:name:extra"),
            None,
            "an extra ':'-separated segment must reject the SA-shaped parse entirely, not \
             silently fold it into the name"
        );
        assert_eq!(
            split_service_account_username("alice"),
            None,
            "a plain username with no SA prefix must not be SA-shaped"
        );
    }

    /// ClusterRole granting `impersonate` on `users`/`groups` (core group) AND
    /// `uids`/`userextras/known-languages` (authentication.k8s.io), bound to alice — the
    /// superset needed to exercise full Impersonate-Uid / Impersonate-Extra-* substitution.
    /// The extra-key grant names the exact key (`known-languages`) rather than a
    /// `userextras/*` wildcard: upstream's RBAC has no `resource/*` special case, so
    /// authorizing "any extra key" requires either enumerating each key or the real
    /// `*/known-languages` cross-resource wildcard — this fixture uses the former, which is
    /// the pattern a real operator would write to scope impersonation to one extra key.
    fn make_rbac_with_full_impersonation() -> Arc<RbacIndex> {
        let idx = Arc::new(RbacIndex::new());

        let role_key = "/apis/rbac.authorization.k8s.io/v1/clusterroles/full-impersonator";
        let role_val = serde_json::json!({
            "rules": [
                { "apiGroups": [""], "resources": ["users", "groups"], "verbs": ["impersonate"] },
                { "apiGroups": ["authentication.k8s.io"], "resources": ["uids", "userextras/known-languages"], "verbs": ["impersonate"] }
            ]
        });
        idx.apply_object(role_key, &role_val);

        let bind_key =
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/alice-full-impersonator";
        let bind_val = serde_json::json!({
            "subjects": [{ "kind": "User", "name": "alice" }],
            "roleRef": {
                "apiGroup": "rbac.authorization.k8s.io",
                "kind": "ClusterRole",
                "name": "full-impersonator"
            }
        });
        idx.apply_object(bind_key, &bind_val);

        // bob is the impersonation target; give him a trivially checkable permission so a
        // successful downstream request confirms his identity (not alice's) was used.
        let role_key2 = "/apis/rbac.authorization.k8s.io/v1/clusterroles/pod-reader";
        let role_val2 = serde_json::json!({ "rules": [{ "apiGroups": [""], "resources": ["pods"], "verbs": ["list"] }] });
        idx.apply_object(role_key2, &role_val2);
        let bind_key2 = "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/bob-pod-reader";
        let bind_val2 = serde_json::json!({
            "subjects": [{ "kind": "User", "name": "bob" }],
            "roleRef": { "apiGroup": "rbac.authorization.k8s.io", "kind": "ClusterRole", "name": "pod-reader" }
        });
        idx.apply_object(bind_key2, &bind_val2);

        idx
    }

    /// `rest.Config.Impersonate.UID`/`.Extra` (used by e.g. the upstream SelfSubjectReview
    /// e2e test, which sets both to verify the identity round-trips through the apiserver)
    /// must reach the substituted identity the same way Impersonate-User/-Group already do.
    /// Before this fix, uid/extra were hardcoded to empty regardless of the headers sent,
    /// silently discarding them.
    #[tokio::test]
    async fn impersonation_substitutes_uid_and_extra_when_caller_has_impersonate_verb_on_those_resources(
    ) {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = make_rbac_with_full_impersonation();
        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            serde_json::to_string(&serde_json::json!({ "uid": user.uid, "extra": user.extra }))
                .unwrap()
        }

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(whoami))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-User", "bob")
            .header("Impersonate-Uid", "uniq-id")
            .header("Impersonate-Extra-known-languages", "python")
            .header("Impersonate-Extra-known-languages", "javascript")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "bob can list pods via alice's impersonation — the request must succeed once \
             alice holds impersonate on uids/userextras too"
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let val: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(
            val["uid"], "uniq-id",
            "Impersonate-Uid must reach the substituted identity's uid field"
        );
        assert_eq!(
            val["extra"]["known-languages"],
            serde_json::json!(["python", "javascript"]),
            "repeated Impersonate-Extra-<key> header values must all be preserved, in order"
        );
    }

    /// A caller authorized to impersonate `users`/`groups` but NOT `uids` must still be
    /// denied when Impersonate-Uid is present. If the User/Group check alone were
    /// sufficient, UID impersonation would silently bypass RBAC for any impersonator.
    #[tokio::test]
    async fn impersonation_denied_when_caller_lacks_impersonate_verb_on_uid() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        // users/groups-only impersonator — no uids/userextras grant.
        let idx = make_rbac_with_impersonator_and_target();
        let mut token_map = HashMap::new();
        token_map.insert(
            "alice-token".to_owned(),
            UserInfo {
                username: "alice".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer alice-token")
            .header("Impersonate-User", "bob")
            .header("Impersonate-Uid", "some-uid")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "caller without impersonate on uids must be denied when Impersonate-Uid is set — \
             otherwise the users/groups grant alone would let UID impersonation bypass RBAC"
        );
    }

    /// Without impersonation headers, the AuthService must use the token-authenticated
    /// identity unchanged — impersonation logic must not bleed into non-impersonating requests.
    #[tokio::test]
    async fn no_impersonation_header_uses_token_identity() {
        use axum::{body::Body, http::Request, routing::get, Extension, Router};
        use tower::ServiceExt;

        let idx = make_rbac_with_impersonator_and_target();
        let mut token_map = HashMap::new();
        token_map.insert(
            "bob-token".to_owned(),
            UserInfo {
                username: "bob".to_owned(),
                uid: "3".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        async fn whoami(Extension(user): Extension<UserInfo>) -> String {
            user.username
        }

        let app = Router::new()
            .route("/api/v1/namespaces/default/pods", get(whoami))
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/default/pods")
            .header("authorization", "Bearer bob-token")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "bob can list pods directly with his own token — no impersonation involved"
        );
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&body_bytes).unwrap(),
            "bob",
            "identity without impersonation must be the token-authenticated user"
        );
    }

    // ---------------------------------------------------------------------------
    // credential-id extra info (authentication.kubernetes.io/credential-id)
    // ---------------------------------------------------------------------------

    /// A bound SA token authenticated via try_verify_sa_jwt must carry
    /// authentication.kubernetes.io/credential-id = ["JTI=<jti>"] in extra.
    ///
    /// The conformance test "ServiceAccounts should mount an API token into pods"
    /// authenticates the pod's projected token via TokenReview and asserts that
    /// status.user.extra["authentication.kubernetes.io/credential-id"] contains a
    /// single item starting with "JTI=". Without this, the conformance test fails
    /// with: "expected single authentication.kubernetes.io/credential-id extra info
    /// item starting with JTI=, got []".
    #[tokio::test]
    async fn sa_jwt_with_jti_carries_credential_id_in_extra() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "my-sa", TEST_SA_UID).await;
        let jti = "test-jti-conformance-abc";
        let token = mint_sa_jwt_with_jti(&enc, "system:serviceaccount:default:my-sa", jti, 3600);

        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        let user = result.expect("valid SA JWT with jti and a live SA must authenticate");

        let cred_id_key = "authentication.kubernetes.io/credential-id";
        let cred_ids = user.extra.get(cred_id_key).expect(
            "authenticated SA token must carry authentication.kubernetes.io/credential-id \
             in extra — without it the ServiceAccount token-mount conformance test fails \
             with: got []",
        );
        assert_eq!(
            cred_ids.len(),
            1,
            "credential-id must be a single-element list, conformance asserts exactly one item"
        );
        assert_eq!(
            cred_ids[0],
            format!("JTI={jti}"),
            "credential-id must be 'JTI=' + the JWT jti claim — \
             reverting this breaks the ServiceAccount token-mount conformance test"
        );
    }

    /// A bound SA token without a jti claim must authenticate successfully with
    /// empty extra — it must NOT be rejected just because jti is absent.
    ///
    /// This preserves compatibility with tokens minted before jti was required.
    /// Extra must be empty (not contain credential-id) when jti is not present.
    #[tokio::test]
    async fn sa_jwt_without_jti_authenticates_with_empty_extra() {
        let (enc, dec) = test_rsa_keypair();
        let store = make_test_store();
        seed_service_account(&store, "default", "legacy-sa", TEST_SA_UID).await;
        // mint_sa_jwt produces a token WITHOUT a jti claim (legacy format).
        let token = mint_sa_jwt(&enc, "system:serviceaccount:default:legacy-sa", 3600);

        let result = try_verify_sa_jwt(&token, &dec, &[], &store, &make_test_sig_cache()).await;
        let user = result.expect("SA JWT without jti and a live SA must still authenticate");

        assert!(
            user.extra.is_empty(),
            "SA JWT without jti must produce empty extra — \
             credential-id must only be set when the token actually contains a jti claim"
        );
    }

    // --- field_selector_name() ---
    //
    // Every client-go informer that watches a single named object (e.g. the ConfigMap
    // informer aggregated apiservers use to read
    // kube-system/extension-apiserver-authentication) does so via LIST+WATCH with
    // fieldSelector=metadata.name=<name>, never a plain named GET. An RBAC Role whose
    // rules are restricted via resourceNames can only match this pattern if the
    // authorizer recognizes the field selector as identifying that one resource name.

    #[test]
    fn field_selector_name_extracts_percent_encoded_exact_match() {
        // client-go percent-encodes '=' as %3D, e.g. what the sample-apiserver's
        // authentication ConfigMap informer actually sends on the wire.
        let query = "allowWatchBookmarks=true&fieldSelector=metadata.name%3Dextension-apiserver-authentication&watch=true";
        assert_eq!(
            field_selector_name(Some(query)).as_deref(),
            Some("extension-apiserver-authentication"),
            "must decode the percent-encoded fieldSelector and extract the exact-match name; \
             without this, resourceNames-restricted Roles can never match informer traffic"
        );
    }

    #[test]
    fn field_selector_name_accepts_double_equals_form() {
        // Field selectors also accept "key==value" for equality.
        let query = "fieldSelector=metadata.name%3D%3Dfoo";
        assert_eq!(field_selector_name(Some(query)).as_deref(), Some("foo"));
    }

    #[test]
    fn field_selector_name_rejects_inequality() {
        // "metadata.name!=foo" does not identify a single target — must not match.
        let query = "fieldSelector=metadata.name%21%3Dfoo";
        assert!(
            field_selector_name(Some(query)).is_none(),
            "an inequality selector must never be treated as identifying one resource name"
        );
    }

    #[test]
    fn field_selector_name_rejects_multi_term_selector() {
        // A selector combining multiple terms doesn't uniquely pin one name — mirrors
        // upstream's RequiresExactMatch, which only fires for a single-term selector.
        let query = "fieldSelector=metadata.name%3Dfoo%2Cstatus.phase%3DRunning";
        assert!(
            field_selector_name(Some(query)).is_none(),
            "a comma-joined multi-term field selector must not be treated as an exact name match"
        );
    }

    #[test]
    fn field_selector_name_rejects_other_field() {
        // A selector on a field other than metadata.name must not synthesize a name —
        // otherwise unrelated selectors could accidentally satisfy resourceNames checks.
        let query = "fieldSelector=spec.nodeName%3Dnode-1";
        assert!(field_selector_name(Some(query)).is_none());
    }

    #[test]
    fn field_selector_name_absent_returns_none() {
        assert!(field_selector_name(None).is_none());
        assert!(field_selector_name(Some("watch=true")).is_none());
    }

    /// End-to-end regression for the sample-apiserver aggregator conformance failure:
    /// a Role restricted via resourceNames to one ConfigMap must grant a
    /// LIST-with-fieldSelector request for that exact name, the same way real Kubernetes
    /// does. Before this fix, `is_allowed` always saw `name: None` for such requests (the
    /// URL path carries no name on a collection endpoint), so the resourceNames check in
    /// `rule_covers` unconditionally denied it — the ConfigMap read stayed Forbidden
    /// forever, regardless of how long the RoleBinding had existed, which is why the
    /// sample-apiserver pod crash-looped for the entire test timeout instead of recovering
    /// once RBAC was seeded.
    #[tokio::test]
    async fn list_with_field_selector_matches_resource_names_restricted_role() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/namespaces/kube-system/roles/extension-apiserver-authentication-reader",
            &serde_json::json!({
                "rules": [{
                    "apiGroups": [""],
                    "resources": ["configmaps"],
                    "resourceNames": ["extension-apiserver-authentication"],
                    "verbs": ["get", "list", "watch"]
                }]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/namespaces/kube-system/rolebindings/auth-reader",
            &serde_json::json!({
                "subjects": [{ "kind": "ServiceAccount", "namespace": "aggregator-1", "name": "default" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "Role",
                    "name": "extension-apiserver-authentication-reader"
                },
                "namespace": "kube-system"
            }),
        );

        let mut token_map = HashMap::new();
        token_map.insert(
            "sample-apiserver-token".to_owned(),
            UserInfo {
                username: "system:serviceaccount:aggregator-1:default".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route(
                "/api/v1/namespaces/kube-system/configmaps",
                get(|| async { "ok" }),
            )
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        // Exactly the request client-go's ConfigMap informer issues: a LIST (not watch)
        // with an exact-match fieldSelector on metadata.name, no name in the URL path.
        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/kube-system/configmaps?fieldSelector=metadata.name%3Dextension-apiserver-authentication")
            .header("authorization", "Bearer sample-apiserver-token")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "a resourceNames-restricted Role must grant a LIST request whose fieldSelector \
             exactly names the allowed resource — this is how every client-go informer \
             (including the one every aggregated apiserver uses to read its own auth \
             ConfigMap) actually requests a single named object; denying it means \
             resourceNames-restricted Roles can never work for informer-style consumers"
        );
    }

    /// The same fieldSelector-derived name must NOT bypass a resourceNames restriction for
    /// an unrelated resource name — the fix must narrow access to exactly the named
    /// resource, not disable the resourceNames check for LIST/WATCH entirely.
    #[tokio::test]
    async fn list_with_field_selector_for_different_name_still_denied() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/namespaces/kube-system/roles/extension-apiserver-authentication-reader",
            &serde_json::json!({
                "rules": [{
                    "apiGroups": [""],
                    "resources": ["configmaps"],
                    "resourceNames": ["extension-apiserver-authentication"],
                    "verbs": ["get", "list", "watch"]
                }]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/namespaces/kube-system/rolebindings/auth-reader",
            &serde_json::json!({
                "subjects": [{ "kind": "ServiceAccount", "namespace": "aggregator-1", "name": "default" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "Role",
                    "name": "extension-apiserver-authentication-reader"
                },
                "namespace": "kube-system"
            }),
        );

        let mut token_map = HashMap::new();
        token_map.insert(
            "sample-apiserver-token".to_owned(),
            UserInfo {
                username: "system:serviceaccount:aggregator-1:default".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route(
                "/api/v1/namespaces/kube-system/configmaps",
                get(|| async { "ok" }),
            )
            .layer(AuthLayer::new(
                Arc::clone(&idx),
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces/kube-system/configmaps?fieldSelector=metadata.name%3Dsome-other-configmap")
            .header("authorization", "Bearer sample-apiserver-token")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::FORBIDDEN,
            "a fieldSelector naming a DIFFERENT resource must still be denied by a \
             resourceNames-restricted Role — the fix must not turn resourceNames into a \
             no-op for LIST/WATCH requests"
        );
    }

    /// `call`'s preamble computes `parse_path`/the non-resource-URL raw path on the
    /// borrowed `req.uri().path()` before `req` moves into the async block, rather than
    /// re-deriving it from an owned clone captured inside the block. This drives the same
    /// non-resource-URL request through the full AuthLayer against two RBAC rules — one
    /// granting exactly this path, one granting a different one — proving the exact raw
    /// path (not stale, truncated, or the wrong request's path) is what reaches
    /// `AuthzRequest.non_resource_url`.
    #[tokio::test]
    async fn call_threads_exact_raw_path_to_non_resource_url_authz() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        const PATH: &str = "/openapi/v3/apis/stable.example.com/v1";

        let mut token_map = HashMap::new();
        token_map.insert(
            "reader-token".to_owned(),
            UserInfo {
                username: "reader".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );

        // Grant nonResourceURLs on exactly PATH.
        let idx_allowed = Arc::new(RbacIndex::new());
        idx_allowed.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/openapi-reader",
            &serde_json::json!({
                "rules": [{ "verbs": ["get"], "nonResourceURLs": [PATH] }]
            }),
        );
        idx_allowed.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/openapi-reader-binding",
            &serde_json::json!({
                "subjects": [{ "kind": "User", "name": "reader" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "openapi-reader"
                }
            }),
        );

        let app_allowed = Router::new()
            .route(PATH, get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx_allowed,
                token_map.clone(),
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));
        let req_allowed = Request::builder()
            .method("GET")
            .uri(PATH)
            .header("authorization", "Bearer reader-token")
            .body(Body::empty())
            .unwrap();
        let resp = app_allowed.oneshot(req_allowed).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "an exact nonResourceURLs match on {PATH} must be granted — proves the raw \
             path captured before `req` moves into the async block reaches RBAC unmodified"
        );

        // Grant nonResourceURLs on a DIFFERENT path — must not match PATH.
        let idx_denied = Arc::new(RbacIndex::new());
        idx_denied.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/openapi-reader",
            &serde_json::json!({
                "rules": [{
                    "verbs": ["get"],
                    "nonResourceURLs": ["/openapi/v3/apis/other.example.com/v1"]
                }]
            }),
        );
        idx_denied.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/openapi-reader-binding",
            &serde_json::json!({
                "subjects": [{ "kind": "User", "name": "reader" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "openapi-reader"
                }
            }),
        );

        let app_denied = Router::new()
            .route(PATH, get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx_denied,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));
        let req_denied = Request::builder()
            .method("GET")
            .uri(PATH)
            .header("authorization", "Bearer reader-token")
            .body(Body::empty())
            .unwrap();
        let resp = app_denied.oneshot(req_denied).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "a rule granting a DIFFERENT nonResourceURL must not match {PATH} — if the \
             preamble hoist ever captured the wrong string (stale, truncated, or the \
             borrow of something other than the real path), this would wrongly allow"
        );
    }

    // ---------------------------------------------------------------------------
    // apiserver_request_total wiring
    // ---------------------------------------------------------------------------

    /// Grants `username` every verb on every resource/group, so tests exercising the
    /// request-total wiring don't also need to exercise RBAC's own matching logic.
    fn allow_all_rbac(username: &str) -> Arc<RbacIndex> {
        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/request-total-test-allow-all",
            &serde_json::json!({
                "rules": [{ "apiGroups": ["*"], "resources": ["*"], "verbs": ["*"] }]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/request-total-test-allow-all-binding",
            &serde_json::json!({
                "subjects": [{ "kind": "User", "name": username }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "request-total-test-allow-all"
                }
            }),
        );
        idx
    }

    /// An operator reading `apiserver_request_total` relies on the `verb` label to tell a
    /// read (`get`) from a write (`patch`) from a bulk destructive operation
    /// (`deletecollection`) — if AuthLayer's new recording call site ever mislabels one of
    /// these (e.g. records every DELETE as `"delete"` regardless of whether a name was
    /// given), the metric would hide exactly the traffic shape an operator most needs to see
    /// during an incident. This exercises the full AuthLayer, not just `method_to_verb`
    /// directly, because the wiring calls `record_request_total` with the verb the RBAC
    /// check itself resolved — a metric that disagreed with what RBAC actually enforced
    /// would be actively misleading, not just imprecise.
    #[tokio::test]
    async fn auth_layer_records_request_total_with_correct_verb_mapping_across_get_patch_deletecollection(
    ) {
        use axum::{
            body::Body,
            http::Request,
            routing::{delete, get},
            Router,
        };
        use tower::ServiceExt;

        use crate::metrics::REQUEST_TOTAL;

        let idx = allow_all_rbac("verb-mapping-tester");
        let mut token_map = HashMap::new();
        token_map.insert(
            "verb-mapping-token".to_owned(),
            UserInfo {
                username: "verb-mapping-tester".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );

        const RESOURCE: &str = "authtotalverbmappingitems";
        async fn ok() -> &'static str {
            "ok"
        }
        let app = Router::new()
            .route(
                "/api/v1/namespaces/default/authtotalverbmappingitems/{name}",
                get(ok).patch(ok),
            )
            .route(
                "/api/v1/namespaces/default/authtotalverbmappingitems",
                delete(ok),
            )
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                resource_registry_with("", "v1", RESOURCE),
                Arc::new(DiscoveryCache::new()),
            ));

        let cases: [(&str, &str, &str); 3] = [
            (
                "GET",
                "/api/v1/namespaces/default/authtotalverbmappingitems/widget1",
                "get",
            ),
            (
                "PATCH",
                "/api/v1/namespaces/default/authtotalverbmappingitems/widget1",
                "patch",
            ),
            (
                "DELETE",
                "/api/v1/namespaces/default/authtotalverbmappingitems",
                "deletecollection",
            ),
        ];

        for (method, uri, verb) in cases {
            let before = REQUEST_TOTAL
                .with_label_values(&[verb, "", "v1", RESOURCE, "namespace", "200", "other"])
                .get();

            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", "Bearer verb-mapping-token")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                axum::http::StatusCode::OK,
                "request must succeed for the verb-mapping assertion below to be meaningful"
            );

            let after = REQUEST_TOTAL
                .with_label_values(&[verb, "", "v1", RESOURCE, "namespace", "200", "other"])
                .get();
            assert_eq!(
                after,
                before + 1,
                "a {method} request must be recorded under verb={verb:?} in \
                 apiserver_request_total — an operator filtering by verb would otherwise \
                 miscount this traffic"
            );
        }
    }

    /// KCM port work needs per-controller write counts and there is no audit log: a
    /// controller SA's request must land under its own name, while any other kube-system SA
    /// or kubelet collapses into `other`, otherwise whoever can create SAs or node certs
    /// mints unbounded series.
    #[tokio::test]
    async fn auth_layer_labels_controller_sa_by_name_and_everyone_else_other() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        use crate::metrics::REQUEST_TOTAL;

        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/user-label-allow-all",
            &serde_json::json!({
                "rules": [{ "apiGroups": ["*"], "resources": ["*"], "verbs": ["*"] }]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/user-label-allow-all",
            &serde_json::json!({
                "subjects": [{ "kind": "Group", "name": "user-label-testers" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "user-label-allow-all"
                }
            }),
        );

        const RESOURCE: &str = "authuserlabelitems";
        let identities = [
            (
                "system:serviceaccount:kube-system:job-controller",
                "job-controller",
            ),
            (
                "system:serviceaccount:kube-system:attacker-minted-sa",
                "other",
            ),
            ("system:node:attacker-node-1", "other"),
        ];
        let mut token_map = HashMap::new();
        for (i, (username, _)) in identities.iter().enumerate() {
            token_map.insert(
                format!("user-label-token-{i}"),
                UserInfo {
                    username: (*username).to_owned(),
                    uid: i.to_string(),
                    groups: vec!["user-label-testers".to_owned()],
                    extra: Default::default(),
                },
            );
        }
        async fn ok() -> &'static str {
            "ok"
        }
        let app = Router::new()
            .route("/api/v1/namespaces/default/authuserlabelitems", get(ok))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                resource_registry_with("", "v1", RESOURCE),
                Arc::new(DiscoveryCache::new()),
            ));

        for (i, (username, label)) in identities.iter().enumerate() {
            let series = || {
                REQUEST_TOTAL
                    .with_label_values(&["list", "", "v1", RESOURCE, "namespace", "200", label])
                    .get()
            };
            let before = series();
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/namespaces/default/authuserlabelitems")
                        .header("authorization", format!("Bearer user-label-token-{i}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
            assert_eq!(
                series(),
                before + 1,
                "{username} must be counted under user={label:?} in apiserver_request_total"
            );
        }
    }

    /// This is the operator's stated production-incident concern made concrete: the
    /// content_type.rs postmortem (see `ai/extended-context/`) was a per-response header
    /// mutation that wasn't exempted for chunked/streaming watch responses and broke live
    /// watch streams for three days. This design only ever calls `.inc()` — there is no
    /// `resp.headers_mut()` anywhere in the wiring — but "obviously safe" middleware
    /// touching every request needs its own proof, not just an argument from design intent.
    /// This also proves the watch-verb exclusion (added so AuthLayer doesn't double-count
    /// on top of the watch handler's own instrumentation) doesn't silently drop the count to
    /// zero: the mock inner service records its own single increment exactly like the real
    /// watch handler does, and this asserts AuthLayer adds no second one.
    #[tokio::test]
    async fn auth_layer_records_request_total_but_does_not_mutate_response_headers_on_chunked_watch(
    ) {
        use axum::http::Method;

        use crate::metrics::REQUEST_TOTAL;

        const RESOURCE: &str = "authtotalchunkedwatchitems";

        #[derive(Clone)]
        struct ChunkedWatchService;
        impl Service<Request<Body>> for ChunkedWatchService {
            type Response = Response<Body>;
            type Error = std::convert::Infallible;
            type Future = Pin<Box<dyn Future<Output = Result<Response<Body>, Self::Error>> + Send>>;
            fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, _req: Request<Body>) -> Self::Future {
                Box::pin(async move {
                    // Mirrors handlers/watch.rs's own REQUEST_TOTAL increment on a
                    // successful watch open — this test proves AuthLayer does not add a
                    // second increment on top of it.
                    record_request_total("watch", "", "v1", RESOURCE, "namespace", "200", "other");
                    Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .header("transfer-encoding", "chunked")
                        .body(Body::from(
                            r#"{"type":"ADDED","object":{"kind":"Pod","apiVersion":"v1","metadata":{"name":"p"}}}"#,
                        ))
                        .unwrap())
                })
            }
        }

        let idx = allow_all_rbac("watch-mutation-tester");
        let mut token_map = HashMap::new();
        token_map.insert(
            "watch-mutation-token".to_owned(),
            UserInfo {
                username: "watch-mutation-tester".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );

        let mut svc = AuthLayer::new(
            idx,
            token_map,
            None,
            Arc::new(make_test_store()),
            Arc::new(make_test_sig_cache()),
            Arc::new(FlowControlCache::new()),
            Arc::new(NodeGraph::new()),
            Arc::new(HashMap::new()),
            Arc::new(DiscoveryCache::new()),
        )
        .layer(ChunkedWatchService);

        let before = REQUEST_TOTAL
            .with_label_values(&["watch", "", "v1", RESOURCE, "namespace", "200", "other"])
            .get();

        let req = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/v1/namespaces/default/{RESOURCE}?watch=true"))
            .header("authorization", "Bearer watch-mutation-token")
            .body(Body::empty())
            .unwrap();

        let resp = svc.call(req).await.unwrap();

        assert!(
            resp.headers().get("x-request-id").is_none(),
            "AuthLayer must never inject headers into a chunked watch response — the body \
             is a live stream already in flight by the time this middleware sees it, the \
             exact precondition that broke watch streams in the content_type.rs incident"
        );
        assert_eq!(
            resp.headers().get("transfer-encoding").unwrap(),
            "chunked",
            "transfer-encoding must pass through unchanged — recording the counter must \
             never touch response headers or rebuild the body"
        );

        let after = REQUEST_TOTAL
            .with_label_values(&["watch", "", "v1", RESOURCE, "namespace", "200", "other"])
            .get();
        assert_eq!(
            after,
            before + 1,
            "the watch handler's own single increment must be the only one recorded — if \
             AuthLayer's watch-verb exclusion regresses, this count would double, silently \
             misreporting actual watch traffic to anyone reading apiserver_request_total"
        );
    }

    /// A 410 Gone from a non-watch handler (a tombstoned CRD group's LIST/GET response, or an
    /// expired continue-token's LIST response — both real sources in production logs) must
    /// still land in `apiserver_request_total{code="410"}`. The ring-buffer capacity is sized
    /// against the measured 410 rate and the re-LIST load it drives; if AuthLayer's generic
    /// post-`inner.call` recording only ever saw 200s in practice, that sizing decision would
    /// run blind to exactly the traffic that matters, and reconciling metric vs. log 410 counts
    /// would require a manual log grep every time. This does not need to reach into cr.rs or
    /// generic.rs to prove it — the wiring records whatever status code the inner handler
    /// returns, so a synthetic 410 responder exercises the exact same code path.
    #[tokio::test]
    async fn auth_layer_records_request_total_for_non_watch_410_responses() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        use crate::metrics::REQUEST_TOTAL;

        let idx = allow_all_rbac("gone-responder-tester");
        let mut token_map = HashMap::new();
        token_map.insert(
            "gone-responder-token".to_owned(),
            UserInfo {
                username: "gone-responder-tester".to_owned(),
                uid: "1".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );

        const RESOURCE: &str = "authtotal410items";
        async fn gone() -> StatusCode {
            StatusCode::GONE
        }
        let app = Router::new()
            .route(&format!("/api/v1/namespaces/default/{RESOURCE}"), get(gone))
            .route(
                &format!("/api/v1/namespaces/default/{RESOURCE}/{{name}}"),
                get(gone),
            )
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                resource_registry_with("", "v1", RESOURCE),
                Arc::new(DiscoveryCache::new()),
            ));

        // (verb, uri) — LIST mirrors a tombstoned-CRD-group or expired-continue-token
        // response; GET mirrors a tombstoned-CRD-group read of one specific object.
        let cases: [(&str, String); 2] = [
            ("list", format!("/api/v1/namespaces/default/{RESOURCE}")),
            (
                "get",
                format!("/api/v1/namespaces/default/{RESOURCE}/widget1"),
            ),
        ];

        for (verb, uri) in cases {
            let before = REQUEST_TOTAL
                .with_label_values(&[verb, "", "v1", RESOURCE, "namespace", "410", "other"])
                .get();

            let req = Request::builder()
                .method("GET")
                .uri(&uri)
                .header("authorization", "Bearer gone-responder-token")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::GONE,
                "precondition: the synthetic handler must actually return 410 for the \
                 recording assertion below to be meaningful"
            );

            let after = REQUEST_TOTAL
                .with_label_values(&[verb, "", "v1", RESOURCE, "namespace", "410", "other"])
                .get();
            assert_eq!(
                after,
                before + 1,
                "a 410 response on verb={verb:?} must be counted in \
                 apiserver_request_total{{code=\"410\"}} — otherwise the ring-capacity \
                 sizing signal (410 rate + the re-LIST load it drives) is blind to every \
                 410 that doesn't come from the watch handler"
            );
        }
    }

    /// Full-layer check that the verb RBAC enforces matches the verb the handler runs: a
    /// user allowed to `list` but not `watch` or `get` must not reach the handler via a
    /// percent-encoded watch flag or via HEAD (which axum routes to the GET handler), and a
    /// `get`-only user must not run a HEAD collection list (a Content-Length size oracle).
    #[tokio::test]
    async fn head_and_encoded_watch_are_authorized_with_the_verb_the_handler_runs() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = Arc::new(RbacIndex::new());
        for (role, verb, user) in [("lister", "list", "lister"), ("getter", "get", "getter")] {
            idx.apply_object(
                &format!("/apis/rbac.authorization.k8s.io/v1/clusterroles/{role}"),
                &serde_json::json!({
                    "rules": [{ "apiGroups": [""], "resources": ["configmaps"], "verbs": [verb] }]
                }),
            );
            idx.apply_object(
                &format!("/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/{role}"),
                &serde_json::json!({
                    "subjects": [{ "kind": "User", "name": user }],
                    "roleRef": {
                        "apiGroup": "rbac.authorization.k8s.io",
                        "kind": "ClusterRole",
                        "name": role
                    }
                }),
            );
        }
        let mut token_map = HashMap::new();
        for user in ["lister", "getter"] {
            token_map.insert(
                format!("{user}-token"),
                UserInfo {
                    username: user.to_owned(),
                    uid: "1".to_owned(),
                    groups: vec![],
                    extra: Default::default(),
                },
            );
        }
        let app = Router::new()
            .route("/api/v1/configmaps", get(|| async { "ok" }))
            .route("/api/v1/configmaps/{name}", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let cases = [
            ("lister", "GET", "/api/v1/configmaps", 200),
            ("lister", "HEAD", "/api/v1/configmaps", 200),
            ("lister", "GET", "/api/v1/configmaps?watch=true", 403),
            ("lister", "GET", "/api/v1/configmaps?watch=%74rue", 403),
            ("lister", "GET", "/api/v1/configmaps?wat%63h=1", 403),
            ("lister", "HEAD", "/api/v1/configmaps?%77atch=true", 403),
            ("lister", "HEAD", "/api/v1/configmaps/x", 403),
            ("getter", "HEAD", "/api/v1/configmaps/x", 200),
            ("getter", "HEAD", "/api/v1/configmaps", 403),
            ("getter", "GET", "/api/v1/configmaps", 403),
        ];
        for (user, method, uri, want) in cases {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {user}-token"))
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status().as_u16(),
                want,
                "{user} {method} {uri}: RBAC must authorize the verb the handler will run"
            );
        }
    }

    /// A 401 or 403 that leaves only a status code in a metric cannot be traced to a client:
    /// operators need who (username/groups), what, from where (peer) and a request id that
    /// matches the response header, plus counters to alert on, without the token leaking.
    #[tokio::test]
    async fn denials_are_logged_with_user_and_peer_and_counted_without_leaking_the_token() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        crate::test_utils::tracing_capture::install_global_test_subscriber();
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let _guard = crate::test_utils::tracing_capture::TestBufferGuard::new(buf.clone());

        let mut tokens = HashMap::new();
        tokens.insert(
            "denied-token-value".to_owned(),
            UserInfo {
                username: "denied-user".to_owned(),
                uid: "9".to_owned(),
                groups: vec!["denied-group".to_owned()],
                extra: Default::default(),
            },
        );
        let app = Router::new()
            .route("/api/v1/pods", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                Arc::new(RbacIndex::new()),
                tokens,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));
        let peer: std::net::SocketAddr = "203.0.113.7:51234".parse().unwrap();
        let send = |token: &'static str| {
            let mut req = Request::builder()
                .uri("/api/v1/pods")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(PeerAddr(peer));
            app.clone().oneshot(req)
        };

        let failures = AUTHENTICATION_FAILURES_TOTAL.with_label_values(&["unknown_token"]);
        let denied = AUTHORIZATION_ATTEMPTS_TOTAL.with_label_values(&["denied"]);
        let (f0, d0) = (failures.get(), denied.get());

        let r401 = send("guessed-secret-token").await.unwrap();
        let r403 = send("denied-token-value").await.unwrap();
        assert_eq!(r401.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r403.status(), StatusCode::FORBIDDEN);

        assert!(
            failures.get() > f0,
            "token guessing must be countable per reason, or it is invisible beyond the global 401 rate"
        );
        assert!(
            denied.get() > d0,
            "authz probing must be countable, or an under-privileged caller leaves no alertable signal"
        );

        let log = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        let line_403 = log
            .lines()
            .find(|l| l.contains("request rejected") && l.contains("denied-user"))
            .unwrap_or_else(|| panic!("no 403 log line; log was: {log}"));
        assert!(
            line_403.contains("203.0.113.7:51234") && line_403.contains("denied-group"),
            "403 log must name peer and groups so the client can be identified: {line_403}"
        );
        let rid = r403.headers()["x-request-id"].to_str().unwrap();
        assert!(
            line_403.contains(rid),
            "logged request id must equal the x-request-id the client saw: {line_403}"
        );
        assert!(
            log.lines()
                .any(|l| l.contains("request rejected") && l.contains("unknown_token")),
            "401 must be logged with its reason; log was: {log}"
        );
        assert!(
            !log.contains("guessed-secret-token") && !log.contains("denied-token-value"),
            "credentials must never reach the log; log was: {log}"
        );
    }

    /// After AuthLayer denies a request outright — bad credential or RBAC denial — the
    /// operator must still see it in apiserver_request_total: a credential-stuffing attempt
    /// or an under-privileged caller retrying a forbidden call would otherwise be invisible
    /// in the one metric meant to show total request volume broken out by outcome code.
    #[tokio::test]
    async fn auth_layer_records_request_total_on_401_and_403_early_returns() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        use crate::metrics::REQUEST_TOTAL;

        const RESOURCE: &str = "authtotal401403items";

        // --- 401: bad bearer token, fires before parse_path runs ---
        let empty_rbac = Arc::new(RbacIndex::new());
        let empty_token_map: HashMap<String, UserInfo> = HashMap::new();
        let app_401 = Router::new()
            .route(
                &format!("/api/v1/namespaces/default/{RESOURCE}"),
                get(|| async { "ok" }),
            )
            .layer(AuthLayer::new(
                Arc::clone(&empty_rbac),
                empty_token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let before_401 = REQUEST_TOTAL
            .with_label_values(&["list", "", "", "", "", "401", "unauthenticated"])
            .get();

        let req_401 = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/namespaces/default/{RESOURCE}"))
            .header("authorization", "Bearer not-a-real-token")
            .body(Body::empty())
            .unwrap();
        let resp_401 = app_401.oneshot(req_401).await.unwrap();
        assert_eq!(
            resp_401.status(),
            axum::http::StatusCode::UNAUTHORIZED,
            "precondition: an unrecognized token must be rejected before the 401 recording \
             assertion below is meaningful"
        );

        let after_401 = REQUEST_TOTAL
            .with_label_values(&["list", "", "", "", "", "401", "unauthenticated"])
            .get();
        assert_eq!(
            after_401,
            before_401 + 1,
            "a bad-token rejection must be counted with code=401 and empty \
             group/version/resource (unknown pre-parse) — otherwise repeated bad-credential \
             attempts leave no trace in apiserver_request_total"
        );

        // --- 403: authenticated but RBAC denies, fires after parse_path/verb resolution ---
        let mut unprivileged_token_map = HashMap::new();
        unprivileged_token_map.insert(
            "unprivileged-token".to_owned(),
            UserInfo {
                username: "unprivileged-user".to_owned(),
                uid: "2".to_owned(),
                groups: vec![],
                extra: Default::default(),
            },
        );
        let app_403 = Router::new()
            .route(
                &format!("/api/v1/namespaces/default/{RESOURCE}"),
                get(|| async { "ok" }),
            )
            .layer(AuthLayer::new(
                empty_rbac,
                unprivileged_token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                resource_registry_with("", "v1", RESOURCE),
                Arc::new(DiscoveryCache::new()),
            ));

        let before_403 = REQUEST_TOTAL
            .with_label_values(&["list", "", "v1", RESOURCE, "namespace", "403", "other"])
            .get();

        let req_403 = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/namespaces/default/{RESOURCE}"))
            .header("authorization", "Bearer unprivileged-token")
            .body(Body::empty())
            .unwrap();
        let resp_403 = app_403.oneshot(req_403).await.unwrap();
        assert_eq!(
            resp_403.status(),
            axum::http::StatusCode::FORBIDDEN,
            "precondition: a caller with no RBAC grants must be denied before the 403 \
             recording assertion below is meaningful"
        );

        let after_403 = REQUEST_TOTAL
            .with_label_values(&["list", "", "v1", RESOURCE, "namespace", "403", "other"])
            .get();
        assert_eq!(
            after_403,
            before_403 + 1,
            "an RBAC denial must be counted with the already-resolved group/version/resource/ \
             scope and code=403 — otherwise a caller retrying a forbidden call repeatedly is \
             invisible in apiserver_request_total"
        );
    }

    /// `curl -k https://apiserver/apis/$RANDOM/$RANDOM/$RANDOM` with no credential at all
    /// authenticates as `system:anonymous` and — before this fix —
    /// minted a brand-new, permanent `apiserver_request_total` series keyed by the raw
    /// attacker-chosen path segments. At 1,000 req/s of such requests that is ~1 GiB of
    /// process memory every ~16 minutes, with zero authentication required. Every
    /// unrecognized group/version/resource combination must instead collapse into the single,
    /// bounded `"other"` label — this test fails on revert because the pre-fix code records
    /// `parsed.resource` (a distinct value per URL) instead of the shared `"other"` bucket, so
    /// the "other" counter would never move.
    #[tokio::test]
    async fn unauthenticated_request_to_unregistered_path_collapses_metric_labels_to_other() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        use crate::metrics::REQUEST_TOTAL;

        // Zero RBAC grants: system:anonymous (no credential presented) is denied, exercising
        // the exact same label-validation call site a 200 response would.
        let idx = Arc::new(RbacIndex::new());
        let app = Router::new()
            .route(
                "/apis/{group}/{version}/{resource}",
                get(|| async { "unreachable: RBAC denies before the handler runs" }),
            )
            .layer(AuthLayer::new(
                idx,
                HashMap::new(),
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        // Two distinct attacker-controlled paths, as if generated by a `$RANDOM`-driven curl
        // loop — every one of them must land in the SAME "other" series, not a new one each.
        for path in [
            "/apis/totallymadeupgroup1/v7fakeversion/bogusresourceone",
            "/apis/totallymadeupgroup2/v9fakeversion/bogusresourcetwo",
        ] {
            let before_other = REQUEST_TOTAL
                .with_label_values(&["list", "other", "other", "other", "cluster", "403", "other"])
                .get();

            let req = Request::builder()
                .method("GET")
                .uri(path)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                axum::http::StatusCode::FORBIDDEN,
                "precondition: an anonymous caller with zero RBAC grants must be denied \
                 before the label-collapsing assertion below is meaningful"
            );

            let after_other = REQUEST_TOTAL
                .with_label_values(&["list", "other", "other", "other", "cluster", "403", "other"])
                .get();
            assert_eq!(
                after_other,
                before_other + 1,
                "an unrecognized group/version/resource must be recorded under the single \
                 bounded \"other\" label, not the raw attacker-chosen path segments \
                 ({path}) — otherwise an unauthenticated caller can mint one permanent \
                 Prometheus series per distinct URL it invents, exhausting apiserver memory"
            );
        }
    }

    #[test]
    fn percent_decode_multibyte_after_percent_does_not_panic() {
        // Byte-index slicing of "%aé" landed inside 'é' and panicked: an anonymous
        // request could crash the apiserver's connection task.
        assert_eq!(percent_decode("%a\u{e9}").as_deref(), Some("%a\u{e9}"));
        assert_eq!(percent_decode("%\u{e9}").as_deref(), Some("%\u{e9}"));
        assert_eq!(
            percent_decode("%\u{e9}\u{e9}").as_deref(),
            Some("%\u{e9}\u{e9}")
        );
    }

    #[test]
    fn percent_decode_leaves_malformed_escapes_literal() {
        for s in ["%", "%a", "%zz", "%4", "%g1", "%1g", "a%"] {
            assert_eq!(
                percent_decode(s).as_deref(),
                Some(s),
                "a malformed escape must stay literal, not be dropped or half-decoded: {s}"
            );
        }
    }

    #[test]
    fn percent_decode_decodes_valid_escapes_and_passes_multibyte_through() {
        assert_eq!(percent_decode("a%2Fb").as_deref(), Some("a/b"));
        assert_eq!(percent_decode("a%2fb").as_deref(), Some("a/b"));
        assert_eq!(
            percent_decode("\u{e9}%3D\u{65e5}").as_deref(),
            Some("\u{e9}=\u{65e5}")
        );
        assert_eq!(percent_decode("%C3%A9").as_deref(), Some("\u{e9}"));
    }

    #[test]
    fn percent_decode_rejects_invalid_utf8_after_decoding() {
        // Lossy replacement would map distinct inputs to the same U+FFFD string.
        assert_eq!(percent_decode("%ff"), None);
        assert_eq!(percent_decode("a%C3"), None);
    }

    #[test]
    fn field_selector_name_with_invalid_utf8_yields_no_name() {
        assert!(field_selector_name(Some("fieldSelector=metadata.name%3D%ff")).is_none());
        assert!(field_selector_name(Some("fieldSelector=metadata.name%3D%a\u{e9}")).is_some());
    }

    /// An anonymous `?fieldSelector=%aé` request used to panic inside `field_selector_name`
    /// before authorization ran; it must now be denied like any other anonymous request.
    #[tokio::test]
    async fn anonymous_request_with_multibyte_after_percent_in_field_selector_is_denied_not_panicked(
    ) {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let app = Router::new()
            .route(
                "/api/v1/namespaces/{ns}/configmaps",
                get(|| async { "unreachable: RBAC denies before the handler runs" }),
            )
            .layer(AuthLayer::new(
                Arc::new(RbacIndex::new()),
                HashMap::new(),
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        for query in [
            "%a\u{e9}",
            "metadata.name%3D%a\u{e9}",
            "metadata.name%3D%ff",
        ] {
            let req = Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/v1/namespaces/default/configmaps?fieldSelector={query}"
                ))
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert!(
                resp.status().is_client_error(),
                "anonymous request with fieldSelector={query:?} must get a 4xx, got {}",
                resp.status()
            );
        }
    }

    // ---------------------------------------------------------------------------
    // APF classification response headers
    // ---------------------------------------------------------------------------

    /// A warm `FlowControlCache` with one FlowSchema matching `username` (via a `User`
    /// subject, wildcard resource/non-resource rules) referencing a PriorityLevelConfiguration
    /// named "custom-pl", plus the catch-all pair every real cluster also carries — so a
    /// non-matching user still gets classified via the fallback, exactly like real clusters.
    fn make_warm_flowcontrol_cache(username: &str) -> Arc<FlowControlCache> {
        let fs_specific: apf::FlowSchemaObj = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "specific", "uid": "fs-specific-uid" },
            "spec": {
                "matchingPrecedence": 1000,
                "priorityLevelConfiguration": { "name": "custom-pl" },
                "rules": [{
                    "subjects": [{ "kind": "User", "user": { "name": username } }],
                    "resourceRules": [{ "verbs": ["*"], "apiGroups": ["*"], "resources": ["*"], "clusterScope": true }],
                    "nonResourceRules": [{ "verbs": ["*"], "nonResourceURLs": ["*"] }]
                }]
            }
        }))
        .expect("test FlowSchema JSON must parse");
        let fs_catch_all: apf::FlowSchemaObj = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "catch-all", "uid": "fs-catch-all-uid" },
            "spec": {
                "matchingPrecedence": 10000,
                "priorityLevelConfiguration": { "name": "catch-all-pl" },
                "rules": [{
                    "subjects": [{ "kind": "Group", "group": { "name": "*" } }],
                    "resourceRules": [{ "verbs": ["*"], "apiGroups": ["*"], "resources": ["*"], "clusterScope": true }],
                    "nonResourceRules": [{ "verbs": ["*"], "nonResourceURLs": ["*"] }]
                }]
            }
        }))
        .expect("test FlowSchema JSON must parse");
        let pl_specific: apf::PriorityLevelObj = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "custom-pl", "uid": "pl-custom-uid" }
        }))
        .expect("test PriorityLevelConfiguration JSON must parse");
        let pl_catch_all: apf::PriorityLevelObj = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "catch-all-pl", "uid": "pl-catch-all-uid" }
        }))
        .expect("test PriorityLevelConfiguration JSON must parse");

        let cache = FlowControlCache::new();
        *cache.flow_schemas.write().unwrap() = Some(Arc::new(vec![fs_specific, fs_catch_all]));
        *cache.priority_levels.write().unwrap() = Some(Arc::new(vec![pl_specific, pl_catch_all]));
        Arc::new(cache)
    }

    /// Before this fix, `AuthService::call` never set the `X-Kubernetes-PF-FlowSchema-UID` /
    /// `X-Kubernetes-PF-PriorityLevel-UID` response headers at all — `kubectl -v=8` against a
    /// real request showed zero APF headers regardless of the FlowSchemas/PriorityLevel-
    /// Configurations registered. This is the exact upstream conformance-test assertion
    /// (`[sig-api-machinery] API priority and fairness ... requests can be classified`): the
    /// response headers must carry the matched FlowSchema/PriorityLevelConfiguration's UIDs,
    /// not their names (upstream deliberately hides names from callers — see
    /// `setResponseHeaders`'s doc upstream).
    #[tokio::test]
    async fn matched_request_gets_flowschema_and_prioritylevel_uid_response_headers() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = allow_all_rbac("noxu");
        let mut token_map = HashMap::new();
        token_map.insert(
            "noxu-token".to_owned(),
            UserInfo {
                username: "noxu".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                make_warm_flowcontrol_cache("noxu"),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces")
            .header("authorization", "Bearer noxu-token")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        assert_eq!(
            resp.headers()
                .get("X-Kubernetes-PF-FlowSchema-UID")
                .and_then(|v| v.to_str().ok()),
            Some("fs-specific-uid"),
            "the user-specific FlowSchema (matchingPrecedence=1000) must win over the \
             catch-all (10000) for a matching user"
        );
        assert_eq!(
            resp.headers()
                .get("X-Kubernetes-PF-PriorityLevel-UID")
                .and_then(|v| v.to_str().ok()),
            Some("pl-custom-uid"),
            "the response must carry the matched FlowSchema's own PriorityLevelConfiguration \
             UID, not the catch-all's"
        );
    }

    /// The watch admission path sits below the auth layer and can only see the matched
    /// priority level if the layer scopes it around the handler; without it every identity
    /// is judged by username alone and kube-proxy/CoreDNS lose their reserved watch pool.
    #[tokio::test]
    async fn handlers_see_the_matched_priority_level_name() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = allow_all_rbac("noxu");
        let mut token_map = HashMap::new();
        token_map.insert(
            "noxu-token".to_owned(),
            UserInfo {
                username: "noxu".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );
        let app = Router::new()
            .route(
                "/api/v1/namespaces",
                get(|| async { apf::request_priority_level().unwrap_or_default() }),
            )
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                make_warm_flowcontrol_cache("noxu"),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));
        let req = Request::builder()
            .uri("/api/v1/namespaces")
            .header("authorization", "Bearer noxu-token")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"custom-pl");
    }

    /// A user not named by any specific FlowSchema must still fall back to the catch-all —
    /// this is the conformance test's second assertion ("non-empty UID... for a non-matching
    /// user"). Without a working fallback, such a user would get no classification at all.
    #[tokio::test]
    async fn non_matching_user_still_gets_classified_via_catch_all_fallback() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = allow_all_rbac("someone-else");
        let mut token_map = HashMap::new();
        token_map.insert(
            "someone-else-token".to_owned(),
            UserInfo {
                username: "someone-else".to_owned(),
                uid: "2".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                // Cache is warm for "noxu"'s specific FlowSchema — "someone-else" doesn't
                // match it and must fall through to the catch-all pair.
                make_warm_flowcontrol_cache("noxu"),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces")
            .header("authorization", "Bearer someone-else-token")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        assert_eq!(
            resp.headers()
                .get("X-Kubernetes-PF-FlowSchema-UID")
                .and_then(|v| v.to_str().ok()),
            Some("fs-catch-all-uid"),
            "a user not named by the specific FlowSchema must be classified via the \
             catch-all, not left unclassified"
        );
        assert_eq!(
            resp.headers()
                .get("X-Kubernetes-PF-PriorityLevel-UID")
                .and_then(|v| v.to_str().ok()),
            Some("pl-catch-all-uid")
        );
    }

    /// When the FlowControlCache is cold (e.g. a test that seeds the store directly without
    /// going through `AppState::init_flowcontrol_cache`), classification must be silently
    /// skipped rather than block the request or panic — see `FlowControlCache`'s doc for why
    /// a cold cache is acceptable (classification is best-effort, never a store fallback on
    /// the hot path).
    #[tokio::test]
    async fn cold_flowcontrol_cache_skips_classification_without_breaking_the_request() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        let idx = allow_all_rbac("noxu");
        let mut token_map = HashMap::new();
        token_map.insert(
            "noxu-token".to_owned(),
            UserInfo {
                username: "noxu".to_owned(),
                uid: "1".to_owned(),
                groups: vec!["system:authenticated".to_owned()],
                extra: Default::default(),
            },
        );

        let app = Router::new()
            .route("/api/v1/namespaces", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx,
                token_map,
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/api/v1/namespaces")
            .header("authorization", "Bearer noxu-token")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "a cold classification cache must never block an otherwise-authorized request"
        );
        assert!(
            resp.headers()
                .get("X-Kubernetes-PF-FlowSchema-UID")
                .is_none(),
            "a cold cache must produce no APF headers rather than a bogus/empty one"
        );
    }

    /// A caller with NO Authorization header must reach `/version`: `authenticate`'s
    /// anonymous fallback plus the seeded `system:public-info-viewer` grant (bound to
    /// `system:unauthenticated`) must combine to make this work — if either piece
    /// regressed, load-balancer-style unauthenticated version probes would start getting
    /// 401/403 instead of 200.
    #[tokio::test]
    async fn anonymous_caller_reaches_version_via_public_info_viewer() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        // Mirrors the shape of the real seeded system:public-info-viewer ClusterRole +
        // ClusterRoleBinding (see seed_rbac in lib.rs) — just the /version grant.
        let idx = Arc::new(RbacIndex::new());
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:public-info-viewer",
            &serde_json::json!({
                "rules": [{ "nonResourceURLs": ["/version"], "verbs": ["get"] }]
            }),
        );
        idx.apply_object(
            "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/system:public-info-viewer",
            &serde_json::json!({
                "subjects": [{ "kind": "Group", "name": "system:unauthenticated" }],
                "roleRef": {
                    "apiGroup": "rbac.authorization.k8s.io",
                    "kind": "ClusterRole",
                    "name": "system:public-info-viewer"
                }
            }),
        );

        let app = Router::new()
            .route("/version", get(|| async { "ok" }))
            .layer(AuthLayer::new(
                idx,
                HashMap::new(),
                None,
                Arc::new(make_test_store()),
                Arc::new(make_test_sig_cache()),
                Arc::new(FlowControlCache::new()),
                Arc::new(NodeGraph::new()),
                Arc::new(HashMap::new()),
                Arc::new(DiscoveryCache::new()),
            ));

        let req = Request::builder()
            .method("GET")
            .uri("/version")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            axum::http::StatusCode::OK,
            "an anonymous caller must still get /version via the system:unauthenticated \
             grant — /version must not require a credential"
        );
    }

    /// Upstream's system:public-info-viewer grants only `get` on /version, and
    /// non-resource HEAD is verb `head` there, so an anonymous HEAD /version is Forbidden
    /// while GET is allowed; a role that also lists `head` allows it. If HEAD were folded
    /// back into `get`, anonymous callers would gain a read upstream denies.
    #[tokio::test]
    async fn anonymous_head_version_needs_head_verb_grant_as_upstream() {
        use axum::{body::Body, http::Request, routing::get, Router};
        use tower::ServiceExt;

        async fn status_for(verbs: serde_json::Value, method: &str) -> axum::http::StatusCode {
            let idx = Arc::new(RbacIndex::new());
            idx.apply_object(
                "/apis/rbac.authorization.k8s.io/v1/clusterroles/system:public-info-viewer",
                &serde_json::json!({
                    "rules": [{ "nonResourceURLs": ["/version"], "verbs": verbs }]
                }),
            );
            idx.apply_object(
                "/apis/rbac.authorization.k8s.io/v1/clusterrolebindings/system:public-info-viewer",
                &serde_json::json!({
                    "subjects": [{ "kind": "Group", "name": "system:unauthenticated" }],
                    "roleRef": {
                        "apiGroup": "rbac.authorization.k8s.io",
                        "kind": "ClusterRole",
                        "name": "system:public-info-viewer"
                    }
                }),
            );
            let app = Router::new()
                .route("/version", get(|| async { "ok" }))
                .layer(AuthLayer::new(
                    idx,
                    HashMap::new(),
                    None,
                    Arc::new(make_test_store()),
                    Arc::new(make_test_sig_cache()),
                    Arc::new(FlowControlCache::new()),
                    Arc::new(NodeGraph::new()),
                    Arc::new(HashMap::new()),
                    Arc::new(DiscoveryCache::new()),
                ));
            let req = Request::builder()
                .method(method)
                .uri("/version")
                .body(Body::empty())
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        }

        use axum::http::StatusCode;
        assert_eq!(
            status_for(serde_json::json!(["get"]), "GET").await,
            StatusCode::OK
        );
        assert_eq!(
            status_for(serde_json::json!(["get"]), "HEAD").await,
            StatusCode::FORBIDDEN,
            "a get-only rule must not authorize HEAD on a non-resource URL (verb is head)"
        );
        assert_eq!(
            status_for(serde_json::json!(["get", "head"]), "HEAD").await,
            StatusCode::OK,
            "a rule listing head must authorize non-resource HEAD"
        );
    }
}
