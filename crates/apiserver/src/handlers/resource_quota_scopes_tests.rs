//! Router-level proof that no update path lets a ResourceQuota's `spec.scopes` change:
//! usage already tracked under the old scopes would silently change meaning, so upstream's
//! `ValidateResourceQuotaUpdate` rejects it with `field is immutable`.

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::subresource_admission_tests::cases::Cluster;

const MERGE: &str = "application/merge-patch+json";
const STRATEGIC: &str = "application/strategic-merge-patch+json";
const JSON_PATCH: &str = "application/json-patch+json";
const APPLY: &str = "application/apply-patch+yaml";

const COLLECTION: &str = "/api/v1/namespaces/default/resourcequotas";
const ITEM: &str = "/api/v1/namespaces/default/resourcequotas/q";

fn quota(scopes: Value) -> Value {
    json!({"apiVersion": "v1", "kind": "ResourceQuota", "metadata": {"name": "q"},
        "spec": {"hard": {"pods": "1"}, "scopes": scopes}})
}

fn assert_immutable(path: &str, status: StatusCode, resp: &Value) {
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{path}: a scope change must be a 422: {resp}"
    );
    let msg = resp["message"].as_str().unwrap_or_default();
    assert!(
        msg.contains(
            "ResourceQuota \"q\" is invalid: spec.scopes: Invalid value: \
             [\"NotTerminating\"]: field is immutable"
        ),
        "{path}: message must follow upstream's ValidateResourceQuotaUpdate wording: {msg}"
    );
}

#[tokio::test]
async fn scope_change_is_rejected_on_every_update_path() {
    let c = Cluster::new().await;
    let (st, resp) = c
        .call(
            "POST",
            COLLECTION,
            "application/json",
            quota(json!(["Terminating"])),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "seed {resp}");

    let new_scopes = json!(["NotTerminating"]);
    let (_, cur) = c.call("GET", ITEM, "application/json", Value::Null).await;
    let mut put = cur.clone();
    put["spec"]["scopes"] = new_scopes.clone();
    let (st, resp) = c.call("PUT", ITEM, "application/json", put).await;
    assert_immutable("PUT", st, &resp);

    let mut sites = 1;
    for (path, ct, uri, b) in [
        (
            "merge-PATCH",
            MERGE,
            ITEM.to_owned(),
            json!({"spec": {"scopes": new_scopes}}),
        ),
        (
            "strategic-PATCH",
            STRATEGIC,
            ITEM.to_owned(),
            json!({"spec": {"scopes": new_scopes}}),
        ),
        (
            "json-PATCH",
            JSON_PATCH,
            ITEM.to_owned(),
            json!([{"op": "replace", "path": "/spec/scopes", "value": new_scopes}]),
        ),
        (
            "apply-PATCH",
            APPLY,
            format!("{ITEM}?fieldManager=applier&force=true"),
            quota(new_scopes.clone()),
        ),
    ] {
        let (st, resp) = c.call("PATCH", &uri, ct, b).await;
        assert_immutable(path, st, &resp);
        sites += 1;
    }
    assert_eq!(sites, 5, "every update path must have run");

    let (_, after) = c.call("GET", ITEM, "application/json", Value::Null).await;
    assert_eq!(
        after["spec"]["scopes"],
        json!(["Terminating"]),
        "a rejected write must leave the stored scopes untouched"
    );

    let (st, resp) = c
        .call(
            "PATCH",
            ITEM,
            MERGE,
            json!({"spec": {"hard": {"pods": "2"}}}),
        )
        .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "changing only spec.hard must stay allowed: {resp}"
    );
}
