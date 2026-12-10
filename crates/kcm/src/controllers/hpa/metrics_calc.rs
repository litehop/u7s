//! Per-metric glue around the replica calculator: which target a metric spec asks for, the
//! status and display name each source type reports, and how the metrics' proposals combine.

use super::{
    conditions::set_condition,
    quantity::{build_quantity, Quantity},
    replica::Tolerances,
    types::{
        Condition, ContainerResourceMetricStatus, ExternalMetricSource, ExternalMetricStatus,
        HpaBehavior, MetricIdentifier, MetricSpec, MetricStatus, MetricTarget, MetricValueStatus,
        ObjectMetricSource, ObjectMetricStatus, PodsMetricSource, PodsMetricStatus,
        ResourceMetricStatus, AVERAGE_VALUE_TARGET, CONTAINER_RESOURCE, EXTERNAL, OBJECT, PODS,
        RESOURCE, SCALING_ACTIVE, VALUE_TARGET,
    },
};
use serde_json::Value;

/// `tolerancesForHpa`: the controller-wide tolerance, overridden per direction by
/// `behavior.scaleUp/scaleDown.tolerance`.
pub fn tolerances_for_hpa(tolerance: f64, behavior: Option<&HpaBehavior>) -> Tolerances {
    let mut t = Tolerances {
        scale_down: tolerance,
        scale_up: tolerance,
    };
    let Some(behavior) = behavior else {
        return t;
    };
    if let Some(v) = behavior
        .scale_down
        .as_ref()
        .and_then(|r| r.tolerance.as_ref())
        .and_then(Quantity::as_approximate_f64)
    {
        t.scale_down = v;
    }
    if let Some(v) = behavior
        .scale_up
        .as_ref()
        .and_then(|r| r.tolerance.as_ref())
        .and_then(Quantity::as_approximate_f64)
    {
        t.scale_up = v;
    }
    t
}

/// `shouldComputeMetricsForZeroReplicas`: `(needs_metric_computation, should_disable)`. A target
/// at zero replicas is only revived by metrics when the HPA itself scaled it to zero or scaling
/// from zero is possible; otherwise the user parked it and autoscaling is off.
pub fn should_compute_metrics_for_zero_replicas(
    min_replicas: i32,
    scaled_to_zero_condition: bool,
    can_scale_from_zero: bool,
) -> (bool, bool) {
    if (min_replicas != 0 && scaled_to_zero_condition) || can_scale_from_zero {
        (true, false)
    } else {
        (false, true)
    }
}

/// A metric's answer: what it asks for, how it is named in messages, and the status to report.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub replicas: i32,
    pub metric: String,
    pub timestamp_ms: Option<i64>,
    pub status: MetricStatus,
}

/// A metric that could not be computed: the `ScalingActive=False` condition to adopt and the
/// error to surface.
#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub condition: Condition,
    pub error: String,
}

#[derive(Debug, PartialEq)]
pub struct Computed {
    /// -1 when nothing usable was computed.
    pub replicas: i32,
    pub metric: String,
    pub statuses: Vec<MetricStatus>,
    pub timestamp_ms: Option<i64>,
    pub error: Option<String>,
}

/// The tail of `computeReplicasForMetrics`: the largest proposal wins. Failing metrics are
/// tolerated while the remaining ones ask to scale up, because a broken metric may be hiding
/// load; if all fail, or the rest would scale down, the first failure's condition is adopted and
/// no scaling happens.
pub fn aggregate_metrics(
    conditions: &mut Vec<Condition>,
    spec_replicas: i32,
    results: Vec<Result<Proposal, Box<Failure>>>,
    now_ms: i64,
) -> Computed {
    let total = results.len();
    let mut statuses = Vec::with_capacity(total);
    let mut replicas = 0;
    let mut metric = String::new();
    let mut timestamp_ms = None;
    let mut invalid = 0;
    let mut first_failure: Option<Failure> = None;
    for r in results {
        match r {
            Err(f) => {
                statuses.push(MetricStatus::default());
                if invalid == 0 {
                    first_failure = Some(*f);
                }
                invalid += 1;
            }
            Ok(p) => {
                statuses.push(p.status);
                if replicas == 0 || p.replicas > replicas {
                    timestamp_ms = p.timestamp_ms;
                    replicas = p.replicas;
                    metric = p.metric;
                }
            }
        }
    }
    let error = first_failure.as_ref().map(|f| {
        format!(
            "invalid metrics ({invalid} invalid out of {total}), first error is: {}",
            f.error
        )
    });
    if invalid >= total || (invalid > 0 && replicas < spec_replicas) {
        if let Some(f) = &first_failure {
            let c = &f.condition;
            set_condition(
                conditions, &c.type_, &c.status, &c.reason, &c.message, now_ms,
            );
        }
        return Computed {
            replicas: -1,
            metric: String::new(),
            statuses,
            timestamp_ms: None,
            error,
        };
    }
    set_condition(
        conditions,
        SCALING_ACTIVE,
        "True",
        "ValidMetricFound",
        &format!("the HPA was able to successfully calculate a replica count from {metric}"),
        now_ms,
    );
    Computed {
        replicas,
        metric,
        statuses,
        timestamp_ms,
        error,
    }
}

/// How an Object or External metric is targeted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Total across the object: `target.value`, milli-units.
    Value(i64),
    /// Per pod: `target.averageValue`, milli-units.
    AverageValue(i64),
}

fn milli(q: &Quantity) -> Result<i64, String> {
    q.milli_value()
        .ok_or_else(|| format!("invalid quantity {:?}", q.0))
}

/// Object metrics take `Value` only when the type says so; any other combination is invalid.
pub fn object_target(target: &MetricTarget) -> Result<Target, String> {
    match (target.type_.as_str(), &target.value, &target.average_value) {
        (VALUE_TARGET, Some(v), _) => Ok(Target::Value(milli(v)?)),
        (AVERAGE_VALUE_TARGET, _, Some(v)) => Ok(Target::AverageValue(milli(v)?)),
        _ => Err("invalid object metric source: neither a value target nor an average value target was set".into()),
    }
}

/// External metrics prefer `averageValue`, then `value`, whatever the declared type.
pub fn external_target(target: &MetricTarget) -> Result<Target, String> {
    if let Some(v) = &target.average_value {
        return Ok(Target::AverageValue(milli(v)?));
    }
    if let Some(v) = &target.value {
        return Ok(Target::Value(milli(v)?));
    }
    Err("invalid external metric source: neither a value target nor an average value target was set".into())
}

/// A Resource or ContainerResource target: a raw per-pod average or a utilization percentage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceTarget {
    AverageValue(i64),
    Utilization(i32),
}

pub fn resource_target(target: &MetricTarget) -> Result<ResourceTarget, String> {
    if let Some(v) = &target.average_value {
        return Ok(ResourceTarget::AverageValue(milli(v)?));
    }
    target
        .average_utilization
        .map(ResourceTarget::Utilization)
        .ok_or_else(|| "invalid resource metric source: neither an average utilization target nor an average value (usage) target was set".into())
}

fn milli_quantity(m: i64) -> Quantity {
    build_quantity("", m)
}

/// Go's `%+v` of a `*metav1.LabelSelector`, which is the generated `String()`.
pub fn selector_display(selector: Option<&Value>) -> String {
    let Some(sel) = selector.filter(|s| !s.is_null()) else {
        return "nil".to_string();
    };
    let mut labels = String::from("map[string]string{");
    if let Some(m) = sel.get("matchLabels").and_then(Value::as_object) {
        let mut keys: Vec<_> = m.keys().collect();
        keys.sort();
        for k in keys {
            labels.push_str(&format!("{k}: {},", m[k].as_str().unwrap_or("")));
        }
    }
    labels.push('}');
    let mut exprs = String::from("[]LabelSelectorRequirement{");
    for e in sel
        .get("matchExpressions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let values: Vec<_> = e
            .get("values")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        exprs.push_str(&format!(
            "LabelSelectorRequirement{{Key:{},Operator:{},Values:[{}],}},",
            e.get("key").and_then(Value::as_str).unwrap_or(""),
            e.get("operator").and_then(Value::as_str).unwrap_or(""),
            values.join(" ")
        ));
    }
    exprs.push('}');
    format!("&LabelSelector{{MatchLabels:{labels},MatchExpressions:{exprs},}}")
}

fn identifier(m: &MetricIdentifier) -> MetricIdentifier {
    MetricIdentifier {
        name: m.name.clone(),
        selector: m.selector.clone(),
    }
}

pub fn object_status(
    spec: &ObjectMetricSource,
    target: Target,
    usage_milli: i64,
) -> (MetricStatus, String) {
    let mut current = MetricValueStatus::default();
    let name = match target {
        Target::Value(_) => {
            current.value = Some(milli_quantity(usage_milli));
            format!("{} metric {}", spec.described_object.kind, spec.metric.name)
        }
        Target::AverageValue(_) => {
            current.average_value = Some(milli_quantity(usage_milli));
            format!(
                "external metric {}({})",
                spec.metric.name,
                selector_display(spec.metric.selector.as_ref())
            )
        }
    };
    (
        MetricStatus {
            type_: OBJECT.into(),
            object: Some(ObjectMetricStatus {
                described_object: spec.described_object.clone(),
                metric: identifier(&spec.metric),
                current,
            }),
            ..Default::default()
        },
        name,
    )
}

pub fn pods_status(spec: &PodsMetricSource, usage_milli: i64) -> (MetricStatus, String) {
    (
        MetricStatus {
            type_: PODS.into(),
            pods: Some(PodsMetricStatus {
                metric: identifier(&spec.metric),
                current: MetricValueStatus {
                    average_value: Some(milli_quantity(usage_milli)),
                    ..Default::default()
                },
            }),
            ..Default::default()
        },
        format!("pods metric {}", spec.metric.name),
    )
}

pub fn external_status(
    spec: &ExternalMetricSource,
    target: Target,
    usage_milli: i64,
) -> (MetricStatus, String) {
    let mut current = MetricValueStatus::default();
    match target {
        Target::Value(_) => current.value = Some(milli_quantity(usage_milli)),
        Target::AverageValue(_) => current.average_value = Some(milli_quantity(usage_milli)),
    }
    (
        MetricStatus {
            type_: EXTERNAL.into(),
            external: Some(ExternalMetricStatus {
                metric: identifier(&spec.metric),
                current,
            }),
            ..Default::default()
        },
        format!(
            "external metric {}({})",
            spec.metric.name,
            selector_display(spec.metric.selector.as_ref())
        ),
    )
}

/// The result of a Resource or ContainerResource calculation, for status and naming.
pub enum ResourceUsage {
    Raw(i64),
    Utilization { percent: i32, raw: i64 },
}

/// `computeStatusForResourceMetric` / `...ContainerResourceMetric`: `container` empty means a
/// plain Resource source.
pub fn resource_status(
    resource: &str,
    container: &str,
    usage: ResourceUsage,
) -> (MetricStatus, String) {
    let is_container = !container.is_empty();
    let (current, name) = match usage {
        ResourceUsage::Raw(raw) => (
            MetricValueStatus {
                average_value: Some(build_quantity(resource, raw)),
                ..Default::default()
            },
            format!("{resource} resource"),
        ),
        ResourceUsage::Utilization { percent, raw } => (
            MetricValueStatus {
                average_utilization: Some(percent),
                average_value: Some(build_quantity(resource, raw)),
                ..Default::default()
            },
            if is_container {
                format!("{resource} container resource utilization (percentage of request)")
            } else {
                format!("{resource} resource utilization (percentage of request)")
            },
        ),
    };
    let mut status = MetricStatus::default();
    if is_container {
        status.type_ = CONTAINER_RESOURCE.into();
        status.container_resource = Some(ContainerResourceMetricStatus {
            name: resource.into(),
            container: container.into(),
            current,
        });
    } else {
        status.type_ = RESOURCE.into();
        status.resource = Some(ResourceMetricStatus {
            name: resource.into(),
            current,
        });
    }
    (status, name)
}

/// Reasons recorded on the failure condition and event per source type.
pub fn failed_get_reason(spec: &MetricSpec) -> &'static str {
    match spec.type_.as_str() {
        OBJECT => "FailedGetObjectMetric",
        PODS => "FailedGetPodsMetric",
        RESOURCE => "FailedGetResourceMetric",
        CONTAINER_RESOURCE => "FailedGetContainerResourceMetric",
        EXTERNAL => "FailedGetExternalMetric",
        _ => "InvalidMetricSourceType",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::hpa::{
        conditions::unable_to_compute,
        types::{CrossVersionObjectReference, HpaScalingRules},
    };
    use serde_json::json;

    fn q(s: &str) -> Option<Quantity> {
        Some(Quantity(s.into()))
    }

    fn proposal(replicas: i32, metric: &str) -> Result<Proposal, Box<Failure>> {
        Ok(Proposal {
            replicas,
            metric: metric.into(),
            timestamp_ms: Some(7),
            status: MetricStatus {
                type_: PODS.into(),
                ..Default::default()
            },
        })
    }

    fn failure(reason: &str, err: &str) -> Result<Proposal, Box<Failure>> {
        Err(Box::new(Failure {
            condition: unable_to_compute(reason, err),
            error: err.into(),
        }))
    }

    #[test]
    fn largest_proposal_wins_across_metrics() {
        let mut conds = Vec::new();
        let c = aggregate_metrics(
            &mut conds,
            3,
            vec![proposal(4, "a"), proposal(9, "b"), proposal(5, "c")],
            0,
        );
        assert_eq!(
            (c.replicas, c.metric.as_str()),
            (9, "b"),
            "the busiest metric sets the size"
        );
        assert_eq!(c.statuses.len(), 3, "one status slot per spec");
        assert!(c.error.is_none());
        assert_eq!(conds[0].reason, "ValidMetricFound");
        assert!(conds[0].message.ends_with("from b"));
    }

    #[test]
    fn a_failing_metric_still_allows_scale_up_from_the_others() {
        let mut conds = Vec::new();
        let c = aggregate_metrics(
            &mut conds,
            3,
            vec![failure("FailedGetPodsMetric", "boom"), proposal(6, "b")],
            0,
        );
        assert_eq!(c.replicas, 6);
        assert_eq!(
            c.error.as_deref(),
            Some("invalid metrics (1 invalid out of 2), first error is: boom"),
            "the error is surfaced even though scaling proceeds"
        );
        assert_eq!(conds[0].status, "True");
    }

    #[test]
    fn a_failing_metric_blocks_scale_down_because_it_may_hide_load() {
        let mut conds = Vec::new();
        let c = aggregate_metrics(
            &mut conds,
            5,
            vec![failure("FailedGetPodsMetric", "boom"), proposal(2, "b")],
            0,
        );
        assert_eq!(c.replicas, -1);
        assert_eq!(
            (
                conds[0].type_.as_str(),
                conds[0].status.as_str(),
                conds[0].reason.as_str()
            ),
            (SCALING_ACTIVE, "False", "FailedGetPodsMetric")
        );
    }

    #[test]
    fn all_metrics_failing_adopts_the_first_failure() {
        let mut conds = Vec::new();
        let c = aggregate_metrics(
            &mut conds,
            1,
            vec![failure("A", "first"), failure("B", "second")],
            0,
        );
        assert_eq!(c.replicas, -1);
        assert_eq!(conds[0].reason, "A");
        assert!(c
            .error
            .unwrap()
            .contains("(2 invalid out of 2), first error is: first"));
    }

    #[test]
    fn controller_tolerance_applies_unless_behavior_overrides_a_direction() {
        let d = tolerances_for_hpa(0.1, None);
        assert_eq!((d.scale_down, d.scale_up), (0.1, 0.1));
        let b = HpaBehavior {
            scale_up: Some(HpaScalingRules {
                tolerance: q("0.5"),
                ..Default::default()
            }),
            scale_down: Some(HpaScalingRules::default()),
        };
        let t = tolerances_for_hpa(0.1, Some(&b));
        assert_eq!(
            (t.scale_down, t.scale_up),
            (0.1, 0.5),
            "a per-direction tolerance must not leak into the other direction"
        );
    }

    #[test]
    fn zero_replicas_only_autoscale_when_the_hpa_owns_the_zero() {
        assert_eq!(
            should_compute_metrics_for_zero_replicas(1, true, false),
            (true, false)
        );
        assert_eq!(
            should_compute_metrics_for_zero_replicas(0, true, true),
            (true, false)
        );
        assert_eq!(
            should_compute_metrics_for_zero_replicas(0, true, false),
            (false, true),
            "a user-parked target must not be revived"
        );
        assert_eq!(
            should_compute_metrics_for_zero_replicas(1, false, false),
            (false, true)
        );
    }

    #[test]
    fn targets_follow_upstreams_precedence_per_source() {
        let both = MetricTarget {
            type_: VALUE_TARGET.into(),
            value: q("5"),
            average_value: q("2"),
            average_utilization: Some(50),
        };
        assert_eq!(
            object_target(&both),
            Ok(Target::Value(5000)),
            "Object follows the declared type"
        );
        assert_eq!(
            external_target(&both),
            Ok(Target::AverageValue(2000)),
            "External prefers averageValue"
        );
        assert_eq!(
            resource_target(&both),
            Ok(ResourceTarget::AverageValue(2000))
        );
        let util = MetricTarget {
            average_utilization: Some(50),
            ..Default::default()
        };
        assert_eq!(resource_target(&util), Ok(ResourceTarget::Utilization(50)));
        let empty = MetricTarget::default();
        assert!(object_target(&empty)
            .unwrap_err()
            .contains("neither a value target"));
        assert!(external_target(&empty)
            .unwrap_err()
            .contains("external metric source"));
        assert!(resource_target(&empty)
            .unwrap_err()
            .contains("average utilization"));
        let mismatch = MetricTarget {
            type_: AVERAGE_VALUE_TARGET.into(),
            value: q("5"),
            ..Default::default()
        };
        assert!(
            object_target(&mismatch).is_err(),
            "type and field must agree"
        );
    }

    #[test]
    fn resource_status_names_utilization_and_container_variants() {
        let (s, name) = resource_status(
            "cpu",
            "",
            ResourceUsage::Utilization {
                percent: 70,
                raw: 350,
            },
        );
        assert_eq!(name, "cpu resource utilization (percentage of request)");
        let r = s.resource.unwrap();
        assert_eq!(r.current.average_utilization, Some(70));
        assert_eq!(r.current.average_value.unwrap().0, "350m");
        let (s, name) = resource_status(
            "memory",
            "app",
            ResourceUsage::Utilization {
                percent: 10,
                raw: 1024 * 1024 * 1000,
            },
        );
        assert_eq!(
            name,
            "memory container resource utilization (percentage of request)"
        );
        assert_eq!(
            s.container_resource
                .unwrap()
                .current
                .average_value
                .unwrap()
                .0,
            "1Mi"
        );
        let (_, name) = resource_status("cpu", "", ResourceUsage::Raw(5));
        assert_eq!(name, "cpu resource");
    }

    #[test]
    fn object_and_external_status_carry_the_current_value_and_name() {
        let spec = ObjectMetricSource {
            described_object: CrossVersionObjectReference {
                kind: "Service".into(),
                name: "s".into(),
                api_version: "v1".into(),
            },
            metric: MetricIdentifier {
                name: "rps".into(),
                selector: None,
            },
            ..Default::default()
        };
        let (s, name) = object_status(&spec, Target::Value(1), 1500);
        assert_eq!(name, "Service metric rps");
        assert_eq!(s.object.unwrap().current.value.unwrap().0, "1500m");
        let (s, name) = object_status(&spec, Target::AverageValue(1), 2000);
        assert_eq!(
            name, "external metric rps(nil)",
            "upstream names per-pod object metrics 'external', and a nil LabelSelector prints as \"nil\""
        );
        assert_eq!(s.object.unwrap().current.average_value.unwrap().0, "2");
        let ext = ExternalMetricSource {
            metric: MetricIdentifier {
                name: "q".into(),
                selector: Some(json!({"matchLabels": {"b": "2", "a": "1"}})),
            },
            ..Default::default()
        };
        let (s, name) = external_status(&ext, Target::Value(1), 3000);
        assert_eq!(
            name,
            "external metric q(&LabelSelector{MatchLabels:map[string]string{a: 1,b: 2,},MatchExpressions:[]LabelSelectorRequirement{},})"
        );
        assert_eq!(s.external.unwrap().current.value.unwrap().0, "3");
        let (s, name) = pods_status(
            &PodsMetricSource {
                metric: MetricIdentifier {
                    name: "qps".into(),
                    selector: None,
                },
                ..Default::default()
            },
            10_000,
        );
        assert_eq!(name, "pods metric qps");
        assert_eq!(s.pods.unwrap().current.average_value.unwrap().0, "10");
    }

    #[test]
    fn every_source_type_has_a_failure_reason() {
        for (t, want) in [
            (OBJECT, "FailedGetObjectMetric"),
            (PODS, "FailedGetPodsMetric"),
            (RESOURCE, "FailedGetResourceMetric"),
            (CONTAINER_RESOURCE, "FailedGetContainerResourceMetric"),
            (EXTERNAL, "FailedGetExternalMetric"),
            ("Bogus", "InvalidMetricSourceType"),
        ] {
            let spec = MetricSpec {
                type_: t.into(),
                ..Default::default()
            };
            assert_eq!(failed_get_reason(&spec), want);
        }
    }
}
