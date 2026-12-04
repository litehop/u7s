//! Black-box: the real `u7s-kcm` binary against a real u7s-apiserver. An expired bootstrap token
//! must leave the store, and nothing else in kube-system may be touched.

mod common;

use base64::Engine as _;
use common::*;
use hyper::Method;
use serde_json::json;
use std::time::Duration;
use u7s_kcm::controllers::token_cleaner::NAME;

const WITHIN: Duration = Duration::from_secs(30);
const TOKEN: &str = "bootstrap.kubernetes.io/token";

async fn create(admin: &Admin, name: &str, type_: &str, expiration: Option<&str>) {
    let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
    let id = name.strip_prefix("bootstrap-token-").unwrap_or("abcdef");
    let mut data = json!({"token-id": b64(id), "token-secret": b64("0123456789abcdef")});
    if let Some(e) = expiration {
        data["expiration"] = json!(b64(e));
    }
    let body = json!({"apiVersion": "v1", "kind": "Secret",
        "metadata": {"name": name, "namespace": "kube-system"},
        "type": type_, "data": data});
    let (st, b) = admin
        .0
        .request(
            Method::POST,
            "/api/v1/namespaces/kube-system/secrets",
            Some(body.to_string()),
        )
        .await
        .unwrap();
    assert!(st.is_success(), "create {name}: {st} {b}");
}

async fn exists(admin: &Admin, name: &str) -> bool {
    let (st, _) = admin
        .0
        .request(
            Method::GET,
            &format!("/api/v1/namespaces/kube-system/secrets/{name}"),
            None,
        )
        .await
        .unwrap();
    st.is_success()
}

/// RFC 3339 UTC, `secs` from now (civil-from-days, Howard Hinnant).
fn rfc3339_in(secs: i64) -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + secs;
    let (days, rem) = (t.div_euclid(86400), t.rem_euclid(86400));
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_token_is_deleted_and_everything_else_is_left_alone() {
    let api = Apiserver::start("tokclean").await;
    let admin = api.admin();
    let _kcm = Kcm::start(&api, &[NAME]);
    create(
        &admin,
        "bootstrap-token-aaaaaa",
        TOKEN,
        Some(&rfc3339_in(-60)),
    )
    .await;
    create(
        &admin,
        "bootstrap-token-bbbbbb",
        TOKEN,
        Some(&rfc3339_in(3600)),
    )
    .await;
    create(&admin, "bootstrap-token-cccccc", TOKEN, None).await;
    create(&admin, "not-a-token", "Opaque", Some(&rfc3339_in(-60))).await;
    create(
        &admin,
        "bootstrap-token-dddddd",
        TOKEN,
        Some(&rfc3339_in(3)),
    )
    .await;

    eventually(
        "expired token Secret was never deleted",
        WITHIN,
        || exists(&admin, "bootstrap-token-aaaaaa"),
        |e: &bool| !*e,
    )
    .await;
    eventually(
        "a token that expires soon was not deleted at its expiry: nothing rechecks it",
        WITHIN,
        || exists(&admin, "bootstrap-token-dddddd"),
        |e: &bool| !*e,
    )
    .await;
    for keep in [
        "bootstrap-token-bbbbbb",
        "bootstrap-token-cccccc",
        "not-a-token",
    ] {
        assert!(exists(&admin, keep).await, "{keep} must not be deleted");
    }
}
