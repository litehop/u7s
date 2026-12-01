//! Collection LIST pagination through the router, for every list entry path: a continue token
//! may only page the collection it was minted for, and selector-filtered pages are filled to
//! `limit` the way etcd3 `GetList` fills them.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Extension, Router,
};
use base64::Engine;
use bytes::Bytes;
use serde_json::{json, Value};
use tower::ServiceExt;
use u7s_store::{SqliteStore, Store};

use crate::handlers::test_support::{
    install_crd, install_namespaced_crd, make_state_with_store, seed_namespace,
};

/// A cluster-scoped list entry path. Objects `o-1` and `o-2` carry `keep=yes`; `o-0` does not.
struct ClusterPath {
    label: &'static str,
    url: &'static str,
    key: fn(&str) -> String,
    body: fn(&str, bool) -> Value,
}

fn cluster_body(kind: &'static str, api_version: &'static str, name: &str, marked: bool) -> Value {
    let mut obj = json!({
        "apiVersion": api_version, "kind": kind, "metadata": {"name": name},
    });
    if marked {
        obj["metadata"]["labels"] = json!({"keep": "yes"});
    }
    obj
}

const CLUSTER_PATHS: &[ClusterPath] = &[
    ClusterPath {
        label: "namespaces (list_namespaces)",
        url: "/api/v1/namespaces",
        key: |n| format!("/registry/namespaces/{n}"),
        body: |n, m| cluster_body("Namespace", "v1", n, m),
    },
    ClusterPath {
        label: "customresourcedefinitions (list_crds)",
        url: "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
        key: |n| format!("/registry/apiextensions.k8s.io/customresourcedefinitions/{n}"),
        body: |n, m| cluster_body("CustomResourceDefinition", "apiextensions.k8s.io/v1", n, m),
    },
    ClusterPath {
        label: "cluster-scoped custom resource (list_cr)",
        url: "/apis/cl.io/v1/gadgets",
        key: |n| format!("/registry/cr/cl.io/gadgets/{n}"),
        body: |n, m| cluster_body("Gadget", "cl.io/v1", n, m),
    },
];

/// One list entry path: how to build its URLs and the stored objects it serves.
struct Path {
    label: &'static str,
    /// URL of the namespaced collection (`{ns}` substituted).
    namespaced: &'static str,
    /// URL of the cluster-wide collection; `None` for cluster-scoped kinds.
    cluster_wide: Option<&'static str>,
    /// Store key of object `name` in `ns`.
    key: fn(&str, &str) -> String,
    body: fn(&str, &str, bool) -> Value,
}

fn namespaced_body(
    kind: &'static str,
    api_version: &'static str,
) -> impl Fn(&str, &str, bool) -> Value {
    move |ns, name, marked| {
        let mut obj = json!({
            "apiVersion": api_version, "kind": kind,
            "metadata": {"name": name, "namespace": ns},
        });
        if marked {
            obj["metadata"]["labels"] = json!({"keep": "yes"});
        }
        obj
    }
}

fn pod_body(ns: &str, name: &str, marked: bool) -> Value {
    let mut obj = namespaced_body("Pod", "v1")(ns, name, marked);
    obj["spec"] = json!({"containers": [{"name": "c", "image": "busybox"}]});
    obj["status"] = json!({"phase": if marked { "Running" } else { "Pending" }});
    obj
}

const PATHS: &[Path] = &[
    Path {
        label: "pods (list_pods + core_list_resource)",
        namespaced: "/api/v1/namespaces/{ns}/pods",
        cluster_wide: Some("/api/v1/pods"),
        key: |ns, n| format!("/registry/pods/{ns}/{n}"),
        body: pod_body,
    },
    Path {
        label: "configmaps (core_list_namespaced_resource -> list_resource)",
        namespaced: "/api/v1/namespaces/{ns}/configmaps",
        cluster_wide: Some("/api/v1/configmaps"),
        key: |ns, n| format!("/registry/configmaps/{ns}/{n}"),
        body: |ns, n, m| namespaced_body("ConfigMap", "v1")(ns, n, m),
    },
    Path {
        label: "deployments (list_namespaced_resource / list_resource)",
        namespaced: "/apis/apps/v1/namespaces/{ns}/deployments",
        cluster_wide: Some("/apis/apps/v1/deployments"),
        key: |ns, n| format!("/registry/apps/deployments/{ns}/{n}"),
        body: |ns, n, m| namespaced_body("Deployment", "apps/v1")(ns, n, m),
    },
    Path {
        label: "custom resource (list_cr_namespaced / list_cr)",
        namespaced: "/apis/ex.io/v1/namespaces/{ns}/widgets",
        cluster_wide: Some("/apis/ex.io/v1/widgets"),
        key: |ns, n| format!("/registry/cr/ex.io/widgets/{ns}/{n}"),
        body: |ns, n, m| namespaced_body("Widget", "ex.io/v1")(ns, n, m),
    },
];

async fn fixture() -> (Router, Arc<SqliteStore>) {
    let store = Arc::new(SqliteStore::new(":memory:").expect("in-memory store"));
    let state = make_state_with_store(store.clone());
    seed_namespace(&state, "ns-a").await;
    seed_namespace(&state, "ns-b").await;
    install_namespaced_crd(&state, "ex.io", "v1", "widgets", "Widget").await;
    for p in PATHS {
        for ns in ["ns-a", "ns-b"] {
            for i in 0..3 {
                // Item 0 of each namespace is the one selectors exclude.
                let obj = (p.body)(ns, &format!("o-{i}"), i != 0);
                store
                    .put(
                        &(p.key)(ns, &format!("o-{i}")),
                        Bytes::from(serde_json::to_vec(&obj).unwrap()),
                        None,
                    )
                    .await
                    .unwrap();
            }
        }
    }
    install_crd(
        &state,
        "cl.io",
        "v1",
        "gadgets",
        "Gadget",
        "Cluster",
        &[".spec.host"],
    )
    .await;
    for p in CLUSTER_PATHS {
        for i in 0..3 {
            let obj = (p.body)(&format!("o-{i}"), i != 0);
            store
                .put(
                    &(p.key)(&format!("o-{i}")),
                    Bytes::from(serde_json::to_vec(&obj).unwrap()),
                    None,
                )
                .await
                .unwrap();
        }
    }
    use crate::handlers::{core, crd, csr, namespaces, pods, resource};
    let app = Router::new()
        .route("/api/v1/namespaces", get(namespaces::list_namespaces))
        .route(
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
            get(crd::list_crds),
        )
        .route("/api/v1/namespaces/{ns}/pods", get(pods::list_pods))
        .route("/api/v1/{resource}", get(core::core_list_resource))
        .route(
            "/api/v1/namespaces/{ns}/{resource}",
            get(core::core_list_namespaced_resource),
        )
        .route(
            "/apis/certificates.k8s.io/v1/certificatesigningrequests",
            get(csr::list_csr),
        )
        .route(
            "/apis/{group}/{version}/{resource}",
            get(resource::list_resource),
        )
        .route(
            "/apis/{group}/{version}/namespaces/{ns}/{resource}",
            get(resource::list_namespaced_resource),
        )
        .layer(Extension(crate::auth::UserInfo {
            username: "admin".into(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        }))
        .with_state(state);
    (app, store)
}

async fn get_raw(app: &Router, uri: &str) -> (StatusCode, Value) {
    let resp = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn get_ok(app: &Router, uri: &str) -> Value {
    let (status, body) = get_raw(app, uri).await;
    assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
    body
}

fn names(list: &Value) -> Vec<String> {
    list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["metadata"]["name"].as_str().unwrap().to_string())
        .collect()
}

fn token(list: &Value) -> Option<String> {
    list["metadata"]["continue"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

fn ns_url(p: &Path, ns: &str) -> String {
    p.namespaced.replace("{ns}", ns)
}

fn assert_out_of_range(status: StatusCode, body: &Value, what: &str) {
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{what}: a token for another collection must be a 400, not a silent restart or an empty \
         page that makes the client believe it finished: {body}"
    );
    assert_eq!(body["reason"], "BadRequest", "{what}: {body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("invalid continue token"),
        "{what}: message must follow upstream's `invalid continue token: ...` form: {body}"
    );
}

/// A namespace-A token replayed on namespace B used to restart B at its top (so the client sees
/// duplicates and never finishes), and B's token on A could return an empty page.
#[tokio::test]
async fn token_minted_for_another_namespace_is_rejected_in_both_directions() {
    let (app, _store) = fixture().await;
    for p in PATHS {
        for (from, to) in [("ns-a", "ns-b"), ("ns-b", "ns-a")] {
            let page = get_ok(&app, &format!("{}?limit=1", ns_url(p, from))).await;
            let t = token(&page).expect("1 of 3 objects must leave a continue token");
            let (status, body) =
                get_raw(&app, &format!("{}?limit=1&continue={t}", ns_url(p, to))).await;
            assert_out_of_range(status, &body, &format!("{}: {from} token on {to}", p.label));
        }
    }
}

/// A cluster-wide token whose cursor sits in namespace B cannot page namespace A, but the same
/// token still pages the cluster-wide list it came from (the guard must not break paging).
#[tokio::test]
async fn cluster_wide_token_cannot_page_a_namespace_it_is_not_inside() {
    let (app, _store) = fixture().await;
    for p in PATHS {
        let url = p.cluster_wide.unwrap();
        // 6 objects sorted ns-a/* then ns-b/*: the 4th lies in ns-b.
        let page = get_ok(&app, &format!("{url}?limit=4")).await;
        assert_eq!(names(&page).len(), 4, "{}", p.label);
        let t = token(&page).expect("4 of 6 objects must leave a continue token");

        let (status, body) =
            get_raw(&app, &format!("{}?limit=4&continue={t}", ns_url(p, "ns-a"))).await;
        assert_out_of_range(status, &body, p.label);

        let rest = get_ok(&app, &format!("{url}?limit=4&continue={t}")).await;
        assert_eq!(
            names(&rest).len(),
            2,
            "{}: the token's own cluster-wide list must still resume after the cursor",
            p.label
        );
        assert_eq!(
            rest["metadata"]["resourceVersion"],
            page["metadata"]["resourceVersion"]
        );
    }
}

/// A namespaced token's key is inside the cluster-wide prefix, so it resumes the cluster-wide
/// list after that key rather than failing; nothing before the cursor is returned again.
#[tokio::test]
async fn namespaced_token_on_cluster_wide_list_resumes_after_its_cursor() {
    let (app, _store) = fixture().await;
    for p in PATHS {
        let page = get_ok(&app, &format!("{}?limit=1", ns_url(p, "ns-a"))).await;
        let t = token(&page).unwrap();
        let rest = get_ok(&app, &format!("{}?continue={t}", p.cluster_wide.unwrap())).await;
        assert_eq!(
            names(&rest).len(),
            5,
            "{}: 6 objects minus the one already served",
            p.label
        );
    }
}

/// Moving the cursor into another namespace without the signing key must fail verification
/// (410, the existing contract for unverifiable tokens), never reach the store.
#[tokio::test]
async fn tampered_token_key_fails_signature_verification() {
    let (app, _store) = fixture().await;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    for p in PATHS {
        let page = get_ok(&app, &format!("{}?limit=1", ns_url(p, "ns-a"))).await;
        let t = token(&page).unwrap();
        let (payload, sig) = t.split_once('.').unwrap();
        let payload = String::from_utf8(b64.decode(payload).unwrap()).unwrap();
        let forged = format!(
            "{}.{sig}",
            b64.encode(payload.replace("/ns-a/", "/ns-b/").as_bytes())
        );
        let (status, body) = get_raw(
            &app,
            &format!("{}?limit=1&continue={forged}", ns_url(p, "ns-b")),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{}: {body}", p.label);
        assert_eq!(body["reason"], "Expired", "{}", p.label);
    }
}

/// CSRs are cluster-scoped and served by their own handler; a token minted for any other
/// collection must not page them.
#[tokio::test]
async fn csr_list_rejects_token_minted_for_another_collection() {
    let (app, _store) = fixture().await;
    let page = get_ok(&app, "/api/v1/namespaces/ns-a/configmaps?limit=1").await;
    let t = token(&page).unwrap();
    let (status, body) = get_raw(
        &app,
        &format!("/apis/certificates.k8s.io/v1/certificatesigningrequests?limit=1&continue={t}"),
    )
    .await;
    assert_out_of_range(status, &body, "csr");
}

/// Every path pages a namespace to completion with no gaps or repeats, with one pinned
/// resourceVersion (the control for the guard: legitimate walks are untouched).
#[tokio::test]
async fn paging_a_namespace_walks_every_object_once() {
    let (app, _store) = fixture().await;
    for p in PATHS {
        let mut seen = vec![];
        let mut cont = String::new();
        let mut rv = None;
        loop {
            let page = get_ok(&app, &format!("{}?limit=2{cont}", ns_url(p, "ns-b"))).await;
            seen.extend(names(&page));
            assert_eq!(
                *rv.get_or_insert(page["metadata"]["resourceVersion"].clone()),
                page["metadata"]["resourceVersion"],
                "{}",
                p.label
            );
            match token(&page) {
                Some(t) => cont = format!("&continue={t}"),
                None => break,
            }
        }
        assert_eq!(seen, ["o-0", "o-1", "o-2"], "{}", p.label);
    }
}

/// Items 1 and 2 match, item 0 does not. Upstream fills a filtered page to `limit` matches
/// (etcd3 `GetList` keeps fetching), so the first page is never an empty page that still
/// carries a continue token — clients treat such a page as "no more results" only when the
/// token is absent and would otherwise loop over empty pages.
#[tokio::test]
async fn label_selector_pages_are_filled_to_limit() {
    let (app, _store) = fixture().await;
    for p in PATHS.iter() {
        let url = ns_url(p, "ns-a");
        let first = get_ok(&app, &format!("{url}?limit=1&labelSelector=keep%3Dyes")).await;
        assert_eq!(names(&first), ["o-1"], "{}", p.label);
        let t = token(&first).expect("o-2 still matches, so a continue token is due");
        assert!(
            first["metadata"].get("remainingItemCount").is_none(),
            "{}: unexamined items' matches are unknown, so no remainingItemCount",
            p.label
        );
        let second = get_ok(
            &app,
            &format!("{url}?limit=1&labelSelector=keep%3Dyes&continue={t}"),
        )
        .await;
        assert_eq!(names(&second), ["o-2"], "{}", p.label);
        assert!(token(&second).is_none(), "{}", p.label);
    }
}

/// Label and field selectors together, over the namespaced and cluster-wide pod lists: the
/// field selector is one the store cannot index, so it is evaluated after the store page.
#[tokio::test]
async fn label_and_field_selectors_with_limit_fill_each_page() {
    let (app, _store) = fixture().await;
    for url in ["/api/v1/namespaces/ns-a/pods", "/api/v1/pods"] {
        let q = "labelSelector=keep%3Dyes&fieldSelector=status.phase%3DRunning";
        let mut seen = vec![];
        let mut cont = String::new();
        let mut pages = 0;
        loop {
            let page = get_ok(&app, &format!("{url}?limit=1&{q}{cont}")).await;
            pages += 1;
            assert_eq!(
                names(&page).len(),
                1,
                "{url}: page {pages} must hold exactly `limit` matches"
            );
            seen.extend(names(&page));
            match token(&page) {
                Some(t) => cont = format!("&continue={t}"),
                None => break,
            }
        }
        let expect = if url == "/api/v1/pods" { 4 } else { 2 };
        assert_eq!(seen.len(), expect, "{url}: {seen:?}");
    }
}

/// The chunking conformance spec reads `remainingItemCount` off an unfiltered first page; a
/// selector-free list must keep the store's exact count (only filtered pages lose it).
#[tokio::test]
async fn unfiltered_page_reports_remaining_item_count() {
    let (app, _store) = fixture().await;
    for p in PATHS {
        let page = get_ok(&app, &format!("{}?limit=1", ns_url(p, "ns-a"))).await;
        assert_eq!(
            page["metadata"]["remainingItemCount"], 2,
            "{}: 2 of 3 objects remain after the first page",
            p.label
        );
    }
}

/// Walks `url?{query}` with `limit` per page until no token remains; returns the pages' names.
async fn walk(app: &Router, url: &str, query: &str, limit: u32) -> Vec<Vec<String>> {
    let mut pages = vec![];
    let mut cont = String::new();
    loop {
        let page = get_ok(app, &format!("{url}?limit={limit}&{query}{cont}")).await;
        pages.push(names(&page));
        match token(&page) {
            Some(t) => cont = format!("&continue={t}"),
            None => return pages,
        }
        assert!(pages.len() < 50, "{url}: paging never terminated");
    }
}

/// Namespace and CRD lists ignored `limit`/`continue`, so a client asking for chunks got the
/// whole collection with no token (and kubectl --chunk-size silently fetched everything).
#[tokio::test]
async fn cluster_scoped_lists_honour_limit_and_continue() {
    let (app, _store) = fixture().await;
    for p in CLUSTER_PATHS {
        let all = names(&get_ok(&app, p.url).await);
        assert!(all.len() >= 3, "{}: {all:?}", p.label);
        let first = get_ok(&app, &format!("{}?limit=2", p.url)).await;
        assert_eq!(
            names(&first).len(),
            2,
            "{}: limit must cap the page",
            p.label
        );
        assert_eq!(
            first["metadata"]["remainingItemCount"],
            (all.len() - 2) as u64,
            "{}: an unfiltered page keeps the store's exact remaining count",
            p.label
        );
        let pages = walk(&app, p.url, "", 2).await;
        assert!(pages.iter().all(|pg| pg.len() <= 2), "{}", p.label);
        assert_eq!(
            pages.concat(),
            all,
            "{}: paging must visit every object once, in list order",
            p.label
        );
    }
}

/// Cluster-scoped Namespaces, CRDs and CRs each once ignored a label selector. Every
/// cluster-scoped path must filter and fill each page to `limit` matches, or a client gets
/// unselected objects or short pages.
#[tokio::test]
async fn cluster_scoped_label_selector_pages_are_filled_to_limit() {
    let (app, _store) = fixture().await;
    for p in CLUSTER_PATHS {
        let q = "labelSelector=keep%3Dyes";
        assert_eq!(
            names(&get_ok(&app, &format!("{}?{q}", p.url)).await),
            ["o-1", "o-2"],
            "{}: an unpaged list must still apply the selector",
            p.label
        );
        let first = get_ok(&app, &format!("{}?limit=1&{q}", p.url)).await;
        assert_eq!(names(&first), ["o-1"], "{}", p.label);
        assert!(token(&first).is_some(), "{}: o-2 still matches", p.label);
        let pages = walk(&app, p.url, q, 1).await;
        assert_eq!(pages[..2], [["o-1"], ["o-2"]], "{}", p.label);
        assert!(
            pages
                .iter()
                .all(|pg| !pg.is_empty() || pages.last() == Some(pg)),
            "{}: only the final page may be empty: {pages:?}",
            p.label
        );
    }
}

/// A field selector evaluated after the store page must also fill pages: `metadata.name!=o-0`
/// cannot be pushed to the store, and the first object after `ns-b`/`o-0` boundaries is dropped.
#[tokio::test]
async fn cluster_scoped_field_selector_pages_are_filled_to_limit() {
    let (app, _store) = fixture().await;
    for p in CLUSTER_PATHS {
        let q = "fieldSelector=metadata.name%21%3Do-0";
        let unpaged = names(&get_ok(&app, &format!("{}?{q}", p.url)).await);
        assert!(!unpaged.contains(&"o-0".to_string()), "{}", p.label);
        assert!(unpaged.contains(&"o-1".to_string()), "{}", p.label);
        let pages = walk(&app, p.url, q, 1).await;
        assert_eq!(pages.concat(), unpaged, "{}", p.label);
        for pg in &pages[..pages.len() - 1] {
            assert_eq!(
                pg.len(),
                1,
                "{}: a page that carries a continue token must hold `limit` matches: {pages:?}",
                p.label
            );
        }
    }
}

/// CR field selectors are evaluated on the decoded object (they may name converted fields),
/// so the store cannot filter them; the page must still be filled to `limit`.
#[tokio::test]
async fn cr_field_selector_pages_are_filled_to_limit() {
    let (app, store) = fixture().await;
    for (name, host) in [("g-0", "x"), ("g-1", "a"), ("g-2", "x"), ("g-3", "a")] {
        let mut obj = cluster_body("Gadget", "cl.io/v1", name, false);
        obj["spec"] = json!({"host": host});
        store
            .put(
                &format!("/registry/cr/cl.io/gadgets/{name}"),
                Bytes::from(serde_json::to_vec(&obj).unwrap()),
                None,
            )
            .await
            .unwrap();
    }
    let url = "/apis/cl.io/v1/gadgets";
    let pages = walk(&app, url, "fieldSelector=spec.host%3Da", 1).await;
    assert_eq!(pages.concat(), ["g-1", "g-3"], "{pages:?}");
    for pg in &pages[..pages.len() - 1] {
        assert_eq!(
            pg.len(),
            1,
            "a short page with a continue token makes clients stop early or loop: {pages:?}"
        );
    }
    let both = walk(
        &app,
        url,
        "fieldSelector=spec.host%3Da&labelSelector=keep%3Dyes",
        1,
    )
    .await;
    assert_eq!(
        both.concat(),
        Vec::<String>::new(),
        "g-* carry no keep label, so label AND field selectors must exclude them"
    );
}

/// Pages fill mid store page (the judged chunk extends past the last slot), so the continue
/// token must sit on the last item the page returned: walking every token must give exactly
/// the matching set, in order. A token past the discarded tail would skip matches; one before
/// the page's last item would repeat them.
#[tokio::test]
async fn walking_selector_pages_yields_each_match_once_in_order() {
    let (app, store) = fixture().await;
    let configmaps = &PATHS[1];
    let mut expected = vec!["o-1".to_string(), "o-2".to_string()];
    for i in 0..100 {
        let name = format!("w-{i:03}");
        let marked = i % 3 == 0;
        if marked {
            expected.push(name.clone());
        }
        store
            .put(
                &(configmaps.key)("ns-a", &name),
                Bytes::from(serde_json::to_vec(&(configmaps.body)("ns-a", &name, marked)).unwrap()),
                None,
            )
            .await
            .unwrap();
    }
    let pages = walk(
        &app,
        &ns_url(configmaps, "ns-a"),
        "labelSelector=keep%3Dyes",
        7,
    )
    .await;
    assert_eq!(pages.concat(), expected, "{pages:?}");
    for pg in &pages[..pages.len() - 1] {
        assert_eq!(pg.len(), 7, "non-final pages are full: {pages:?}");
    }
}
