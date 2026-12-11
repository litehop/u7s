use super::*;
use crate::controllers::hpa::quantity::Quantity;
use crate::controllers::hpa::types::{
    Condition, CrossVersionObjectReference, ExternalMetricSource, HpaBehavior, HpaScalingPolicy,
    HpaScalingRules, HpaSpec, MetricIdentifier, MetricTarget, ResourceMetricSource,
};
use hyper::StatusCode;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

/// A scripted API server: every request is logged, and a route answers its queued responses in
/// order, repeating the last one.
#[derive(Default)]
struct Api {
    routes: Mutex<HashMap<String, VecDeque<(StatusCode, String)>>>,
    log: Mutex<Vec<(String, Option<String>)>>,
}

impl Api {
    fn on(&self, key: &str, status: u16, body: Value) -> &Self {
        self.routes
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .push_back((StatusCode::from_u16(status).unwrap(), body.to_string()));
        self
    }

    /// Forgets what `key` answered so far and answers `body` from now on.
    fn replace(&self, key: &str, status: u16, body: Value) -> &Self {
        self.routes.lock().unwrap().remove(key);
        self.on(key, status, body)
    }

    fn answer(&self, key: String, body: Option<String>) -> Result<(StatusCode, String), String> {
        self.log.lock().unwrap().push((key.clone(), body));
        let mut routes = self.routes.lock().unwrap();
        let q = routes
            .get_mut(&key)
            .ok_or_else(|| format!("unscripted {key}"))?;
        Ok(if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q[0].clone()
        })
    }

    fn count(&self, key: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k == key)
            .count()
    }

    fn body(&self, key: &str) -> Value {
        let log = self.log.lock().unwrap();
        let (_, body) = log
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .unwrap_or_else(|| panic!("no request {key}"));
        serde_json::from_str(body.as_ref().expect("a PUT body")).unwrap()
    }
}

impl Http for Api {
    async fn get(&self, path: &str, _accept: &str) -> Result<(StatusCode, String), String> {
        self.answer(format!("GET {path}"), None)
    }

    async fn put(&self, path: &str, body: String) -> Result<(StatusCode, String), String> {
        self.answer(format!("PUT {path}"), Some(body))
    }
}

#[derive(Default)]
struct Recorded(Mutex<Vec<(Kind, String, String)>>);

impl Events for Arc<Recorded> {
    fn event(&self, _hpa: &Hpa, kind: Kind, reason: &str, message: String) {
        self.0
            .lock()
            .unwrap()
            .push((kind, reason.to_owned(), message));
    }
}

impl Recorded {
    fn has(&self, reason: &str) -> bool {
        self.0.lock().unwrap().iter().any(|e| e.1 == reason)
    }

    fn message(&self, reason: &str) -> String {
        self.0
            .lock()
            .unwrap()
            .iter()
            .find(|e| e.1 == reason)
            .unwrap_or_else(|| panic!("no {reason} event"))
            .2
            .clone()
    }
}

const NOW: &str = "2026-12-10T00:10:00Z";
const SCALE: &str = "/apis/apps/v1/namespaces/ns/deployments/web/scale";
const HPA_PATH: &str = "/apis/autoscaling/v2/namespaces/ns/horizontalpodautoscalers/web";
const STATUS_PATH: &str = "/apis/autoscaling/v2/namespaces/ns/horizontalpodautoscalers/web/status";

fn now_ms() -> i64 {
    crate::time::parse_time(NOW).unwrap() * 1000
}

fn put_scale() -> String {
    format!("PUT {SCALE}")
}

fn put_status_key() -> String {
    format!("PUT {STATUS_PATH}")
}

fn scale_body(replicas: i32, selector: &str) -> Value {
    json!({"metadata": {"name": "web", "namespace": "ns", "uid": "s1", "resourceVersion": "7"},
        "spec": {"replicas": replicas}, "status": {"replicas": replicas, "selector": selector}})
}

fn pod(name: &str) -> Value {
    json!({"metadata": {"name": name, "labels": {"app": "web"}},
        "spec": {"containers": [{"name": "c", "resources": {"requests": {"cpu": "1"}}}]},
        "status": {"phase": "Running", "startTime": "2026-12-09T00:00:00Z",
            "conditions": [{"type": "Ready", "status": "True",
                "lastTransitionTime": "2026-12-09T00:00:30Z"}]}})
}

fn pod_metrics(names: &[String], usage: &str) -> Value {
    json!({"items": names.iter().map(|n| json!({
        "metadata": {"name": n}, "timestamp": NOW, "window": "30s",
        "containers": [{"name": "c", "usage": {"cpu": usage}}]})).collect::<Vec<_>>()})
}

fn pods_path(selector: &str) -> String {
    format!(
        "GET /api/v1/namespaces/ns/pods?limit=500&labelSelector={}",
        crate::informer::enc(selector)
    )
}

fn metrics_path(selector: &str) -> String {
    format!(
        "GET /apis/metrics.k8s.io/v1beta1/namespaces/ns/pods?labelSelector={}",
        crate::informer::enc(selector)
    )
}

fn cpu_hpa(target_utilization: i32) -> Hpa {
    Hpa {
        name: "web".into(),
        namespace: "ns".into(),
        uid: "h1".into(),
        generation: 3,
        spec: HpaSpec {
            scale_target_ref: CrossVersionObjectReference {
                kind: "Deployment".into(),
                name: "web".into(),
                api_version: "apps/v1".into(),
            },
            min_replicas: Some(1),
            max_replicas: 10,
            metrics: vec![MetricSpec {
                type_: RESOURCE.into(),
                resource: Some(ResourceMetricSource {
                    name: "cpu".into(),
                    target: MetricTarget {
                        type_: "Utilization".into(),
                        average_utilization: Some(target_utilization),
                        ..Default::default()
                    },
                }),
                ..Default::default()
            }],
            behavior: None,
        },
        status: HpaStatus::default(),
    }
}

/// A cluster with a `replicas`-pod `web` Deployment whose pods each use `usage` CPU against a
/// 1-CPU request.
fn cluster(replicas: i32, usage: &str) -> Arc<Api> {
    let api = Arc::new(Api::default());
    let res = json!({"resource": "deployments", "scope": "Namespaced",
        "responseKind": {"kind": "Deployment"},
        "subresources": [{"subresource": "scale",
            "responseKind": {"group": "autoscaling", "version": "v1", "kind": "Scale"}}]});
    api.on(
        "GET /api",
        200,
        json!({"kind": "APIGroupDiscoveryList", "items": []}),
    );
    api.on(
        "GET /apis",
        200,
        json!({"kind": "APIGroupDiscoveryList", "items": [
            {"metadata": {"name": "apps"}, "versions": [{"version": "v1", "resources": [res]}]}]}),
    );
    api.on(&format!("GET {SCALE}"), 200, scale_body(replicas, "app=web"));
    api.on(&put_scale(), 200, scale_body(replicas, "app=web"));
    let names: Vec<String> = (0..replicas.max(1)).map(|i| format!("p{i}")).collect();
    api.on(
        &pods_path("app=web"),
        200,
        json!({"items": names.iter().map(|n| pod(n)).collect::<Vec<_>>()}),
    );
    api.on(&metrics_path("app=web"), 200, pod_metrics(&names, usage));
    api.on(
        &format!("GET {HPA_PATH}"),
        200,
        json!({"metadata": {"name": "web", "namespace": "ns", "uid": "h1", "resourceVersion": "100"},
            "spec": {}, "status": {}}),
    );
    api.on(
        &put_status_key(),
        200,
        json!({"metadata": {"name": "web", "uid": "h1", "resourceVersion": "200"}}),
    );
    api
}

fn reconciler(api: &Arc<Api>) -> (Reconciler<Api, Arc<Recorded>>, Arc<Recorded>) {
    let events = Arc::new(Recorded::default());
    let r = Reconciler::new(
        api.clone(),
        events.clone(),
        &Settings {
            tolerance: 0.1,
            downscale_stabilization_secs: 300,
            cpu_initialization_period_ms: 300_000,
            initial_readiness_delay_ms: 30_000,
        },
    );
    (r, events)
}

fn written_status(api: &Api) -> Value {
    api.body(&put_status_key())["status"].clone()
}

fn condition(status: &Value, type_: &str) -> Value {
    status["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == type_)
        .unwrap_or_else(|| panic!("no {type_} condition in {status}"))
        .clone()
}

fn status_and_reason(c: &Value) -> (Value, Value) {
    (c["status"].clone(), c["reason"].clone())
}

#[tokio::test]
async fn load_above_target_scales_the_deployment_up_within_the_rate_cap_and_reports_why() {
    let api = cluster(2, "1500m");
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.body(&put_scale())["spec"]["replicas"],
        4,
        "150% against a 50% target asks for 6, but without behavior a rescale is capped at max(2x, 4)"
    );
    assert_eq!(
        events.message("SuccessfulRescale"),
        "New size: 4; reason: cpu resource utilization (percentage of request) above target",
        "kubectl describe shows this message"
    );
    let s = written_status(&api);
    assert_eq!(
        (s["currentReplicas"].clone(), s["desiredReplicas"].clone()),
        (json!(2), json!(4))
    );
    assert_eq!(
        s["observedGeneration"], 3,
        "observedGeneration tells clients the spec was seen"
    );
    assert!(
        s["lastScaleTime"].is_string(),
        "a rescale stamps lastScaleTime"
    );
    assert_eq!(
        s["currentMetrics"][0]["resource"]["current"]["averageUtilization"],
        150
    );
    assert_eq!(condition(&s, "ScalingActive")["status"], "True");
    assert_eq!(condition(&s, "AbleToScale")["reason"], "SucceededRescale");
    assert_eq!(
        status_and_reason(&condition(&s, "ScalingLimited")),
        (json!("True"), json!("ScaleUpLimit"))
    );
}

#[tokio::test]
async fn load_within_tolerance_leaves_the_scale_alone_but_still_publishes_the_status() {
    let api = cluster(2, "520m");
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.count(&put_scale()),
        0,
        "52% against 50% is inside the 10% tolerance band; rescaling would flap"
    );
    let s = written_status(&api);
    assert_eq!(s["desiredReplicas"], 2);
    assert!(s.get("lastScaleTime").is_none_or(Value::is_null));
    assert_eq!(condition(&s, "AbleToScale")["reason"], "ReadyForNewScale");
    assert!(!events.has("SuccessfulRescale"));
}

#[tokio::test]
async fn an_unchanged_status_is_not_written_again() {
    let api = cluster(2, "520m");
    let (r, _) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    r.register(&hpa);
    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();
    hpa.status = serde_json::from_value(written_status(&api)).unwrap();
    api.log.lock().unwrap().clear();

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.count(&put_status_key()),
        0,
        "a write every 15 s per HPA would bump resourceVersion forever and wake every watcher"
    );
}

#[tokio::test]
async fn a_restart_does_not_scale_down_before_the_stabilization_window_has_history() {
    let api = cluster(5, "100m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.count(&put_scale()),
        0,
        "the first look seeds the window with the current 5, so 20% load must not drop it to 1 at once"
    );
    assert_eq!(
        condition(&written_status(&api), "AbleToScale")["reason"],
        "ScaleDownStabilized"
    );
}

#[tokio::test]
async fn low_load_scales_down_once_the_window_has_passed() {
    let api = cluster(5, "100m");
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();
    assert_eq!(api.count(&put_scale()), 0);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms() + 301_000)
        .await
        .unwrap();

    assert_eq!(api.body(&put_scale())["spec"]["replicas"], 1);
    assert_eq!(
        events.message("SuccessfulRescale"),
        "New size: 1; reason: All metrics below target"
    );
}

#[tokio::test]
async fn behavior_policies_limit_a_scale_down_and_apply_the_hpas_own_window() {
    let api = cluster(10, "100m");
    let (r, _) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.behavior = Some(HpaBehavior {
        scale_down: Some(HpaScalingRules {
            stabilization_window_seconds: Some(0),
            policies: vec![HpaScalingPolicy {
                type_: "Pods".into(),
                value: 2,
                period_seconds: 60,
            }],
            ..Default::default()
        }),
        ..Default::default()
    });
    r.register(&hpa);
    r.reconcile_autoscaler(&hpa, "ns/web", now_ms() - 600_000)
        .await
        .unwrap();

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.body(&put_scale())["spec"]["replicas"],
        8,
        "a Pods policy of 2 per minute caps the drop from 10 even though load asks for 2"
    );
    assert_eq!(
        condition(&written_status(&api), "ScalingLimited")["reason"],
        "ScaleDownLimit"
    );
}

#[tokio::test]
async fn a_target_kind_the_cluster_does_not_serve_is_reported_on_the_hpa_not_swallowed() {
    let api = cluster(2, "1");
    let (r, events) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.scale_target_ref.kind = "Widget".into();

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.starts_with("unable to determine resource for scale target reference"),
        "{err}"
    );
    assert!(events.has("FailedGetScale"));
    assert_eq!(
        status_and_reason(&condition(&written_status(&api), "AbleToScale")),
        (json!("False"), json!("FailedGetScale")),
        "without this condition kubectl shows a healthy HPA that never scales"
    );
}

#[tokio::test]
async fn an_unparseable_target_api_version_is_a_spec_error_with_the_upstream_text() {
    let api = cluster(2, "1");
    let (r, _) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.scale_target_ref.api_version = "a/b/c".into();

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert_eq!(
        err,
        "invalid API version in scale target reference: unexpected GroupVersion string: a/b/c"
    );
}

#[tokio::test]
async fn a_target_without_a_selector_cannot_be_measured_and_says_so() {
    let api = cluster(2, "1");
    api.replace(&format!("GET {SCALE}"), 200, scale_body(2, ""));
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(err.contains("selector is required"), "{err}");
    assert!(events.has("SelectorRequired"));
    assert!(events.has("FailedComputeMetricsReplicas"));
    assert_eq!(
        condition(&written_status(&api), "ScalingActive")["reason"],
        "InvalidSelector"
    );
    assert_eq!(api.count(&put_scale()), 0);
}

#[tokio::test]
async fn an_invalid_selector_is_reported_instead_of_listing_every_pod() {
    let api = cluster(2, "1");
    api.replace(&format!("GET {SCALE}"), 200, scale_body(2, "app in"));
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.contains("couldn't convert selector into a corresponding internal selector object"),
        "{err}"
    );
    assert!(events.has("InvalidSelector"));
    assert_eq!(
        api.count(&pods_path("app in")),
        0,
        "a selector that does not parse must not reach the pods LIST"
    );
}

#[tokio::test]
async fn pods_claimed_by_two_hpas_are_refused_by_both() {
    let api = cluster(2, "1500m");
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    r.selectors.put_if_absent(
        "ns",
        Key {
            namespace: "ns".into(),
            name: "other".into(),
        },
        crate::controllers::hpa::label_selector::parse("app=web").unwrap(),
    );

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.contains(
            "pods by selector app=web are controlled by more than one HPA (e.g. [ns/other ns/web])"
        ),
        "{err}"
    );
    assert!(events.has("AmbiguousSelector"));
    assert_eq!(
        condition(&written_status(&api), "ScalingActive")["reason"],
        "AmbiguousSelector"
    );
    assert_eq!(
        api.count(&put_scale()),
        0,
        "two HPAs scaling one workload would fight; neither may act"
    );
}

#[tokio::test]
async fn a_freshly_registered_hpa_selects_no_pod_so_it_cannot_make_another_ambiguous() {
    let api = cluster(2, "1500m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    let mut newcomer = cpu_hpa(50);
    newcomer.name = "newcomer".into();
    r.register(&newcomer);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.count(&put_scale()),
        1,
        "an HPA that has not parsed its selector yet matches nothing (labels.Nothing)"
    );
}

#[tokio::test]
async fn unregister_drops_the_selector_so_a_deleted_hpa_stops_blocking_its_neighbours() {
    let api = cluster(2, "1500m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    let mut gone = cpu_hpa(50);
    gone.name = "gone".into();
    r.register(&gone);
    r.selectors.put_if_present(
        "ns",
        &Key {
            namespace: "ns".into(),
            name: "gone".into(),
        },
        crate::controllers::hpa::label_selector::parse("app=web").unwrap(),
    );
    r.unregister(&gone);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.count(&put_scale()), 1);
}

#[tokio::test]
async fn missing_metrics_stop_scaling_and_say_which_metric_failed() {
    let api = cluster(2, "1");
    api.replace(&metrics_path("app=web"), 200, json!({"items": []}));
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.contains("invalid metrics (1 invalid out of 1), first error is: failed to get cpu resource metric value: failed to get cpu utilization: unable to get metrics for resource cpu: no metrics returned from resource metrics API"),
        "{err}"
    );
    assert!(events.has("FailedGetResourceMetric"));
    assert!(events.has("FailedComputeMetricsReplicas"));
    assert_eq!(
        status_and_reason(&condition(&written_status(&api), "ScalingActive")),
        (json!("False"), json!("FailedGetResourceMetric"))
    );
    assert_eq!(
        api.count(&put_scale()),
        0,
        "no data must never scale a workload"
    );
}

#[tokio::test]
async fn a_zero_replica_target_the_user_parked_is_left_at_zero_with_scaling_disabled() {
    let api = cluster(0, "1");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.count(&put_scale()), 0);
    assert_eq!(
        status_and_reason(&condition(&written_status(&api), "ScalingActive")),
        (json!("False"), json!("ScalingDisabled")),
        "a user's scale-to-zero must stay put, not be undone by a CPU metric of no pods"
    );
}

#[tokio::test]
async fn a_target_above_max_is_pulled_down_without_reading_metrics() {
    let api = cluster(12, "1");
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.body(&put_scale())["spec"]["replicas"], 10);
    assert_eq!(
        events.message("SuccessfulRescale"),
        "New size: 10; reason: Current number of replicas above Spec.MaxReplicas"
    );
    assert_eq!(api.count(&metrics_path("app=web")), 0);
}

#[tokio::test]
async fn a_conflicting_scale_write_is_retried_on_the_freshest_scale() {
    let api = cluster(2, "1500m");
    api.replace(&put_scale(), 409, json!({"message": "conflict"}));
    api.on(&put_scale(), 200, scale_body(4, "app=web"));
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.count(&put_scale()), 2);
    assert_eq!(
        api.count(&format!("GET {SCALE}")),
        2,
        "after a conflict the scale is read again so the retry carries the new resourceVersion"
    );
    assert!(events.has("SuccessfulRescale"));
}

#[tokio::test]
async fn a_failed_scale_write_is_an_event_and_a_false_condition_and_not_a_recorded_rescale() {
    let api = cluster(2, "1500m");
    api.replace(&put_scale(), 403, json!({"message": "forbidden"}));
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.starts_with("failed to rescale Deployment/ns/web: "),
        "{err}"
    );
    assert!(events.message("FailedRescale").starts_with(
        "New size: 4; reason: cpu resource utilization (percentage of request) above target; error: "
    ));
    let s = written_status(&api);
    assert_eq!(
        status_and_reason(&condition(&s, "AbleToScale")),
        (json!("False"), json!("FailedUpdateScale"))
    );
    assert!(
        s.get("lastScaleTime").is_none_or(Value::is_null),
        "no scale happened, so lastScaleTime must not move"
    );
}

#[tokio::test]
async fn a_failed_status_write_is_an_event_and_an_error() {
    let api = cluster(2, "520m");
    api.replace(
        &put_status_key(),
        409,
        json!({"message": "the object has been modified"}),
    );
    let (r, events) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.starts_with("failed to update status for web: "),
        "{err}"
    );
    assert!(events.has("FailedUpdateStatus"));
}

#[tokio::test]
async fn a_status_computed_for_a_deleted_hpa_is_not_written_onto_its_successor() {
    let api = cluster(2, "520m");
    api.replace(
        &format!("GET {HPA_PATH}"),
        200,
        json!({"metadata": {"name": "web", "uid": "someone-else", "resourceVersion": "5"}}),
    );
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.count(&put_status_key()), 0);
}

#[tokio::test]
async fn a_cache_older_than_our_own_status_write_is_not_reconciled_from() {
    let api = cluster(2, "520m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    let (deleted, res) = r
        .reconcile_key("ns/web", Some(&hpa), "100", now_ms())
        .await;
    assert_eq!((deleted, res), (false, Ok(())));
    assert_eq!(
        api.count(&put_status_key()),
        1,
        "the write is stamped resourceVersion 200"
    );
    api.log.lock().unwrap().clear();

    let (deleted, res) = r
        .reconcile_key("ns/web", Some(&hpa), "150", now_ms())
        .await;

    assert!(!deleted);
    assert!(
        res.unwrap_err()
            .contains("read version: 150 is not as new as written version: 200"),
        "reconciling from the pre-write cache would recompute and overwrite the status just published"
    );
    assert!(
        api.log.lock().unwrap().is_empty(),
        "a skipped sync must not touch the scale or the pods"
    );

    let (_, res) = r
        .reconcile_key("ns/web", Some(&hpa), "200", now_ms())
        .await;
    assert_eq!(
        res,
        Ok(()),
        "once the informer has caught up the HPA reconciles again"
    );
    assert!(api.count(&pods_path("app=web")) > 0);
}

#[tokio::test]
async fn a_deleted_hpa_is_not_requeued_and_its_delete_event_unblocks_the_key() {
    let api = cluster(2, "520m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    r.reconcile_key("ns/web", Some(&hpa), "100", now_ms())
        .await
        .1
        .unwrap();
    r.unregister(&hpa);

    let (deleted, res) = r.reconcile_key("ns/web", None, "100", now_ms()).await;

    assert_eq!(
        (deleted, res),
        (true, Ok(())),
        "a stale informer must not keep a deleted HPA's key alive"
    );
}

#[tokio::test]
async fn a_malformed_key_is_dropped_not_retried_forever() {
    let api = cluster(2, "1");
    let (r, _) = reconciler(&api);
    let (deleted, res) = r.reconcile_key("a/b/c", None, "1", now_ms()).await;
    assert!(
        deleted,
        "requeueing a key that can never parse would loop at the resync period"
    );
    assert!(res.unwrap_err().contains("unexpected key format"));
}

#[test]
fn group_of_an_api_version_follows_parse_group_version() {
    assert_eq!(parse_group("apps/v1"), Ok("apps"));
    assert_eq!(parse_group("v1"), Ok(""));
    assert_eq!(parse_group(""), Ok(""));
    assert!(parse_group("a/b/c").is_err());
}

fn external_hpa(min_replicas: i32) -> Hpa {
    let mut h = cpu_hpa(50);
    h.spec.min_replicas = Some(min_replicas);
    h.spec.metrics = vec![MetricSpec {
        type_: EXTERNAL.into(),
        external: Some(ExternalMetricSource {
            metric: MetricIdentifier {
                name: "queue_len".into(),
                selector: None,
            },
            target: MetricTarget {
                type_: "AverageValue".into(),
                average_value: Some(Quantity("5".into())),
                ..Default::default()
            },
        }),
        ..Default::default()
    }];
    h
}

fn queue_len_path() -> String {
    "GET /apis/external.metrics.k8s.io/v1beta1/namespaces/ns/queue_len".into()
}

fn queue_len(api: &Api, value: &str) {
    api.on(
        &queue_len_path(),
        200,
        json!({"items": [{"metricName": "queue_len", "timestamp": NOW, "value": value}]}),
    );
}

fn scaled_to_zero_status() -> HpaStatus {
    HpaStatus {
        conditions: vec![Condition {
            type_: SCALED_TO_ZERO.into(),
            status: "True".into(),
            reason: "ScaledToZero".into(),
            message: "the HPA controller scaled the workload to zero".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn immediate_scale_down() -> Option<HpaBehavior> {
    Some(HpaBehavior {
        scale_down: Some(HpaScalingRules {
            stabilization_window_seconds: Some(0),
            policies: vec![HpaScalingPolicy {
                type_: "Percent".into(),
                value: 100,
                period_seconds: 15,
            }],
            ..Default::default()
        }),
        ..Default::default()
    })
}

#[tokio::test]
async fn an_external_metric_at_zero_scales_to_zero_and_records_scaled_to_zero() {
    let api = cluster(2, "1");
    queue_len(&api, "0");
    let (r, events) = reconciler(&api);
    let mut hpa = external_hpa(0);
    hpa.spec.behavior = immediate_scale_down();
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.body(&put_scale())["spec"]["replicas"], 0);
    assert_eq!(
        events.message("SuccessfulRescale"),
        "New size: 0; reason: All metrics below target"
    );
    let s = written_status(&api);
    let c = condition(&s, "ScaledToZero");
    assert_eq!(
        (c["status"].clone(), c["reason"].clone(), c["message"].clone()),
        (
            json!("True"),
            json!("ScaledToZero"),
            json!("the HPA controller scaled the workload to zero")
        ),
        "without this condition the HPA could never tell its own scale-to-zero from a user's, and would not scale back up"
    );
    assert_eq!(s["desiredReplicas"], 0);
}

#[tokio::test]
async fn a_scale_to_zero_without_object_or_external_metrics_is_not_marked_scaled_to_zero() {
    let api = cluster(2, "0");
    let (r, _) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.min_replicas = Some(0);
    hpa.spec.behavior = immediate_scale_down();
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.body(&put_scale())["spec"]["replicas"], 0);
    let c = condition(&written_status(&api), "ScaledToZero");
    assert_eq!(
        status_and_reason(&c),
        (json!("False"), json!("NotScaledToZero")),
        "a CPU-only HPA cannot measure demand at zero pods, so it must never claim to own the zero"
    );
}

#[tokio::test]
async fn a_target_at_zero_that_the_hpa_did_not_scale_stays_at_zero_without_asking_for_metrics() {
    let api = cluster(0, "1");
    queue_len(&api, "20");
    let (r, events) = reconciler(&api);
    let hpa = external_hpa(0);
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(api.count(&put_scale()), 0);
    assert_eq!(
        api.count(&queue_len_path()),
        0,
        "a deployment parked at zero by its owner must not be woken by queue depth"
    );
    let c = condition(&written_status(&api), "ScalingActive");
    assert_eq!(
        (c["status"].clone(), c["reason"].clone(), c["message"].clone()),
        (
            json!("False"),
            json!("ScalingDisabled"),
            json!("scaling is disabled since the replica count of the target is zero")
        )
    );
    assert!(!events.has("SuccessfulRescale"));
}

#[tokio::test]
async fn an_hpa_that_scaled_to_zero_scales_from_zero_when_the_external_metric_returns() {
    let api = cluster(0, "1");
    queue_len(&api, "20");
    let (r, events) = reconciler(&api);
    let mut hpa = external_hpa(0);
    hpa.status = scaled_to_zero_status();
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.body(&put_scale())["spec"]["replicas"],
        4,
        "20 queued items at 5 per pod is 4 pods, within the 0-to-4 rate cap"
    );
    assert_eq!(
        events.message("SuccessfulRescale"),
        "New size: 4; reason: external metric queue_len(nil) above target"
    );
    let s = written_status(&api);
    assert_eq!(
        status_and_reason(&condition(&s, "ScalingActive")),
        (json!("True"), json!("ValidMetricFound"))
    );
    assert_eq!(
        status_and_reason(&condition(&s, "ScaledToZero")),
        (json!("False"), json!("NotScaledToZero")),
        "once the workload is running again the marker must clear"
    );
}

#[tokio::test]
async fn scaling_from_zero_never_lands_below_a_raised_min_replicas() {
    let api = cluster(0, "1");
    queue_len(&api, "0");
    let (r, events) = reconciler(&api);
    let mut hpa = external_hpa(3);
    hpa.status = scaled_to_zero_status();
    hpa.spec.behavior = Some(HpaBehavior::default());
    r.register(&hpa);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    assert_eq!(
        api.body(&put_scale())["spec"]["replicas"],
        3,
        "with behavior set a zero recommendation at zero replicas is not clamped, so an HPA whose minReplicas was raised would stay at zero"
    );
    assert_eq!(
        events.message("SuccessfulRescale"),
        "New size: 3; reason: Current number of replicas below Spec.MinReplicas"
    );
}

fn memory_metric() -> MetricSpec {
    MetricSpec {
        type_: RESOURCE.into(),
        resource: Some(ResourceMetricSource {
            name: "memory".into(),
            target: MetricTarget {
                type_: "Utilization".into(),
                average_utilization: Some(50),
                ..Default::default()
            },
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn one_failing_metric_keeps_the_working_ones_and_scales_up_on_them() {
    let api = cluster(2, "1500m");
    let (r, events) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.metrics.push(memory_metric());
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.starts_with("invalid metrics (1 invalid out of 2), first error is: failed to get memory resource metric value: "),
        "{err}"
    );
    assert_eq!(
        api.body(&put_scale())["spec"]["replicas"],
        4,
        "a broken metric may be hiding load, so the healthy one may still scale up"
    );
    assert!(events.has("FailedGetResourceMetric"));
    let s = written_status(&api);
    assert_eq!(
        status_and_reason(&condition(&s, "ScalingActive")),
        (json!("True"), json!("ValidMetricFound"))
    );
    assert_eq!(
        s["currentMetrics"],
        json!([
            {"type": "Resource", "resource": {"name": "cpu",
                "current": {"averageUtilization": 150, "averageValue": "1500m"}}},
            {"type": ""}
        ]),
        "currentMetrics keeps one slot per spec metric; a failed one is left zero-valued"
    );
}

#[tokio::test]
async fn one_failing_metric_blocks_a_scale_down_the_working_ones_ask_for() {
    let api = cluster(2, "100m");
    let (r, events) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.metrics.insert(0, memory_metric());
    hpa.spec.behavior = immediate_scale_down();
    r.register(&hpa);

    let err = r
        .reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        err.contains("failed to compute desired number of replicas based on listed metrics for Deployment/ns/web: invalid metrics (1 invalid out of 2), first error is: failed to get memory resource metric value: "),
        "{err}"
    );
    assert_eq!(
        api.count(&put_scale()),
        0,
        "scaling down while a metric is unreadable could drop capacity the blind metric needs"
    );
    assert!(events.has("FailedComputeMetricsReplicas"));
    let s = written_status(&api);
    assert_eq!(
        status_and_reason(&condition(&s, "ScalingActive")),
        (json!("False"), json!("FailedGetResourceMetric"))
    );
    assert_eq!(s["currentMetrics"][0], json!({"type": ""}));
    assert_eq!(s["currentMetrics"][1]["resource"]["name"], "cpu");
}

/// The sum of the samples of `name` whose labels include every pair in `labels`. The registry is
/// process-wide and tests run in parallel, so a test reads it as before/after.
fn sample(name: &str, labels: &[(&str, &str)]) -> f64 {
    prometheus::gather()
        .iter()
        .filter(|f| f.name() == name)
        .flat_map(|f| {
            let kind = f.get_field_type();
            f.get_metric().iter().map(move |m| (kind, m))
        })
        .filter(|(_, m)| {
            labels.iter().all(|(k, v)| {
                m.get_label()
                    .iter()
                    .any(|l| l.name() == *k && l.value() == *v)
            })
        })
        .map(|(kind, m)| match kind {
            prometheus::proto::MetricType::HISTOGRAM => m.get_histogram().get_sample_count() as f64,
            prometheus::proto::MetricType::GAUGE => m.get_gauge().get_value(),
            _ => m.get_counter().get_value(),
        })
        .sum()
}

const RECONCILIATIONS: &str = "horizontal_pod_autoscaler_controller_reconciliations_total";
const RECONCILIATION_SECONDS: &str =
    "horizontal_pod_autoscaler_controller_reconciliation_duration_seconds";
const COMPUTATIONS: &str = "horizontal_pod_autoscaler_controller_metric_computation_total";
const COMPUTATION_SECONDS: &str =
    "horizontal_pod_autoscaler_controller_metric_computation_duration_seconds";

#[tokio::test]
async fn a_rescale_is_counted_as_the_action_it_took_with_no_error() {
    let api = cluster(2, "1500m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    let up = [("action", "scale_up"), ("error", "none")];
    let by_type = [("action", "scale_up"), ("error", "none"), ("metric_type", "Resource")];
    let before = [
        sample(RECONCILIATIONS, &up),
        sample(RECONCILIATION_SECONDS, &up),
        sample(COMPUTATIONS, &by_type),
        sample(COMPUTATION_SECONDS, &by_type),
    ];

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap();

    let after = [
        sample(RECONCILIATIONS, &up),
        sample(RECONCILIATION_SECONDS, &up),
        sample(COMPUTATIONS, &by_type),
        sample(COMPUTATION_SECONDS, &by_type),
    ];
    for (i, what) in [
        "reconciliations_total",
        "reconciliation_duration_seconds",
        "metric_computation_total",
        "metric_computation_duration_seconds",
    ]
    .iter()
    .enumerate()
    {
        assert!(
            after[i] > before[i],
            "{what}{{action=scale_up,error=none}} must move on a scale-up: an alert on autoscaling activity reads it"
        );
    }
    assert!(
        prometheus::gather().iter().any(|f| {
            f.name() == "horizontal_pod_autoscaler_controller_desired_replicas"
                && f.get_metric().iter().any(|m| {
                    let has = |k: &str, v: &str| {
                        m.get_label()
                            .iter()
                            .any(|l| l.name() == k && l.value() == v)
                    };
                    has("namespace", "ns") && has("hpa_name", "web")
                })
        }),
        "desired_replicas is the per-HPA series dashboards plot against current replicas"
    );
}

#[tokio::test]
async fn an_unparseable_target_is_the_hpas_own_fault_not_an_internal_error() {
    let api = cluster(2, "1");
    let (r, _) = reconciler(&api);
    let mut hpa = cpu_hpa(50);
    hpa.spec.scale_target_ref.api_version = "a/b/c".into();
    let spec = [("action", "none"), ("error", "spec")];
    let before = sample(RECONCILIATIONS, &spec);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(
        sample(RECONCILIATIONS, &spec) > before,
        "error=spec tells the HPA's author the fix is in its manifest; error=internal would page the operator"
    );
}

#[tokio::test]
async fn a_failing_scale_read_is_an_internal_error() {
    let api = cluster(2, "1");
    api.replace(&format!("GET {SCALE}"), 500, json!({"message": "boom"}));
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    let internal = [("action", "none"), ("error", "internal")];
    let before = sample(RECONCILIATIONS, &internal);

    r.reconcile_autoscaler(&hpa, "ns/web", now_ms())
        .await
        .unwrap_err();

    assert!(sample(RECONCILIATIONS, &internal) > before);
}

#[tokio::test]
async fn a_stale_cache_skip_is_counted_by_group_and_resource() {
    let api = cluster(2, "520m");
    let (r, _) = reconciler(&api);
    let hpa = cpu_hpa(50);
    r.register(&hpa);
    let _ = r
        .reconcile_key("ns/web", Some(&hpa), "100", now_ms())
        .await;
    let skips = [("group", "autoscaling"), ("resource", "horizontalpodautoscalers")];
    let before = sample(
        "horizontal_pod_autoscaler_controller_stale_sync_skips_total",
        &skips,
    );

    let _ = r
        .reconcile_key("ns/web", Some(&hpa), "150", now_ms())
        .await;

    assert!(
        sample(
            "horizontal_pod_autoscaler_controller_stale_sync_skips_total",
            &skips
        ) > before,
        "skips are the only signal that the watch cache is lagging our own writes"
    );
}

