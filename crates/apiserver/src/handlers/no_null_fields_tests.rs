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

/// `(plural, field)` that upstream validation requires (422) but this server still accepts, so an
/// object without it is not a valid probe.
const REQUIRED_UPSTREAM: &[(&str, &str)] = &[("pods", "spec"), ("replicationcontrollers", "spec")];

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
        req = req.header(
            "content-type",
            if method == "PATCH" {
                "application/merge-patch+json"
            } else {
                "application/json"
            },
        );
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

/// One discovery entry: `name` is `plural` or `plural/subresource`.
struct Served {
    group: String,
    version: String,
    name: String,
    kind: String,
    namespaced: bool,
    verbs: Vec<String>,
}

impl Served {
    fn has(&self, verb: &str) -> bool {
        self.verbs.iter().any(|v| v == verb)
    }

    fn writable(&self) -> bool {
        self.has("update") || self.has("patch") || self.has("create")
    }

    fn api_version(&self) -> String {
        if self.group.is_empty() {
            self.version.clone()
        } else {
            format!("{}/{}", self.group, self.version)
        }
    }
}

/// Every resource and subresource the router advertises, in every served version.
async fn served(router: &axum::Router) -> Vec<Served> {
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
    let mut out = Vec::new();
    for (group, version) in gvs {
        let uri = if group.is_empty() {
            "/api/v1".to_string()
        } else {
            format!("/apis/{group}/{version}")
        };
        let (_, l) = call(router, "GET", &uri, None).await;
        for r in l["resources"].as_array().into_iter().flatten() {
            out.push(Served {
                group: group.clone(),
                version: version.clone(),
                name: r["name"].as_str().unwrap().to_owned(),
                kind: r["kind"].as_str().unwrap().to_owned(),
                namespaced: r["namespaced"].as_bool().unwrap(),
                verbs: r["verbs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect(),
            });
        }
    }
    out
}

/// The writes a client sends to a subresource, as `(method, body)`. `parent` is the stored
/// parent object as served; `None` means the subresource has no case, which the test reports.
fn subresource_writes(
    group: &str,
    sub: &str,
    parent: &Value,
    name: &str,
    ns: Option<&str>,
) -> Option<Vec<(&'static str, Value)>> {
    let part = sub.split_once('/').map(|(_, s)| s)?;
    match (group, sub, part) {
        (_, _, "status") | ("certificates.k8s.io", _, "approval") => {
            Some(vec![("PUT", parent.clone()), ("PATCH", json!({}))])
        }
        (_, _, "scale") => {
            let mut meta = json!({"name": name});
            if let Some(ns) = ns {
                meta["namespace"] = json!(ns);
            }
            Some(vec![
                (
                    "PUT",
                    json!({"apiVersion": "autoscaling/v1", "kind": "Scale", "metadata": meta,
                        "spec": {"replicas": 1}}),
                ),
                ("PATCH", json!({"spec": {"replicas": 1}})),
            ])
        }
        ("", "pods/binding", _) => Some(vec![(
            "POST",
            json!({"apiVersion": "v1", "kind": "Binding", "metadata": {"name": name},
                "target": {"kind": "Node", "name": "n"}}),
        )]),
        ("", "pods/ephemeralcontainers", _) => Some(vec![
            ("PUT", parent.clone()),
            (
                "PATCH",
                json!({"spec": {"ephemeralContainers": [{"name": "dbg", "image": "busybox"}]}}),
            ),
        ]),
        ("", "pods/eviction", _) => Some(vec![(
            "POST",
            json!({"apiVersion": "policy/v1", "kind": "Eviction", "metadata": {"name": name}}),
        )]),
        ("", "pods/resize", _) => Some(vec![
            ("PUT", parent.clone()),
            (
                "PATCH",
                json!({"spec": {"containers": [{"name": "c", "resources": {"requests": {}}}]}}),
            ),
        ]),
        _ => None,
    }
}

fn report_nulls(kind: &str, what: &str, v: &Value, problems: &mut BTreeSet<String>) {
    let mut found = Vec::new();
    nulls(v, kind, "", &mut found);
    if !found.is_empty() {
        problems.insert(format!(
            "{kind} {what} serves explicit null at {found:?}; upstream omits an empty \
             field, and a strict client rejects null for a list or map"
        ));
    }
}

/// A `null` where upstream omits the field breaks strict decoders (generated clients, protobuf
/// JSON) and diverges from the wire format. The usual cause is a mutable `v["a"]["b"]` look-up
/// that inserts `null` for a missing key; every kind's minimal object is created, written back
/// (PUT, empty merge PATCH) and written through each of its writable subresources, in every
/// served version, so a new autovivifying site fails here rather than in a client.
#[tokio::test]
async fn minimal_object_of_every_builtin_kind_is_stored_and_served_without_null() {
    let store = std::sync::Arc::new(u7s_store::SqliteStore::new(":memory:").unwrap());
    let state = make_state_with_store(store.clone());
    seed_namespace(&state, "ns").await;
    super::test_support::grant_signer_verb(&state, "admin", "approve", "example.com/s");
    let router = crate::build_router(state);

    let cases = cases();
    let all = served(&router).await;
    let mut problems = BTreeSet::new();
    for res in all.iter().filter(|r| r.name.contains('/') && r.writable()) {
        if subresource_writes(&res.group, &res.name, &Value::Null, "x", None).is_none() {
            problems.insert(format!(
                "{}/{} ({}) is a served writable subresource but has no write case in \
                 subresource_writes(): add one so its write path is checked for autovivified nulls",
                res.group, res.name, res.kind
            ));
        }
    }
    for res in all
        .iter()
        .filter(|r| !r.name.contains('/') && r.has("create") && r.has("get"))
    {
        let (group, version, plural, kind) = (&res.group, &res.version, &res.name, &res.kind);
        let Some((_, _, body)) = cases.iter().find(|(g, p, _)| g == group && p == plural) else {
            problems.insert(format!(
                "{kind} ({group}/{plural}) is served but has no minimal object in cases(): add one so \
                 its create path is checked for autovivified nulls"
            ));
            continue;
        };
        let mut variants = vec![(None, body.clone())];
        for (k, v) in body.as_object().into_iter().flatten() {
            if k != "metadata"
                && v.is_object()
                && !REQUIRED_UPSTREAM.contains(&(plural.as_str(), k.as_str()))
            {
                let mut without = body.clone();
                without.as_object_mut().unwrap().remove(k);
                variants.push((Some(k.clone()), without));
            }
        }
        for (omitted, body) in variants {
            let mut obj = body;
            obj["apiVersion"] = json!(res.api_version());
            obj["kind"] = json!(kind);
            if obj["metadata"]["name"].is_null() {
                obj["metadata"]["name"] = json!("nn");
            }
            let name = obj["metadata"]["name"].as_str().unwrap().to_owned();
            let ns = res.namespaced.then_some("ns");
            let base = match (group.is_empty(), ns) {
                (true, Some(_)) => format!("/api/v1/namespaces/ns/{plural}"),
                (true, None) => format!("/api/v1/{plural}"),
                (false, Some(_)) => format!("/apis/{group}/{version}/namespaces/ns/{plural}"),
                (false, None) => format!("/apis/{group}/{version}/{plural}"),
            };
            let label = match &omitted {
                None => format!("{kind} {version}"),
                Some(k) => format!("{kind} {version} without {k}"),
            };
            let item = format!("{base}/{name}");
            let (status, created) = call(&router, "POST", &base, Some(&obj)).await;
            if omitted.is_some() && status == StatusCode::UNPROCESSABLE_ENTITY {
                eprintln!("variant rejected by validation: {label}");
                continue;
            }
            if status != StatusCode::CREATED {
                problems.insert(format!(
                    "{label}: minimal object refused ({status}): {created}"
                ));
                continue;
            }
            let (_, got) = call(&router, "GET", &item, None).await;
            let (_, list) = call(&router, "GET", &base, None).await;
            report_nulls(&label, "create response", &created, &mut problems);
            report_nulls(&label, "GET", &got, &mut problems);
            report_nulls(&label, "LIST item", &list["items"][0], &mut problems);

            let mut writes = vec![
                (item.clone(), "PUT", got.clone()),
                (item.clone(), "PATCH", json!({})),
            ];
            for sub in all.iter().filter(|s| {
                s.group == *group
                    && s.version == *version
                    && s.name.split_once('/').is_some_and(|(p, _)| p == plural)
                    && s.writable()
            }) {
                let sub_uri = format!("{item}/{}", sub.name.split_once('/').unwrap().1);
                for (m, b) in
                    subresource_writes(group, &sub.name, &got, &name, ns).unwrap_or_default()
                {
                    writes.push((sub_uri.clone(), m, b));
                }
            }
            // Eviction deletes the pod, so it goes last.
            writes.sort_by_key(|(uri, ..)| uri.ends_with("/eviction"));
            for (uri, method, mut body) in writes {
                if method == "PUT" && body["kind"] == *kind {
                    let (_, current) = call(&router, "GET", &item, None).await;
                    body["metadata"]["resourceVersion"] =
                        current["metadata"]["resourceVersion"].clone();
                }
                let what = format!("{method} {}", uri.strip_prefix(&base).unwrap_or(&uri));
                let (status, resp) = call(&router, method, &uri, Some(&body)).await;
                if !status.is_success() {
                    problems.insert(format!("{label}: {what} refused ({status}): {resp}"));
                    continue;
                }
                report_nulls(&label, &format!("{what} response"), &resp, &mut problems);
                let (_, after) = call(&router, "GET", &item, None).await;
                report_nulls(&label, &format!("GET after {what}"), &after, &mut problems);
            }

            let stored = store
                .list("/registry/", u7s_store::ListOptions::default())
                .await
                .unwrap();
            for entry in stored.items {
                let v: Value = serde_json::from_slice(&entry.value).unwrap();
                if v["metadata"]["name"].as_str() != Some(name.as_str()) {
                    continue;
                }
                let mut found = Vec::new();
                nulls(&v, v["kind"].as_str().unwrap_or(""), "", &mut found);
                if !found.is_empty() {
                    problems.insert(format!(
                        "{} ({version}) is stored with explicit null at {found:?}: every reader, \
                     including controllers deserializing into typed lists, inherits it",
                        entry.key
                    ));
                }
            }
            // Probes must not influence each other (a LimitRange would default every later pod's
            // resources) and the next version needs the name free. Roles stay: bindings reference them.
            if !matches!(plural.as_str(), "roles" | "clusterroles") {
                let (status, resp) = call(&router, "DELETE", &item, None).await;
                if !status.is_success() && status != StatusCode::NOT_FOUND {
                    problems.insert(format!("{label}: cleanup DELETE {status}: {resp}"));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{}",
        problems.into_iter().collect::<Vec<_>>().join("\n")
    );
}
