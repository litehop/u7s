//! Every built-in kind, created through the real router (create + defaulting), must be stored
//! and served without a `null` that a mutable `serde_json` index created. Upstream (Go
//! `omitempty`) omits empty fields; a `null` where it omits one breaks strict decoders and
//! diverges from the wire format.

use std::collections::BTreeSet;

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower_service::Service as _;
use u7s_store::Store as _;

use super::test_support::{make_state_with_store, seed_namespace};

/// `(kind, path)` pairs where upstream itself serializes `null`; `[]` stands for any array index.
const UPSTREAM_NULLS: &[(&str, &str, &str)] = &[];

fn admin() -> crate::auth::UserInfo {
    crate::auth::UserInfo {
        username: "admin".into(),
        uid: String::new(),
        groups: vec![],
        extra: Default::default(),
    }
}

async fn call(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let mut req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    req.extensions_mut().insert(admin());
    let resp = router.clone().call(req).await.expect("router");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, v)
}

fn nulls(v: &Value, kind: &str, path: &str, out: &mut Vec<String>) {
    match v {
        Value::Null => {
            let generic = path
                .split('[')
                .map(|s| s.split_once(']').map_or(s, |(_, rest)| rest))
                .collect::<Vec<_>>()
                .join("[]");
            if !UPSTREAM_NULLS
                .iter()
                .any(|(k, p, _)| *k == kind && *p == generic)
            {
                out.push(path.to_owned());
            }
        }
        Value::Object(m) => m
            .iter()
            .for_each(|(k, c)| nulls(c, kind, &format!("{path}.{k}"), out)),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .for_each(|(i, c)| nulls(c, kind, &format!("{path}[{i}]"), out)),
        _ => {}
    }
}

fn pod_spec() -> Value {
    json!({"containers": [{"name": "c", "image": "busybox"}]})
}

fn labelled_template() -> Value {
    json!({"metadata": {"labels": {"a": "b"}}, "spec": pod_spec()})
}

fn match_constraints() -> Value {
    json!({"resourceRules": [{"apiGroups": [""], "apiVersions": ["v1"],
        "operations": ["CREATE"], "resources": ["pods"]}]})
}

fn webhook() -> Value {
    json!([{"name": "w.example.com", "clientConfig": {"url": "https://x.example.com/h"},
        "sideEffects": "None", "admissionReviewVersions": ["v1"],
        "rules": [{"apiGroups": ["never.example.com"], "apiVersions": ["v1"],
            "operations": ["CREATE"], "resources": ["nothings"]}]}])
}

/// `(group, plural, body)`; `metadata.name` defaults to `nn`. Bodies are the least a client
/// must send, so every omitted optional list/map is a place defaulting could autovivify.
fn cases() -> Vec<(&'static str, &'static str, Value)> {
    let cert = rcgen::generate_simple_self_signed(vec!["example.com".to_string()])
        .expect("self-signed cert")
        .cert
        .pem();
    let selector = json!({"matchLabels": {"a": "b"}});
    vec![
        ("", "configmaps", json!({})),
        (
            "",
            "endpoints",
            json!({"subsets": [{"addresses": [{"ip": "10.0.0.1"}], "ports": [{"port": 80}]}]}),
        ),
        (
            "",
            "events",
            json!({"involvedObject": {"kind": "Pod", "name": "p", "namespace": "ns"},
            "reason": "r", "type": "Normal", "message": "m"}),
        ),
        (
            "",
            "limitranges",
            json!({"spec": {"limits": [{"type": "Container", "max": {"cpu": "1"}}]}}),
        ),
        ("", "namespaces", json!({})),
        ("", "nodes", json!({})),
        (
            "",
            "persistentvolumeclaims",
            json!({"spec": {"accessModes": ["ReadWriteOnce"],
            "resources": {"requests": {"storage": "1Gi"}}}}),
        ),
        (
            "",
            "persistentvolumes",
            json!({"spec": {"capacity": {"storage": "1Gi"},
            "accessModes": ["ReadWriteOnce"], "hostPath": {"path": "/tmp"}}}),
        ),
        ("", "pods", json!({"spec": pod_spec()})),
        ("", "podtemplates", json!({"template": labelled_template()})),
        (
            "",
            "replicationcontrollers",
            json!({"spec": {"selector": {"a": "b"}, "template": labelled_template()}}),
        ),
        (
            "",
            "resourcequotas",
            json!({"spec": {"hard": {"pods": "10"}}}),
        ),
        ("", "secrets", json!({"stringData": {"k": "v"}})),
        ("", "serviceaccounts", json!({})),
        ("", "services", json!({"spec": {"ports": [{"port": 80}]}})),
        (
            "admissionregistration.k8s.io",
            "mutatingadmissionpolicies",
            json!({"spec": {
            "matchConstraints": match_constraints(), "failurePolicy": "Fail",
            "mutations": [{"patchType": "ApplyConfiguration",
                "applyConfiguration": {"expression": "Object{}"}}]}}),
        ),
        (
            "admissionregistration.k8s.io",
            "mutatingadmissionpolicybindings",
            json!({"spec": {"policyName": "p"}}),
        ),
        (
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
            json!({"webhooks": webhook()}),
        ),
        (
            "admissionregistration.k8s.io",
            "validatingadmissionpolicies",
            json!({"spec": {
            "matchConstraints": match_constraints(), "validations": [{"expression": "true"}]}}),
        ),
        (
            "admissionregistration.k8s.io",
            "validatingadmissionpolicybindings",
            json!({"spec": {
            "policyName": "p", "validationActions": ["Deny"]}}),
        ),
        (
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
            json!({"webhooks": webhook()}),
        ),
        (
            "apiextensions.k8s.io",
            "customresourcedefinitions",
            json!({
            "metadata": {"name": "widgets.example.io"},
            "spec": {"group": "example.io", "scope": "Namespaced",
                "names": {"plural": "widgets", "singular": "widget", "kind": "Widget", "listKind": "WidgetList"},
                "versions": [{"name": "v1", "served": true, "storage": true,
                    "schema": {"openAPIV3Schema": {"type": "object"}}}]}}),
        ),
        (
            "apiregistration.k8s.io",
            "apiservices",
            json!({
            "metadata": {"name": "v1.x.example.com"},
            "spec": {"group": "x.example.com", "version": "v1", "groupPriorityMinimum": 1,
                "versionPriority": 1, "insecureSkipTLSVerify": true,
                "service": {"name": "s", "namespace": "ns"}}}),
        ),
        (
            "apps",
            "controllerrevisions",
            json!({"data": {}, "revision": 1}),
        ),
        (
            "apps",
            "daemonsets",
            json!({"spec": {"selector": selector, "template": labelled_template()}}),
        ),
        (
            "apps",
            "deployments",
            json!({"spec": {"selector": selector, "template": labelled_template()}}),
        ),
        (
            "apps",
            "replicasets",
            json!({"spec": {"selector": selector, "template": labelled_template()}}),
        ),
        (
            "apps",
            "statefulsets",
            json!({"spec": {"selector": selector, "serviceName": "s",
            "template": labelled_template()}}),
        ),
        (
            "autoscaling",
            "horizontalpodautoscalers",
            json!({"spec": {"maxReplicas": 3,
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"}}}),
        ),
        (
            "batch",
            "cronjobs",
            json!({"spec": {"schedule": "* * * * *", "jobTemplate": {"spec": {
            "template": {"spec": {"containers": [{"name": "c", "image": "busybox"}],
                "restartPolicy": "OnFailure"}}}}}}),
        ),
        (
            "batch",
            "jobs",
            json!({"spec": {"template": {"spec": {
            "containers": [{"name": "c", "image": "busybox"}], "restartPolicy": "Never"}}}}),
        ),
        (
            "certificates.k8s.io",
            "clustertrustbundles",
            json!({"spec": {"trustBundle": cert}}),
        ),
        (
            "certificates.k8s.io",
            "podcertificaterequests",
            json!({"spec": {
            "signerName": "example.com/signer", "podName": "p", "podUID": "pu",
            "serviceAccountName": "default", "serviceAccountUID": "su", "nodeName": "n",
            "nodeUID": "nu", "maxExpirationSeconds": 3600, "stubPKCS10Request": stub_csr()}}),
        ),
        (
            "certificates.k8s.io",
            "certificatesigningrequests",
            json!({"spec": {
            "request": base64_pem(include_str!("csr_fixtures/r2048_sha384.pem")),
            "signerName": "example.com/s", "usages": ["digital signature"]}}),
        ),
        ("coordination.k8s.io", "leases", json!({"spec": {}})),
        (
            "coordination.k8s.io",
            "leasecandidates",
            json!({"spec": {"leaseName": "l",
            "binaryVersion": "1.37.0", "emulationVersion": "1.37.0",
            "preferredStrategies": ["OldestEmulationVersion"]}}),
        ),
        (
            "discovery.k8s.io",
            "endpointslices",
            json!({"addressType": "IPv4",
            "endpoints": [{"addresses": ["10.0.0.1"]}], "ports": [{"port": 80}]}),
        ),
        (
            "events.k8s.io",
            "events",
            json!({"metadata": {"name": "nn-ev"}, "eventTime": "2024-01-01T00:00:00.000000Z",
            "reportingController": "example.com/c", "reportingInstance": "c-1", "action": "a",
            "reason": "r", "type": "Normal", "note": "n",
            "regarding": {"kind": "Pod", "name": "p", "namespace": "ns"}}),
        ),
        (
            "flowcontrol.apiserver.k8s.io",
            "flowschemas",
            json!({"spec": {
            "priorityLevelConfiguration": {"name": "global-default"},
            "rules": [{"subjects": [{"kind": "Group", "group": {"name": "g"}}],
                "nonResourceRules": [{"verbs": ["*"], "nonResourceURLs": ["*"]}]}]}}),
        ),
        (
            "flowcontrol.apiserver.k8s.io",
            "prioritylevelconfigurations",
            json!({"spec": {
            "type": "Limited", "limited": {"nominalConcurrencyShares": 5,
                "limitResponse": {"type": "Reject"}}}}),
        ),
        (
            "networking.k8s.io",
            "ingressclasses",
            json!({"spec": {"controller": "example.com/c"}}),
        ),
        (
            "networking.k8s.io",
            "ingresses",
            json!({"spec": {"defaultBackend": {
            "service": {"name": "s", "port": {"number": 80}}}}}),
        ),
        (
            "networking.k8s.io",
            "ipaddresses",
            json!({"metadata": {"name": "10.0.0.5"},
            "spec": {"parentRef": {"resource": "services", "name": "s", "namespace": "ns"}}}),
        ),
        (
            "networking.k8s.io",
            "networkpolicies",
            json!({"spec": {"podSelector": {}}}),
        ),
        (
            "networking.k8s.io",
            "servicecidrs",
            json!({"spec": {"cidrs": ["10.200.0.0/16"]}}),
        ),
        ("node.k8s.io", "runtimeclasses", json!({"handler": "h"})),
        (
            "policy",
            "poddisruptionbudgets",
            json!({"spec": {"minAvailable": 1, "selector": selector}}),
        ),
        ("rbac.authorization.k8s.io", "clusterroles", json!({})),
        (
            "rbac.authorization.k8s.io",
            "clusterrolebindings",
            json!({
            "roleRef": {"kind": "ClusterRole", "name": "nn"}}),
        ),
        ("rbac.authorization.k8s.io", "roles", json!({})),
        (
            "rbac.authorization.k8s.io",
            "rolebindings",
            json!({
            "roleRef": {"kind": "Role", "name": "nn"}}),
        ),
        ("resource.k8s.io", "deviceclasses", json!({"spec": {}})),
        (
            "resource.k8s.io",
            "devicetaintrules",
            json!({"spec": {
            "taint": {"key": "k", "effect": "NoSchedule"}}}),
        ),
        ("resource.k8s.io", "resourceclaims", json!({"spec": {}})),
        (
            "resource.k8s.io",
            "resourceclaimtemplates",
            json!({"spec": {"spec": {}}}),
        ),
        (
            "resource.k8s.io",
            "resourceslices",
            json!({"spec": {"driver": "d.example.com",
            "pool": {"name": "p", "generation": 1, "resourceSliceCount": 1}, "allNodes": true}}),
        ),
        ("scheduling.k8s.io", "priorityclasses", json!({"value": 1})),
        ("storage.k8s.io", "csidrivers", json!({"spec": {}})),
        (
            "storage.k8s.io",
            "csinodes",
            json!({"spec": {"drivers": []}}),
        ),
        (
            "storage.k8s.io",
            "storageclasses",
            json!({"provisioner": "example.com/p"}),
        ),
        (
            "storage.k8s.io",
            "volumeattachments",
            json!({"spec": {"attacher": "example.com/a",
            "nodeName": "n", "source": {"persistentVolumeName": "pv"}}}),
        ),
        (
            "storage.k8s.io",
            "volumeattributesclasses",
            json!({"driverName": "example.com/d"}),
        ),
        (
            "storage.k8s.io",
            "csistoragecapacities",
            json!({"storageClassName": "sc"}),
        ),
        (
            "storagemigration.k8s.io",
            "storageversionmigrations",
            json!({"spec": {
            "resource": {"group": "", "version": "v1", "resource": "secrets"}}}),
        ),
    ]
}

fn stub_csr() -> String {
    use base64::Engine as _;
    let key = rcgen::KeyPair::generate().expect("key");
    let csr = rcgen::CertificateParams::default()
        .serialize_request(&key)
        .expect("csr");
    base64::engine::general_purpose::STANDARD.encode(csr.der())
}

fn base64_pem(pem: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(pem)
}

/// The `(group, version, plural, kind, namespaced)` of every stored built-in resource the
/// router advertises, one version per `(group, plural)`.
async fn served_kinds(router: &axum::Router) -> Vec<(String, String, String, String, bool)> {
    let mut gvs = vec![(String::new(), "v1".to_string())];
    let (_, groups) = call(router, "GET", "/apis", None).await;
    for g in groups["groups"].as_array().unwrap() {
        for v in g["versions"].as_array().unwrap() {
            gvs.push((
                g["name"].as_str().unwrap().into(),
                v["version"].as_str().unwrap().into(),
            ));
        }
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (g, v) in gvs {
        let uri = if g.is_empty() {
            "/api/v1".to_string()
        } else {
            format!("/apis/{g}/{v}")
        };
        let (_, l) = call(router, "GET", &uri, None).await;
        for r in l["resources"].as_array().into_iter().flatten() {
            let name = r["name"].as_str().unwrap();
            let stored = r["verbs"].as_array().unwrap().iter().any(|v| v == "create")
                && r["verbs"].as_array().unwrap().iter().any(|v| v == "get");
            if name.contains('/') || !stored || !seen.insert((g.clone(), name.to_owned())) {
                continue;
            }
            out.push((
                g.clone(),
                v.clone(),
                name.to_owned(),
                r["kind"].as_str().unwrap().to_owned(),
                r["namespaced"].as_bool().unwrap(),
            ));
        }
    }
    out
}

/// A `null` where upstream omits the field breaks strict decoders (generated clients, protobuf
/// JSON) and diverges from the wire format. The usual cause is a mutable `v["a"]["b"]` look-up
/// that inserts `null` for a missing key; every kind's minimal object is checked so a new
/// autovivifying site fails here rather than in a client.
#[tokio::test]
async fn minimal_object_of_every_builtin_kind_is_stored_and_served_without_null() {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let state = make_state_with_store(store.clone());
    seed_namespace(&state, "ns").await;
    let router = crate::build_router(state);

    let cases = cases();
    let mut problems = Vec::new();
    let mut names = BTreeSet::new();
    for (group, version, plural, kind, namespaced) in served_kinds(&router).await {
        let Some((_, _, body)) = cases.iter().find(|(g, p, _)| *g == group && *p == plural) else {
            problems.push(format!(
                "{kind} ({group}/{plural}) is served but has no minimal object in cases(): add one so \
                 its create path is checked for autovivified nulls"
            ));
            continue;
        };
        let mut obj = body.clone();
        let api_version = if group.is_empty() {
            version.clone()
        } else {
            format!("{group}/{version}")
        };
        obj["apiVersion"] = json!(api_version);
        obj["kind"] = json!(kind);
        if obj["metadata"]["name"].is_null() {
            obj["metadata"]["name"] = json!("nn");
        }
        let name = obj["metadata"]["name"].as_str().unwrap().to_owned();
        let base = match (group.is_empty(), namespaced) {
            (true, true) => format!("/api/v1/namespaces/ns/{plural}"),
            (true, false) => format!("/api/v1/{plural}"),
            (false, true) => format!("/apis/{group}/{version}/namespaces/ns/{plural}"),
            (false, false) => format!("/apis/{group}/{version}/{plural}"),
        };
        let (status, created) = call(&router, "POST", &base, Some(&obj)).await;
        if status != StatusCode::CREATED {
            problems.push(format!(
                "{kind}: minimal object refused ({status}): {created}"
            ));
            continue;
        }
        let (_, got) = call(&router, "GET", &format!("{base}/{name}"), None).await;
        let (_, list) = call(&router, "GET", &base, None).await;
        names.insert(name.clone());
        for (what, v) in [
            ("create response", &created),
            ("GET", &got),
            ("LIST item", &list["items"][0]),
        ] {
            let mut found = Vec::new();
            nulls(v, &kind, "", &mut found);
            if !found.is_empty() {
                problems.push(format!(
                    "{kind} {what} serves explicit null at {found:?}; upstream omits an empty \
                     field, and a strict client rejects null for a list or map"
                ));
            }
        }
    }

    let stored = store
        .list("/registry/", u7s_store::ListOptions::default())
        .await
        .unwrap();
    for item in stored.items {
        let v: Value = serde_json::from_slice(&item.value).unwrap();
        let is_probe = v["metadata"]["name"]
            .as_str()
            .is_some_and(|n| names.contains(n));
        if !is_probe {
            continue;
        }
        let mut found = Vec::new();
        nulls(&v, v["kind"].as_str().unwrap_or(""), "", &mut found);
        if !found.is_empty() {
            problems.push(format!(
                "{} is stored with explicit null at {found:?}: every reader, including controllers \
                 deserializing into typed lists, inherits it",
                item.key
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
