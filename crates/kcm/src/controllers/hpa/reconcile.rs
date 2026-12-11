//! One HPA's reconcile, upstream's `reconcileKey` and `reconcileAutoscaler`: read the target's
//! scale, compute the replicas each metric asks for, normalize them through the stabilization
//! window and `behavior`, rescale, and write the status. Generic over the HTTP client and the
//! event sink so tests script both.

use super::{
    behavior::Engine,
    clients::{
        discovery::{Discovery, Mapping},
        failure,
        metrics::{MetricsClient, ObjectRef},
        pods::list_pods,
        scale::{GroupResource, Scale, ScaleClient, ScaleError},
        Http, JSON,
    },
    conditions::{scaled_to_zero, set_condition, unable_to_compute},
    consistency::Consistency,
    label_selector,
    metrics_calc::{
        aggregate_metrics, external_status, external_target, failed_get_reason, object_status,
        object_target, pods_status, resource_status, resource_target, selector_display,
        should_compute_metrics_for_zero_replicas, tolerances_for_hpa, Computed, Failure, Proposal,
        ResourceTarget, ResourceUsage, Target,
    },
    object::Hpa,
    quantity::Quantity,
    replica::{PodInfo, ReplicaCalculator, Tolerances},
    monitor::{self, Action, Fault},
    selector_store::{Key, SelectorStore},
    types::{
        HpaStatus, MetricSpec, MetricStatus, MetricTarget, ABLE_TO_SCALE, CONTAINER_RESOURCE,
        EXTERNAL, OBJECT, PODS, RESOURCE, SCALED_TO_ZERO, SCALING_ACTIVE,
    },
};
use crate::{
    api,
    controllers::pod_gc::rfc3339,
    events::{Kind, Recorder, Subject},
    informer::enc,
    selector::Selector,
};
use serde_json::Value;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// What a reconcile reports to the metrics beyond its result.
struct Seen {
    action: Action,
    /// The error was the HPA's own spec (`errSpec`).
    spec: bool,
}

impl Default for Seen {
    fn default() -> Self {
        Seen {
            action: Action::None,
            spec: false,
        }
    }
}

/// `retry.DefaultRetry`: five attempts, ten milliseconds apart.
const KNOWN_SOURCES: [&str; 5] = [OBJECT, PODS, RESOURCE, CONTAINER_RESOURCE, EXTERNAL];

const RESCALE_ATTEMPTS: usize = 5;
const RESCALE_BACKOFF: Duration = Duration::from_millis(10);

pub trait Events: Send + Sync {
    fn event(&self, hpa: &Hpa, kind: Kind, reason: &str, message: String);
}

impl Events for Recorder {
    fn event(&self, hpa: &Hpa, kind: Kind, reason: &str, message: String) {
        self.emit(
            &Subject {
                api_version: "autoscaling/v2",
                kind: "HorizontalPodAutoscaler",
                namespace: &hpa.namespace,
                name: &hpa.name,
                uid: &hpa.uid,
            },
            kind,
            reason,
            message,
        );
    }
}

pub struct Settings {
    pub tolerance: f64,
    pub downscale_stabilization_secs: i32,
    pub cpu_initialization_period_ms: i64,
    pub initial_readiness_delay_ms: i64,
}

pub struct Reconciler<H, E> {
    http: Arc<H>,
    discovery: Arc<Discovery<H>>,
    scale: ScaleClient<H>,
    metrics: MetricsClient<H>,
    events: E,
    calc: ReplicaCalculator,
    tolerance: f64,
    engine: Mutex<Engine>,
    pub selectors: SelectorStore,
    pub consistency: Mutex<Consistency>,
}

/// A metric that failed: the text of the Warning event and `ScalingActive` condition, and the
/// error returned to the caller, which upstream wraps differently per source type.
struct Fail {
    condition: String,
    returned: String,
}

impl Fail {
    fn same(e: impl Into<String>) -> Fail {
        let e = e.into();
        Fail {
            condition: e.clone(),
            returned: e,
        }
    }

    fn wrapped(self, prefix: String) -> Fail {
        Fail {
            condition: self.condition,
            returned: format!("{prefix}: {}", self.returned),
        }
    }
}

fn missing_source(kind: &str) -> Fail {
    Fail::same(format!("metric source of type {kind} has no {kind} field"))
}

/// `schema.ParseGroupVersion`: the group of an `apiVersion`; an empty one is the core group.
fn parse_group(api_version: &str) -> Result<&str, String> {
    match api_version.split_once('/') {
        None => Ok(""),
        Some((g, v)) if !v.contains('/') => Ok(g),
        Some(_) => Err(format!("unexpected GroupVersion string: {api_version}")),
    }
}

fn milli(q: &Quantity) -> Result<i64, String> {
    q.milli_value()
        .ok_or_else(|| format!("invalid quantity {:?}", q.0))
}

impl<H: Http, E: Events> Reconciler<H, E> {
    pub fn new(http: Arc<H>, events: E, s: &Settings) -> Self {
        let discovery = Arc::new(Discovery::new(http.clone()));
        Reconciler {
            scale: ScaleClient::new(http.clone(), discovery.clone()),
            metrics: MetricsClient::new(http.clone(), discovery.clone()),
            http,
            discovery,
            events,
            calc: ReplicaCalculator {
                cpu_initialization_period_ms: s.cpu_initialization_period_ms,
                delay_of_initial_readiness_ms: s.initial_readiness_delay_ms,
            },
            tolerance: s.tolerance,
            engine: Mutex::new(Engine::new(s.downscale_stabilization_secs)),
            selectors: SelectorStore::default(),
            consistency: Mutex::default(),
        }
    }

    /// Drops what discovery learned; the next lookup refetches (upstream's periodic
    /// `mapper.Reset()` and custom-metrics version invalidation).
    pub fn reset_discovery(&self) {
        self.discovery.reset();
    }

    /// `enqueueHPA`'s bookkeeping: until a reconcile parses the real selector, the HPA selects
    /// no pod, so it cannot make another HPA's pods look ambiguous.
    pub fn register(&self, hpa: &Hpa) {
        let added = self.selectors.put_if_absent(
            &hpa.namespace,
            Key {
                namespace: hpa.namespace.clone(),
                name: hpa.name.clone(),
            },
            Selector::nothing(),
        );
        if added {
            monitor::hpa_added();
        }
    }

    /// `deleteHPA`'s bookkeeping.
    pub fn unregister(&self, hpa: &Hpa) {
        self.consistency
            .lock()
            .unwrap()
            .clear(&hpa.key(), &hpa.uid);
        self.selectors.delete(
            &hpa.namespace,
            &Key {
                namespace: hpa.namespace.clone(),
                name: hpa.name.clone(),
            },
        );
        monitor::hpa_deleted();
    }

    /// `reconcileKey`: whether the HPA is gone (so the key is not requeued), and the outcome.
    /// `cached` is the informer's copy and `read_rv` its last synced resourceVersion.
    pub async fn reconcile_key(
        &self,
        key: &str,
        cached: Option<&Hpa>,
        read_rv: &str,
        now_ms: i64,
    ) -> (bool, Result<(), String>) {
        let parts: Vec<&str> = key.split('/').collect();
        if parts.is_empty() || parts.len() > 2 {
            return (true, Err(format!("unexpected key format: {key:?}")));
        }
        let ready = self.consistency.lock().unwrap().ensure_ready(key, read_rv);
        if let Err(stale) = ready {
            monitor::requeue_skip("autoscaling", "horizontalpodautoscalers");
            return (false, Err(stale.to_string()));
        }
        let Some(hpa) = cached else {
            self.consistency.lock().unwrap().clear(key, "");
            tracing::info!("Horizontal Pod Autoscaler {key} has been deleted");
            self.engine.lock().unwrap().forget(key);
            return (true, Ok(()));
        };
        (false, self.reconcile_autoscaler(hpa, key, now_ms).await)
    }

    fn tolerances(&self, hpa: &Hpa) -> Tolerances {
        tolerances_for_hpa(self.tolerance, hpa.spec.behavior.as_ref())
    }

    async fn failed_get_scale(&self, hpa: &mut Hpa, original: &HpaStatus, err: &str, now_ms: i64) {
        self.events
            .event(hpa, Kind::Warning, "FailedGetScale", err.to_owned());
        set_condition(
            &mut hpa.status.conditions,
            ABLE_TO_SCALE,
            "False",
            "FailedGetScale",
            &format!("the HPA controller was unable to get the target's current scale: {err}"),
            now_ms,
        );
        if let Err(e) = self.update_status_if_needed(original, hpa).await {
            tracing::error!("{e}");
        }
    }

    pub async fn reconcile_autoscaler(
        &self,
        shared: &Hpa,
        key: &str,
        now_ms: i64,
    ) -> Result<(), String> {
        let started = Instant::now();
        let mut seen = Seen::default();
        let result = self
            .reconcile_autoscaler_observed(shared, key, now_ms, &mut seen)
            .await;
        let fault = match (&result, seen.spec) {
            (Ok(()), _) => Fault::None,
            (Err(_), true) => Fault::Spec,
            (Err(_), false) => Fault::Internal,
        };
        monitor::reconciliation(seen.action, fault, started.elapsed());
        result
    }

    async fn reconcile_autoscaler_observed(
        &self,
        shared: &Hpa,
        key: &str,
        now_ms: i64,
        seen: &mut Seen,
    ) -> Result<(), String> {
        let mut hpa = shared.clone();
        let original = hpa.status.clone();
        let ns = hpa.namespace.clone();
        let target = hpa.spec.scale_target_ref.clone();
        let reference = format!("{}/{ns}/{}", target.kind, target.name);

        let group = match parse_group(&target.api_version) {
            Ok(g) => g,
            Err(e) => {
                self.failed_get_scale(&mut hpa, &original, &e, now_ms).await;
                seen.spec = true;
                return Err(format!(
                    "invalid API version in scale target reference: {e}"
                ));
            }
        };
        let mappings: Vec<Mapping> = match self.discovery.rest_mappings(group, &target.kind).await {
            Ok(m) => m,
            Err(e) => {
                self.failed_get_scale(&mut hpa, &original, &e, now_ms).await;
                return Err(format!(
                    "unable to determine resource for scale target reference: {e}"
                ));
            }
        };
        let (mut scale, target_gr) = match self
            .scale
            .get_for_mappings(&ns, &target.name, &mappings)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                let e = e.to_string();
                self.failed_get_scale(&mut hpa, &original, &e, now_ms).await;
                return Err(format!(
                    "failed to query scale subresource for {reference}: {e}"
                ));
            }
        };
        set_condition(
            &mut hpa.status.conditions,
            ABLE_TO_SCALE,
            "True",
            "SucceededGetScale",
            "the HPA controller was able to get the target's current scale",
            now_ms,
        );
        let current = scale.replicas;
        self.engine
            .lock()
            .unwrap()
            .record_initial_recommendation(current, key, now_ms);

        let min_replicas = hpa.spec.min_replicas.unwrap_or(1);
        let max_replicas = hpa.spec.max_replicas;
        let mut desired = 0;
        let mut rescale_reason = String::new();
        let mut rescale = true;
        let mut statuses: Vec<MetricStatus> = Vec::new();
        let mut ret_err: Option<String> = None;

        let has_object_or_external = hpa.spec.has_object_or_external_metrics();
        let scaled_to_zero_condition = scaled_to_zero(&hpa.status.conditions);
        let can_scale_from_zero = scaled_to_zero_condition && has_object_or_external;
        let mut needs_metrics = true;

        if current == 0 {
            let (needs, disable) = should_compute_metrics_for_zero_replicas(
                min_replicas,
                scaled_to_zero_condition,
                can_scale_from_zero,
            );
            needs_metrics = needs;
            if disable {
                desired = 0;
                rescale = false;
                set_condition(
                    &mut hpa.status.conditions,
                    SCALING_ACTIVE,
                    "False",
                    "ScalingDisabled",
                    "scaling is disabled since the replica count of the target is zero",
                    now_ms,
                );
            }
        } else if current > max_replicas {
            rescale_reason = "Current number of replicas above Spec.MaxReplicas".into();
            desired = max_replicas;
            needs_metrics = false;
        } else if current < min_replicas {
            rescale_reason = "Current number of replicas below Spec.MinReplicas".into();
            desired = min_replicas;
            needs_metrics = false;
        }

        if needs_metrics {
            let c = self
                .compute_replicas_for_metrics(&mut hpa, &scale, now_ms)
                .await;
            if let (Some(err), -1) = (&c.error, c.replicas) {
                let desired_status = hpa.status.desired_replicas;
                set_status(&mut hpa, current, desired_status, c.statuses, false, now_ms);
                if let Err(e) = self.update_status_if_needed(&original, &hpa).await {
                    tracing::error!("{e}");
                }
                self.events.event(
                    &hpa,
                    Kind::Warning,
                    "FailedComputeMetricsReplicas",
                    err.clone(),
                );
                return Err(format!(
                    "failed to compute desired number of replicas based on listed metrics for {reference}: {err}"
                ));
            }
            ret_err = c.error;
            statuses = c.statuses;
            tracing::debug!(
                "Proposing desired replicas{}: {} metric {} scaleTarget {reference}",
                if current == 0 { " from zero" } else { "" },
                c.replicas,
                c.metric
            );

            let mut rescale_metric = String::new();
            if c.replicas > desired {
                desired = c.replicas;
                rescale_metric = c.metric;
            }
            if desired > current {
                rescale_reason = format!("{rescale_metric} above target");
            }
            if desired < current {
                rescale_reason = "All metrics below target".into();
            }
            desired = {
                let mut engine = self.engine.lock().unwrap();
                let Hpa { spec, status, .. } = &mut hpa;
                match spec.behavior.as_mut() {
                    None => engine.normalize_desired_replicas(
                        &mut status.conditions,
                        key,
                        current,
                        desired,
                        min_replicas,
                        max_replicas,
                        now_ms,
                    ),
                    Some(b) => engine.normalize_desired_replicas_with_behaviors(
                        &mut status.conditions,
                        b,
                        key,
                        current,
                        desired,
                        min_replicas,
                        max_replicas,
                        now_ms,
                    ),
                }
            };
            if current == 0 && min_replicas != 0 && scaled_to_zero_condition && desired < min_replicas
            {
                desired = min_replicas;
                if rescale_reason.is_empty() {
                    rescale_reason = "Current number of replicas below Spec.MinReplicas".into();
                }
            }
            rescale = desired != current;
        }

        if rescale {
            if let Err(err) = self.rescale(&ns, &target_gr, &mut scale, desired).await {
                self.events.event(
                    &hpa,
                    Kind::Warning,
                    "FailedRescale",
                    format!("New size: {desired}; reason: {rescale_reason}; error: {err}"),
                );
                set_condition(
                    &mut hpa.status.conditions,
                    ABLE_TO_SCALE,
                    "False",
                    "FailedUpdateScale",
                    &format!("the HPA controller was unable to update the target scale: {err}"),
                    now_ms,
                );
                let desired_status = hpa.status.desired_replicas;
                set_status(&mut hpa, current, desired_status, statuses, false, now_ms);
                if let Err(e) = self.update_status_if_needed(&original, &hpa).await {
                    tracing::error!("{e}");
                }
                return Err(format!("failed to rescale {reference}: {err}"));
            }
            set_condition(
                &mut hpa.status.conditions,
                ABLE_TO_SCALE,
                "True",
                "SucceededRescale",
                &format!("the HPA controller was able to update the target scale to {desired}"),
                now_ms,
            );
            self.events.event(
                &hpa,
                Kind::Normal,
                "SuccessfulRescale",
                format!("New size: {desired}; reason: {rescale_reason}"),
            );
            self.engine.lock().unwrap().store_scale_event(
                hpa.spec.behavior.as_ref(),
                key,
                current,
                desired,
                now_ms,
            );
            seen.action = if desired > current {
                Action::ScaleUp
            } else {
                Action::ScaleDown
            };
            tracing::info!(
                "Successfully rescaled HPA {key} from {current} to {desired}: {rescale_reason}"
            );
            if current > 0 && desired == 0 && min_replicas == 0 && has_object_or_external {
                set_condition(
                    &mut hpa.status.conditions,
                    SCALED_TO_ZERO,
                    "True",
                    "ScaledToZero",
                    "the HPA controller scaled the workload to zero",
                    now_ms,
                );
            } else {
                set_condition(
                    &mut hpa.status.conditions,
                    SCALED_TO_ZERO,
                    "False",
                    "NotScaledToZero",
                    "the HPA controller did not scale the workload to zero",
                    now_ms,
                );
            }
        } else {
            tracing::debug!("Decided not to scale {reference} to {desired}");
            desired = current;
        }

        set_status(&mut hpa, current, desired, statuses, rescale, now_ms);
        monitor::desired_replicas(&hpa.namespace, &hpa.name, desired);
        self.update_status_if_needed(&original, &hpa).await?;
        match ret_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `RetryOnConflict`: each attempt writes `desired` on the freshest scale read.
    async fn rescale(
        &self,
        ns: &str,
        gr: &GroupResource,
        scale: &mut Scale,
        desired: i32,
    ) -> Result<(), ScaleError> {
        let mut last = None;
        for attempt in 0..RESCALE_ATTEMPTS {
            scale.replicas = desired;
            let err = match self.scale.update(ns, gr, scale).await {
                Ok(_) => return Ok(()),
                Err(e) => e,
            };
            match self.scale.get(ns, gr, &scale.name).await {
                Ok(latest) => *scale = latest,
                Err(e) => tracing::error!(
                    "error getting latest scale for {ns}/{} during conflict retry: {e}",
                    scale.name
                ),
            }
            if !matches!(err, ScaleError::Conflict(_)) {
                return Err(err);
            }
            last = Some(err);
            if attempt + 1 < RESCALE_ATTEMPTS {
                tokio::time::sleep(RESCALE_BACKOFF).await;
            }
        }
        Err(last.expect("at least one attempt"))
    }

    /// `validateAndParseSelector`: the scale's selector must be present, parse, and select no
    /// pod that another HPA also selects. Returns the pods it selects.
    async fn validate_and_parse_selector(
        &self,
        hpa: &mut Hpa,
        selector: &str,
        now_ms: i64,
    ) -> Result<Vec<PodInfo>, String> {
        if selector.is_empty() {
            let msg = "selector is required";
            self.events
                .event(hpa, Kind::Warning, "SelectorRequired", msg.into());
            set_condition(
                &mut hpa.status.conditions,
                SCALING_ACTIVE,
                "False",
                "InvalidSelector",
                "the HPA target's scale is missing a selector",
                now_ms,
            );
            return Err(msg.into());
        }
        let parsed = match label_selector::parse(selector) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!(
                    "couldn't convert selector into a corresponding internal selector object: {e}"
                );
                self.events
                    .event(hpa, Kind::Warning, "InvalidSelector", msg.clone());
                set_condition(
                    &mut hpa.status.conditions,
                    SCALING_ACTIVE,
                    "False",
                    "InvalidSelector",
                    &msg,
                    now_ms,
                );
                return Err(msg);
            }
        };
        let own = Key {
            namespace: hpa.namespace.clone(),
            name: hpa.name.clone(),
        };
        if !self.selectors.put_if_present(&hpa.namespace, &own, parsed) {
            return Err(format!(
                "HPA {}/{} was deleted during reconciliation",
                hpa.namespace, hpa.name
            ));
        }
        let pods = list_pods(&*self.http, &hpa.namespace, selector).await?;
        let mut selecting =
            self.selectors
                .hpas_matching_pods(&hpa.namespace, pods.iter().map(|p| &p.labels), 2);
        if selecting.len() > 1 {
            selecting.sort_by(|a, b| a.name.cmp(&b.name));
            let names: Vec<String> = selecting
                .iter()
                .map(|k| format!("{}/{}", k.namespace, k.name))
                .collect();
            let msg = format!(
                "pods by selector {selector} are controlled by more than one HPA (e.g. [{}])",
                names.join(" ")
            );
            self.events
                .event(hpa, Kind::Warning, "AmbiguousSelector", msg.clone());
            set_condition(
                &mut hpa.status.conditions,
                SCALING_ACTIVE,
                "False",
                "AmbiguousSelector",
                &msg,
                now_ms,
            );
            return Err(msg);
        }
        Ok(pods)
    }

    async fn compute_replicas_for_metrics(
        &self,
        hpa: &mut Hpa,
        scale: &Scale,
        now_ms: i64,
    ) -> Computed {
        let pods = match self
            .validate_and_parse_selector(hpa, &scale.selector, now_ms)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                return Computed {
                    replicas: -1,
                    metric: String::new(),
                    statuses: Vec::new(),
                    timestamp_ms: None,
                    error: Some(e),
                }
            }
        };
        let specs = hpa.spec.metrics.clone();
        let mut results = Vec::with_capacity(specs.len());
        for spec in &specs {
            let started = Instant::now();
            let r = self
                .compute_replicas_for_metric(hpa, spec, scale, &pods, now_ms)
                .await;
            let (action, fault) = match &r {
                Ok(p) => (Action::of(p.replicas, hpa.status.current_replicas), Fault::None),
                Err(_) if !KNOWN_SOURCES.contains(&spec.type_.as_str()) => {
                    (Action::None, Fault::Spec)
                }
                Err(_) => (Action::None, Fault::Internal),
            };
            monitor::metric_computation(action, fault, started.elapsed(), &spec.type_);
            results.push(r);
        }
        aggregate_metrics(&mut hpa.status.conditions, scale.replicas, results, now_ms)
    }

    /// `computeReplicasForMetric`: dispatches on the source type; a failure carries the
    /// condition and the event is recorded here.
    async fn compute_replicas_for_metric(
        &self,
        hpa: &Hpa,
        spec: &MetricSpec,
        scale: &Scale,
        pods: &[PodInfo],
        now_ms: i64,
    ) -> Result<Proposal, Box<Failure>> {
        let outcome = match spec.type_.as_str() {
            OBJECT => self
                .object_metric(hpa, spec, scale, pods)
                .await
                .map_err(|f| f.wrapped("failed to get object metric value".into())),
            PODS => self
                .pods_metric(hpa, spec, scale, pods, now_ms)
                .await
                .map_err(|f| f.wrapped("failed to get pods metric value".into())),
            RESOURCE => {
                let name = spec.resource.as_ref().map_or("", |r| r.name.as_str());
                self.resource_metric(hpa, spec, scale, pods, now_ms)
                    .await
                    .map_err(|f| f.wrapped(format!("failed to get {name} resource metric value")))
            }
            CONTAINER_RESOURCE => {
                let container = spec
                    .container_resource
                    .as_ref()
                    .map_or("", |r| r.container.as_str());
                self.resource_metric(hpa, spec, scale, pods, now_ms)
                    .await
                    .map_err(|f| {
                        f.wrapped(format!("failed to get {container} container metric value"))
                    })
            }
            EXTERNAL => {
                let name = spec.external.as_ref().map_or("", |e| e.metric.name.as_str());
                self.external_metric(hpa, spec, scale, pods)
                    .await
                    .map_err(|f| f.wrapped(format!("failed to get {name} external metric value")))
            }
            other => Err(Fail::same(format!("unknown metric source type {other:?}"))),
        };
        outcome.map_err(|f| {
            let reason = failed_get_reason(spec);
            self.events
                .event(hpa, Kind::Warning, reason, f.condition.clone());
            Box::new(Failure {
                condition: unable_to_compute(reason, &f.condition),
                error: f.returned,
            })
        })
    }

    async fn object_metric(
        &self,
        hpa: &Hpa,
        spec: &MetricSpec,
        scale: &Scale,
        pods: &[PodInfo],
    ) -> Result<Proposal, Fail> {
        let o = spec.object.as_ref().ok_or_else(|| missing_source("object"))?;
        let metric_selector = label_selector::to_query(o.metric.selector.as_ref()).map_err(Fail::same)?;
        let target = object_target(&o.target).map_err(Fail::same)?;
        let tolerances = self.tolerances(hpa);
        let object = ObjectRef {
            api_version: o.described_object.api_version.clone(),
            kind: o.described_object.kind.clone(),
            name: o.described_object.name.clone(),
        };
        let (usage, ts) = self
            .metrics
            .get_object_metric(&o.metric.name, &hpa.namespace, &object, &metric_selector)
            .await
            .map_err(|e| {
                let msg = format!(
                    "unable to get metric {} on {} {}/{}: {e}",
                    o.metric.name, object.kind, hpa.namespace, object.name
                );
                match target {
                    Target::Value(_) => Fail::same(msg),
                    Target::AverageValue(_) => Fail {
                        condition: msg.clone(),
                        returned: format!("failed to get {} object metric: {msg}", o.metric.name),
                    },
                }
            })?;
        let (replicas, usage, timestamp_ms) = match target {
            Target::Value(t) => (
                self.calc
                    .get_object_metric_replicas(scale.replicas, t, usage, tolerances, pods)
                    .map_err(Fail::same)?,
                usage,
                None,
            ),
            Target::AverageValue(t) => {
                let (replicas, per_pod) = self.calc.get_object_per_pod_metric_replicas(
                    scale.status_replicas,
                    t,
                    usage,
                    tolerances,
                );
                (replicas, per_pod, Some(ts))
            }
        };
        let (status, metric) = object_status(o, target, usage);
        Ok(Proposal {
            replicas,
            metric,
            timestamp_ms,
            status,
        })
    }

    async fn pods_metric(
        &self,
        hpa: &Hpa,
        spec: &MetricSpec,
        scale: &Scale,
        pods: &[PodInfo],
        now_ms: i64,
    ) -> Result<Proposal, Fail> {
        let p = spec.pods.as_ref().ok_or_else(|| missing_source("pods"))?;
        let metric_selector = label_selector::to_query(p.metric.selector.as_ref()).map_err(Fail::same)?;
        let target = p
            .target
            .average_value
            .as_ref()
            .ok_or_else(|| Fail::same("invalid pods metric source: no average value target was set"))
            .and_then(|q| milli(q).map_err(Fail::same))?;
        let (metrics, ts) = self
            .metrics
            .get_raw_metric(&p.metric.name, &hpa.namespace, &scale.selector, &metric_selector)
            .await
            .map_err(|e| Fail::same(format!("unable to get metric {}: {e}", p.metric.name)))?;
        let (replicas, usage) = self
            .calc
            .get_metric_replicas(
                scale.replicas,
                target,
                self.tolerances(hpa),
                metrics,
                pods,
                now_ms,
            )
            .map_err(Fail::same)?;
        let (status, metric) = pods_status(p, usage);
        Ok(Proposal {
            replicas,
            metric,
            timestamp_ms: Some(ts),
            status,
        })
    }

    /// `computeStatusForResourceMetric` and its container variant.
    async fn resource_metric(
        &self,
        hpa: &Hpa,
        spec: &MetricSpec,
        scale: &Scale,
        pods: &[PodInfo],
        now_ms: i64,
    ) -> Result<Proposal, Fail> {
        let (resource, container, target): (&str, &str, &MetricTarget) =
            match (&spec.resource, &spec.container_resource) {
                (Some(r), _) if spec.type_ == RESOURCE => (&r.name, "", &r.target),
                (_, Some(c)) if spec.type_ == CONTAINER_RESOURCE => (&c.name, &c.container, &c.target),
                _ => return Err(missing_source(&spec.type_)),
            };
        let tolerances = self.tolerances(hpa);
        let usage = resource_target(target).map_err(Fail::same)?;
        let (metrics, ts) = self
            .metrics
            .get_resource_metric(resource, &hpa.namespace, &scale.selector, container)
            .await
            .map_err(|e| {
                Fail::same(format!(
                    "failed to get {resource} {}: unable to get metrics for resource {resource}: {e}",
                    match usage {
                        ResourceTarget::AverageValue(_) => "usage",
                        ResourceTarget::Utilization(_) => "utilization",
                    }
                ))
            })?;
        let (replicas, usage) = match usage {
            ResourceTarget::AverageValue(t) => {
                let (replicas, raw) = self
                    .calc
                    .get_raw_resource_replicas(
                        scale.replicas,
                        t,
                        resource,
                        tolerances,
                        metrics,
                        pods,
                        now_ms,
                    )
                    .map_err(|e| Fail::same(format!("failed to get {resource} usage: {e}")))?;
                (replicas, ResourceUsage::Raw(raw))
            }
            ResourceTarget::Utilization(t) => {
                let r = self
                    .calc
                    .get_resource_replicas(
                        scale.replicas,
                        t,
                        resource,
                        tolerances,
                        metrics,
                        pods,
                        container,
                        now_ms,
                    )
                    .map_err(|e| Fail::same(format!("failed to get {resource} utilization: {e}")))?;
                (
                    r.replicas,
                    ResourceUsage::Utilization {
                        percent: r.utilization,
                        raw: r.raw_utilization,
                    },
                )
            }
        };
        let (status, metric) = resource_status(resource, container, usage);
        Ok(Proposal {
            replicas,
            metric,
            timestamp_ms: Some(ts),
            status,
        })
    }

    async fn external_metric(
        &self,
        hpa: &Hpa,
        spec: &MetricSpec,
        scale: &Scale,
        pods: &[PodInfo],
    ) -> Result<Proposal, Fail> {
        let e = spec.external.as_ref().ok_or_else(|| missing_source("external"))?;
        let target = external_target(&e.target).map_err(Fail::same)?;
        let tolerances = self.tolerances(hpa);
        let name = &e.metric.name;
        let selector = label_selector::to_query(e.metric.selector.as_ref()).map_err(Fail::same)?;
        let (values, ts) = self
            .metrics
            .get_external_metric(name, &hpa.namespace, &selector)
            .await
            .map_err(|err| {
                Fail::same(format!(
                    "unable to get external metric {}/{name}/{}: {err}",
                    hpa.namespace,
                    selector_display(e.metric.selector.as_ref())
                ))
            })?;
        let (replicas, usage) = match target {
            Target::AverageValue(t) => {
                self.calc
                    .get_external_per_pod_metric_replicas(scale.status_replicas, t, &values, tolerances)
            }
            Target::Value(t) => self
                .calc
                .get_external_metric_replicas(scale.replicas, t, &values, tolerances, pods)
                .map_err(|err| {
                    Fail::same(format!("failed to get external metric {name}: {err}"))
                })?,
        };
        let (status, metric) = external_status(e, target, usage);
        let timestamp_ms = match target {
            Target::AverageValue(_) => Some(ts),
            Target::Value(_) => None,
        };
        Ok(Proposal {
            replicas,
            metric,
            timestamp_ms,
            status,
        })
    }

    async fn update_status_if_needed(
        &self,
        original: &HpaStatus,
        hpa: &Hpa,
    ) -> Result<(), String> {
        if *original == hpa.status {
            return Ok(());
        }
        self.update_status(hpa).await
    }

    async fn get_live(&self, path: &str) -> Result<Option<Value>, String> {
        let (st, body) = self.http.get(path, JSON).await?;
        if st == hyper::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !st.is_success() {
            return Err(failure("GET", path, st, &body));
        }
        serde_json::from_str(&body)
            .map(Some)
            .map_err(|e| format!("GET {path}: {e}"))
    }

    /// `updateStatus`: replaces `status` on the live object, since the cache holds only what
    /// the controller reads, and records the written version for the consistency check.
    async fn update_status(&self, hpa: &Hpa) -> Result<(), String> {
        let path = format!(
            "/apis/autoscaling/v2/namespaces/{}/horizontalpodautoscalers/{}",
            enc(&hpa.namespace),
            enc(&hpa.name)
        );
        let url = format!("{path}/status");
        let status = serde_json::to_value(&hpa.status).map_err(|e| e.to_string())?;
        let wrote: Mutex<Option<String>> = Mutex::new(None);
        let written = api::put_status(
            &url,
            &hpa.uid,
            1,
            || self.get_live(&path),
            |live| {
                let (url, wrote) = (&url, &wrote);
                async move {
                    let r = self.http.put(url, live.to_string()).await?;
                    if r.0.is_success() {
                        *wrote.lock().unwrap() = serde_json::from_str::<Value>(&r.1)
                            .ok()
                            .and_then(|v| v["metadata"]["resourceVersion"].as_str().map(str::to_owned));
                    }
                    Ok(r)
                }
            },
            |live| live["status"] = status.clone(),
        )
        .await;
        if let Err(e) = written {
            self.events
                .event(hpa, Kind::Warning, "FailedUpdateStatus", e.clone());
            return Err(format!("failed to update status for {}: {e}", hpa.name));
        }
        let rv = wrote.lock().unwrap().take();
        if let Some(rv) = rv {
            self.consistency
                .lock()
                .unwrap()
                .wrote_at(&hpa.key(), &hpa.uid, &rv);
        }
        Ok(())
    }
}

/// `setStatus`: rebuilds the status around the new replica counts and metric statuses, keeping
/// the conditions and the last scale time unless this reconcile rescaled.
fn set_status(
    hpa: &mut Hpa,
    current: i32,
    desired: i32,
    statuses: Vec<MetricStatus>,
    rescale: bool,
    now_ms: i64,
) {
    hpa.status = HpaStatus {
        observed_generation: Some(hpa.generation),
        last_scale_time: if rescale {
            Some(rfc3339(now_ms.div_euclid(1000)))
        } else {
            hpa.status.last_scale_time.take()
        },
        current_replicas: current,
        desired_replicas: desired,
        current_metrics: statuses,
        conditions: std::mem::take(&mut hpa.status.conditions),
    };
}

#[cfg(test)]
mod tests;
