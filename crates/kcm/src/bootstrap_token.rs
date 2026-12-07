//! The bootstrap-token Secret as bootstrap-signer and token-cleaner read it, and the one
//! informer configuration they share (a resource has one cached shape and one watch).

use crate::{
    informer::{Config, Informer, Object},
    narrow::{namespaced_object, Meta},
    registry::Registry,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};

pub const TOKEN_NAMESPACE: &str = "kube-system";
const TOKEN_TYPE: &str = "bootstrap.kubernetes.io/token";
pub const NAME_PREFIX: &str = "bootstrap-token-";

#[derive(Deserialize)]
pub struct NarrowSecret {
    pub metadata: Meta,
    pub data: Option<BTreeMap<String, String>>,
}

namespaced_object!(NarrowSecret);

impl NarrowSecret {
    /// The decoded value of a data key; empty when absent or not base64, as upstream's `GetData`.
    pub fn get(&self, key: &str) -> String {
        self.data
            .as_ref()
            .and_then(|d| d.get(key))
            .and_then(|v| STANDARD.decode(v).ok())
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
    }

    /// Upstream's `GetExpiration`: `(seconds left, expired)`. No `expiration` key means it never
    /// expires; an unparseable one counts as expired, so a mangled expiry cannot keep a token alive.
    pub fn expiration(&self, now: i64) -> (i64, bool) {
        let exp = self.get("expiration");
        if exp.is_empty() {
            return (0, false);
        }
        match crate::time::parse_time(&exp) {
            Some(t) if t > now => (t - now, false),
            _ => (0, true),
        }
    }
}

/// The bootstrap-token Secrets of kube-system, from the type field selector so no other Secret
/// is ever cached.
pub fn token_secrets(registry: &Registry) -> Arc<Informer<NarrowSecret>> {
    let mut cfg = Config::new(format!("/api/v1/namespaces/{TOKEN_NAMESPACE}/secrets"));
    cfg.field_selector = Some(format!("type={TOKEN_TYPE}"));
    registry.informer::<NarrowSecret>(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn secret(data: &[(&str, &str)]) -> NarrowSecret {
        let data: BTreeMap<_, _> = data
            .iter()
            .map(|(k, v)| (k.to_string(), STANDARD.encode(v)))
            .collect();
        serde_json::from_value(
            json!({"metadata": {"name": "bootstrap-token-abcdef"}, "data": data}),
        )
        .unwrap()
    }

    #[test]
    fn expiry_fails_closed_on_garbage_and_never_expires_without_a_key() {
        assert_eq!(secret(&[]).expiration(100), (0, false));
        assert_eq!(
            secret(&[("expiration", "1970-01-01T00:03:20Z")]).expiration(100),
            (100, false)
        );
        assert_eq!(
            secret(&[("expiration", "1970-01-01T00:01:40Z")]).expiration(100),
            (0, true),
            "a token is expired at its expiry instant, as upstream's timeRemaining <= 0"
        );
        assert_eq!(
            secret(&[("expiration", "tomorrow")]).expiration(100),
            (0, true),
            "an unparseable expiry must not keep a credential alive"
        );
    }
}
