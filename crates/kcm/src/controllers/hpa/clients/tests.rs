use super::discovery::{Discovery, Mapping};
use super::metrics::{MetricsClient, ObjectRef};
use super::pods::list_pods;
use super::scale::{GroupResource, Scale, ScaleClient, ScaleError};
use super::*;
use crate::controllers::hpa::quantity::milli_value;
use crate::controllers::hpa::replica::{CondStatus, Phase};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A server answering fixed bodies per `METHOD path?query`, recording every request.
#[derive(Default)]
pub(super) struct Script {
    routes: Mutex<HashMap<String, (StatusCode, String)>>,
    pub log: Mutex<Vec<(String, Option<String>)>>,
}

impl Script {
    fn on(&self, key: &str, status: u16, body: Value) -> &Self {
        self.routes.lock().unwrap().insert(
            key.to_owned(),
            (StatusCode::from_u16(status).unwrap(), body.to_string()),
        );
        self
    }

    fn answer(&self, key: String, body: Option<String>) -> Result<(StatusCode, String), String> {
        self.log.lock().unwrap().push((key.clone(), body));
        self.routes
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .ok_or_else(|| format!("unscripted {key}"))
    }

    fn count(&self, key: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == key)
            .count()
    }
}

impl Http for Script {
    async fn get(&self, path: &str, _accept: &str) -> Result<(StatusCode, String), String> {
        self.answer(format!("GET {path}"), None)
    }

    async fn put(&self, path: &str, body: String) -> Result<(StatusCode, String), String> {
        self.answer(format!("PUT {path}"), Some(body))
    }
}

fn version(name: &str, resources: Vec<Value>) -> Value {
    json!({"version": name, "resources": resources})
}

fn res(resource: &str, kind: &str, scale: Option<(&str, &str)>) -> Value {
    let subs: Vec<Value> = scale
        .map(|(g, v)| {
            json!({"subresource": "scale", "responseKind": {"group": g, "version": v, "kind": "Scale"}})
        })
        .into_iter()
        .collect();
    json!({"resource": resource, "scope": "Namespaced", "responseKind": {"kind": kind}, "subresources": subs})
}

fn group(name: &str, versions: Vec<Value>) -> Value {
    json!({"metadata": {"name": name}, "versions": versions})
}

fn list(groups: Vec<Value>) -> Value {
    json!({"kind": "APIGroupDiscoveryList", "items": groups})
}

/// A cluster serving `apps` (v1 preferred, v1beta1 older), core pods and custom metrics.
fn cluster() -> Arc<Script> {
    let s = Arc::new(Script::default());
    s.on(
        "GET /api",
        200,
        list(vec![group(
            "",
            vec![version("v1", vec![res("pods", "Pod", None)])],
        )]),
    );
    s.on(
        "GET /apis",
        200,
        list(vec![
            group(
                "apps",
                vec![
                    version(
                        "v1",
                        vec![res(
                            "deployments",
                            "Deployment",
                            Some(("autoscaling", "v1")),
                        )],
                    ),
                    version(
                        "v1beta1",
                        vec![res(
                            "deployments",
                            "Deployment",
                            Some(("autoscaling", "v1")),
                        )],
                    ),
                ],
            ),
            group(
                "custom.metrics.k8s.io",
                vec![version("v1beta2", vec![]), version("v1beta1", vec![])],
            ),
        ]),
    );
    s
}

fn deployments() -> GroupResource {
    GroupResource {
        group: "apps".into(),
        resource: "deployments".into(),
    }
}

#[test]
fn nanocore_usage_rounds_up_to_milli_so_an_idle_pod_is_not_reported_as_zero() {
    assert_eq!(milli_value("12345678n"), Some(13));
    assert_eq!(milli_value("1n"), Some(1));
    assert_eq!(milli_value("1500u"), Some(2));
    assert_eq!(milli_value("250m"), Some(250));
    assert_eq!(milli_value("2"), Some(2000));
    assert_eq!(milli_value("128Mi"), Some(128 * 1024 * 1024 * 1000));
    assert_eq!(milli_value("junk"), None);
}

#[test]
fn metric_windows_parse_as_go_prints_them() {
    assert_eq!(go_duration("30s"), Ok(Duration::from_secs(30)));
    assert_eq!(go_duration("1m0s"), Ok(Duration::from_secs(60)));
    assert_eq!(
        go_duration("1h2m3.5s"),
        Ok(Duration::from_millis(3_723_500))
    );
    assert_eq!(go_duration("0"), Ok(Duration::ZERO));
    assert!(go_duration("30").is_err(), "a bare number has no unit");
}

#[tokio::test]
async fn mappings_list_every_served_version_preferred_first_so_a_fallback_can_try_older_ones() {
    let s = cluster();
    let d = Discovery::new(s.clone());
    let m = d.rest_mappings("apps", "Deployment").await.unwrap();
    let versions: Vec<_> = m.iter().map(|m| m.version.as_str()).collect();
    assert_eq!(versions, ["v1", "v1beta1"]);
    assert_eq!(m[0].resource, "deployments");
    assert_eq!(d.rest_mapping("", "Pod").await.unwrap().base(), "/api/v1");
}

#[tokio::test]
async fn a_miss_refetches_discovery_once_so_a_crd_installed_later_is_found() {
    let s = cluster();
    let d = Discovery::new(s.clone());
    d.rest_mapping("apps", "Deployment").await.unwrap();
    assert_eq!(s.count("GET /apis"), 1);
    let err = d.rest_mapping("example.io", "Widget").await.unwrap_err();
    assert_eq!(err, r#"no matches for kind "Widget" in group "example.io""#);
    assert_eq!(
        s.count("GET /apis"),
        2,
        "a CRD created after the snapshot must be discoverable without waiting for the periodic reset"
    );
    d.rest_mapping("apps", "Deployment").await.unwrap();
    assert_eq!(s.count("GET /apis"), 2, "a hit must not refetch");
}

#[tokio::test]
async fn a_stale_aggregated_version_is_not_mapped_because_its_resources_are_unknown() {
    let s = Arc::new(Script::default());
    s.on("GET /api", 200, list(vec![]));
    s.on(
        "GET /apis",
        200,
        list(vec![group(
            "ext.io",
            vec![json!({"version": "v1", "freshness": "Stale", "resources": [res("things", "Thing", None)]})],
        )]),
    );
    let d = Discovery::new(s);
    assert!(d.rest_mapping("ext.io", "Thing").await.is_err());
}

#[tokio::test]
async fn a_stale_preferred_custom_metrics_version_yields_the_next_known_one_as_client_go_drops_stale_versions() {
    let s = Arc::new(Script::default());
    s.on("GET /api", 200, list(vec![]));
    s.on(
        "GET /apis",
        200,
        list(vec![group(
            "custom.metrics.k8s.io",
            vec![
                json!({"version": "v1beta2", "freshness": "Stale", "resources": []}),
                version("v1beta1", vec![]),
            ],
        )]),
    );
    assert_eq!(
        Discovery::new(s).custom_metrics_version().await.unwrap(),
        "v1beta1",
        "SplitGroupsAndResources leaves stale versions out of the group, so upstream never picks one"
    );
}

#[tokio::test]
async fn custom_metrics_version_prefers_the_servers_choice_among_those_the_client_speaks() {
    let s = cluster();
    let d = Discovery::new(s.clone());
    assert_eq!(d.custom_metrics_version().await.unwrap(), "v1beta2");

    let s = Arc::new(Script::default());
    s.on("GET /api", 200, list(vec![]));
    s.on(
        "GET /apis",
        200,
        list(vec![group(
            "custom.metrics.k8s.io",
            vec![version("v1alpha1", vec![]), version("v1beta1", vec![])],
        )]),
    );
    assert_eq!(
        Discovery::new(s).custom_metrics_version().await.unwrap(),
        "v1beta1",
        "an unknown preferred version must fall back to the first known one"
    );

    let none = Arc::new(Script::default());
    none.on("GET /api", 200, list(vec![]));
    none.on("GET /apis", 200, list(vec![]));
    assert_eq!(
        Discovery::new(none)
            .custom_metrics_version()
            .await
            .unwrap_err(),
        "no custom metrics API (custom.metrics.k8s.io) registered"
    );
}

fn scale_json(replicas: i32) -> Value {
    json!({"kind": "Scale", "apiVersion": "autoscaling/v1",
        "metadata": {"name": "web", "namespace": "ns", "uid": "u1", "resourceVersion": "7"},
        "spec": {"replicas": replicas},
        "status": {"replicas": 2, "selector": "app=web"}})
}

#[tokio::test]
async fn scale_get_reads_replicas_and_selector_from_the_preferred_version() {
    let s = cluster();
    s.on(
        "GET /apis/apps/v1/namespaces/ns/deployments/web/scale",
        200,
        scale_json(3),
    );
    let c = ScaleClient::new(s.clone(), Arc::new(Discovery::new(s.clone())));
    let got = c.get("ns", &deployments(), "web").await.unwrap();
    assert_eq!(
        got,
        Scale {
            namespace: "ns".into(),
            name: "web".into(),
            uid: "u1".into(),
            resource_version: "7".into(),
            replicas: 3,
            status_replicas: 2,
            selector: "app=web".into(),
        },
        "the selector is how the HPA finds the pods to read metrics for"
    );
}

#[tokio::test]
async fn scale_update_puts_the_advertised_kind_with_the_read_resource_version() {
    let s = cluster();
    s.on(
        "PUT /apis/apps/v1/namespaces/ns/deployments/web/scale",
        200,
        scale_json(5),
    );
    let c = ScaleClient::new(s.clone(), Arc::new(Discovery::new(s.clone())));
    let mut scale = Scale {
        namespace: "ns".into(),
        name: "web".into(),
        uid: "u1".into(),
        resource_version: "7".into(),
        ..Scale::default()
    };
    scale.replicas = 5;
    let out = c.update("ns", &deployments(), &scale).await.unwrap();
    assert_eq!(out.replicas, 5);
    let log = s.log.lock().unwrap();
    let put: Value = serde_json::from_str(log.last().unwrap().1.as_ref().unwrap()).unwrap();
    assert_eq!(put["apiVersion"], "autoscaling/v1");
    assert_eq!(put["kind"], "Scale");
    assert_eq!(put["spec"]["replicas"], 5);
    assert_eq!(
        put["metadata"]["resourceVersion"], "7",
        "without it a rescale would silently overwrite a concurrent change"
    );
}

#[tokio::test]
async fn scale_update_conflict_is_distinguishable_so_the_caller_can_retry() {
    let s = cluster();
    s.on(
        "PUT /apis/apps/v1/namespaces/ns/deployments/web/scale",
        409,
        json!({"kind": "Status", "message": "the object has been modified"}),
    );
    let c = ScaleClient::new(s.clone(), Arc::new(Discovery::new(s.clone())));
    let err = c
        .update(
            "ns",
            &deployments(),
            &Scale {
                name: "web".into(),
                ..Scale::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScaleError::Conflict(m) if m.contains("the object has been modified")));
}

#[tokio::test]
async fn mappings_are_tried_in_order_and_the_first_error_is_reported() {
    let s = cluster();
    let ok = "GET /apis/apps/v1/namespaces/ns/deployments/web/scale";
    s.on(ok, 404, json!({"message": "not found"}));
    let c = ScaleClient::new(s.clone(), Arc::new(Discovery::new(s.clone())));
    let mappings = vec![
        Mapping {
            group: "apps".into(),
            version: "v1".into(),
            resource: "deployments".into(),
            kind: "Deployment".into(),
            namespaced: true,
        },
        Mapping {
            group: "apps".into(),
            version: "v1".into(),
            resource: "missing".into(),
            kind: "Missing".into(),
            namespaced: true,
        },
    ];
    let err = c
        .get_for_mappings("ns", "web", &mappings)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("HTTP 404 Not Found: not found"),
        "the first mapping's error explains the failure; got {err}"
    );
    s.on(ok, 200, scale_json(1));
    let (scale, gr) = c.get_for_mappings("ns", "web", &mappings).await.unwrap();
    assert_eq!(
        (scale.replicas, gr.to_string()),
        (1, "deployments.apps".into())
    );
    assert_eq!(
        c.get_for_mappings("ns", "web", &[])
            .await
            .unwrap_err()
            .to_string(),
        "unrecognized resource"
    );
}

fn pod_metrics(items: Value) -> Value {
    json!({"kind": "PodMetricsList", "items": items})
}

fn pm(name: &str, containers: Value) -> Value {
    json!({"metadata": {"name": name}, "timestamp": "2026-01-02T03:04:05Z", "window": "30s",
        "containers": containers})
}

fn metrics(s: &Arc<Script>) -> MetricsClient<Script> {
    MetricsClient::new(s.clone(), Arc::new(Discovery::new(s.clone())))
}

#[tokio::test]
async fn resource_metric_sums_containers_and_skips_pods_missing_the_resource() {
    let s = cluster();
    s.on(
        "GET /apis/metrics.k8s.io/v1beta1/namespaces/ns/pods?labelSelector=app%3Dweb",
        200,
        pod_metrics(json!([
            pm("a", json!([{"name": "x", "usage": {"cpu": "100m"}}, {"name": "y", "usage": {"cpu": "50000000n"}}])),
            pm("b", json!([{"name": "x", "usage": {"memory": "1Mi"}}])),
            pm("c", json!([])),
        ])),
    );
    let (got, ts) = metrics(&s)
        .get_resource_metric("cpu", "ns", "app=web", "")
        .await
        .unwrap();
    assert_eq!(
        got.len(),
        1,
        "pods without the resource must be dropped, not read as zero usage"
    );
    assert_eq!(got["a"].value, 150);
    assert_eq!(got["a"].window_ms, 30_000);
    assert_eq!(ts, 1767323045000);
}

#[tokio::test]
async fn container_metric_reads_only_the_named_container() {
    let s = cluster();
    s.on(
        "GET /apis/metrics.k8s.io/v1beta1/namespaces/ns/pods?labelSelector=app%3Dweb",
        200,
        pod_metrics(json!([
            pm("a", json!([{"name": "app", "usage": {"cpu": "200m"}}, {"name": "side", "usage": {"cpu": "900m"}}])),
            pm("b", json!([{"name": "side", "usage": {"cpu": "900m"}}])),
        ])),
    );
    let (got, _) = metrics(&s)
        .get_resource_metric("cpu", "ns", "app=web", "app")
        .await
        .unwrap();
    assert_eq!(got.keys().collect::<Vec<_>>(), ["a"]);
    assert_eq!(got["a"].value, 200);
}

#[tokio::test]
async fn an_empty_metrics_list_is_an_error_so_the_hpa_reports_missing_metrics() {
    let s = cluster();
    s.on(
        "GET /apis/metrics.k8s.io/v1beta1/namespaces/ns/pods",
        200,
        pod_metrics(json!([])),
    );
    let err = metrics(&s)
        .get_resource_metric("cpu", "ns", "", "")
        .await
        .unwrap_err();
    assert_eq!(err, "no metrics returned from resource metrics API");
}

fn mv(name: &str, value: &str) -> Value {
    json!({"describedObject": {"kind": "Pod", "name": name}, "timestamp": "2026-01-02T03:04:05Z",
        "windowSeconds": 20, "value": value, "metric": {"name": "qps"}})
}

#[tokio::test]
async fn raw_metric_lists_pods_through_the_preferred_custom_version() {
    let s = cluster();
    s.on(
        "GET /apis/custom.metrics.k8s.io/v1beta2/namespaces/ns/pods/*/qps?labelSelector=app%3Dweb&metricLabelSelector=env%3Dprod",
        200,
        json!({"items": [mv("a", "1500m"), mv("b", "2")]}),
    );
    let (got, _) = metrics(&s)
        .get_raw_metric("qps", "ns", "app=web", "env=prod")
        .await
        .unwrap();
    assert_eq!(got["a"].value, 1500);
    assert_eq!(got["b"].value, 2000);
    assert_eq!(got["a"].window_ms, 20_000);
}

#[tokio::test]
async fn object_metric_maps_the_kind_to_its_group_resource() {
    let s = cluster();
    s.on(
        "GET /apis/custom.metrics.k8s.io/v1beta2/namespaces/ns/deployments.apps/web/qps",
        200,
        json!({"items": [mv("web", "7")]}),
    );
    let obj = ObjectRef {
        api_version: "apps/v1".into(),
        kind: "Deployment".into(),
        name: "web".into(),
    };
    let (v, _) = metrics(&s)
        .get_object_metric("qps", "ns", &obj, "")
        .await
        .unwrap();
    assert_eq!(v, 7000);
}

#[tokio::test]
async fn object_metric_demands_exactly_one_value_because_two_would_be_ambiguous() {
    let s = cluster();
    s.on(
        "GET /apis/custom.metrics.k8s.io/v1beta2/namespaces/ns/deployments.apps/web/qps",
        200,
        json!({"items": [mv("web", "7"), mv("web", "8")]}),
    );
    let obj = ObjectRef {
        api_version: "apps/v1".into(),
        kind: "Deployment".into(),
        name: "web".into(),
    };
    let err = metrics(&s)
        .get_object_metric("qps", "ns", &obj, "")
        .await
        .unwrap_err();
    assert!(
        err.ends_with("returned 2 results when we asked for exactly one"),
        "{err}"
    );
}

#[tokio::test]
async fn a_namespace_object_reads_the_namespaces_own_metric() {
    let s = cluster();
    s.on(
        "GET /apis/custom.metrics.k8s.io/v1beta2/namespaces/ns/metrics/qps",
        200,
        json!({"items": [mv("ns", "3")]}),
    );
    let obj = ObjectRef {
        api_version: "v1".into(),
        kind: "Namespace".into(),
        name: "other".into(),
    };
    let (v, _) = metrics(&s)
        .get_object_metric("qps", "ns", &obj, "")
        .await
        .unwrap();
    assert_eq!(
        v, 3000,
        "the HPA's own namespace, never the named one, so a tenant cannot read another's metric"
    );
}

#[tokio::test]
async fn external_metric_returns_every_matching_value() {
    let s = cluster();
    s.on(
        "GET /apis/external.metrics.k8s.io/v1beta1/namespaces/ns/queue_len?labelSelector=q%3Dmain",
        200,
        json!({"items": [
            {"metricName": "queue_len", "timestamp": "2026-01-02T03:04:05Z", "value": "10"},
            {"metricName": "queue_len", "timestamp": "2026-01-02T03:04:06Z", "value": "500m"},
        ]}),
    );
    let (vals, ts) = metrics(&s)
        .get_external_metric("queue_len", "ns", "q=main")
        .await
        .unwrap();
    assert_eq!(vals, [10_000, 500]);
    assert_eq!(ts, 1767323045000);
}

#[tokio::test]
async fn a_failed_metrics_read_names_the_api_that_failed() {
    let s = cluster();
    s.on(
        "GET /apis/external.metrics.k8s.io/v1beta1/namespaces/ns/m",
        503,
        json!({"message": "the server is currently unable to handle the request"}),
    );
    let err = metrics(&s)
        .get_external_metric("m", "ns", "")
        .await
        .unwrap_err();
    assert!(
        err.starts_with("unable to fetch metrics from external metrics API:"),
        "{err}"
    );
}

fn pod_page(names: &[&str], cont: &str) -> Value {
    let items: Vec<Value> = names
        .iter()
        .map(|n| {
            json!({"metadata": {"name": n, "labels": {"app": "web", "tier": "fe"}},
                "spec": {"overhead": {"cpu": "10m"}, "containers": [{"name": "app", "resources": {"requests": {"cpu": "250m", "memory": "64Mi"}}}],
                         "initContainers": [{"name": "side", "restartPolicy": "Always", "resources": {"requests": {"cpu": "100m"}}},
                                            {"name": "init"}]},
                "status": {"phase": "Running", "startTime": "2026-01-02T03:04:00Z",
                    "conditions": [{"type": "Initialized", "status": "True"},
                                   {"type": "Ready", "status": "False", "lastTransitionTime": "2026-01-02T03:04:05Z"}]}})
        })
        .collect();
    json!({"metadata": {"continue": cont}, "items": items})
}

#[tokio::test]
async fn pod_list_follows_pages_and_projects_what_the_calculator_reads() {
    let s = Arc::new(Script::default());
    s.on(
        "GET /api/v1/namespaces/ns/pods?limit=500&labelSelector=app%3Dweb",
        200,
        pod_page(&["a"], "t1"),
    );
    s.on(
        "GET /api/v1/namespaces/ns/pods?limit=500&labelSelector=app%3Dweb&continue=t1",
        200,
        pod_page(&["b"], ""),
    );
    let pods = list_pods(&*s, "ns", "app=web").await.unwrap();
    assert_eq!(
        pods.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    let p = &pods[0];
    assert_eq!(p.phase, Phase::Running);
    assert_eq!(p.start_time_ms, Some(1767323040000));
    assert!(!p.deleting);
    let ready = p.ready.unwrap();
    assert_eq!(
        (ready.status, ready.last_transition_ms),
        (CondStatus::False, 1767323045000),
        "readiness decides whether a pod's metrics count, and the transition time how long it has been settling"
    );
    assert_eq!(
        p.labels.get("tier"),
        Some("fe"),
        "the ambiguous-selector check matches HPA selectors against these labels"
    );
    assert_eq!(
        p.overhead["cpu"], 10,
        "RuntimeClass overhead is part of a pod's request, so dropping it skews utilization"
    );
    assert_eq!(p.containers[0].requests["cpu"], 250);
    assert_eq!(p.containers[0].requests["memory"], 64 * 1024 * 1024 * 1000);
    assert!(
        p.init_containers[0].restartable,
        "sidecars count toward a pod's requests"
    );
    assert!(!p.init_containers[1].restartable);
    assert!(p.pod_requests.is_empty());
}

#[tokio::test]
async fn pod_times_that_are_null_stay_unset_and_a_null_ready_transition_is_the_zero_time() {
    let s = Arc::new(Script::default());
    s.on(
        "GET /api/v1/namespaces/ns/pods?limit=500&labelSelector=",
        200,
        json!({"items": [{"metadata": {"name": "p", "deletionTimestamp": null},
            "status": {"phase": "Pending", "startTime": null,
                "conditions": [{"type": "Ready", "status": "Unknown"}]}}]}),
    );
    let p = list_pods(&*s, "ns", "").await.unwrap().remove(0);
    assert_eq!(
        p.start_time_ms, None,
        "a pod that has not started has no start time"
    );
    assert!(!p.deleting);
    assert_eq!(p.phase, Phase::Pending);
    assert_eq!(
        p.ready.unwrap().last_transition_ms,
        ZERO_TIME_MS,
        "a missing transition time is upstream's zero time, not an error that hides the pod"
    );
}

#[tokio::test]
async fn a_pod_whose_lists_the_apiserver_serves_as_null_still_reads() {
    let s = Arc::new(Script::default());
    s.on(
        "GET /api/v1/namespaces/ns/pods?limit=500&labelSelector=",
        200,
        json!({"items": [{"metadata": {"name": "p"},
            "spec": {"containers": null, "initContainers": null},
            "status": {"phase": "Running", "conditions": null}}]}),
    );
    let p = list_pods(&*s, "ns", "").await.unwrap().remove(0);
    assert!(
        p.containers.is_empty() && p.init_containers.is_empty() && p.ready.is_none(),
        "Go decodes null as an empty slice; failing here stopped every HPA on a live cluster, whose pods carry `initContainers: null`"
    );
}

#[test]
fn a_null_metric_time_is_the_zero_time_but_an_empty_one_is_an_error_as_upstream() {
    assert_eq!(timestamp_ms(None), Ok(ZERO_TIME_MS));
    assert_eq!(timestamp_ms(Some("1970-01-01T00:00:01Z")), Ok(1000));
    assert!(timestamp_ms(Some("yesterday")).is_err());
    assert!(
        timestamp_ms(Some("")).is_err(),
        "metav1.Time fails the read on an empty string; treating it as unset would scale on data upstream refuses"
    );
    assert!(optional_timestamp_ms(Some("")).is_err());
    assert_eq!(optional_timestamp_ms(None), Ok(None));
}

#[tokio::test]
async fn a_metric_without_a_timestamp_still_reads_with_the_zero_time() {
    let s = cluster();
    s.on(
        "GET /apis/metrics.k8s.io/v1beta1/namespaces/ns/pods",
        200,
        pod_metrics(json!([{"metadata": {"name": "a"}, "timestamp": null,
            "containers": [{"name": "x", "usage": {"cpu": "1"}}]}])),
    );
    let (got, ts) = metrics(&s)
        .get_resource_metric("cpu", "ns", "", "")
        .await
        .unwrap();
    assert_eq!(
        (got["a"].timestamp_ms, ts),
        (ZERO_TIME_MS, ZERO_TIME_MS),
        "failing the whole read would stop scaling for one metrics-server glitch"
    );
}

#[tokio::test]
async fn raw_metric_window_is_windowseconds_or_the_default_minute() {
    let s = cluster();
    let mut item = mv("a", "1");
    item.as_object_mut().unwrap().remove("windowSeconds");
    item["window"] = json!(5);
    s.on(
        "GET /apis/custom.metrics.k8s.io/v1beta2/namespaces/ns/pods/*/qps",
        200,
        json!({"items": [item]}),
    );
    let (got, _) = metrics(&s)
        .get_raw_metric("qps", "ns", "", "")
        .await
        .unwrap();
    assert_eq!(
        got["a"].window_ms, 60_000,
        "the custom metrics API has no `window` field; only windowSeconds counts"
    );
}

#[tokio::test]
async fn raw_metric_reports_the_missing_custom_api_before_the_unmappable_pod_kind() {
    let s = Arc::new(Script::default());
    s.on("GET /api", 200, list(vec![]));
    s.on("GET /apis", 200, list(vec![]));
    let err = metrics(&s)
        .get_raw_metric("qps", "ns", "", "")
        .await
        .unwrap_err();
    assert_eq!(
        err,
        "unable to fetch metrics from custom metrics API: no custom metrics API (custom.metrics.k8s.io) registered",
        "upstream resolves the custom API version first, so that is the error an operator sees"
    );
}

#[test]
fn an_overflowing_window_is_an_error_not_a_panic_in_the_controller() {
    assert!(go_duration("999999999999999999999h").is_err());
    assert!(
        go_duration("9223372037s").is_err(),
        "beyond an int64 of nanoseconds, as Go rejects"
    );
    assert_eq!(window_ms("1.5s"), Ok(1500));
}

#[tokio::test]
async fn a_scale_kind_other_than_autoscaling_v1_is_put_as_advertised() {
    let s = Arc::new(Script::default());
    s.on("GET /api", 200, list(vec![]));
    s.on(
        "GET /apis",
        200,
        list(vec![group(
            "example.io",
            vec![version(
                "v1",
                vec![res("widgets", "Widget", Some(("example.io", "v2")))],
            )],
        )]),
    );
    s.on(
        "PUT /apis/example.io/v1/namespaces/ns/widgets/w/scale",
        200,
        scale_json(2),
    );
    let c = ScaleClient::new(s.clone(), Arc::new(Discovery::new(s.clone())));
    let gr = GroupResource {
        group: "example.io".into(),
        resource: "widgets".into(),
    };
    let scale = Scale {
        name: "w".into(),
        replicas: 2,
        ..Scale::default()
    };
    c.update("ns", &gr, &scale).await.unwrap();
    let log = s.log.lock().unwrap();
    let put: Value = serde_json::from_str(log.last().unwrap().1.as_ref().unwrap()).unwrap();
    assert_eq!(
        (put["apiVersion"].as_str(), put["kind"].as_str()),
        (Some("example.io/v2"), Some("Scale")),
        "a CRD may serve its own scale kind; sending autoscaling/v1 would be rejected"
    );
}

#[tokio::test]
async fn pod_list_errors_instead_of_returning_a_partial_set() {
    let s = Arc::new(Script::default());
    s.on(
        "GET /api/v1/namespaces/ns/pods?limit=500&labelSelector=",
        500,
        json!({"message": "boom"}),
    );
    assert!(list_pods(&*s, "ns", "")
        .await
        .unwrap_err()
        .contains("HTTP 500"));
}
