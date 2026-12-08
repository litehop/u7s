//! Rejects namespaced writes whose body names a different namespace than the request path.
//!
//! Upstream returns 400 for a body `metadata.namespace` that differs from the URL; an empty
//! one is filled from the URL by the handlers. Enforcing it in one layer in front of every
//! route covers all present and future write handlers (built-ins, CRs, subresources, every
//! patch type and server-side apply) instead of relying on each handler to remember.

use axum::{
    body::Body,
    extract::Request,
    http::Method,
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{
    handlers::json_patch::{json_pointer_segments, ssa_body_to_json},
    status::Status,
};

const MISMATCH: &str =
    "the namespace of the provided object does not match the namespace sent on the request";

/// The namespace segment of a namespaced object-write path, or `None` for paths whose body is
/// not an object in that namespace (the Namespace object itself and its status/finalize
/// subresources, and the opaque proxy/exec/attach/portforward streams).
fn request_namespace(path: &str) -> Option<&str> {
    let mut seg = path.trim_start_matches('/').split('/');
    match seg.next()? {
        "api" => seg.next()?,
        "apis" => {
            seg.next()?;
            seg.next()?
        }
        _ => return None,
    };
    if seg.next()? != "namespaces" {
        return None;
    }
    let ns = seg.next()?;
    let rest: Vec<&str> = seg.collect();
    match rest.as_slice() {
        [] | ["status"] | ["finalize"] => None,
        [_, _, "proxy" | "exec" | "attach" | "portforward", ..] => None,
        _ => Some(ns),
    }
}

fn namespace_conflicts(meta_ns: &serde_json::Value, ns: &str) -> bool {
    match meta_ns {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.is_empty() && s != ns,
        _ => true,
    }
}

fn object_conflicts(obj: &serde_json::Value, ns: &str) -> bool {
    namespace_conflicts(&obj["metadata"]["namespace"], ns)
}

/// Whether a patch body would set `metadata.namespace` to something other than `ns`.
/// A merge/strategic patch (or apply configuration) is an object that must not carry a
/// different namespace; a JSON patch is judged per operation target. Clearing the namespace
/// is accepted like upstream, which defaults it from the request.
fn patch_conflicts(patch: &serde_json::Value, ns: &str) -> bool {
    let Some(ops) = patch.as_array() else {
        return object_conflicts(patch, ns);
    };
    ops.iter().any(|op| {
        let kind = op["op"].as_str().unwrap_or_default();
        // Only operations carrying a literal value can be judged statically. An emptied
        // namespace is defaulted from the URL and a copy/move source is only known once applied;
        // the patch handler enforces the URL namespace on the patched result either way.
        if !matches!(kind, "add" | "replace") {
            return false;
        }
        let Some(path) = op["path"].as_str() else {
            return false;
        };
        let segs = json_pointer_segments(path);
        let value = &op["value"];
        match segs.as_slice() {
            [] => !value.is_object() || object_conflicts(value, ns),
            [m] if m == "metadata" => {
                !value.is_object()
                    || value
                        .as_object()
                        .is_some_and(|o| o.contains_key("namespace"))
                        && namespace_conflicts(&value["namespace"], ns)
            }
            [m, n] if m == "metadata" && n == "namespace" => namespace_conflicts(value, ns),
            _ => false,
        }
    })
}

fn body_conflicts(method: &Method, content_type: &str, body: &[u8], ns: &str) -> bool {
    let is_patch = *method == Method::PATCH;
    let value = if content_type.contains("application/apply-patch+yaml") {
        ssa_body_to_json(body).ok()
    } else if content_type.starts_with("application/vnd.kubernetes.protobuf") {
        let raw = bytes::Bytes::copy_from_slice(body);
        crate::util::extract_body_quiet(&raw, content_type)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
    } else {
        serde_json::from_slice(body).ok()
    };
    let Some(value) = value else {
        // Unparseable bodies are the handler's to reject with its own precise error.
        return false;
    };
    if is_patch {
        patch_conflicts(&value, ns)
    } else {
        object_conflicts(&value, ns)
    }
}

/// Only an exceeded size limit is a 413; a body that timed out is a 504 Timeout, and any
/// other read failure (client reset) a 400, so clients are not told to shrink a body that
/// was merely slow.
fn read_error_response(err: &axum::Error) -> Response {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if e.is::<http_body_util::LengthLimitError>() {
            return crate::body_budget::too_large(crate::MAX_BODY_BYTES);
        }
        cur = e.source();
    }
    if crate::inflight::is_body_timeout(err) {
        return Status::gateway_timeout(
            "Timeout: request did not complete within the allotted timeout".into(),
        )
        .into_response();
    }
    Status::bad_request(format!("unable to read the request body: {err}")).into_response()
}

pub(crate) async fn guard(req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::POST | Method::PUT | Method::PATCH) {
        return next.run(req).await;
    }
    let Some(ns) = request_namespace(req.uri().path()).map(str::to_owned) else {
        return next.run(req).await;
    };
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, crate::MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return read_error_response(&e),
    };
    let content_type = crate::util::content_type(&parts.headers).to_owned();
    if body_conflicts(&parts.method, &content_type, &bytes, &ns) {
        return Status::bad_request(MISMATCH.into()).into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use serde_json::json;

    #[test]
    fn only_object_write_paths_are_guarded() {
        assert_eq!(request_namespace("/api/v1/namespaces/a/pods"), Some("a"));
        assert_eq!(
            request_namespace("/api/v1/namespaces/a/pods/p/binding"),
            Some("a")
        );
        assert_eq!(
            request_namespace("/apis/rbac.authorization.k8s.io/v1/namespaces/a/rolebindings/x"),
            Some("a")
        );
        // The Namespace object's own metadata has no metadata.namespace; proxy bodies are opaque
        // payloads for the backend, so a guard there would reject legitimate traffic.
        assert_eq!(request_namespace("/api/v1/namespaces/a"), None);
        assert_eq!(request_namespace("/api/v1/namespaces/a/finalize"), None);
        assert_eq!(
            request_namespace("/api/v1/namespaces/a/pods/p/proxy/x"),
            None
        );
        assert_eq!(request_namespace("/api/v1/pods"), None);
    }

    #[test]
    fn json_patch_cannot_retarget_namespace() {
        let c = |p: serde_json::Value| patch_conflicts(&p, "a");
        assert!(c(
            json!([{"op":"replace","path":"/metadata/namespace","value":"b"}])
        ));
        assert!(c(
            json!([{"op":"add","path":"/metadata/namespace","value":7}])
        ));
        assert!(c(
            json!([{"op":"replace","path":"/metadata","value":{"namespace":"b"}}])
        ));
        assert!(c(
            json!([{"op":"replace","path":"","value":{"metadata":{"namespace":"b"}}}])
        ));
        assert!(!c(
            json!([{"op":"replace","path":"/metadata/namespace","value":"a"}])
        ));
        assert!(!c(
            json!([{"op":"add","path":"/metadata/labels/x","value":"b"}])
        ));
        // Upstream defaults an emptied namespace from the request, so none of these may be
        // refused; copy/move sources are only known after the patch is applied.
        for accepted in [
            json!([{"op":"remove","path":"/metadata/namespace"}]),
            json!([{"op":"replace","path":"/metadata/namespace","value":""}]),
            json!([{"op":"replace","path":"/metadata/namespace","value":null}]),
            json!([{"op":"replace","path":"/metadata","value":{"name":"x","namespace":"a"}}]),
            json!([{"op":"copy","from":"/data/x","path":"/metadata/namespace"}]),
            json!([{"op":"move","from":"/data/x","path":"/metadata/namespace"}]),
            // Non-object values on non-add/replace ops would conflict if the op-kind gate were
            // removed; the handler judges the patched result instead.
            json!([{"op":"test","path":"/metadata","value":"x"}]),
            json!([{"op":"test","path":"","value":"x"}]),
            json!([{"op":"remove","path":"/metadata"}]),
            json!([{"op":"remove","path":""}]),
            json!([{"op":"move","from":"/data/x","path":"/metadata","value":"x"}]),
        ] {
            assert!(!c(accepted.clone()), "{accepted}");
        }
    }

    #[test]
    fn merge_patch_cannot_change_namespace_but_may_clear_it() {
        let c = |p: serde_json::Value| patch_conflicts(&p, "a");
        assert!(c(json!({"metadata":{"namespace":"b"}})));
        assert!(!c(json!({"metadata":{"namespace":null}})));
        assert!(
            !c(json!({"metadata":null})),
            "erasing metadata is the patch handler's name-mismatch 400, not a namespace mismatch"
        );
        assert!(!c(json!({"metadata":{"namespace":"a","labels":{"x":"y"}}})));
        assert!(!c(json!({"data":{"namespace":"b"}})));
    }

    /// The guard must read a block-style YAML apply body itself: a flow-only parse would let a
    /// multi-line apply configuration carry a foreign namespace past it.
    #[test]
    fn multiline_yaml_apply_body_is_inspected_for_a_foreign_namespace() {
        let yaml = |ns: &str| {
            format!(
                "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cm\n  labels:\n    k: v\n  namespace: {ns}\ndata:\n  x: b\n"
            )
        };
        let ct = "application/apply-patch+yaml";
        assert!(body_conflicts(
            &Method::PATCH,
            ct,
            yaml("b").as_bytes(),
            "a"
        ));
        assert!(!body_conflicts(
            &Method::PATCH,
            ct,
            yaml("a").as_bytes(),
            "a"
        ));
    }

    #[tokio::test]
    async fn oversize_namespaced_write_gets_a_protobuf_413_status_for_a_protobuf_client() {
        use tower::ServiceExt as _;
        let router = axum::Router::new()
            .fallback(|| async { StatusCode::CREATED })
            .layer(axum::middleware::from_fn(guard))
            .layer(axum::middleware::from_fn(
                crate::status_negotiation::negotiate_errors,
            ));
        let req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/api/v1/namespaces/a/configmaps")
            .header("accept", "application/vnd.kubernetes.protobuf")
            .body(Body::from(vec![b'x'; crate::MAX_BODY_BYTES + 1]))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        crate::status_negotiation::tests::assert_oversize_status_is_protobuf(resp).await;
    }

    #[tokio::test]
    async fn only_an_exceeded_limit_is_413_and_a_stalled_body_is_504() {
        let over = axum::body::to_bytes(Body::from(vec![0u8; 8]), 4)
            .await
            .unwrap_err();
        assert_eq!(
            read_error_response(&over).status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        let stalled = Body::from_stream(futures_util::stream::once(async {
            Err::<bytes::Bytes, _>(crate::inflight::BodyReadTimedOut)
        }));
        let timeout = axum::body::to_bytes(stalled, 1024).await.unwrap_err();
        assert_eq!(
            read_error_response(&timeout).status(),
            StatusCode::GATEWAY_TIMEOUT,
            "a slow body must not tell the client its body was too large"
        );

        let reset = Body::from_stream(futures_util::stream::once(async {
            Err::<bytes::Bytes, _>(std::io::Error::other("reset"))
        }));
        let reset = axum::body::to_bytes(reset, 1024).await.unwrap_err();
        assert_eq!(
            read_error_response(&reset).status(),
            StatusCode::BAD_REQUEST
        );
    }

    mod routed {
        use super::*;
        use crate::handlers::test_support::{install_namespaced_crd, make_state, seed_namespace};
        use crate::rbac::AuthzRequest;
        use axum::http::{header::CONTENT_TYPE, Request};
        use tower::ServiceExt as _;

        const RBAC: &str = "rbac.authorization.k8s.io";

        async fn send(
            state: &crate::state::AppState,
            method: &str,
            uri: &str,
            content_type: &str,
            body: serde_json::Value,
        ) -> (StatusCode, serde_json::Value) {
            let app =
                crate::build_router(state.clone()).layer(axum::Extension(crate::auth::UserInfo {
                    username: "carol".into(),
                    ..Default::default()
                }));
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(CONTENT_TYPE, content_type)
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }

        fn rolebinding(meta_ns: Option<&str>) -> serde_json::Value {
            let mut meta = json!({"name": "rb"});
            if let Some(ns) = meta_ns {
                meta["namespace"] = json!(ns);
            }
            json!({"apiVersion": format!("{RBAC}/v1"), "kind": "RoleBinding", "metadata": meta,
                   "subjects": [{"kind": "User", "name": "carol"}],
                   "roleRef": {"apiGroup": RBAC, "kind": "Role", "name": "r"}})
        }

        fn assert_mismatch(r: (StatusCode, serde_json::Value), what: &str) {
            assert_eq!(
                r.0,
                StatusCode::BAD_REQUEST,
                "{what}: a body naming another namespace must be rejected, else a namespace \
                 admin writes objects (e.g. RoleBindings) into kube-system: {}",
                r.1
            );
            assert_eq!(r.1["message"], MISMATCH, "{what}");
        }

        #[tokio::test]
        async fn rolebinding_body_namespace_mismatch_rejected_on_every_write_verb() {
            let state = make_state();
            seed_namespace(&state, "a").await;
            let url = format!("/apis/{RBAC}/v1/namespaces/a/rolebindings");
            let json_ct = "application/json";
            assert_mismatch(
                send(
                    &state,
                    "POST",
                    &url,
                    json_ct,
                    rolebinding(Some("kube-system")),
                )
                .await,
                "create",
            );
            let named = format!("{url}/rb");
            assert_mismatch(
                send(
                    &state,
                    "PUT",
                    &named,
                    json_ct,
                    rolebinding(Some("kube-system")),
                )
                .await,
                "update/create-via-PUT",
            );
            let ns_patch = json!({"metadata": {"namespace": "kube-system"}});
            assert_mismatch(
                send(
                    &state,
                    "PATCH",
                    &named,
                    "application/merge-patch+json",
                    ns_patch.clone(),
                )
                .await,
                "JSON merge patch",
            );
            assert_mismatch(
                send(
                    &state,
                    "PATCH",
                    &named,
                    "application/strategic-merge-patch+json",
                    ns_patch,
                )
                .await,
                "strategic merge patch",
            );
            assert_mismatch(
                send(
                    &state,
                    "PATCH",
                    &named,
                    "application/json-patch+json",
                    json!([{"op": "replace", "path": "/metadata/namespace", "value": "kube-system"}]),
                )
                .await,
                "JSON patch",
            );
            assert_mismatch(
                send(
                    &state,
                    "PATCH",
                    &format!("{named}?fieldManager=m"),
                    "application/apply-patch+yaml",
                    rolebinding(Some("kube-system")),
                )
                .await,
                "server-side apply",
            );
        }

        #[tokio::test]
        async fn body_namespace_mismatch_rejected_for_custom_resources_and_subresources() {
            let state = make_state();
            seed_namespace(&state, "a").await;
            install_namespaced_crd(&state, "ex.io", "v1", "widgets", "Widget").await;
            let cr = json!({"apiVersion": "ex.io/v1", "kind": "Widget",
                            "metadata": {"name": "w", "namespace": "kube-system"}});
            let base = "/apis/ex.io/v1/namespaces/a/widgets";
            assert_mismatch(
                send(&state, "POST", base, "application/json", cr.clone()).await,
                "CR create",
            );
            assert_mismatch(
                send(
                    &state,
                    "PUT",
                    &format!("{base}/w"),
                    "application/json",
                    cr.clone(),
                )
                .await,
                "CR update",
            );
            assert_mismatch(
                send(
                    &state,
                    "PUT",
                    &format!("{base}/w/status"),
                    "application/json",
                    cr.clone(),
                )
                .await,
                "CR status",
            );
            assert_mismatch(
                send(
                    &state,
                    "PATCH",
                    &format!("{base}/w"),
                    "application/apply-patch+yaml",
                    cr,
                )
                .await,
                "CR apply",
            );
            let binding = json!({"apiVersion": "v1", "kind": "Binding",
                "metadata": {"name": "p", "namespace": "kube-system"},
                "target": {"kind": "Node", "name": "n"}});
            assert_mismatch(
                send(
                    &state,
                    "POST",
                    "/api/v1/namespaces/a/pods/p/binding",
                    "application/json",
                    binding,
                )
                .await,
                "pods/binding subresource",
            );
        }

        fn ld(field: u8, data: &[u8]) -> Vec<u8> {
            let mut out = vec![(field << 3) | 2];
            let mut n = data.len();
            while n >= 0x80 {
                out.push((n & 0x7f) as u8 | 0x80);
                n >>= 7;
            }
            out.push(n as u8);
            out.extend_from_slice(data);
            out
        }

        fn envelope(kind: &str, raw: &[u8]) -> Vec<u8> {
            let mut type_meta = ld(1, b"ex.io/v1");
            type_meta.extend(ld(2, kind.as_bytes()));
            let mut out = vec![0x6b, 0x38, 0x73, 0x00];
            out.extend(ld(1, &type_meta));
            out.extend(ld(2, raw));
            out.extend(ld(4, b"application/json"));
            out
        }

        /// The guard decodes a protobuf body once while the CR handler decodes again, so an
        /// envelope nested in a JSON-typed envelope used to slip a foreign
        /// `metadata.namespace` past the guard and into storage.
        #[tokio::test]
        async fn nested_protobuf_envelope_cannot_smuggle_foreign_namespace_into_cr_replace() {
            let state = make_state();
            seed_namespace(&state, "a").await;
            install_namespaced_crd(&state, "ex.io", "v1", "widgets", "Widget").await;
            let url = "/apis/ex.io/v1/namespaces/a/widgets";
            let (status, body) = send(
                &state,
                "POST",
                url,
                "application/json",
                json!({"apiVersion": "ex.io/v1", "kind": "Widget", "metadata": {"name": "w"}}),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");

            let inner = envelope(
                "Widget",
                br#"{"apiVersion":"ex.io/v1","kind":"Widget","metadata":{"name":"w","namespace":"kube-system"}}"#,
            );
            let outer = envelope("Widget", &inner);
            let app =
                crate::build_router(state.clone()).layer(axum::Extension(crate::auth::UserInfo {
                    username: "carol".into(),
                    ..Default::default()
                }));
            use tower::ServiceExt as _;
            let resp = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("PUT")
                        .uri(format!("{url}/w"))
                        .header(
                            axum::http::header::CONTENT_TYPE,
                            "application/vnd.kubernetes.protobuf",
                        )
                        .body(Body::from(outer))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "a nested envelope must be refused, not unwrapped past the namespace guard"
            );
            let (status, got) = send(
                &state,
                "GET",
                &format!("{url}/w"),
                "application/json",
                json!({}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{got}");
            assert_eq!(
                got["metadata"]["namespace"], "a",
                "the stored CR must keep the URL namespace"
            );
        }

        #[tokio::test]
        async fn empty_or_matching_body_namespace_is_accepted_and_stamped_from_the_url() {
            let state = make_state();
            seed_namespace(&state, "a").await;
            for meta_ns in [None, Some(""), Some("a")] {
                let mut cm = json!({"apiVersion": "v1", "kind": "ConfigMap",
                                    "metadata": {"name": format!("cm-{}", meta_ns.unwrap_or("none").len())}});
                if let Some(ns) = meta_ns {
                    cm["metadata"]["namespace"] = json!(ns);
                }
                let (status, body) = send(
                    &state,
                    "POST",
                    "/api/v1/namespaces/a/configmaps",
                    "application/json",
                    cm,
                )
                .await;
                assert_eq!(status, StatusCode::CREATED, "{meta_ns:?}: {body}");
                assert_eq!(
                    body["metadata"]["namespace"], "a",
                    "{meta_ns:?}: an omitted namespace must be filled from the URL"
                );
            }
        }

        async fn stored_namespace(state: &crate::state::AppState, ns: &str, name: &str) -> String {
            let (status, got) = send(
                state,
                "GET",
                &format!("/api/v1/namespaces/{ns}/configmaps/{name}"),
                "application/json",
                json!({}),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{got}");
            got["metadata"]["namespace"].as_str().unwrap().to_owned()
        }

        async fn seed_configmap(state: &crate::state::AppState) {
            seed_namespace(state, "a").await;
            seed_namespace(state, "b").await;
            let (status, body) = send(
                state,
                "POST",
                "/api/v1/namespaces/a/configmaps",
                "application/json",
                json!({"apiVersion": "v1", "kind": "ConfigMap",
                       "metadata": {"name": "cm"}, "data": {"x": "b"}}),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }

        async fn send_raw(
            state: &crate::state::AppState,
            method: &str,
            uri: &str,
            content_type: &str,
            body: Vec<u8>,
        ) -> (StatusCode, serde_json::Value) {
            let app =
                crate::build_router(state.clone()).layer(axum::Extension(crate::auth::UserInfo {
                    username: "carol".into(),
                    ..Default::default()
                }));
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header(CONTENT_TYPE, content_type)
                .body(Body::from(body))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap_or_default())
        }

        /// Every PATCH form must leave the object in the URL namespace: rejected with the
        /// mismatch 400, or accepted with the namespace restored from the URL (upstream fills an
        /// emptied namespace from the request). None may move the object to another namespace.
        #[tokio::test]
        async fn no_patch_form_can_move_a_namespaced_object_into_another_namespace() {
            let state = make_state();
            seed_configmap(&state).await;
            let url = "/api/v1/namespaces/a/configmaps/cm?fieldManager=m";
            let jp = "application/json-patch+json";
            let merge = "application/merge-patch+json";
            let sm = "application/strategic-merge-patch+json";
            let forms: Vec<(&str, &str, serde_json::Value, bool)> = vec![
                (
                    "json-patch replace",
                    jp,
                    json!([{"op":"replace","path":"/metadata/namespace","value":"b"}]),
                    true,
                ),
                (
                    "json-patch remove",
                    jp,
                    json!([{"op":"remove","path":"/metadata/namespace"}]),
                    false,
                ),
                (
                    "json-patch replace namespace with empty string",
                    jp,
                    json!([{"op":"replace","path":"/metadata/namespace","value":""}]),
                    false,
                ),
                (
                    "json-patch replace namespace with the URL namespace",
                    jp,
                    json!([{"op":"replace","path":"/metadata/namespace","value":"a"}]),
                    false,
                ),
                (
                    "json-patch metadata replaced with the URL namespace",
                    jp,
                    json!([{"op":"replace","path":"/metadata","value":{"name":"cm","namespace":"a"}}]),
                    false,
                ),
                (
                    "merge patch null namespace",
                    merge,
                    json!({"metadata":{"namespace":null}}),
                    false,
                ),
                (
                    "json-patch copy of a foreign namespace string",
                    jp,
                    json!([{"op":"copy","from":"/data/x","path":"/metadata/namespace"}]),
                    true,
                ),
                (
                    "json-patch move of a foreign namespace string in",
                    jp,
                    json!([{"op":"move","from":"/data/x","path":"/metadata/namespace"}]),
                    true,
                ),
                (
                    "json-patch move of the namespace away",
                    jp,
                    json!([{"op":"move","from":"/metadata/namespace","path":"/data/ns"}]),
                    false,
                ),
                (
                    "json-patch metadata replaced without namespace",
                    jp,
                    json!([{"op":"replace","path":"/metadata","value":{"name":"cm"}}]),
                    false,
                ),
                (
                    "merge patch foreign namespace",
                    merge,
                    json!({"metadata":{"namespace":"b"}}),
                    true,
                ),
                (
                    "merge patch metadata without namespace",
                    merge,
                    json!({"metadata":{"name":"cm","labels":{"k":"v"}}}),
                    false,
                ),
                (
                    "strategic patch foreign namespace",
                    sm,
                    json!({"metadata":{"namespace":"b"}}),
                    true,
                ),
                (
                    "strategic $patch: replace with foreign namespace",
                    sm,
                    json!({"metadata":{"$patch":"replace","name":"cm","namespace":"b"}}),
                    true,
                ),
                (
                    "strategic $patch: replace dropping namespace",
                    sm,
                    json!({"metadata":{"$patch":"replace","name":"cm"}}),
                    false,
                ),
                (
                    "server-side apply foreign namespace",
                    "application/apply-patch+yaml",
                    json!({"apiVersion":"v1","kind":"ConfigMap",
                           "metadata":{"name":"cm","namespace":"b"}}),
                    true,
                ),
            ];
            for (what, ct, patch, rejected) in forms {
                let (status, body) = send(&state, "PATCH", url, ct, patch).await;
                if rejected {
                    assert_mismatch((status, body), what);
                } else {
                    assert_eq!(status, StatusCode::OK, "{what}: {body}");
                }
                assert_eq!(
                    stored_namespace(&state, "a", "cm").await,
                    "a",
                    "{what}: the object must stay in the URL namespace"
                );
            }
            let (status, _) = send(
                &state,
                "GET",
                "/api/v1/namespaces/b/configmaps/cm",
                "application/json",
                json!({}),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "no patch form may have materialised the object in namespace b"
            );
        }

        /// Erasing metadata leaves the patched object with an empty name; upstream checkName
        /// answers 400 with the name text, so a client must not be told about a namespace.
        #[tokio::test]
        async fn patches_erasing_metadata_get_upstreams_name_mismatch_400() {
            let state = make_state();
            seed_configmap(&state).await;
            let url = "/api/v1/namespaces/a/configmaps/cm?fieldManager=m";
            let forms = [
                (
                    "merge patch metadata null",
                    "application/merge-patch+json",
                    json!({"metadata":null}),
                ),
                (
                    "strategic $patch: delete on metadata",
                    "application/strategic-merge-patch+json",
                    json!({"metadata":{"$patch":"delete"}}),
                ),
                (
                    "json-patch remove /metadata",
                    "application/json-patch+json",
                    json!([{"op":"remove","path":"/metadata"}]),
                ),
            ];
            for (what, ct, patch) in forms {
                let (status, body) = send(&state, "PATCH", url, ct, patch).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{what}: {body}");
                assert_eq!(
                    body["message"],
                    "the name of the object () does not match the name on the URL (cm)",
                    "{what}"
                );
                assert_eq!(stored_namespace(&state, "a", "cm").await, "a", "{what}");
            }
        }

        #[tokio::test]
        async fn protobuf_body_cannot_smuggle_a_foreign_namespace() {
            let state = make_state();
            seed_namespace(&state, "a").await;
            install_namespaced_crd(&state, "ex.io", "v1", "widgets", "Widget").await;
            let raw = br#"{"apiVersion":"ex.io/v1","kind":"Widget","metadata":{"name":"w","namespace":"b"}}"#;
            let r = send_raw(
                &state,
                "POST",
                "/apis/ex.io/v1/namespaces/a/widgets",
                "application/vnd.kubernetes.protobuf",
                envelope("Widget", raw),
            )
            .await;
            assert_mismatch(r, "protobuf create");
        }

        #[tokio::test]
        async fn namespace_admin_cannot_bind_a_clusterrole_in_another_namespace() {
            let state = make_state();
            seed_namespace(&state, "a").await;
            seed_namespace(&state, "b").await;
            let idx = &state.rbac_index;
            idx.apply_object(
                &format!("/apis/{RBAC}/v1/namespaces/a/roles/carol-role"),
                &json!({"rules": [
                    {"apiGroups": [RBAC], "resources": ["rolebindings"], "verbs": ["create"]},
                    {"apiGroups": [""], "resources": ["secrets"], "verbs": ["get"]}]}),
            );
            idx.apply_object(
                &format!("/apis/{RBAC}/v1/namespaces/a/rolebindings/carol-rb"),
                &json!({"subjects": [{"kind": "User", "name": "carol"}],
                        "roleRef": {"apiGroup": RBAC, "kind": "Role", "name": "carol-role"}}),
            );
            idx.apply_object(
                &format!("/apis/{RBAC}/v1/clusterroles/secret-reader"),
                &json!({"rules": [{"apiGroups": [""], "resources": ["secrets"], "verbs": ["get"]}]}),
            );
            // Top-level `namespace` (not metadata.namespace) is what the RBAC index used to trust.
            let mut evil = rolebinding(None);
            evil["metadata"]["name"] = json!("evil");
            evil["namespace"] = json!("b");
            evil["roleRef"] =
                json!({"apiGroup": RBAC, "kind": "ClusterRole", "name": "secret-reader"});
            let (status, body) = send(
                &state,
                "POST",
                &format!("/apis/{RBAC}/v1/namespaces/a/rolebindings"),
                "application/json",
                evil,
            )
            .await;
            assert!(status.is_success(), "{status} {body}");
            let req = |ns| AuthzRequest {
                username: "carol",
                groups: &[],
                verb: "get",
                api_group: "",
                resource: "secrets",
                subresource: "",
                namespace: Some(ns),
                name: Some("x"),
                non_resource_url: None,
            };
            assert!(
                idx.is_allowed(&req("a")),
                "binding must apply in the URL namespace"
            );
            assert!(
                !idx.is_allowed(&req("b")),
                "a RoleBinding created in ns a must never grant rights in ns b"
            );
        }
    }
}
