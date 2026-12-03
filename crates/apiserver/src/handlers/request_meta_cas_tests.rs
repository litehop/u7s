//! Router-level proof that a request body whose `metadata` has a wrong-typed field is a 400 on
//! every replace/patch/subresource path. Defaulting it away would turn `resourceVersion: 5`
//! into "no precondition" and let a stale client overwrite a concurrent write.

use axum::http::StatusCode;
use bytes::Bytes;
use serde_json::{json, Value};
use u7s_store::Store;

use super::subresource_admission_tests::cases::Cluster;
use super::test_support::grant_signer_verb;

const MERGE: &str = "application/merge-patch+json";
const JSON: &str = "application/json";

struct Site {
    label: &'static str,
    method: &'static str,
    uri: &'static str,
    ct: &'static str,
}

const fn put(label: &'static str, uri: &'static str) -> Site {
    Site {
        label,
        method: "PUT",
        uri,
        ct: JSON,
    }
}

const fn patch(label: &'static str, uri: &'static str) -> Site {
    Site {
        label,
        method: "PATCH",
        uri,
        ct: MERGE,
    }
}

const SITES: &[Site] = &[
    put("pod PUT", "/api/v1/namespaces/default/pods/p"),
    put("pod status PUT", "/api/v1/namespaces/default/pods/p/status"),
    put(
        "pod ephemeralcontainers PUT",
        "/api/v1/namespaces/default/pods/p/ephemeralcontainers",
    ),
    put("pod resize PUT", "/api/v1/namespaces/default/pods/p/resize"),
    patch("pod PATCH", "/api/v1/namespaces/default/pods/p"),
    patch(
        "pod status PATCH",
        "/api/v1/namespaces/default/pods/p/status",
    ),
    patch(
        "pod ephemeralcontainers PATCH",
        "/api/v1/namespaces/default/pods/p/ephemeralcontainers",
    ),
    patch(
        "pod resize PATCH",
        "/api/v1/namespaces/default/pods/p/resize",
    ),
    put("namespace PUT", "/api/v1/namespaces/ns1"),
    put("namespace status PUT", "/api/v1/namespaces/ns1/status"),
    put("namespace finalize PUT", "/api/v1/namespaces/ns1/finalize"),
    patch("namespace PATCH", "/api/v1/namespaces/ns1"),
    patch("namespace status PATCH", "/api/v1/namespaces/ns1/status"),
    put("node status PUT", "/api/v1/nodes/n1/status"),
    patch("node status PATCH", "/api/v1/nodes/n1/status"),
    put(
        "deployment status PUT",
        "/apis/apps/v1/namespaces/default/deployments/d/status",
    ),
    patch(
        "deployment status PATCH",
        "/apis/apps/v1/namespaces/default/deployments/d/status",
    ),
    patch(
        "deployment scale PATCH",
        "/apis/apps/v1/namespaces/default/deployments/d/scale",
    ),
    put("configmap PUT", "/api/v1/namespaces/default/configmaps/cm"),
    patch(
        "configmap PATCH",
        "/api/v1/namespaces/default/configmaps/cm",
    ),
    put(
        "clusterrole PUT",
        "/apis/rbac.authorization.k8s.io/v1/clusterroles/cr1",
    ),
    patch(
        "clusterrole PATCH",
        "/apis/rbac.authorization.k8s.io/v1/clusterroles/cr1",
    ),
    put("node PUT", "/api/v1/nodes/n1"),
    put(
        "csr approval PUT",
        "/apis/certificates.k8s.io/v1/certificatesigningrequests/c1/approval",
    ),
    patch(
        "csr approval PATCH",
        "/apis/certificates.k8s.io/v1/certificatesigningrequests/c1/approval",
    ),
    put(
        "crd status PUT",
        "/apis/apiextensions.k8s.io/v1/customresourcedefinitions/widgets.example.com/status",
    ),
    put(
        "namespaced cr PUT",
        "/apis/example.com/v1/namespaces/default/widgets/w",
    ),
    patch(
        "namespaced cr PATCH",
        "/apis/example.com/v1/namespaces/default/widgets/w",
    ),
    put(
        "namespaced cr status PUT",
        "/apis/example.com/v1/namespaces/default/widgets/w/status",
    ),
    patch(
        "namespaced cr status PATCH",
        "/apis/example.com/v1/namespaces/default/widgets/w/status",
    ),
    put("cluster cr PUT", "/apis/example.com/v1/gadgets/g"),
    patch("cluster cr PATCH", "/apis/example.com/v1/gadgets/g"),
    put(
        "cluster cr status PUT",
        "/apis/example.com/v1/gadgets/g/status",
    ),
    patch(
        "cluster cr status PATCH",
        "/apis/example.com/v1/gadgets/g/status",
    ),
];

fn crd(plural: &str, kind: &str, scope: &str) -> Value {
    json!({
        "apiVersion": "apiextensions.k8s.io/v1", "kind": "CustomResourceDefinition",
        "metadata": {"name": format!("{plural}.example.com")},
        "spec": {
            "group": "example.com",
            "names": {"plural": plural, "singular": plural, "kind": kind,
                "listKind": format!("{kind}List")},
            "scope": scope,
            "versions": [{
                "name": "v1", "served": true, "storage": true,
                "schema": {"openAPIV3Schema": {"type": "object",
                    "x-kubernetes-preserve-unknown-fields": true}},
                "subresources": {"status": {}}
            }]
        }
    })
}

async fn seed(c: &Cluster) {
    let seeds = [
        (
            "/api/v1/namespaces/default/pods",
            json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
                "spec": {"containers": [{"name": "app", "image": "nginx"}]}}),
        ),
        (
            "/api/v1/namespaces",
            json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": "ns1"}}),
        ),
        (
            "/api/v1/nodes",
            json!({"apiVersion": "v1", "kind": "Node", "metadata": {"name": "n1"}}),
        ),
        (
            "/apis/apps/v1/namespaces/default/deployments",
            json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "d"},
                "spec": {"replicas": 1, "selector": {"matchLabels": {"a": "b"}},
                    "template": {"metadata": {"labels": {"a": "b"}},
                        "spec": {"containers": [{"name": "app", "image": "nginx"}]}}}}),
        ),
        (
            "/api/v1/namespaces/default/configmaps",
            json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cm"},
                "data": {"k": "v"}}),
        ),
        (
            "/apis/rbac.authorization.k8s.io/v1/clusterroles",
            json!({"apiVersion": "rbac.authorization.k8s.io/v1", "kind": "ClusterRole",
                "metadata": {"name": "cr1"}, "rules": []}),
        ),
        (
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
            crd("widgets", "Widget", "Namespaced"),
        ),
        (
            "/apis/apiextensions.k8s.io/v1/customresourcedefinitions",
            crd("gadgets", "Gadget", "Cluster"),
        ),
        (
            "/apis/example.com/v1/namespaces/default/widgets",
            json!({"apiVersion": "example.com/v1", "kind": "Widget",
                "metadata": {"name": "w"}, "spec": {"replicas": 1}}),
        ),
        (
            "/apis/example.com/v1/gadgets",
            json!({"apiVersion": "example.com/v1", "kind": "Gadget",
                "metadata": {"name": "g"}, "spec": {"replicas": 1}}),
        ),
    ];
    for (collection, body) in seeds {
        let (st, resp) = c.call("POST", collection, JSON, body).await;
        assert_eq!(st, StatusCode::CREATED, "seed {collection}: {resp}");
    }
    grant_signer_verb(&c.state, "alice", "approve", "example.com/signer");
    c.store
        .put(
            "/registry/certificates.k8s.io/certificatesigningrequests/c1",
            Bytes::from(
                json!({"apiVersion": "certificates.k8s.io/v1",
                    "kind": "CertificateSigningRequest", "metadata": {"name": "c1"},
                    "spec": {"request": "AAAA", "signerName": "example.com/signer",
                        "usages": ["digital signature"]}})
                .to_string(),
            ),
            None,
        )
        .await
        .unwrap();
}

fn base_uri(uri: &str) -> &str {
    [
        "/status",
        "/finalize",
        "/ephemeralcontainers",
        "/resize",
        "/approval",
        "/scale",
    ]
    .iter()
    .find_map(|s| uri.strip_suffix(s))
    .unwrap_or(uri)
}

async fn request_body(c: &Cluster, s: &Site, meta: Value) -> Value {
    let (st, stored) = c.call("GET", base_uri(s.uri), JSON, Value::Null).await;
    assert_eq!(st, StatusCode::OK, "{}: {stored}", s.label);
    let mut b = if s.uri.ends_with("/scale") {
        json!({"apiVersion": "autoscaling/v1", "kind": "Scale",
            "metadata": {"name": "d", "namespace": "default"}, "spec": {"replicas": 3}})
    } else if s.method == "PATCH" {
        json!({"metadata": {}})
    } else {
        stored
    };
    for (k, v) in meta.as_object().unwrap() {
        b["metadata"][k] = v.clone();
    }
    b
}

/// A wrong-typed `resourceVersion` must be rejected on every site rather than dropped, which
/// would skip the compare-and-swap; the stored object must be untouched.
#[tokio::test]
async fn wrong_typed_resource_version_is_400_and_leaves_stored_object_unchanged() {
    let c = Cluster::new().await;
    seed(&c).await;
    for s in SITES {
        for bad in [json!(5), json!({"a": 1})] {
            let (_, before) = c.call("GET", base_uri(s.uri), JSON, Value::Null).await;
            let body = request_body(&c, s, json!({"resourceVersion": bad})).await;
            let (st, resp) = c.call(s.method, s.uri, s.ct, body).await;
            assert_eq!(
                st,
                StatusCode::BAD_REQUEST,
                "{} with resourceVersion {bad}: an undecodable rv must not skip the CAS: {resp}",
                s.label
            );
            let (_, after) = c.call("GET", base_uri(s.uri), JSON, Value::Null).await;
            assert_eq!(
                before, after,
                "{}: a rejected write must not persist",
                s.label
            );
        }
    }
}

/// Wrong-typed `finalizers` are what the finalizer-drain and delete-policy
/// decisions read; defaulting them away would store the object and strand or prematurely drain it.
#[tokio::test]
async fn wrong_typed_finalizers_are_400_and_leave_stored_object_unchanged() {
    let c = Cluster::new().await;
    seed(&c).await;
    for s in SITES {
        for meta in [json!({"finalizers": "x"}), json!({"finalizers": [5]})] {
            let (_, before) = c.call("GET", base_uri(s.uri), JSON, Value::Null).await;
            let body = request_body(&c, s, meta.clone()).await;
            let (st, resp) = c.call(s.method, s.uri, s.ct, body).await;
            assert_eq!(
                st,
                StatusCode::BAD_REQUEST,
                "{} with {meta}: undecodable metadata must be rejected: {resp}",
                s.label
            );
            let (_, after) = c.call("GET", base_uri(s.uri), JSON, Value::Null).await;
            assert_eq!(
                before, after,
                "{}: a rejected write must not persist",
                s.label
            );
        }
    }
}

/// A well-formed but stale `resourceVersion` must still 409, proving the strict decode did not
/// bypass the compare-and-swap.
#[tokio::test]
async fn stale_resource_version_is_409_on_every_site() {
    let c = Cluster::new().await;
    seed(&c).await;
    for s in SITES {
        let body = request_body(&c, s, json!({"resourceVersion": "1"})).await;
        let (st, resp) = c.call(s.method, s.uri, s.ct, body).await;
        assert_eq!(
            st,
            StatusCode::CONFLICT,
            "{}: a stale rv must lose the CAS, not overwrite: {resp}",
            s.label
        );
    }
}

/// A merge patch whose labels hold a non-string value is undecodable metadata: 400, not a
/// silently blanked label set.
#[tokio::test]
async fn merge_patch_with_non_string_label_is_400_on_pod_and_namespace() {
    let c = Cluster::new().await;
    seed(&c).await;
    for uri in [
        "/api/v1/namespaces/default/pods/p",
        "/api/v1/namespaces/default/pods/p/status",
        "/api/v1/namespaces/ns1",
        "/api/v1/namespaces/ns1/status",
    ] {
        let (_, before) = c.call("GET", base_uri(uri), JSON, Value::Null).await;
        let (st, resp) = c
            .call(
                "PATCH",
                uri,
                MERGE,
                json!({"metadata": {"labels": {"k": 1}}}),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {resp}");
        let (_, after) = c.call("GET", base_uri(uri), JSON, Value::Null).await;
        assert_eq!(before, after, "{uri}: a rejected patch must not persist");
    }
}

/// Binding and Eviction bodies carry metadata too; wrong-typed metadata there must not be
/// silently dropped either.
#[tokio::test]
async fn binding_and_eviction_reject_wrong_typed_metadata() {
    let c = Cluster::new().await;
    seed(&c).await;
    for (uri, kind, api) in [
        ("/api/v1/namespaces/default/pods/p/binding", "Binding", "v1"),
        (
            "/api/v1/namespaces/default/pods/p/eviction",
            "Eviction",
            "policy/v1",
        ),
    ] {
        let (st, resp) = c
            .call(
                "POST",
                uri,
                JSON,
                json!({"apiVersion": api, "kind": kind,
                    "metadata": {"name": "p", "labels": {"k": 1}},
                    "target": {"kind": "Node", "name": "n1"}}),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{kind}: {resp}");
    }
}
