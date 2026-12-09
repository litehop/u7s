//! Router-level proof that no PVC update path lets a claim grow past the namespace's storage
//! quota: a resize that bypassed admission would let a namespace exceed `requests.storage`.

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::subresource_admission_tests::cases::Cluster;

const PVCS: &str = "/api/v1/namespaces/default/persistentvolumeclaims";
const ITEM: &str = "/api/v1/namespaces/default/persistentvolumeclaims/a";

fn pvc(name: &str, storage: &str) -> Value {
    json!({"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": name},
        "spec": {"accessModes": ["ReadWriteOnce"], "storageClassName": "gold",
            "resources": {"requests": {"storage": storage}}}})
}

async fn cluster_with_quota_and_claim() -> Cluster {
    let c = Cluster::new().await;
    c.create(
        "/apis/storage.k8s.io/v1/storageclasses",
        json!({"apiVersion": "storage.k8s.io/v1", "kind": "StorageClass",
            "metadata": {"name": "gold"}, "provisioner": "p", "allowVolumeExpansion": true}),
    )
    .await;
    c.create(
        "/api/v1/namespaces/default/resourcequotas",
        json!({"apiVersion": "v1", "kind": "ResourceQuota", "metadata": {"name": "q"},
            "spec": {"hard": {"requests.storage": "1Gi"}}}),
    )
    .await;
    c.create(PVCS, pvc("a", "600Mi")).await;
    c
}

#[tokio::test]
async fn namespace_cannot_exceed_storage_quota_by_creating_a_second_claim() {
    let c = cluster_with_quota_and_claim().await;
    let (st, resp) = c
        .call("POST", PVCS, "application/json", pvc("b", "600Mi"))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{resp}");
    let msg = resp["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains("exceeded quota: q, requested: requests.storage=600Mi, used: requests.storage=600Mi, limited: requests.storage=1Gi"),
        "message must follow upstream's wording: {msg}"
    );
}

#[tokio::test]
async fn namespace_cannot_exceed_storage_quota_by_resizing_a_claim_on_any_update_path() {
    let c = cluster_with_quota_and_claim().await;
    let grown = json!("2Gi");
    let mut put = pvc("a", "2Gi");
    put["metadata"]["resourceVersion"] =
        c.call("GET", ITEM, "application/json", Value::Null).await.1["metadata"]["resourceVersion"]
            .clone();
    let merge = json!({"spec": {"resources": {"requests": {"storage": grown}}}});
    let cases = [
        ("PUT", "PUT", "application/json", ITEM.to_owned(), put),
        (
            "merge-PATCH",
            "PATCH",
            "application/merge-patch+json",
            ITEM.to_owned(),
            merge.clone(),
        ),
        (
            "strategic-PATCH",
            "PATCH",
            "application/strategic-merge-patch+json",
            ITEM.to_owned(),
            merge,
        ),
        (
            "json-PATCH",
            "PATCH",
            "application/json-patch+json",
            ITEM.to_owned(),
            json!([{"op": "replace", "path": "/spec/resources/requests/storage", "value": grown}]),
        ),
        (
            "apply-PATCH",
            "PATCH",
            "application/apply-patch+yaml",
            format!("{ITEM}?fieldManager=applier&force=true"),
            pvc("a", "2Gi"),
        ),
    ];
    let mut sites = 0;
    for (label, method, ct, uri, body) in cases {
        let (st, resp) = c.call(method, &uri, ct, body).await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "{label}: a resize past requests.storage must be denied: {resp}"
        );
        sites += 1;
    }
    assert_eq!(sites, 5, "every PVC update path must have run");

    let (_, after) = c.call("GET", ITEM, "application/json", Value::Null).await;
    assert_eq!(
        after["spec"]["resources"]["requests"]["storage"], "600Mi",
        "a denied resize must leave the stored request untouched"
    );
}

#[tokio::test]
async fn resize_within_storage_quota_and_unchanged_update_are_allowed() {
    let c = cluster_with_quota_and_claim().await;
    let (st, resp) = c
        .call(
            "PATCH",
            ITEM,
            "application/merge-patch+json",
            json!({"spec": {"resources": {"requests": {"storage": "1Gi"}}}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "growth up to the hard limit: {resp}");
    let (st, resp) = c
        .call(
            "PATCH",
            ITEM,
            "application/merge-patch+json",
            json!({"metadata": {"labels": {"x": "y"}}}),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "no growth charges nothing: {resp}");
}
