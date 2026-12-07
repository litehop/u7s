//! Deletes bootstrap-token Secrets in kube-system once they expire, so an expired join credential
//! does not stay in the store. The apiserver already refuses an expired token; this bounds how
//! long its secret material is kept.
//!
//! Matches upstream's `tokencleaner`: a Secret whose `expiration` has passed, or does not
//! parse, is deleted under a UID precondition; one that expires later is looked at again at
//! its expiry.

use super::Ctx;
use crate::{
    api::api_error,
    bootstrap_token::{token_secrets, NarrowSecret, TOKEN_NAMESPACE},
    informer::{Event, Object},
    time::now_secs,
    workqueue,
};
use hyper::{Method, StatusCode};
use serde_json::json;
use std::time::Duration;

pub const NAME: &str = "token-cleaner-controller";

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    /// Delete, guarded by this UID (when the cache has one).
    Delete(Option<String>),
    /// Not expired yet: look again after this many seconds.
    Recheck(u64),
}

pub fn plan(secret: &NarrowSecret, now: i64) -> Action {
    match secret.expiration(now) {
        (_, true) => Action::Delete(secret.metadata.uid.clone().filter(|u| !u.is_empty())),
        (left, false) if left > 0 => Action::Recheck(left as u64),
        _ => Action::None,
    }
}

pub async fn run(ctx: Ctx) -> Result<(), String> {
    let q = workqueue::queue();
    let secrets = token_secrets(&ctx.informers);
    let q_s = q.clone();
    secrets.subscribe(move |ev| {
        if let Event::Applied { new, .. } = ev {
            q_s.add(new.name());
        }
    });
    secrets.wait_synced().await?;
    let (client, secrets, q2) = (&ctx.client, &secrets, q.clone());
    workqueue::serve(NAME, q, 1, workqueue::RETRY, |name| {
        let q = q2.clone();
        async move {
            let Some(secret) = secrets.get(TOKEN_NAMESPACE, &name) else {
                return Ok(());
            };
            match plan(&secret, now_secs()) {
                Action::None => Ok(()),
                Action::Recheck(s) => {
                    q.add_after(name, Duration::from_secs(s));
                    Ok(())
                }
                Action::Delete(uid) => {
                    let path = format!("/api/v1/namespaces/{TOKEN_NAMESPACE}/secrets/{name}");
                    let mut opts = json!({"apiVersion": "v1", "kind": "DeleteOptions"});
                    if let Some(uid) = uid {
                        opts["preconditions"] = json!({"uid": uid});
                    }
                    let (st, body) = client
                        .request(Method::DELETE, &path, Some(opts.to_string()))
                        .await
                        .map_err(|e| format!("DELETE {path}: {e:#}"))?;
                    delete_outcome(&path, st, &body)
                }
            }
        }
    })
    .await
}

/// Already gone (404) or replaced since the cache saw it (409, the UID precondition): done.
fn delete_outcome(path: &str, st: StatusCode, body: &str) -> Result<(), String> {
    if st.is_success() || st == StatusCode::NOT_FOUND || st == StatusCode::CONFLICT {
        Ok(())
    } else {
        Err(api_error(&format!("DELETE {path}"), st, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    fn secret(expiration: Option<&str>) -> NarrowSecret {
        let data = expiration.map(|e| json!({"expiration": STANDARD.encode(e)}));
        serde_json::from_value(json!({
            "metadata": {"name": "bootstrap-token-abcdef", "namespace": "kube-system", "uid": "u1"},
            "data": data,
        }))
        .unwrap()
    }

    #[test]
    fn expired_token_is_deleted_under_its_uid() {
        assert_eq!(
            plan(&secret(Some("1970-01-01T00:00:10Z")), 100),
            Action::Delete(Some("u1".into())),
            "the UID precondition keeps a recreated same-named token from being deleted"
        );
    }

    #[test]
    fn unparseable_expiry_is_deleted_not_kept_forever() {
        assert!(matches!(
            plan(&secret(Some("soon")), 100),
            Action::Delete(_)
        ));
    }

    #[test]
    fn live_token_is_rechecked_at_expiry_and_a_permanent_one_left_alone() {
        assert_eq!(
            plan(&secret(Some("1970-01-01T00:03:20Z")), 100),
            Action::Recheck(100),
            "with no timer an expired token would linger until the next unrelated event"
        );
        assert_eq!(plan(&secret(None), 100), Action::None);
    }

    #[test]
    fn delete_races_are_tolerated_real_errors_retried() {
        assert!(delete_outcome("p", StatusCode::NOT_FOUND, "").is_ok());
        assert!(delete_outcome("p", StatusCode::CONFLICT, "").is_ok());
        assert!(delete_outcome("p", StatusCode::FORBIDDEN, "RBAC").is_err());
    }
}
