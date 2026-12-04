//! Signs the `kubeconfig` key of `kube-public/cluster-info` with every usable bootstrap token,
//! one detached HS256 JWS per token under `jws-kubeconfig-<token-id>`. A joining node that
//! fetches cluster-info anonymously verifies the signature under its token secret before it
//! trusts the CA the kubeconfig carries; with no signature the join refuses to proceed.
//!
//! Matches upstream's `bootstrapsigner`: a token signs when its Secret is named
//! `bootstrap-token-<id>`, `token-id` equals `<id>`, `token-secret` is set, it has not expired
//! (an unparseable expiry counts as expired) and `usage-bootstrap-signing` is `true`.

use super::Ctx;
use crate::{
    api::{api_error, get_json},
    informer::{Config, Object},
    narrow::{namespaced_object, Meta, NarrowCm},
    time::{now_secs, parse_time},
    workqueue,
};
use aws_lc_rs::hmac;
use base64::{engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

pub const NAME: &str = "bootstrap-signer-controller";
const CONFIGMAP_NAMESPACE: &str = "kube-public";
const CONFIGMAP: &str = "cluster-info";
const TOKEN_NAMESPACE: &str = "kube-system";
const TOKEN_TYPE: &str = "bootstrap.kubernetes.io/token";
const NAME_PREFIX: &str = "bootstrap-token-";
const KUBECONFIG_KEY: &str = "kubeconfig";
const JWS_PREFIX: &str = "jws-kubeconfig-";
/// The queue holds one key: every secret and ConfigMap event recomputes the whole ConfigMap.
const KEY: &str = "cluster-info";

#[derive(Deserialize)]
pub struct NarrowSecret {
    pub metadata: Meta,
    pub data: Option<BTreeMap<String, String>>,
}

namespaced_object!(NarrowSecret);

impl NarrowSecret {
    /// The decoded value of a data key; empty when absent or not base64, as upstream's `GetData`.
    fn get(&self, key: &str) -> String {
        self.data
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(|v| STANDARD.decode(v).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
    }
}

/// `(token id, token secret)` when `secret` may sign at time `now`.
pub fn signing_token(secret: &NarrowSecret, now: i64) -> Option<(String, String)> {
    let name_id = secret.metadata.name.strip_prefix(NAME_PREFIX)?;
    if name_id.len() != 6 || !name_id.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    {
        return None;
    }
    let id = secret.get("token-id");
    if id.is_empty() || id != name_id {
        return None;
    }
    let token_secret = secret.get("token-secret");
    if token_secret.is_empty() {
        return None;
    }
    let expiration = secret.get("expiration");
    if !expiration.is_empty() && parse_time(&expiration).is_none_or(|t| t <= now) {
        return None;
    }
    (secret.get("usage-bootstrap-signing") == "true").then_some((id, token_secret))
}

/// The detached JWS (`header..signature`) over `content`, as go-jose's compact serialisation
/// with the payload elided: the verifier recomputes the signature over `header.base64url(content)`.
pub fn detached_jws(content: &str, token_id: &str, token_secret: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"HS256","kid":"{token_id}"}}"#));
    let input = format!("{header}.{}", URL_SAFE_NO_PAD.encode(content));
    let key = hmac::Key::new(hmac::HMAC_SHA256, token_secret.as_bytes());
    let sig = hmac::sign(&key, input.as_bytes());
    format!("{header}..{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
}

/// The ConfigMap's data with every `jws-kubeconfig-*` key replaced by one per signing token, or
/// `None` when it already is that (or has no kubeconfig to sign).
pub fn plan(
    data: &BTreeMap<String, String>,
    tokens: &BTreeMap<String, String>,
) -> Option<BTreeMap<String, String>> {
    let content = data.get(KUBECONFIG_KEY)?;
    let mut next: BTreeMap<String, String> = data
        .iter()
        .filter(|(k, _)| !k.starts_with(JWS_PREFIX))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (id, secret) in tokens {
        next.insert(format!("{JWS_PREFIX}{id}"), detached_jws(content, id, secret));
    }
    (&next != data).then_some(next)
}

fn tokens(secrets: &crate::informer::Informer<NarrowSecret>) -> BTreeMap<String, String> {
    let now = now_secs();
    secrets.with(|s| {
        s.in_namespace(TOKEN_NAMESPACE)
            .filter_map(|secret| signing_token(secret, now))
            .collect()
    })
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let mut cfg = Config::new(format!("/api/v1/namespaces/{TOKEN_NAMESPACE}/secrets"));
    cfg.field_selector = Some(format!("type={TOKEN_TYPE}"));
    let secrets = ctx.informers.informer::<NarrowSecret>(cfg);
    let q_s = q.clone();
    secrets.subscribe(move |_| q_s.add(KEY));
    let mut cfg = Config::new(format!("/api/v1/namespaces/{CONFIGMAP_NAMESPACE}/configmaps"));
    cfg.field_selector = Some(format!("metadata.name={CONFIGMAP}"));
    let configmaps = ctx.informers.informer::<NarrowCm>(cfg);
    let q_c = q.clone();
    configmaps.subscribe(move |ev| {
        if ev.object().name() == CONFIGMAP {
            q_c.add(KEY);
        }
    });
    secrets.wait_synced().await?;
    configmaps.wait_synced().await?;
    let (client, secrets) = (&ctx.client, &secrets);
    workqueue::serve(NAME, q, 1, workqueue::RETRY, |_| async move {
        let path = format!("/api/v1/namespaces/{CONFIGMAP_NAMESPACE}/configmaps/{CONFIGMAP}");
        let Some(mut live) = get_json(client, &path).await? else {
            return Ok(());
        };
        let data: BTreeMap<String, String> =
            serde_json::from_value(live["data"].clone()).unwrap_or_default();
        let Some(next) = plan(&data, &tokens(secrets)) else {
            return Ok(());
        };
        live["data"] = json!(next);
        let (st, body) = client
            .request(Method::PUT, &path, Some(live.to_string()))
            .await
            .map_err(|e| format!("PUT {path}: {e:#}"))?;
        write_outcome(&path, st, &body)
    })
    .await
}

/// A conflict means the ConfigMap changed since the read, and a 404 that it is gone; either
/// way the next event recomputes it, so neither is a failure (upstream ignores both).
fn write_outcome(path: &str, st: StatusCode, body: &str) -> Result<(), String> {
    if st.is_success() || st == StatusCode::CONFLICT || st == StatusCode::NOT_FOUND {
        Ok(())
    } else {
        Err(api_error(&format!("PUT {path}"), st, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> String {
        STANDARD.encode(s)
    }

    fn secret(name: &str, data: &[(&str, &str)]) -> NarrowSecret {
        let data: BTreeMap<_, _> = data.iter().map(|(k, v)| (k.to_string(), b64(v))).collect();
        serde_json::from_value(json!({"metadata": {"name": name, "namespace": "kube-system"}, "data": data}))
            .unwrap()
    }

    fn usable(name: &str, id: &str) -> NarrowSecret {
        secret(
            name,
            &[
                ("token-id", id),
                ("token-secret", "0123456789abcdef"),
                ("usage-bootstrap-signing", "true"),
            ],
        )
    }

    /// The shape `install.sh` verifies: HMAC-SHA256 over `header.base64url(content)` under the token secret.
    #[test]
    fn jws_is_the_detached_hs256_the_join_script_verifies() {
        let jws = detached_jws("apiVersion: v1\n", "abcdef", "0123456789abcdef");
        let (header, rest) = jws.split_once("..").unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.decode(header).unwrap(),
            br#"{"alg":"HS256","kid":"abcdef"}"#,
            "go-jose emits sorted keys; a joiner recomputes this header byte for byte"
        );
        let input = format!("{header}.{}", URL_SAFE_NO_PAD.encode("apiVersion: v1\n"));
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"0123456789abcdef");
        hmac::verify(&key, input.as_bytes(), &URL_SAFE_NO_PAD.decode(rest).unwrap())
            .expect("signature must verify under the token secret, with the content elided");
    }

    #[test]
    fn only_well_formed_unexpired_signing_tokens_sign() {
        let now = 1_000;
        assert_eq!(
            signing_token(&usable("bootstrap-token-abcdef", "abcdef"), now),
            Some(("abcdef".into(), "0123456789abcdef".into()))
        );
        assert!(
            signing_token(&usable("bootstrap-token-abcdef", "zzzzzz"), now).is_none(),
            "a Secret whose token-id disagrees with its name must not sign: it would let one token id be forged under another's name"
        );
        assert!(signing_token(&usable("bootstrap-token-ABCDEF", "ABCDEF"), now).is_none());
        assert!(signing_token(&usable("bootstrap-token-abc", "abc"), now).is_none());
        assert!(signing_token(&usable("other-abcdef", "abcdef"), now).is_none());
        let no_usage = secret(
            "bootstrap-token-abcdef",
            &[("token-id", "abcdef"), ("token-secret", "s")],
        );
        assert!(signing_token(&no_usage, now).is_none(), "signing is opt-in per token");
        let mut expired = vec![("token-id", "abcdef"), ("token-secret", "s"), ("usage-bootstrap-signing", "true")];
        expired.push(("expiration", "1970-01-01T00:00:10Z"));
        assert!(
            signing_token(&secret("bootstrap-token-abcdef", &expired), now).is_none(),
            "an expired token must stop vouching for the cluster CA"
        );
        expired.pop();
        expired.push(("expiration", "not a time"));
        assert!(
            signing_token(&secret("bootstrap-token-abcdef", &expired), now).is_none(),
            "an unparseable expiry fails closed"
        );
        expired.pop();
        expired.push(("expiration", "1970-01-01T01:00:00Z"));
        assert!(signing_token(&secret("bootstrap-token-abcdef", &expired), now).is_some());
    }

    fn cm(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn plan_adds_one_signature_per_token_and_is_idempotent() {
        let tokens = cm(&[("abcdef", "s1"), ("ghijkl", "s2")]);
        let data = cm(&[("kubeconfig", "kc")]);
        let signed = plan(&data, &tokens).unwrap();
        assert_eq!(signed.len(), 3);
        assert_eq!(signed["jws-kubeconfig-abcdef"], detached_jws("kc", "abcdef", "s1"));
        assert!(plan(&signed, &tokens).is_none(), "an up-to-date ConfigMap must not be rewritten");
    }

    #[test]
    fn plan_drops_signatures_of_removed_tokens_and_resigns_changed_content() {
        let data = cm(&[
            ("kubeconfig", "kc"),
            ("jws-kubeconfig-gone00", "x"),
            ("other", "kept"),
        ]);
        let next = plan(&data, &cm(&[])).unwrap();
        assert_eq!(next, cm(&[("kubeconfig", "kc"), ("other", "kept")]), "a revoked token's signature must disappear");
        let tokens = cm(&[("abcdef", "s")]);
        let signed = plan(&cm(&[("kubeconfig", "old")]), &tokens).unwrap();
        let resigned = plan(&cm(&[("kubeconfig", "new"), ("jws-kubeconfig-abcdef", &signed["jws-kubeconfig-abcdef"])]), &tokens).unwrap();
        assert_eq!(resigned["jws-kubeconfig-abcdef"], detached_jws("new", "abcdef", "s"));
    }

    #[test]
    fn plan_without_a_kubeconfig_signs_nothing() {
        assert!(plan(&cm(&[("x", "y")]), &cm(&[("abcdef", "s")])).is_none());
    }

    #[test]
    fn write_races_are_tolerated_real_errors_retried() {
        assert!(write_outcome("p", StatusCode::CONFLICT, "").is_ok());
        assert!(write_outcome("p", StatusCode::NOT_FOUND, "").is_ok());
        assert!(write_outcome("p", StatusCode::FORBIDDEN, "RBAC").is_err());
    }
}
