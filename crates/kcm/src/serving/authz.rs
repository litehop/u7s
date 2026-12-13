//! Delegated authorization (`DelegatingAuthorizationOptions`): `system:masters` and the
//! always-allowed paths are answered locally, everything else is a SubjectAccessReview.

use super::{authn::User, cache::TtlCache, review};
use crate::client::ApiClient;
use serde_json::json;
use std::sync::Arc;
use tokio::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Denied, or no opinion: both are a 403, with the reviewer's reason if it gave one.
    Forbid(String),
}

pub struct Sar {
    pub client: Arc<ApiClient>,
    pub cache: TtlCache<Decision>,
    pub allow_ttl: Duration,
    pub deny_ttl: Duration,
}

pub struct Authorizer {
    pub always_allow_groups: Vec<String>,
    pub always_allow_paths: Vec<String>,
    pub sar: Option<Sar>,
}

/// `path.NewAuthorizer`: a pattern ending in `*` is a prefix, any other is the whole path.
fn path_allowed(patterns: &[String], path: &str) -> bool {
    let path = path.trim_start_matches('/');
    patterns.iter().any(|p| {
        let p = p.trim_start_matches('/');
        match p.strip_suffix('*') {
            Some(prefix) => path.starts_with(prefix),
            None => p == path,
        }
    })
}

impl Authorizer {
    /// `Err` is a failed review (500); it is not cached.
    pub async fn authorize(&self, user: &User, verb: &str, path: &str) -> Result<Decision, String> {
        if user
            .groups
            .iter()
            .any(|g| self.always_allow_groups.contains(g))
            || path_allowed(&self.always_allow_paths, path)
        {
            return Ok(Decision::Allow);
        }
        let Some(sar) = &self.sar else {
            return Ok(Decision::Forbid(String::new()));
        };
        let mut groups = user.groups.clone();
        groups.sort();
        let spec = json!({
            "nonResourceAttributes": {"path": path, "verb": verb},
            "user": user.name,
            "groups": groups,
            "uid": user.uid,
            "extra": user.extra,
        });
        let key = spec.to_string();
        if let Some(hit) = sar.cache.get(&key) {
            return Ok(hit);
        }
        let body = json!({
            "apiVersion": "authorization.k8s.io/v1",
            "kind": "SubjectAccessReview",
            "spec": spec,
        });
        let resp = review::post(
            &sar.client,
            "/apis/authorization.k8s.io/v1/subjectaccessreviews",
            &body,
        )
        .await?;
        let status = &resp["status"];
        let decision = if status["allowed"].as_bool() == Some(true) {
            Decision::Allow
        } else {
            Decision::Forbid(status["reason"].as_str().unwrap_or("").to_owned())
        };
        let ttl = if decision == Decision::Allow {
            sar.allow_ttl
        } else {
            sar.deny_ttl
        };
        sar.cache.put(key, decision.clone(), ttl);
        Ok(decision)
    }
}

pub fn forbidden_message(user: &str, verb: &str, path: &str, reason: &str) -> String {
    let msg = format!("User {user:?} cannot {verb} path {path:?}");
    let msg = if reason.is_empty() {
        msg
    } else {
        format!("{msg}: {reason}")
    };
    msg.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_health_paths_are_open_but_their_subpaths_and_metrics_are_not() {
        let p = pats(&["/healthz", "/readyz", "/livez"]);
        assert!(path_allowed(&p, "/healthz"));
        assert!(
            !path_allowed(&p, "/healthz/ping"),
            "only the exact health paths skip authorization, as upstream"
        );
        assert!(!path_allowed(&p, "/metrics"));
    }

    #[test]
    fn a_trailing_star_allows_the_prefix() {
        assert!(path_allowed(&pats(&["/debug/*"]), "/debug/pprof/heap"));
        assert!(!path_allowed(&pats(&["/debug/*"]), "/metrics"));
    }

    #[test]
    fn the_forbidden_message_names_user_verb_and_path_like_the_apiserver() {
        assert_eq!(
            forbidden_message("system:anonymous", "get", "/metrics", ""),
            "User \"system:anonymous\" cannot get path \"/metrics\""
        );
    }
}
