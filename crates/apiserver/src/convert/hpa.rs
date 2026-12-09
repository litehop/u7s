//! HorizontalPodAutoscaler spokes for autoscaling/v1 and autoscaling/v2.
//!
//! The hub has the v2 shape (including `behavior.*.tolerance`) without round-trip annotations.
//! v1 maps to it per release-1.37 `pkg/apis/autoscaling/v1/conversion.go`: the first CPU
//! utilization metric becomes `targetCPUUtilizationPercentage`, every other metric, all current
//! metrics, `behavior` and `conditions` ride in `autoscaling.alpha.kubernetes.io/*` annotations.
//! `behavior` is serialized the way upstream does it, as the Go internal type with Go field names
//! as keys, which is also the only place `tolerance` survives a v1 round trip.

use super::{ConvertError, Hub, Spoke};
use serde_json::{json, Map, Value};

const METRICS_ANN: &str = "autoscaling.alpha.kubernetes.io/metrics";
const CURRENT_METRICS_ANN: &str = "autoscaling.alpha.kubernetes.io/current-metrics";
const BEHAVIOR_ANN: &str = "autoscaling.alpha.kubernetes.io/behavior";
const CONDITIONS_ANN: &str = "autoscaling.alpha.kubernetes.io/conditions";
const SCALE_DOWN_TOLERANCE_ANN: &str = "autoscaling.alpha.kubernetes.io/scale-down-tolerance";
const SCALE_UP_TOLERANCE_ANN: &str = "autoscaling.alpha.kubernetes.io/scale-up-tolerance";
const ROUND_TRIP_ANNS: [&str; 6] = [
    METRICS_ANN,
    CURRENT_METRICS_ANN,
    BEHAVIOR_ANN,
    CONDITIONS_ANN,
    SCALE_DOWN_TOLERANCE_ANN,
    SCALE_UP_TOLERANCE_ANN,
];

const DEFAULT_CPU_UTILIZATION: i64 = 80;

pub(super) static V1: Spoke = Spoke {
    resource: "horizontalpodautoscalers",
    identity: false,
    default: default_v1,
    to_hub: v1_to_hub,
    from_hub: v1_from_hub,
};

pub(super) static V2: Spoke = Spoke {
    resource: "horizontalpodautoscalers",
    identity: false,
    default: default_v2,
    to_hub: v2_to_hub,
    from_hub: v2_from_hub,
};

type Obj = Map<String, Value>;

fn present<'a>(m: &'a Obj, k: &str) -> Option<&'a Value> {
    m.get(k).filter(|v| !v.is_null())
}

fn copy_present(src: &Obj, dst: &mut Obj, keys: &[&str]) {
    for k in keys {
        if let Some(v) = present(src, k) {
            dst.insert((*k).to_string(), v.clone());
        }
    }
}

/// Go `encoding/json` matches object keys case-insensitively.
fn get_ci<'a>(m: &'a Obj, key: &str) -> Option<&'a Value> {
    m.iter()
        .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.is_null())
        .map(|(_, v)| v)
}

fn take_obj(m: &mut Obj, k: &str) -> Obj {
    match m.remove(k) {
        Some(Value::Object(o)) => o,
        _ => Obj::new(),
    }
}

/// Removes the round-trip annotations from `metadata.annotations`, returning what was removed.
fn drop_round_trip(root: &mut Obj) -> Obj {
    let mut removed = Obj::new();
    let Some(Value::Object(meta)) = root.get_mut("metadata") else {
        return removed;
    };
    let Some(Value::Object(anns)) = meta.get_mut("annotations") else {
        return removed;
    };
    for k in ROUND_TRIP_ANNS {
        if let Some(v) = anns.remove(k) {
            removed.insert(k.to_string(), v);
        }
    }
    if !removed.is_empty() && anns.is_empty() {
        meta.remove("annotations");
    }
    removed
}

fn set_annotation(root: &mut Obj, key: &str, value: Value) {
    let meta = root
        .entry("metadata")
        .or_insert_with(|| Value::Object(Obj::new()));
    let Some(meta) = meta.as_object_mut() else {
        return;
    };
    let anns = meta
        .entry("annotations")
        .or_insert_with(|| Value::Object(Obj::new()));
    if let Some(anns) = anns.as_object_mut() {
        anns.insert(
            key.to_string(),
            Value::String(serde_json::to_string(&value).expect("Value serializes")),
        );
    }
}

fn parse_list(ann: &Obj, key: &str) -> Option<Vec<Obj>> {
    serde_json::from_str(ann.get(key)?.as_str()?).ok()
}

fn is_zero_quantity(v: &Value) -> bool {
    let Some(s) = v.as_str() else { return false };
    let num = s
        .trim_start_matches(['+', '-'])
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()
        .unwrap_or("");
    !num.is_empty() && num.chars().all(|c| c == '0' || c == '.')
}

fn zero_q() -> Value {
    json!("0")
}

fn or_zero(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or_else(zero_q)
}

fn name_or_empty(m: &Obj, k: &str) -> Value {
    present(m, k).cloned().unwrap_or_else(|| json!(""))
}

fn cross_ref(src: Option<&Value>) -> Value {
    let mut out = Obj::new();
    if let Some(src) = src.and_then(Value::as_object) {
        out.insert("kind".into(), name_or_empty(src, "kind"));
        out.insert("name".into(), name_or_empty(src, "name"));
        copy_present(src, &mut out, &["apiVersion"]);
    }
    Value::Object(out)
}

fn metric_identifier(name: Option<&Value>, selector: Option<&Value>) -> Value {
    let mut out = Obj::new();
    out.insert("name".into(), name.cloned().unwrap_or_else(|| json!("")));
    if let Some(s) = selector.filter(|s| !s.is_null()) {
        out.insert("selector".into(), s.clone());
    }
    Value::Object(out)
}

fn opt(out: &mut Obj, k: &str, v: Option<&Value>) {
    if let Some(v) = v.filter(|v| !v.is_null()) {
        out.insert(k.to_string(), v.clone());
    }
}

fn sub(m: &Obj, k: &str) -> Obj {
    m.get(k)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

type SrcFn = fn(&Obj) -> Value;

fn convert_metric(m: &Obj, table: &[(&str, SrcFn); 5]) -> Value {
    let mut out = Obj::new();
    copy_present(m, &mut out, &["type"]);
    for (key, f) in table {
        if let Some(src) = m.get(*key).and_then(Value::as_object) {
            out.insert((*key).to_string(), f(src));
        }
    }
    Value::Object(out)
}

// ---- v1 metric specs -> v2 ----

fn spec_object_v1_v2(o: &Obj) -> Value {
    let average = present(o, "averageValue");
    let target_value = present(o, "targetValue");
    let mut target = Obj::new();
    if average.is_none() {
        target.insert("type".into(), json!("Value"));
        target.insert("value".into(), or_zero(target_value));
    } else {
        target.insert("type".into(), json!("AverageValue"));
        // v1 cannot omit targetValue and serializes zero, which fails v2 validation on round trip.
        opt(
            &mut target,
            "value",
            target_value.filter(|v| !is_zero_quantity(v)),
        );
        opt(&mut target, "averageValue", average);
    }
    json!({
        "describedObject": cross_ref(o.get("target")),
        "target": target,
        "metric": metric_identifier(o.get("metricName"), o.get("selector")),
    })
}

fn spec_pods_v1_v2(o: &Obj) -> Value {
    json!({
        "metric": metric_identifier(o.get("metricName"), o.get("selector")),
        "target": {"type": "AverageValue", "averageValue": or_zero(o.get("targetAverageValue"))},
    })
}

fn spec_resource_v1_v2(o: &Obj) -> Value {
    let util = present(o, "targetAverageUtilization");
    let mut target = Obj::new();
    target.insert(
        "type".into(),
        json!(if util.is_some() {
            "Utilization"
        } else {
            "AverageValue"
        }),
    );
    opt(&mut target, "averageValue", o.get("targetAverageValue"));
    opt(&mut target, "averageUtilization", util);
    let mut out = Obj::new();
    out.insert("name".into(), name_or_empty(o, "name"));
    out.insert("target".into(), Value::Object(target));
    Value::Object(out)
}

fn spec_container_resource_v1_v2(o: &Obj) -> Value {
    let mut v = spec_resource_v1_v2(o);
    v["container"] = name_or_empty(o, "container");
    v
}

fn spec_external_v1_v2(o: &Obj) -> Value {
    let value = present(o, "targetValue");
    let mut target = Obj::new();
    target.insert(
        "type".into(),
        json!(if value.is_none() {
            "AverageValue"
        } else {
            "Value"
        }),
    );
    opt(&mut target, "value", value);
    opt(&mut target, "averageValue", o.get("targetAverageValue"));
    json!({
        "metric": metric_identifier(o.get("metricName"), o.get("metricSelector")),
        "target": target,
    })
}

const SPEC_V1_V2: [(&str, SrcFn); 5] = [
    ("object", spec_object_v1_v2),
    ("pods", spec_pods_v1_v2),
    ("resource", spec_resource_v1_v2),
    ("containerResource", spec_container_resource_v1_v2),
    ("external", spec_external_v1_v2),
];

// ---- v2 metric specs -> v1 ----

fn spec_object_v2_v1(o: &Obj) -> Value {
    let target = sub(o, "target");
    let metric = sub(o, "metric");
    let mut out = Obj::new();
    out.insert("target".into(), cross_ref(o.get("describedObject")));
    out.insert("metricName".into(), name_or_empty(&metric, "name"));
    out.insert("targetValue".into(), or_zero(target.get("value")));
    opt(&mut out, "selector", metric.get("selector"));
    opt(&mut out, "averageValue", target.get("averageValue"));
    Value::Object(out)
}

fn spec_pods_v2_v1(o: &Obj) -> Value {
    let target = sub(o, "target");
    let metric = sub(o, "metric");
    let mut out = Obj::new();
    out.insert("metricName".into(), name_or_empty(&metric, "name"));
    out.insert(
        "targetAverageValue".into(),
        or_zero(target.get("averageValue")),
    );
    opt(&mut out, "selector", metric.get("selector"));
    Value::Object(out)
}

fn spec_resource_v2_v1(o: &Obj) -> Value {
    let target = sub(o, "target");
    let mut out = Obj::new();
    out.insert("name".into(), name_or_empty(o, "name"));
    opt(
        &mut out,
        "targetAverageUtilization",
        target.get("averageUtilization"),
    );
    opt(&mut out, "targetAverageValue", target.get("averageValue"));
    Value::Object(out)
}

fn spec_container_resource_v2_v1(o: &Obj) -> Value {
    let mut v = spec_resource_v2_v1(o);
    v["container"] = name_or_empty(o, "container");
    v
}

fn spec_external_v2_v1(o: &Obj) -> Value {
    let target = sub(o, "target");
    let metric = sub(o, "metric");
    let mut out = Obj::new();
    out.insert("metricName".into(), name_or_empty(&metric, "name"));
    opt(&mut out, "metricSelector", metric.get("selector"));
    opt(&mut out, "targetValue", target.get("value"));
    opt(&mut out, "targetAverageValue", target.get("averageValue"));
    Value::Object(out)
}

const SPEC_V2_V1: [(&str, SrcFn); 5] = [
    ("object", spec_object_v2_v1),
    ("pods", spec_pods_v2_v1),
    ("resource", spec_resource_v2_v1),
    ("containerResource", spec_container_resource_v2_v1),
    ("external", spec_external_v2_v1),
];

// ---- v1 metric statuses -> v2 ----

fn status_object_v1_v2(o: &Obj) -> Value {
    let mut current = Obj::new();
    current.insert("value".into(), or_zero(o.get("currentValue")));
    opt(&mut current, "averageValue", o.get("averageValue"));
    json!({
        "metric": metric_identifier(o.get("metricName"), o.get("selector")),
        "current": current,
        "describedObject": cross_ref(o.get("target")),
    })
}

fn status_pods_v1_v2(o: &Obj) -> Value {
    json!({
        "metric": metric_identifier(o.get("metricName"), o.get("selector")),
        "current": {"averageValue": or_zero(o.get("currentAverageValue"))},
    })
}

fn status_resource_v1_v2(o: &Obj) -> Value {
    let mut current = Obj::new();
    current.insert("averageValue".into(), or_zero(o.get("currentAverageValue")));
    opt(
        &mut current,
        "averageUtilization",
        o.get("currentAverageUtilization"),
    );
    json!({"name": name_or_empty(o, "name"), "current": current})
}

fn status_container_resource_v1_v2(o: &Obj) -> Value {
    let mut v = status_resource_v1_v2(o);
    v["container"] = name_or_empty(o, "container");
    v
}

fn status_external_v1_v2(o: &Obj) -> Value {
    let mut current = Obj::new();
    current.insert("value".into(), or_zero(o.get("currentValue")));
    opt(&mut current, "averageValue", o.get("currentAverageValue"));
    json!({
        "metric": metric_identifier(o.get("metricName"), o.get("metricSelector")),
        "current": current,
    })
}

const STATUS_V1_V2: [(&str, SrcFn); 5] = [
    ("object", status_object_v1_v2),
    ("pods", status_pods_v1_v2),
    ("resource", status_resource_v1_v2),
    ("containerResource", status_container_resource_v1_v2),
    ("external", status_external_v1_v2),
];

// ---- v2 metric statuses -> v1 ----

fn status_object_v2_v1(o: &Obj) -> Value {
    let current = sub(o, "current");
    let metric = sub(o, "metric");
    let mut out = Obj::new();
    out.insert("target".into(), cross_ref(o.get("describedObject")));
    out.insert("metricName".into(), name_or_empty(&metric, "name"));
    out.insert("currentValue".into(), or_zero(current.get("value")));
    opt(&mut out, "selector", metric.get("selector"));
    opt(&mut out, "averageValue", current.get("averageValue"));
    Value::Object(out)
}

fn status_pods_v2_v1(o: &Obj) -> Value {
    let current = sub(o, "current");
    let metric = sub(o, "metric");
    let mut out = Obj::new();
    out.insert("metricName".into(), name_or_empty(&metric, "name"));
    out.insert(
        "currentAverageValue".into(),
        or_zero(current.get("averageValue")),
    );
    opt(&mut out, "selector", metric.get("selector"));
    Value::Object(out)
}

fn status_resource_v2_v1(o: &Obj) -> Value {
    let current = sub(o, "current");
    let mut out = Obj::new();
    out.insert("name".into(), name_or_empty(o, "name"));
    opt(
        &mut out,
        "currentAverageUtilization",
        current.get("averageUtilization"),
    );
    out.insert(
        "currentAverageValue".into(),
        or_zero(current.get("averageValue")),
    );
    Value::Object(out)
}

fn status_container_resource_v2_v1(o: &Obj) -> Value {
    let mut v = status_resource_v2_v1(o);
    v["container"] = name_or_empty(o, "container");
    v
}

fn status_external_v2_v1(o: &Obj) -> Value {
    let current = sub(o, "current");
    let metric = sub(o, "metric");
    let mut out = Obj::new();
    out.insert("metricName".into(), name_or_empty(&metric, "name"));
    opt(&mut out, "metricSelector", metric.get("selector"));
    out.insert("currentValue".into(), or_zero(current.get("value")));
    opt(&mut out, "currentAverageValue", current.get("averageValue"));
    Value::Object(out)
}

const STATUS_V2_V1: [(&str, SrcFn); 5] = [
    ("object", status_object_v2_v1),
    ("pods", status_pods_v2_v1),
    ("resource", status_resource_v2_v1),
    ("containerResource", status_container_resource_v2_v1),
    ("external", status_external_v2_v1),
];

// ---- behavior <-> annotation (Go internal type, Go field names) ----

fn rules_from_go(go: &Value) -> Value {
    let Some(go) = go.as_object() else {
        return json!({});
    };
    let mut out = Obj::new();
    opt(
        &mut out,
        "stabilizationWindowSeconds",
        get_ci(go, "StabilizationWindowSeconds"),
    );
    opt(&mut out, "selectPolicy", get_ci(go, "SelectPolicy"));
    if let Some(Value::Array(policies)) = get_ci(go, "Policies") {
        let policies = policies
            .iter()
            .filter_map(Value::as_object)
            .map(|p| {
                let mut o = Obj::new();
                opt(&mut o, "type", get_ci(p, "Type"));
                opt(&mut o, "value", get_ci(p, "Value"));
                opt(&mut o, "periodSeconds", get_ci(p, "PeriodSeconds"));
                Value::Object(o)
            })
            .collect();
        out.insert("policies".into(), Value::Array(policies));
    }
    opt(&mut out, "tolerance", get_ci(go, "Tolerance"));
    Value::Object(out)
}

fn rules_to_go(rules: Option<&Value>) -> Value {
    let Some(r) = rules.and_then(Value::as_object) else {
        return Value::Null;
    };
    let field = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let policies = match r.get("policies") {
        Some(Value::Array(ps)) => Value::Array(
            ps.iter()
                .filter_map(Value::as_object)
                .map(|p| {
                    let g = |k: &str| p.get(k).cloned().unwrap_or(Value::Null);
                    json!({"Type": g("type"), "Value": g("value"), "PeriodSeconds": g("periodSeconds")})
                })
                .collect(),
        ),
        _ => Value::Null,
    };
    json!({
        "StabilizationWindowSeconds": field("stabilizationWindowSeconds"),
        "SelectPolicy": field("selectPolicy"),
        "Policies": policies,
        "Tolerance": field("tolerance"),
    })
}

fn behavior_from_annotation(s: &str) -> Option<Value> {
    let go: Obj = serde_json::from_str(s).ok()?;
    let mut behavior = Obj::new();
    if let Some(up) = get_ci(&go, "ScaleUp") {
        behavior.insert("scaleUp".into(), rules_from_go(up));
    }
    if let Some(down) = get_ci(&go, "ScaleDown") {
        behavior.insert("scaleDown".into(), rules_from_go(down));
    }
    // Upstream ignores an annotation that decodes to the zero behavior.
    (!behavior.is_empty()).then_some(Value::Object(behavior))
}

fn behavior_to_annotation(behavior: &Value) -> Value {
    json!({
        "ScaleUp": rules_to_go(behavior.get("scaleUp")),
        "ScaleDown": rules_to_go(behavior.get("scaleDown")),
    })
}

fn cpu_utilization_target(metric: &Value) -> Option<&Value> {
    if metric.get("type")?.as_str()? != "Resource" {
        return None;
    }
    let resource = metric.get("resource")?;
    if resource.get("name")?.as_str()? != "cpu" {
        return None;
    }
    resource
        .get("target")?
        .get("averageUtilization")
        .filter(|v| !v.is_null())
}

fn cpu_utilization_current(metric: &Value) -> Option<&Value> {
    if metric.get("type")?.as_str()? != "Resource" {
        return None;
    }
    let resource = metric.get("resource")?;
    if resource.get("name")?.as_str()? != "cpu" {
        return None;
    }
    resource
        .get("current")?
        .get("averageUtilization")
        .filter(|v| !v.is_null())
}

fn cpu_metric(utilization: Value) -> Value {
    json!({
        "type": "Resource",
        "resource": {"name": "cpu", "target": {"type": "Utilization", "averageUtilization": utilization}},
    })
}

// ---- v2 spoke ----

fn v2_to_hub(v: Value) -> Result<Hub, ConvertError> {
    let Value::Object(mut root) = v else {
        return Err(ConvertError(
            "HorizontalPodAutoscaler is not an object".into(),
        ));
    };
    root.remove("apiVersion");
    drop_round_trip(&mut root);
    Ok(Hub(Value::Object(root)))
}

fn v2_from_hub(hub: &Hub) -> Value {
    let mut root = hub.0.as_object().cloned().unwrap_or_default();
    drop_round_trip(&mut root);
    root.insert("apiVersion".into(), json!("autoscaling/v2"));
    Value::Object(root)
}

fn spec_mut(obj: &mut Value) -> Option<&mut Obj> {
    if obj.get("spec").is_none_or(Value::is_null) {
        obj.as_object_mut()?
            .insert("spec".into(), Value::Object(Obj::new()));
    }
    obj.get_mut("spec")?.as_object_mut()
}

fn is_unset(m: &Obj, k: &str) -> bool {
    m.get(k).is_none_or(Value::is_null)
}

fn default_v1(obj: &mut Value) {
    let Some(spec) = spec_mut(obj) else { return };
    if is_unset(spec, "minReplicas") {
        spec.insert("minReplicas".into(), json!(1));
    }
}

/// `SetDefaults_HorizontalPodAutoscaler`: `minReplicas`, the default CPU metric, and per-field
/// scaling-rule defaults once `behavior` is set.
///
/// kube-controller-manager dereferences `behavior.scaleUp.stabilizationWindowSeconds` without a
/// nil guard, relying on this defaulting. `scaleDown.stabilizationWindowSeconds` stays unset on
/// purpose: kcm applies its own flag-driven default at reconcile time.
fn default_v2(obj: &mut Value) {
    let Some(spec) = spec_mut(obj) else { return };
    if is_unset(spec, "minReplicas") {
        spec.insert("minReplicas".into(), json!(1));
    }
    if spec
        .get("metrics")
        .is_none_or(|m| m.is_null() || m.as_array().is_some_and(Vec::is_empty))
    {
        spec.insert(
            "metrics".into(),
            json!([cpu_metric(json!(DEFAULT_CPU_UTILIZATION))]),
        );
    }
    let Some(Value::Object(behavior)) = spec.get_mut("behavior") else {
        return;
    };
    for (key, scale_up) in [("scaleUp", true), ("scaleDown", false)] {
        if is_unset(behavior, key) {
            behavior.insert(key.into(), json!({}));
        }
        if let Some(Value::Object(rules)) = behavior.get_mut(key) {
            default_rules(rules, scale_up);
        }
    }
}

fn default_rules(rules: &mut Obj, scale_up: bool) {
    if scale_up && is_unset(rules, "stabilizationWindowSeconds") {
        rules.insert("stabilizationWindowSeconds".into(), json!(0));
    }
    if is_unset(rules, "selectPolicy") {
        rules.insert("selectPolicy".into(), json!("Max"));
    }
    if is_unset(rules, "policies") {
        let policies = if scale_up {
            json!([
                {"type": "Pods", "value": 4, "periodSeconds": 15},
                {"type": "Percent", "value": 100, "periodSeconds": 15}
            ])
        } else {
            json!([{"type": "Percent", "value": 100, "periodSeconds": 15}])
        };
        rules.insert("policies".into(), policies);
    }
}

// ---- v1 spoke ----

fn v1_to_hub(v: Value) -> Result<Hub, ConvertError> {
    let Value::Object(mut root) = v else {
        return Err(ConvertError(
            "HorizontalPodAutoscaler is not an object".into(),
        ));
    };
    root.remove("apiVersion");
    let ann = drop_round_trip(&mut root);
    let v1_spec = take_obj(&mut root, "spec");
    let v1_status = take_obj(&mut root, "status");

    let mut spec = Obj::new();
    copy_present(
        &v1_spec,
        &mut spec,
        &["scaleTargetRef", "minReplicas", "maxReplicas"],
    );

    let mut metrics: Vec<Value> = parse_list(&ann, METRICS_ANN)
        .map(|l| l.iter().map(|m| convert_metric(m, &SPEC_V1_V2)).collect())
        .unwrap_or_default();
    if let Some(cpu) = present(&v1_spec, "targetCPUUtilizationPercentage") {
        metrics.push(cpu_metric(cpu.clone()));
    }
    if metrics.is_empty() {
        metrics.push(cpu_metric(json!(DEFAULT_CPU_UTILIZATION)));
    }
    spec.insert("metrics".into(), Value::Array(metrics));
    if let Some(b) = ann
        .get(BEHAVIOR_ANN)
        .and_then(Value::as_str)
        .and_then(behavior_from_annotation)
    {
        spec.insert("behavior".into(), b);
    }
    root.insert("spec".into(), Value::Object(spec));

    let mut status = Obj::new();
    copy_present(
        &v1_status,
        &mut status,
        &[
            "observedGeneration",
            "lastScaleTime",
            "currentReplicas",
            "desiredReplicas",
        ],
    );
    if let Some(cpu) = present(&v1_status, "currentCPUUtilizationPercentage") {
        status.insert(
            "currentMetrics".into(),
            json!([{"type": "Resource", "resource": {"name": "cpu", "current": {"averageUtilization": cpu}}}]),
        );
    }
    // The annotation carries the raw values, so it replaces the CPU-percentage placeholder.
    if let Some(list) = parse_list(&ann, CURRENT_METRICS_ANN) {
        let converted: Vec<Value> = list
            .iter()
            .map(|m| convert_metric(m, &STATUS_V1_V2))
            .collect();
        if converted.is_empty() {
            status.remove("currentMetrics");
        } else {
            status.insert("currentMetrics".into(), Value::Array(converted));
        }
    }
    if let Some(list) = parse_list(&ann, CONDITIONS_ANN) {
        if !list.is_empty() {
            status.insert(
                "conditions".into(),
                Value::Array(list.into_iter().map(Value::Object).collect()),
            );
        }
    }
    if !status.is_empty() {
        root.insert("status".into(), Value::Object(status));
    }
    Ok(Hub(Value::Object(root)))
}

fn v1_from_hub(hub: &Hub) -> Value {
    let mut root = hub.0.as_object().cloned().unwrap_or_default();
    root.insert("apiVersion".into(), json!("autoscaling/v1"));
    drop_round_trip(&mut root);
    let hub_spec = take_obj(&mut root, "spec");
    let hub_status = take_obj(&mut root, "status");

    let mut spec = Obj::new();
    copy_present(
        &hub_spec,
        &mut spec,
        &["scaleTargetRef", "minReplicas", "maxReplicas"],
    );
    let hub_metrics = hub_spec
        .get("metrics")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if let Some(cpu) = hub_metrics.iter().find_map(cpu_utilization_target) {
        spec.insert("targetCPUUtilizationPercentage".into(), cpu.clone());
    }
    root.insert("spec".into(), Value::Object(spec));

    let mut status = Obj::new();
    copy_present(
        &hub_status,
        &mut status,
        &[
            "observedGeneration",
            "lastScaleTime",
            "currentReplicas",
            "desiredReplicas",
        ],
    );
    let hub_current = hub_status
        .get("currentMetrics")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    if let Some(cpu) = hub_current.iter().rev().find_map(cpu_utilization_current) {
        status.insert("currentCPUUtilizationPercentage".into(), cpu.clone());
    }
    if !status.is_empty() {
        root.insert("status".into(), Value::Object(status));
    }

    let to_v1 = |ms: &[Value], table: &[(&str, SrcFn); 5]| -> Vec<Value> {
        ms.iter()
            .filter_map(Value::as_object)
            .map(|m| convert_metric(m, table))
            .collect()
    };
    let other_metrics: Vec<Value> = to_v1(
        &hub_metrics
            .iter()
            .filter(|m| cpu_utilization_target(m).is_none())
            .cloned()
            .collect::<Vec<_>>(),
        &SPEC_V2_V1,
    );
    if !other_metrics.is_empty() {
        set_annotation(&mut root, METRICS_ANN, Value::Array(other_metrics));
    }
    if !hub_current.is_empty() {
        set_annotation(
            &mut root,
            CURRENT_METRICS_ANN,
            Value::Array(to_v1(hub_current, &STATUS_V2_V1)),
        );
    }
    if let Some(b) = present(&hub_spec, "behavior") {
        set_annotation(&mut root, BEHAVIOR_ANN, behavior_to_annotation(b));
    }
    if let Some(Value::Array(conds)) = hub_status.get("conditions") {
        if !conds.is_empty() {
            set_annotation(&mut root, CONDITIONS_ANN, Value::Array(conds.clone()));
        }
    }
    Value::Object(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::{decode_stored, encode};

    const G: &str = "autoscaling";
    const K: &str = "HorizontalPodAutoscaler";

    fn hub_of(v: Value) -> Hub {
        decode_stored(v).unwrap().unwrap()
    }

    fn v1_obj(spec: Value, status: Value, annotations: Value) -> Value {
        json!({
            "apiVersion": "autoscaling/v1", "kind": K,
            "metadata": {"name": "h", "namespace": "ns", "annotations": annotations},
            "spec": spec, "status": status,
        })
    }

    fn base_spec() -> Value {
        json!({"scaleTargetRef": {"kind": "Deployment", "name": "d", "apiVersion": "apps/v1"},
               "minReplicas": 2, "maxReplicas": 9})
    }

    /// The full v2 object used for the cross-version round trips: every annotation-carried field
    /// is populated.
    fn rich_v2() -> Value {
        json!({
            "apiVersion": "autoscaling/v2", "kind": K,
            "metadata": {"name": "h", "namespace": "ns", "labels": {"a": "b"},
                         "annotations": {"user": "keep"}},
            "spec": {
                "scaleTargetRef": {"kind": "Deployment", "name": "d", "apiVersion": "apps/v1"},
                "minReplicas": 2, "maxReplicas": 9,
                "metrics": [
                    {"type": "Pods", "pods": {"metric": {"name": "tps"},
                        "target": {"type": "AverageValue", "averageValue": "100"}}},
                    {"type": "External", "external": {
                        "metric": {"name": "q", "selector": {"matchLabels": {"k": "v"}}},
                        "target": {"type": "Value", "value": "30"}}},
                    // upstream re-appends the CPU metric after annotation metrics, so it only
                    // round-trips stably in last position
                    {"type": "Resource", "resource": {"name": "cpu",
                        "target": {"type": "Utilization", "averageUtilization": 65}}},
                ],
                "behavior": {
                    "scaleUp": {"stabilizationWindowSeconds": 0, "selectPolicy": "Max",
                        "policies": [{"type": "Pods", "value": 4, "periodSeconds": 15}],
                        "tolerance": "20m"},
                    "scaleDown": {"selectPolicy": "Min", "tolerance": "5m"}
                }
            },
            "status": {
                "observedGeneration": 3, "currentReplicas": 4, "desiredReplicas": 5,
                "currentMetrics": [
                    {"type": "Resource", "resource": {"name": "cpu",
                        "current": {"averageUtilization": 71, "averageValue": "710m"}}},
                    {"type": "Pods", "pods": {"metric": {"name": "tps"},
                        "current": {"averageValue": "90"}}},
                ],
                "conditions": [{"type": "AbleToScale", "status": "True",
                    "lastTransitionTime": "2026-01-01T00:00:00Z", "reason": "Ready", "message": "ok"}]
            }
        })
    }

    #[test]
    fn v2_to_v1_to_v2_loses_nothing_so_a_v1_client_update_cannot_erase_v2_only_fields() {
        let hub = hub_of(rich_v2());
        let v1 = encode(G, K, "v1", &hub).unwrap();
        let back = decode_stored(v1).unwrap().unwrap();
        assert_eq!(
            back, hub,
            "behavior (incl. tolerance), non-CPU metrics, currentMetrics and conditions must \
             survive the v1 view or a v1 read-modify-write silently drops them"
        );
    }

    #[test]
    fn v1_view_exposes_cpu_as_percentage_and_the_rest_in_annotations() {
        let v1 = encode(G, K, "v1", &hub_of(rich_v2())).unwrap();
        assert_eq!(v1["spec"]["targetCPUUtilizationPercentage"], 65);
        assert_eq!(v1["status"]["currentCPUUtilizationPercentage"], 71);
        let anns = &v1["metadata"]["annotations"];
        assert_eq!(anns["user"], "keep");
        let metrics: Value = serde_json::from_str(anns[METRICS_ANN].as_str().unwrap()).unwrap();
        assert_eq!(
            metrics,
            json!([
                {"type": "Pods", "pods": {"metricName": "tps", "targetAverageValue": "100"}},
                {"type": "External", "external": {"metricName": "q",
                    "metricSelector": {"matchLabels": {"k": "v"}}, "targetValue": "30"}}
            ]),
            "the CPU utilization metric lives in the v1 field, never duplicated in the annotation"
        );
        assert!(anns.get(CURRENT_METRICS_ANN).is_some());
        assert!(anns.get(CONDITIONS_ANN).is_some());
        assert!(v1["spec"].get("metrics").is_none() && v1["spec"].get("behavior").is_none());
    }

    #[test]
    fn tolerance_survives_v1_only_inside_the_behavior_annotation_with_go_field_names() {
        let v1 = encode(G, K, "v1", &hub_of(rich_v2())).unwrap();
        let ann = v1["metadata"]["annotations"][BEHAVIOR_ANN]
            .as_str()
            .unwrap();
        let go: Value = serde_json::from_str(ann).unwrap();
        assert_eq!(go["ScaleUp"]["Tolerance"], "20m");
        assert_eq!(go["ScaleDown"]["Tolerance"], "5m");
        assert_eq!(go["ScaleUp"]["Policies"][0]["PeriodSeconds"], 15);
        assert_eq!(
            go["ScaleDown"]["StabilizationWindowSeconds"],
            Value::Null,
            "unset pointers marshal as null like Go's encoding/json, matching upstream bytes"
        );
        assert!(
            v1["metadata"]["annotations"]
                .get(SCALE_UP_TOLERANCE_ANN)
                .is_none(),
            "1.37 never writes the scale-up/down-tolerance annotations"
        );
    }

    #[test]
    fn v1_to_v2_to_v1_is_stable_so_alternating_versions_never_drift_the_object() {
        let annotations = json!({
            METRICS_ANN: r#"[{"type":"Object","object":{"target":{"kind":"Ingress","name":"i","apiVersion":"networking.k8s.io/v1"},"metricName":"rps","targetValue":"10k"}}]"#,
            BEHAVIOR_ANN: r#"{"ScaleUp":{"Tolerance":"30m","SelectPolicy":"Max"},"ScaleDown":null}"#,
            CURRENT_METRICS_ANN: r#"[{"type":"Object","object":{"target":{"kind":"Ingress","name":"i","apiVersion":"networking.k8s.io/v1"},"metricName":"rps","currentValue":"9k"}}]"#,
            CONDITIONS_ANN: r#"[{"type":"ScalingActive","status":"False","reason":"x","message":"y"}]"#,
        });
        let spec = {
            let mut s = base_spec();
            s["targetCPUUtilizationPercentage"] = json!(50);
            s
        };
        let status = json!({"currentReplicas": 1, "desiredReplicas": 3, "currentCPUUtilizationPercentage": 40});
        let v1_in = v1_obj(spec, status, annotations);
        let hub1 = hub_of(v1_in);
        let v2 = encode(G, K, "v2", &hub1).unwrap();
        let hub2 = hub_of(v2);
        assert_eq!(hub1, hub2);
        let v1_out = encode(G, K, "v1", &hub2).unwrap();
        let hub3 = hub_of(v1_out.clone());
        assert_eq!(hub3, hub1);
        assert_eq!(v1_out["spec"]["targetCPUUtilizationPercentage"], 50);
        assert_eq!(
            hub1.as_value()["spec"]["behavior"]["scaleUp"]["tolerance"],
            "30m",
            "a v1 object carrying the behavior annotation is what a v2 client must see"
        );
    }

    #[test]
    fn v2_view_strips_round_trip_annotations_so_v2_clients_never_see_v1_plumbing() {
        let v1 = encode(G, K, "v1", &hub_of(rich_v2())).unwrap();
        let hub = hub_of(v1);
        let v2 = encode(G, K, "v2", &hub).unwrap();
        assert_eq!(v2["metadata"]["annotations"], json!({"user": "keep"}));
        let only_plumbing = json!({
            "apiVersion": "autoscaling/v2", "kind": K,
            "metadata": {"name": "h", "annotations": {BEHAVIOR_ANN: "{}"}},
            "spec": {"maxReplicas": 1}
        });
        let out = encode(G, K, "v2", &hub_of(only_plumbing)).unwrap();
        assert!(
            out["metadata"].get("annotations").is_none(),
            "an annotations map emptied by stripping must disappear, not render as {{}}"
        );
    }

    #[test]
    fn client_supplied_round_trip_annotations_are_ignored_when_rendering_v1() {
        // upstream drops them first so a client cannot forge hub state through annotations
        let mut v2 = rich_v2();
        v2["metadata"]["annotations"][BEHAVIOR_ANN] = json!(r#"{"ScaleUp":{"Tolerance":"99"}}"#);
        v2["spec"].as_object_mut().unwrap().remove("behavior");
        let v1 = encode(G, K, "v1", &hub_of(v2)).unwrap();
        assert!(
            v1["metadata"]["annotations"].get(BEHAVIOR_ANN).is_none(),
            "no hub behavior means no behavior annotation"
        );
    }

    // Golden cases: upstream conversion_test.go
    // TestConvert_autoscaling_HorizontalPodAutoscalerSpec_To_v1_HorizontalPodAutoscalerSpec.

    fn spec_to_v1(metrics: Value) -> Value {
        let v2 = json!({"apiVersion": "autoscaling/v2", "kind": K, "metadata": {"name": "h"},
            "spec": {"minReplicas": 1, "maxReplicas": 3, "metrics": metrics}});
        encode(G, K, "v1", &hub_of(v2)).unwrap()["spec"].clone()
    }

    fn cpu_avg_value() -> Value {
        json!({"type": "Resource", "resource": {"name": "cpu",
            "target": {"type": "AverageValue", "averageValue": "300m"}}})
    }

    fn cpu_util(n: i64) -> Value {
        cpu_metric(json!(n))
    }

    #[test]
    fn golden_cpu_average_value_then_utilization_picks_the_utilization_for_v1() {
        let spec = spec_to_v1(json!([cpu_avg_value(), cpu_util(70)]));
        assert_eq!(
            spec,
            json!({"minReplicas": 1, "maxReplicas": 3, "targetCPUUtilizationPercentage": 70}),
            "kubectl on v1 must see the utilization target, not nothing, when an AverageValue CPU metric precedes it"
        );
    }

    #[test]
    fn golden_cpu_utilization_only() {
        let spec = spec_to_v1(json!([cpu_util(60)]));
        assert_eq!(spec["targetCPUUtilizationPercentage"], 60);
    }

    #[test]
    fn golden_without_metrics_has_no_v1_cpu_target() {
        let spec = spec_to_v1(json!([]));
        assert!(
            spec.get("targetCPUUtilizationPercentage").is_none(),
            "an HPA with no metrics must not invent a CPU target when rendered at v1"
        );
    }

    // Upstream v1 -> internal rules.

    #[test]
    fn v1_without_any_metric_gets_the_default_80_percent_cpu_target() {
        let hub = hub_of(v1_obj(base_spec(), json!({}), json!({})));
        assert_eq!(
            hub.as_value()["spec"]["metrics"],
            json!([cpu_util(80)]),
            "v1 had an implicit 80% CPU default in the controller; v2 readers need it explicit"
        );
    }

    #[test]
    fn v1_annotation_metrics_precede_the_cpu_target() {
        let mut spec = base_spec();
        spec["targetCPUUtilizationPercentage"] = json!(33);
        let ann = json!({METRICS_ANN:
            r#"[{"type":"Pods","pods":{"metricName":"tps","targetAverageValue":"7"}}]"#});
        let hub = hub_of(v1_obj(spec, json!({}), ann));
        let types: Vec<_> = hub.as_value()["spec"]["metrics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            types,
            ["Pods", "Resource"],
            "upstream orders annotation metrics first"
        );
    }

    #[test]
    fn malformed_annotations_are_ignored_like_upstream_instead_of_failing_the_read() {
        let ann = json!({METRICS_ANN: "not json", BEHAVIOR_ANN: "[1]",
                         CURRENT_METRICS_ANN: "{}", CONDITIONS_ANN: "x"});
        let hub = hub_of(v1_obj(base_spec(), json!({"currentReplicas": 1}), ann));
        assert_eq!(hub.as_value()["spec"]["metrics"], json!([cpu_util(80)]));
        assert!(hub.as_value()["spec"].get("behavior").is_none());
        assert!(hub.as_value()["status"].get("conditions").is_none());
        assert!(
            hub.as_value()["metadata"].get("annotations").is_none(),
            "round-trip annotations are consumed even when unparsable"
        );
    }

    #[test]
    fn v1_object_metric_zero_target_value_dropped_for_average_value_targets() {
        // v1 cannot omit targetValue and serializes "0", which would fail v2 validation.
        let ann = json!({METRICS_ANN: r#"[{"type":"Object","object":{
            "target":{"kind":"Ingress","name":"i"},"metricName":"m",
            "targetValue":"0","averageValue":"5"}}]"#});
        let hub = hub_of(v1_obj(base_spec(), json!({}), ann));
        let target = &hub.as_value()["spec"]["metrics"][0]["object"]["target"];
        assert_eq!(
            target,
            &json!({"type": "AverageValue", "averageValue": "5"})
        );
    }

    #[test]
    fn v1_current_cpu_percentage_becomes_a_current_metric_unless_annotation_has_raw_values() {
        let hub = hub_of(v1_obj(
            base_spec(),
            json!({"currentCPUUtilizationPercentage": 12}),
            json!({}),
        ));
        assert_eq!(
            hub.as_value()["status"]["currentMetrics"][0]["resource"]["current"]
                ["averageUtilization"],
            12
        );
        let ann = json!({CURRENT_METRICS_ANN:
            r#"[{"type":"Resource","resource":{"name":"cpu","currentAverageUtilization":12,"currentAverageValue":"120m"}}]"#});
        let hub = hub_of(v1_obj(
            base_spec(),
            json!({"currentCPUUtilizationPercentage": 12}),
            ann,
        ));
        assert_eq!(
            hub.as_value()["status"]["currentMetrics"][0]["resource"]["current"]["averageValue"],
            "120m",
            "the annotation holds the raw value the percentage alone would lose"
        );
    }

    #[test]
    fn a_v1_row_ignores_v2_only_fields_instead_of_guessing() {
        let mut spec = base_spec();
        spec["metrics"] = json!([cpu_util(10)]);
        spec["behavior"] = json!({"scaleUp": {}});
        let hub = hub_of(v1_obj(spec, json!({}), json!({})));
        assert_eq!(hub.as_value()["spec"]["metrics"], json!([cpu_util(80)]));
        assert!(hub.as_value()["spec"].get("behavior").is_none());
    }

    // ---- defaults ----

    #[test]
    fn v1_default_sets_min_replicas_only() {
        let mut o = v1_obj(json!({"maxReplicas": 3}), json!({}), json!({}));
        (V1.default)(&mut o);
        assert_eq!(o["spec"]["minReplicas"], 1);
        assert!(o["spec"].get("metrics").is_none());
        let mut o = v1_obj(
            json!({"maxReplicas": 3, "minReplicas": 5}),
            json!({}),
            json!({}),
        );
        (V1.default)(&mut o);
        assert_eq!(
            o["spec"]["minReplicas"], 5,
            "an explicit minReplicas must not be reset"
        );
    }

    fn v2_spec(spec: Value) -> Value {
        json!({"apiVersion": "autoscaling/v2", "kind": K, "metadata": {"name": "h"}, "spec": spec})
    }

    #[test]
    fn v2_default_fills_min_replicas_and_cpu_metric() {
        let mut o = v2_spec(json!({"maxReplicas": 3}));
        (V2.default)(&mut o);
        assert_eq!(o["spec"]["minReplicas"], 1);
        assert_eq!(
            o["spec"]["metrics"],
            json!([cpu_util(80)]),
            "an HPA without metrics must scale on 80% CPU like upstream, not be a no-op"
        );
        assert!(
            o["spec"].get("behavior").is_none(),
            "behavior must not be invented for HPAs that never set it"
        );
        let mut o = v2_spec(json!({"maxReplicas": 3, "minReplicas": 10,
            "metrics": [cpu_avg_value()]}));
        (V2.default)(&mut o);
        assert_eq!(o["spec"]["minReplicas"], 10);
        assert_eq!(o["spec"]["metrics"], json!([cpu_avg_value()]));
    }

    #[test]
    fn v2_empty_scale_up_is_fully_defaulted_or_kcm_nil_derefs() {
        let mut o = v2_spec(json!({"maxReplicas": 3, "behavior": {"scaleUp": {}}}));
        (V2.default)(&mut o);
        let up = &o["spec"]["behavior"]["scaleUp"];
        assert_eq!(up["stabilizationWindowSeconds"], 0);
        assert_eq!(up["selectPolicy"], "Max");
        assert_eq!(
            up["policies"],
            json!([{"type": "Pods", "value": 4, "periodSeconds": 15},
                   {"type": "Percent", "value": 100, "periodSeconds": 15}])
        );
    }

    #[test]
    fn v2_scale_up_with_only_tolerance_keeps_it_and_defaults_the_rest() {
        let mut o = v2_spec(json!({"maxReplicas": 3,
            "behavior": {"scaleUp": {"tolerance": "20m"}}}));
        (V2.default)(&mut o);
        let up = &o["spec"]["behavior"]["scaleUp"];
        assert_eq!(
            up["tolerance"], "20m",
            "caller-set tolerance must survive defaulting"
        );
        assert_eq!(up["stabilizationWindowSeconds"], 0);
        assert_eq!(up["selectPolicy"], "Max");
    }

    #[test]
    fn v2_scale_down_never_defaults_stabilization_window() {
        let mut o = v2_spec(json!({"maxReplicas": 3, "behavior": {"scaleDown": {}}}));
        (V2.default)(&mut o);
        let down = &o["spec"]["behavior"]["scaleDown"];
        assert_eq!(down["selectPolicy"], "Max");
        assert_eq!(
            down["policies"],
            json!([{"type": "Percent", "value": 100, "periodSeconds": 15}])
        );
        assert!(
            down.get("stabilizationWindowSeconds").is_none(),
            "defaulting it would override kcm's --horizontal-pod-autoscaler-downscale-stabilization"
        );
    }

    #[test]
    fn v2_behavior_present_defaults_both_directions_like_upstream() {
        let mut o = v2_spec(json!({"maxReplicas": 3, "behavior": {}}));
        (V2.default)(&mut o);
        let b = &o["spec"]["behavior"];
        assert_eq!(b["scaleUp"]["stabilizationWindowSeconds"], 0);
        assert_eq!(b["scaleDown"]["selectPolicy"], "Max");
    }

    #[test]
    fn v2_default_is_idempotent_and_keeps_caller_values() {
        let mut o = v2_spec(json!({"maxReplicas": 3,
            "behavior": {"scaleUp": {"stabilizationWindowSeconds": 60}}}));
        (V2.default)(&mut o);
        (V2.default)(&mut o);
        assert_eq!(
            o["spec"]["behavior"]["scaleUp"]["stabilizationWindowSeconds"], 60,
            "a second defaulting pass on update must not reset an explicit window to 0"
        );
    }
}
