//! The request pipeline of the secure port, in upstream's order: authenticate (401), authorize
//! (403, or 500 if the review itself failed), then the routes `NewBaseHandler` installs.

use super::{
    authn::Authenticator,
    authz::{forbidden_message, Authorizer, Decision},
};
use bytes::Bytes;
use http_body_util::Full;
use hyper::{header, HeaderMap, Method, Response, StatusCode, Uri};
use prometheus::{Encoder, TextEncoder};
use rustls::pki_types::CertificateDer;
use serde::Serialize;
use std::collections::BTreeSet;

pub type Resp = Response<Full<Bytes>>;

pub struct State {
    pub authn: Authenticator,
    pub authz: Authorizer,
    /// The healthz checks: one `ping` per started controller, or a bare `ping` with none.
    pub checks: Vec<String>,
}

const PLAIN: &str = "text/plain; charset=utf-8";
const METRICS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8; escaping=underscores";

fn respond(status: StatusCode, content_type: &str, nosniff: bool, body: impl Into<Bytes>) -> Resp {
    let mut r = Response::new(Full::new(body.into()));
    *r.status_mut() = status;
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-cache, private".parse().unwrap());
    h.insert(header::CONTENT_TYPE, content_type.parse().unwrap());
    if nosniff {
        h.insert("x-content-type-options", "nosniff".parse().unwrap());
    }
    r
}

#[derive(Serialize)]
struct Empty {}

/// A `metav1.Status` failure, with the key order of the apiserver's JSON encoder.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status<'a> {
    kind: &'static str,
    api_version: &'static str,
    metadata: Empty,
    status: &'static str,
    message: &'a str,
    reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Empty>,
    code: u16,
}

fn status_body(code: u16, reason: &str, message: &str, pretty: bool) -> String {
    let s = Status {
        kind: "Status",
        api_version: "v1",
        metadata: Empty {},
        status: "Failure",
        message,
        reason,
        details: (code == 403).then_some(Empty {}),
        code,
    };
    let json = if pretty {
        serde_json::to_string_pretty(&s)
    } else {
        serde_json::to_string(&s)
    };
    json.expect("a Status serializes")
}

/// `isPrettyPrint`: `?pretty=<bool>` decides when given, otherwise the user agent of a CLI or
/// browser does.
fn is_pretty(uri: &Uri, headers: &HeaderMap) -> bool {
    let given = uri
        .query()
        .into_iter()
        .flat_map(|q| q.split('&'))
        .find_map(|kv| kv.strip_prefix("pretty="))
        .filter(|v| !v.is_empty());
    if let Some(v) = given {
        return matches!(v, "1" | "t" | "T" | "TRUE" | "true" | "True");
    }
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    ["curl", "Wget", "Mozilla/5.0"]
        .iter()
        .any(|p| ua.starts_with(p))
}

pub async fn handle(
    state: &State,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    certs: &[CertificateDer<'static>],
) -> Resp {
    let path = uri.path();
    let pretty = is_pretty(uri, headers);
    let Ok(user) = state.authn.authenticate(headers, certs).await else {
        return respond(
            StatusCode::UNAUTHORIZED,
            "application/json",
            false,
            status_body(401, "Unauthorized", "Unauthorized", pretty),
        );
    };
    let verb = method.as_str().to_ascii_lowercase();
    match state.authz.authorize(&user, &verb, path).await {
        Ok(Decision::Allow) => {}
        Ok(Decision::Forbid(reason)) => {
            let msg = forbidden_message(&user.name, &verb, path, &reason);
            return respond(
                StatusCode::FORBIDDEN,
                "application/json",
                true,
                status_body(403, "Forbidden", &format!("forbidden: {msg}"), pretty),
            );
        }
        Err(e) => {
            tracing::error!("authorization of {path} failed: {e}");
            return respond(
                StatusCode::INTERNAL_SERVER_ERROR,
                PLAIN,
                true,
                format!(
                    "Internal Server Error: {:?}: {e}\n",
                    uri.path_and_query().map_or(path, |p| p.as_str())
                )
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;"),
            );
        }
    }
    route(state, path, uri.query().unwrap_or(""))
}

fn route(state: &State, path: &str, query: &str) -> Resp {
    match path {
        "/healthz" => healthz(&state.checks, query),
        "/metrics" => metrics(),
        _ => {
            let check = path
                .strip_prefix("/healthz/")
                .filter(|c| state.checks.iter().any(|n| n == c));
            match check {
                Some(_) => respond(StatusCode::OK, PLAIN, false, "ok"),
                None => respond(StatusCode::NOT_FOUND, PLAIN, true, "404 page not found\n"),
            }
        }
    }
}

fn metrics() -> Resp {
    let mut buf = Vec::new();
    let enc = TextEncoder::new();
    match enc.encode(&prometheus::gather(), &mut buf) {
        Ok(()) => respond(StatusCode::OK, METRICS_CONTENT_TYPE, false, buf),
        Err(e) => respond(
            StatusCode::INTERNAL_SERVER_ERROR,
            PLAIN,
            true,
            format!("An error has occurred while serving metrics:\n\n{e}\n"),
        ),
    }
}

fn percent_decode(s: &str) -> String {
    super::authn::percent_decode(&s.replace('+', " "))
}

/// `handleRootHealth` with checks that cannot fail: `ok`, or with `?verbose` one line per check.
/// `?exclude=<name>` marks a check excluded and warns about names that match none.
fn healthz(checks: &[String], query: &str) -> Resp {
    let (mut verbose, mut excluded) = (false, BTreeSet::new());
    for kv in query.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        match percent_decode(k).as_str() {
            "verbose" => verbose = true,
            "exclude" => {
                excluded.insert(percent_decode(v));
            }
            _ => {}
        }
    }
    if !verbose {
        return respond(StatusCode::OK, PLAIN, true, "ok");
    }
    let mut out = String::new();
    for c in checks {
        if excluded.remove(c) {
            out += &format!("[+]{c} excluded: ok\n");
        } else {
            out += &format!("[+]{c} ok\n");
        }
    }
    if !excluded.is_empty() {
        let names: Vec<String> = excluded.iter().map(|n| format!("{n:?}")).collect();
        out += &format!(
            "warn: some health checks cannot be excluded: no matches for {}\n",
            names.join(",")
        );
    }
    out += "healthz check passed\n";
    respond(StatusCode::OK, PLAIN, true, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serving::tls::{provider, ClientCas};
    use http_body_util::BodyExt;

    fn state(checks: &[&str]) -> State {
        State {
            authn: Authenticator {
                token: None,
                cas: ClientCas::new(provider()),
            },
            authz: Authorizer {
                always_allow_groups: vec!["system:masters".into()],
                always_allow_paths: vec!["/healthz".into(), "/readyz".into(), "/livez".into()],
                sar: None,
            },
            checks: checks.iter().map(|c| (*c).to_owned()).collect(),
        }
    }

    async fn get(s: &State, uri: &str) -> (u16, String, String) {
        let r = handle(
            s,
            &Method::GET,
            &uri.parse().unwrap(),
            &HeaderMap::new(),
            &[],
        )
        .await;
        let (status, ct) = (
            r.status().as_u16(),
            r.headers()
                .get(header::CONTENT_TYPE)
                .map(|v| v.to_str().unwrap().to_owned())
                .unwrap_or_default(),
        );
        let body = r.into_body().collect().await.unwrap().to_bytes();
        (status, ct, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn healthz_answers_ok_without_credentials_so_kubelet_probes_need_no_rbac() {
        let (st, ct, body) = get(&state(&["a", "b"]), "/healthz").await;
        assert_eq!((st, body.as_str()), (200, "ok"));
        assert_eq!(ct, "text/plain; charset=utf-8");
    }

    #[tokio::test]
    async fn verbose_healthz_lists_every_controller_check_then_the_summary() {
        let (_, _, body) = get(
            &state(&["a-controller", "b-controller"]),
            "/healthz?verbose",
        )
        .await;
        assert_eq!(
            body, "[+]a-controller ok\n[+]b-controller ok\nhealthz check passed\n",
            "operators read this to see which controllers the process runs"
        );
    }

    #[tokio::test]
    async fn exclude_marks_a_check_and_warns_about_a_name_that_matches_none() {
        let (_, _, body) = get(&state(&["a"]), "/healthz?verbose&exclude=a&exclude=zz").await;
        assert_eq!(
            body,
            "[+]a excluded: ok\nwarn: some health checks cannot be excluded: no matches for \"zz\"\nhealthz check passed\n"
        );
    }

    #[tokio::test]
    async fn a_process_without_controllers_still_reports_the_ping_check() {
        let s = State {
            checks: vec!["ping".into()],
            ..state(&[])
        };
        let (_, _, body) = get(&s, "/healthz?verbose").await;
        assert_eq!(body, "[+]ping ok\nhealthz check passed\n");
    }

    #[tokio::test]
    async fn readyz_and_livez_are_open_but_not_served_by_the_controller_manager() {
        for p in ["/readyz", "/livez"] {
            let (st, _, body) = get(&state(&["a"]), p).await;
            assert_eq!(
                (st, body.as_str()),
                (404, "404 page not found\n"),
                "upstream kube-controller-manager serves only /healthz; {p} must be a 404, not a 403, so probes see the same as against Go"
            );
        }
    }

    #[tokio::test]
    async fn a_healthz_subpath_needs_authorization_unlike_healthz_itself() {
        let (st, _, body) = get(&state(&["a"]), "/healthz/a").await;
        assert_eq!(st, 403, "only the exact health paths are always allowed");
        assert_eq!(
            body,
            "{\"kind\":\"Status\",\"apiVersion\":\"v1\",\"metadata\":{},\"status\":\"Failure\",\"message\":\"forbidden: User \\\"system:anonymous\\\" cannot get path \\\"/healthz/a\\\"\",\"reason\":\"Forbidden\",\"details\":{},\"code\":403}"
        );
    }

    #[tokio::test]
    async fn anonymous_metrics_is_forbidden_with_upstreams_status_body() {
        let (st, ct, body) = get(&state(&["a"]), "/metrics").await;
        assert_eq!((st, ct.as_str()), (403, "application/json"));
        assert_eq!(
            body,
            "{\"kind\":\"Status\",\"apiVersion\":\"v1\",\"metadata\":{},\"status\":\"Failure\",\"message\":\"forbidden: User \\\"system:anonymous\\\" cannot get path \\\"/metrics\\\"\",\"reason\":\"Forbidden\",\"details\":{},\"code\":403}",
            "kubectl and scrapers parse this Status; scrape errors name the denied path"
        );
    }

    #[tokio::test]
    async fn cli_user_agents_and_pretty_true_get_the_indented_status_upstream_sends_them() {
        let s = state(&["a"]);
        let mut h = HeaderMap::new();
        h.insert(header::USER_AGENT, "curl/8.5.0".parse().unwrap());
        let r = handle(&s, &Method::GET, &"/metrics".parse().unwrap(), &h, &[]).await;
        let body =
            String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert_eq!(
            body,
            "{\n  \"kind\": \"Status\",\n  \"apiVersion\": \"v1\",\n  \"metadata\": {},\n  \"status\": \"Failure\",\n  \"message\": \"forbidden: User \\\"system:anonymous\\\" cannot get path \\\"/metrics\\\"\",\n  \"reason\": \"Forbidden\",\n  \"details\": {},\n  \"code\": 403\n}",
            "kubectl get --raw and curl users read this indented, as from the Go binary"
        );
        let (_, _, compact) = get(&s, "/metrics?pretty=false").await;
        assert!(compact.starts_with("{\"kind\""), "{compact}");
        let (_, _, forced) = get(&s, "/metrics?pretty=true").await;
        assert!(forced.starts_with("{\n  \"kind\""), "{forced}");
    }

    #[tokio::test]
    async fn an_unknown_path_is_authorized_before_it_is_looked_up_so_it_leaks_nothing() {
        let (st, _, _) = get(&state(&["a"]), "/nope").await;
        assert_eq!(
            st, 403,
            "an unknown path is authorized first, so it leaks nothing"
        );
    }

    #[tokio::test]
    async fn the_masters_group_is_authorized_without_asking_the_apiserver() {
        let user = super::super::authn::User {
            name: "admin".into(),
            groups: vec!["system:masters".into()],
            ..Default::default()
        };
        let s = state(&["a"]);
        assert_eq!(
            s.authz.authorize(&user, "get", "/metrics").await,
            Ok(Decision::Allow)
        );
        assert!(route(&s, "/metrics", "").status().is_success());
        assert_eq!(
            route(&s, "/metrics", "").headers()[header::CONTENT_TYPE],
            "text/plain; version=0.0.4; charset=utf-8; escaping=underscores"
        );
    }
}
