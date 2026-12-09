//! Admission sees a built-in kind served at several versions (HPA autoscaling v1/v2) or groups
//! (Event core/events.k8s.io) at the version its policy matched, through the same hub codec the
//! storage paths use. A webhook or ValidatingAdmissionPolicy registered at one version must not
//! be bypassable by writing through the other, and must judge an object of its own shape; a
//! mutating webhook's patch against that shape must land in storage.
//!
//! Cells covered by `admission_matrix`, per ordered (request, rule) version pair of each kind:
//! {mutating webhook, validating webhook, ValidatingAdmissionPolicy, MutatingAdmissionPolicy} x
//! {object, oldObject} x {CREATE, UPDATE, DELETE} x {Exact at the request's version, Exact at
//! the other version, Equivalent at the other version}. N/A: `object` on DELETE (reported null),
//! `oldObject` on CREATE, MutatingAdmissionPolicy on DELETE (nothing to mutate).

use axum::http::StatusCode;
use serde_json::{json, Value};

use super::subresource_admission_tests::cases::{
    json_patch, put_registry, register_webhook_for, register_webhook_if, spawn_hook, Cluster,
};

#[derive(Clone, Copy, PartialEq, Debug)]
struct Gv(&'static str, &'static str);

impl Gv {
    fn api_version(self) -> String {
        if self.0.is_empty() {
            self.1.to_string()
        } else {
            format!("{}/{}", self.0, self.1)
        }
    }
}

#[derive(Clone, Copy)]
struct Fx {
    kind: &'static str,
    plural: &'static str,
    gvs: [Gv; 2],
}

const HPA: Fx = Fx {
    kind: "HorizontalPodAutoscaler",
    plural: "horizontalpodautoscalers",
    gvs: [Gv("autoscaling", "v1"), Gv("autoscaling", "v2")],
};

const EVENT: Fx = Fx {
    kind: "Event",
    plural: "events",
    gvs: [Gv("", "v1"), Gv("events.k8s.io", "v1")],
};

impl Fx {
    fn uri(&self, gv: Gv, name: Option<&str>) -> String {
        let root = if gv.0.is_empty() {
            format!("/api/{}", gv.1)
        } else {
            format!("/apis/{}/{}", gv.0, gv.1)
        };
        let coll = format!("{root}/namespaces/default/{}", self.plural);
        match name {
            Some(n) => format!("{coll}/{n}"),
            None => coll,
        }
    }

    fn body(&self, gv: Gv, name: &str) -> Value {
        let meta = json!({"name": name, "namespace": "default"});
        let target = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "d"});
        let regarding = json!({"kind": "Pod", "name": "p", "namespace": "default",
            "apiVersion": "v1"});
        match (self.kind, gv.1, gv.0) {
            ("HorizontalPodAutoscaler", "v1", _) => json!({
                "apiVersion": gv.api_version(), "kind": self.kind, "metadata": meta,
                "spec": {"scaleTargetRef": target, "minReplicas": 1, "maxReplicas": 5,
                         "targetCPUUtilizationPercentage": 50}
            }),
            ("HorizontalPodAutoscaler", _, _) => json!({
                "apiVersion": gv.api_version(), "kind": self.kind, "metadata": meta,
                "spec": {"scaleTargetRef": target, "minReplicas": 1, "maxReplicas": 5,
                    "metrics": [{"type": "Resource", "resource": {"name": "cpu",
                        "target": {"type": "Utilization", "averageUtilization": 50}}}]}
            }),
            (_, _, "") => json!({
                "apiVersion": "v1", "kind": "Event", "metadata": meta,
                "involvedObject": regarding, "reason": "Scheduled", "message": "m",
                "type": "Normal", "source": {"component": "c"},
                "firstTimestamp": "2026-12-09T00:00:00Z", "lastTimestamp": "2026-12-09T00:00:00Z",
                "count": 1
            }),
            _ => json!({
                "apiVersion": "events.k8s.io/v1", "kind": "Event", "metadata": meta,
                "regarding": regarding, "reason": "Scheduled", "note": "m", "type": "Normal",
                "action": "Binding", "reportingController": "c", "reportingInstance": "c-1",
                "eventTime": "2026-12-09T00:00:00.000000Z"
            }),
        }
    }

    fn edited(&self, mut cur: Value) -> Value {
        if self.kind == "Event" {
            cur["series"] = json!({"count": 2, "lastObservedTime": "2026-12-09T00:00:01.000000Z"});
        } else {
            cur["spec"]["maxReplicas"] = json!(8);
        }
        cur
    }

    /// Whether `obj` has the shape of version `gv`, not of the other one.
    fn shaped(&self, gv: Gv, obj: &Value) -> bool {
        let has = |p: &str| !obj.pointer(p).is_none_or(Value::is_null);
        obj["apiVersion"] == gv.api_version()
            && match (self.kind, gv) {
                ("HorizontalPodAutoscaler", Gv(_, "v1")) => {
                    has("/spec/targetCPUUtilizationPercentage") && !has("/spec/metrics")
                }
                ("HorizontalPodAutoscaler", _) => {
                    has("/spec/metrics") && !has("/spec/targetCPUUtilizationPercentage")
                }
                (_, Gv("", _)) => has("/involvedObject") && !has("/regarding"),
                _ => has("/regarding") && !has("/involvedObject"),
            }
    }

    /// CEL that holds when `root` has the shape of `gv`.
    fn shape_expr(&self, gv: Gv, root: &str) -> String {
        let has = |p: &str| format!("has({root}.{p})");
        match (self.kind, gv) {
            ("HorizontalPodAutoscaler", Gv(_, "v1")) => format!(
                "{} && !{}",
                has("spec.targetCPUUtilizationPercentage"),
                has("spec.metrics")
            ),
            ("HorizontalPodAutoscaler", _) => format!(
                "{} && !{}",
                has("spec.metrics"),
                has("spec.targetCPUUtilizationPercentage")
            ),
            (_, Gv("", _)) => format!("{} && !{}", has("involvedObject"), has("regarding")),
            _ => format!("{} && !{}", has("regarding"), has("involvedObject")),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Op {
    Create,
    Update,
    Delete,
}

impl Op {
    fn name(self) -> &'static str {
        match self {
            Op::Create => "CREATE",
            Op::Update => "UPDATE",
            Op::Delete => "DELETE",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Variant {
    ExactAtRequest,
    ExactAtOther,
    EquivalentAtOther,
}

impl Variant {
    fn policy(self) -> &'static str {
        match self {
            Variant::EquivalentAtOther => "Equivalent",
            _ => "Exact",
        }
    }
}

async fn run_op(c: &Cluster, k: Fx, a: Gv, op: Op) -> (StatusCode, Value) {
    match op {
        Op::Create => {
            c.call("POST", &k.uri(a, None), "application/json", k.body(a, "o"))
                .await
        }
        Op::Update => {
            let (status, cur) = c
                .call("GET", &k.uri(a, Some("o")), "application/json", Value::Null)
                .await;
            assert_eq!(status, StatusCode::OK, "{cur}");
            c.call(
                "PUT",
                &k.uri(a, Some("o")),
                "application/json",
                k.edited(cur),
            )
            .await
        }
        Op::Delete => {
            c.call(
                "DELETE",
                &k.uri(a, Some("o")),
                "application/json",
                Value::Null,
            )
            .await
        }
    }
}

/// The version a policy of `variant` is written against and so shows its objects at.
fn rule_gv(variant: Variant, a: Gv, b: Gv) -> Gv {
    match variant {
        Variant::ExactAtRequest => a,
        _ => b,
    }
}

fn called(variant: Variant) -> bool {
    variant != Variant::ExactAtOther
}

fn describe(k: Fx, a: Gv, b: Gv, variant: Variant, consumer: &str, op: Op) -> String {
    format!(
        "{} request at {} rule at {} {variant:?} {consumer} {}",
        k.kind,
        a.api_version(),
        b.api_version(),
        op.name()
    )
}

/// Slots a cell checks: `object` exists on CREATE/UPDATE, `oldObject` on UPDATE/DELETE.
fn slots(op: Op) -> (bool, bool) {
    (op != Op::Delete, op != Op::Create)
}

async fn webhook_cell(k: Fx, a: Gv, b: Gv, variant: Variant, mutating: bool, op: Op) -> usize {
    let who = describe(
        k,
        a,
        b,
        variant,
        if mutating { "mutating" } else { "validating" },
        op,
    );
    let c = Cluster::new().await;
    if op != Op::Create {
        c.create(&k.uri(a, None), k.body(a, "o")).await;
    }
    let hook = spawn_hook(|_| json!({"allowed": true})).await;
    let rule = rule_gv(variant, a, b);
    let rule = if variant == Variant::ExactAtOther {
        b
    } else {
        rule
    };
    register_webhook_for(
        &c.store,
        mutating,
        "w",
        &hook.url,
        rule.0,
        rule.1,
        Some(variant.policy()),
        &[k.plural],
        &[op.name()],
    )
    .await;
    let (status, resp) = run_op(&c, k, a, op).await;
    assert!(status.is_success(), "{who}: {status} {resp}");
    let reqs = hook.requests();
    let (has_obj, has_old) = slots(op);
    let cells = has_obj as usize + has_old as usize;
    if !called(variant) {
        assert!(
            reqs.is_empty(),
            "{who}: a matchPolicy Exact rule at another version must not fire: {reqs:?}"
        );
        return cells;
    }
    assert_eq!(reqs.len(), 1, "{who}: {reqs:?}");
    let r = &reqs[0];
    let shown = rule;
    assert_eq!(
        (r["kind"]["group"].as_str(), r["kind"]["version"].as_str()),
        (Some(shown.0), Some(shown.1)),
        "{who}: kind must name the matched version: {r}"
    );
    assert_eq!(
        (
            r["resource"]["group"].as_str(),
            r["resource"]["version"].as_str(),
            r["resource"]["resource"].as_str()
        ),
        (Some(shown.0), Some(shown.1), Some(k.plural)),
        "{who}: resource must name the matched version: {r}"
    );
    assert_eq!(
        (
            r["requestKind"]["group"].as_str(),
            r["requestKind"]["version"].as_str(),
            r["requestKind"]["kind"].as_str()
        ),
        (Some(a.0), Some(a.1), Some(k.kind)),
        "{who}: requestKind must keep the client's version: {r}"
    );
    assert_eq!(
        (
            r["requestResource"]["group"].as_str(),
            r["requestResource"]["version"].as_str()
        ),
        (Some(a.0), Some(a.1)),
        "{who}: requestResource must keep the client's version: {r}"
    );
    if has_obj {
        assert!(
            k.shaped(shown, &r["object"]),
            "{who}: object must be shaped at {}: {r}",
            shown.api_version()
        );
    } else {
        assert!(r["object"].is_null(), "{who}: DELETE object is null: {r}");
    }
    if has_old {
        assert!(
            k.shaped(shown, &r["oldObject"]),
            "{who}: oldObject must be shaped at {}: {r}",
            shown.api_version()
        );
    }
    cells
}

/// A webhook gated by a `matchConditions` expression over one slot of the object shape at the
/// rule's version must fire exactly when the matched-version view holds it: the condition is
/// evaluated on the object converted to the matched kind, so a webhook scoped by version-specific
/// fields neither skips nor errors into failurePolicy for a request at another version.
async fn condition_cell(
    k: Fx,
    a: Gv,
    b: Gv,
    variant: Variant,
    mutating: bool,
    op: Op,
    old_slot: bool,
) {
    let slot = if old_slot { "oldObject" } else { "object" };
    let who = format!(
        "{} matchCondition on {slot}",
        describe(
            k,
            a,
            b,
            variant,
            if mutating { "mutating" } else { "validating" },
            op
        )
    );
    let c = Cluster::new().await;
    if op != Op::Create {
        c.create(&k.uri(a, None), k.body(a, "o")).await;
    }
    let hook = spawn_hook(|_| json!({"allowed": true})).await;
    let rule = rule_gv(variant, a, b);
    let expr = format!(
        "{} && {}",
        k.shape_expr(rule, slot),
        request_expr(rule, a, a)
    );
    register_webhook_if(
        &c.store,
        mutating,
        "w",
        &hook.url,
        rule.0,
        rule.1,
        Some(variant.policy()),
        &[k.plural],
        &[op.name()],
        Some(&expr),
    )
    .await;
    let (status, resp) = run_op(&c, k, a, op).await;
    assert!(
        status.is_success(),
        "{who}: the condition must evaluate, not error into failurePolicy: {status} {resp}"
    );
    assert_eq!(
        hook.requests().len(),
        1,
        "{who}: the webhook must fire when the matched-version view satisfies the condition"
    );
}

#[tokio::test]
async fn webhook_match_conditions_evaluate_the_matched_version_view() {
    let pairs = [
        (HPA, HPA.gvs[0], HPA.gvs[1]),
        (HPA, HPA.gvs[1], HPA.gvs[0]),
        (EVENT, EVENT.gvs[0], EVENT.gvs[1]),
        (EVENT, EVENT.gvs[1], EVENT.gvs[0]),
    ];
    let mut cells = 0;
    for (k, a, b) in pairs {
        for variant in [Variant::ExactAtRequest, Variant::EquivalentAtOther] {
            for op in [Op::Create, Op::Update, Op::Delete] {
                let (has_obj, has_old) = slots(op);
                for mutating in [true, false] {
                    for (present, old_slot) in [(has_obj, false), (has_old, true)] {
                        if present {
                            condition_cell(k, a, b, variant, mutating, op, old_slot).await;
                            cells += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cells, 64, "every non-N/A cell must have been exercised");
}

/// The v2-only `spec.metrics` field is absent from a v1 body; a condition that selects it must
/// still evaluate (and hold) for a v1 request matched through an Equivalent v2 rule.
#[tokio::test]
async fn v2_only_field_access_in_a_match_condition_does_not_error_on_a_v1_request() {
    let (k, a, b) = (HPA, HPA.gvs[0], HPA.gvs[1]);
    for (mutating, op, root) in [
        (true, Op::Create, "object"),
        (false, Op::Update, "object"),
        (false, Op::Update, "oldObject"),
        (true, Op::Delete, "oldObject"),
    ] {
        let c = Cluster::new().await;
        if op != Op::Create {
            c.create(&k.uri(a, None), k.body(a, "o")).await;
        }
        let hook = spawn_hook(|_| json!({"allowed": true})).await;
        register_webhook_if(
            &c.store,
            mutating,
            "w",
            &hook.url,
            b.0,
            b.1,
            Some("Equivalent"),
            &[k.plural],
            &[op.name()],
            Some(&format!("{root}.spec.metrics.size() > 0")),
        )
        .await;
        let (status, resp) = run_op(&c, k, a, op).await;
        assert!(status.is_success(), "{root} {}: {status} {resp}", op.name());
        assert_eq!(hook.requests().len(), 1, "{root} {}", op.name());
    }
}

fn constraints(k: Fx, rule: Gv, policy: &str, op: Op) -> Value {
    json!({"matchPolicy": policy, "resourceRules": [{
        "apiGroups": [rule.0], "apiVersions": [rule.1],
        "resources": [k.plural], "operations": [op.name()]
    }]})
}

/// CEL of the request-field part of a check: `request.kind` names the matched version,
/// requestKind/requestResource the client's, and `request.resource` is `resource` — the matched
/// version for a policy, the client's for a webhook matchCondition (as upstream).
fn request_expr(shown: Gv, resource: Gv, a: Gv) -> String {
    format!(
        "request.kind.group == '{}' && request.kind.version == '{}' && \
         request.resource.group == '{}' && request.resource.version == '{}' && \
         request.requestKind.group == '{}' && request.requestKind.version == '{}' && \
         request.requestResource.group == '{}' && request.requestResource.version == '{}'",
        shown.0, shown.1, resource.0, resource.1, a.0, a.1, a.0, a.1
    )
}

async fn put_policy_binding(c: &Cluster, kind: &str, plural: &str, spec: Value, binding: Value) {
    put_registry(
        &c.store,
        &format!("{plural}/p"),
        json!({"apiVersion": "admissionregistration.k8s.io/v1", "kind": kind,
            "metadata": {"name": "p"}, "spec": spec}),
    )
    .await;
    let bkind = format!("{kind}Binding");
    put_registry(
        &c.store,
        &format!("{}bindings/p", kind.to_lowercase()),
        json!({"apiVersion": "admissionregistration.k8s.io/v1", "kind": bkind,
            "metadata": {"name": "p"}, "spec": binding}),
    )
    .await;
}

async fn vap_cell(k: Fx, a: Gv, b: Gv, variant: Variant, op: Op) -> usize {
    let who = describe(k, a, b, variant, "VAP", op);
    let c = Cluster::new().await;
    if op != Op::Create {
        c.create(&k.uri(a, None), k.body(a, "o")).await;
    }
    let rule = if variant == Variant::ExactAtOther {
        b
    } else {
        rule_gv(variant, a, b)
    };
    let (has_obj, has_old) = slots(op);
    let slot = |present: bool, root: &str| {
        if present {
            format!("(({}) ? 'ok' : 'bad')", k.shape_expr(rule, root))
        } else {
            "'n/a'".to_string()
        }
    };
    let message = format!(
        "(({}) ? 'req-ok' : 'req-bad') + ' obj=' + {} + ' old=' + {}",
        request_expr(rule, rule, a),
        slot(has_obj, "object"),
        slot(has_old, "oldObject")
    );
    put_policy_binding(
        &c,
        "ValidatingAdmissionPolicy",
        "validatingadmissionpolicies",
        json!({"matchConstraints": constraints(k, rule, variant.policy(), op),
            "validations": [{"expression": "false", "messageExpression": message}]}),
        json!({"policyName": "p", "validationActions": ["Deny"]}),
    )
    .await;
    let (status, resp) = run_op(&c, k, a, op).await;
    let cells = has_obj as usize + has_old as usize;
    if !called(variant) {
        assert!(
            status.is_success(),
            "{who}: an Exact policy at another version must not apply: {status} {resp}"
        );
        return cells;
    }
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{who}: {resp}");
    let msg = resp["message"].as_str().unwrap_or_default();
    assert!(msg.contains("req-ok"), "{who}: request fields: {msg}");
    if has_obj {
        assert!(msg.contains("obj=ok"), "{who}: object shape: {msg}");
    }
    if has_old {
        assert!(msg.contains("old=ok"), "{who}: oldObject shape: {msg}");
    }
    cells
}

async fn map_cell(k: Fx, a: Gv, b: Gv, variant: Variant, op: Op) -> usize {
    let who = describe(k, a, b, variant, "MAP", op);
    let c = Cluster::new().await;
    if op != Op::Create {
        c.create(&k.uri(a, None), k.body(a, "o")).await;
    }
    let rule = if variant == Variant::ExactAtOther {
        b
    } else {
        rule_gv(variant, a, b)
    };
    let (_, has_old) = slots(op);
    let label = |name: &str, cond: String| {
        format!("(({cond}) ? [JSONPatch{{op: 'add', path: '/metadata/labels/{name}', value: 'yes'}}] : [])")
    };
    let mut expr = format!(
        "{} + {}",
        label("req", request_expr(rule, rule, a)),
        label("obj", k.shape_expr(rule, "object"))
    );
    if has_old {
        expr = format!("{expr} + {}", label("old", k.shape_expr(rule, "oldObject")));
    }
    put_policy_binding(
        &c,
        "MutatingAdmissionPolicy",
        "mutatingadmissionpolicies",
        json!({"matchConstraints": constraints(k, rule, variant.policy(), op),
            "mutations": [{"patchType": "JSONPatch", "jsonPatch": {"expression": expr}}]}),
        json!({"policyName": "p"}),
    )
    .await;
    let (status, resp) = run_op(&c, k, a, op).await;
    assert!(status.is_success(), "{who}: {status} {resp}");
    let labels = &resp["metadata"]["labels"];
    let cells = 1 + has_old as usize;
    if !called(variant) {
        assert!(
            labels.is_null(),
            "{who}: an Exact policy at another version must not mutate: {resp}"
        );
        return cells;
    }
    assert_eq!(labels["req"], "yes", "{who}: request fields: {resp}");
    assert_eq!(labels["obj"], "yes", "{who}: object shape: {resp}");
    if has_old {
        assert_eq!(labels["old"], "yes", "{who}: oldObject shape: {resp}");
    }
    assert_eq!(
        resp["apiVersion"],
        a.api_version(),
        "{who}: the patched object must come back at the client's version: {resp}"
    );
    cells
}

#[tokio::test]
async fn admission_matrix() {
    let pairs = [
        (HPA, HPA.gvs[0], HPA.gvs[1]),
        (HPA, HPA.gvs[1], HPA.gvs[0]),
        (EVENT, EVENT.gvs[0], EVENT.gvs[1]),
        (EVENT, EVENT.gvs[1], EVENT.gvs[0]),
    ];
    let variants = [
        Variant::ExactAtRequest,
        Variant::ExactAtOther,
        Variant::EquivalentAtOther,
    ];
    let ops = [Op::Create, Op::Update, Op::Delete];
    let mut cells = 0;
    for (k, a, b) in pairs {
        for variant in variants {
            for op in ops {
                for mutating in [true, false] {
                    cells += webhook_cell(k, a, b, variant, mutating, op).await;
                }
                cells += vap_cell(k, a, b, variant, op).await;
                if op != Op::Delete {
                    cells += map_cell(k, a, b, variant, op).await;
                }
            }
        }
    }
    assert_eq!(cells, 180, "every non-N/A cell must have been exercised");
}

/// The mutated object a webhook returns at the matched version must go back through the codec
/// to the client's version before it is stored, or the patch is lost or the row is stored in the
/// wrong shape.
#[tokio::test]
async fn mutating_webhook_patch_at_the_matched_version_lands_in_storage() {
    // HPA v1 request, rule at v2: a v2-only Pods metric is added and must survive in the v2 row.
    let c = Cluster::new().await;
    let hook = spawn_hook(json_patch(
        json!([{"op": "add", "path": "/spec/metrics/-", "value":
        {"type": "Pods", "pods": {"metric": {"name": "qps"},
            "target": {"type": "AverageValue", "averageValue": "10"}}}}]),
    ))
    .await;
    register_webhook_for(
        &c.store,
        true,
        "w",
        &hook.url,
        "autoscaling",
        "v2",
        None,
        &["horizontalpodautoscalers"],
        &["CREATE"],
    )
    .await;
    let (status, resp) = c
        .call(
            "POST",
            &HPA.uri(HPA.gvs[0], None),
            "application/json",
            HPA.body(HPA.gvs[0], "o"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let row = c
        .stored("/registry/autoscaling/horizontalpodautoscalers/default/o")
        .await;
    assert_eq!(row["apiVersion"], "autoscaling/v2", "{row}");
    assert_eq!(
        row["spec"]["metrics"].as_array().map(Vec::len),
        Some(2),
        "the v2 metric a webhook added must be stored: {row}"
    );
    assert_eq!(resp["apiVersion"], "autoscaling/v1", "{resp}");

    // HPA v2 request, rule at v1: the CPU target patched in the v1 shape lands in the v2 metric.
    let c = Cluster::new().await;
    let hook = spawn_hook(json_patch(json!([
        {"op": "replace", "path": "/spec/targetCPUUtilizationPercentage", "value": 70}
    ])))
    .await;
    register_webhook_for(
        &c.store,
        true,
        "w",
        &hook.url,
        "autoscaling",
        "v1",
        None,
        &["horizontalpodautoscalers"],
        &["CREATE"],
    )
    .await;
    let (status, resp) = c
        .call(
            "POST",
            &HPA.uri(HPA.gvs[1], None),
            "application/json",
            HPA.body(HPA.gvs[1], "o"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let row = c
        .stored("/registry/autoscaling/horizontalpodautoscalers/default/o")
        .await;
    assert_eq!(
        row["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"], 70,
        "a v1-shaped patch must reach the v2 row: {row}"
    );

    // Event: core request, rule at events.k8s.io patches `note`; the stored core row has it as
    // `message`.
    let c = Cluster::new().await;
    let hook = spawn_hook(json_patch(json!([
        {"op": "replace", "path": "/note", "value": "patched"}
    ])))
    .await;
    register_webhook_for(
        &c.store,
        true,
        "w",
        &hook.url,
        "events.k8s.io",
        "v1",
        None,
        &["events"],
        &["CREATE"],
    )
    .await;
    let (status, resp) = c
        .call(
            "POST",
            &EVENT.uri(EVENT.gvs[0], None),
            "application/json",
            EVENT.body(EVENT.gvs[0], "o"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["message"], "patched", "{resp}");
    let row = c.stored("/registry/events/default/o").await;
    assert_eq!(row["message"], "patched", "{row}");

    // Event: events.k8s.io request, rule at core patches `message`; the client sees `note`.
    let c = Cluster::new().await;
    let hook = spawn_hook(json_patch(json!([
        {"op": "replace", "path": "/message", "value": "patched"}
    ])))
    .await;
    register_webhook_for(
        &c.store,
        true,
        "w",
        &hook.url,
        "",
        "v1",
        None,
        &["events"],
        &["CREATE"],
    )
    .await;
    let (status, resp) = c
        .call(
            "POST",
            &EVENT.uri(EVENT.gvs[1], None),
            "application/json",
            EVENT.body(EVENT.gvs[1], "o"),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    assert_eq!(resp["note"], "patched", "{resp}");
    let row = c.stored("/registry/events/default/o").await;
    assert_eq!(row["message"], "patched", "{row}");
}

/// A PATCH loads the old object at the client's version, but a webhook's `matchConditions` are
/// evaluated on the object converted to the matched kind: a condition written against the
/// matched version must hold whether the rule matches Exact at the client's version or
/// Equivalent at the other.
#[tokio::test]
async fn patch_match_conditions_see_the_old_object_at_the_matched_version() {
    for (k, a, b, patch) in [
        (
            HPA,
            HPA.gvs[0],
            HPA.gvs[1],
            json!({"spec": {"maxReplicas": 9}}),
        ),
        (
            EVENT,
            EVENT.gvs[1],
            EVENT.gvs[0],
            json!({"series": {"count": 2, "lastObservedTime": "2026-12-09T00:00:01.000000Z"}}),
        ),
    ] {
        for (rule, policy) in [(a, "Exact"), (b, "Equivalent")] {
            let c = Cluster::new().await;
            c.create(&k.uri(a, None), k.body(a, "o")).await;
            let hook = spawn_hook(|_| json!({"allowed": true})).await;
            register_webhook_if(
                &c.store,
                false,
                "w",
                &hook.url,
                rule.0,
                rule.1,
                Some(policy),
                &[k.plural],
                &["UPDATE"],
                Some(&k.shape_expr(rule, "oldObject")),
            )
            .await;
            let (status, resp) = c
                .call(
                    "PATCH",
                    &k.uri(a, Some("o")),
                    "application/merge-patch+json",
                    patch.clone(),
                )
                .await;
            assert!(status.is_success(), "{}: {status} {resp}", k.kind);
            assert_eq!(
                hook.requests().len(),
                1,
                "{} {policy}: the matchCondition on oldObject must hold at {}",
                k.kind,
                rule.api_version()
            );
        }
    }
}

/// Same for a MutatingAdmissionPolicy: its patch is written against the matched version.
#[tokio::test]
async fn mutating_policy_patch_at_the_matched_version_lands_in_storage() {
    let cases = [
        (
            HPA,
            HPA.gvs[0],
            HPA.gvs[1],
            "[JSONPatch{op: 'add', path: '/spec/metrics/-', value: {'type': 'Pods', 'pods': \
             {'metric': {'name': 'qps'}, 'target': {'type': 'AverageValue', 'averageValue': '10'}}}}]",
            "/registry/autoscaling/horizontalpodautoscalers/default/o",
        ),
        (
            EVENT,
            EVENT.gvs[0],
            EVENT.gvs[1],
            "[JSONPatch{op: 'replace', path: '/note', value: 'patched'}]",
            "/registry/events/default/o",
        ),
    ];
    for (k, a, b, expr, key) in cases {
        let c = Cluster::new().await;
        put_policy_binding(
            &c,
            "MutatingAdmissionPolicy",
            "mutatingadmissionpolicies",
            json!({"matchConstraints": constraints(k, b, "Equivalent", Op::Create),
                "mutations": [{"patchType": "JSONPatch", "jsonPatch": {"expression": expr}}]}),
            json!({"policyName": "p"}),
        )
        .await;
        let (status, resp) = run_op(&c, k, a, Op::Create).await;
        assert_eq!(status, StatusCode::CREATED, "{}: {resp}", k.kind);
        let row = c.stored(key).await;
        if k.kind == "Event" {
            assert_eq!(row["message"], "patched", "{row}");
        } else {
            assert_eq!(
                row["spec"]["metrics"].as_array().map(Vec::len),
                Some(2),
                "the v2 metric a policy added must be stored: {row}"
            );
        }
    }
}

/// A DELETECOLLECTION hands admission the stored rows; an Exact webhook must still be shown
/// each `oldObject` at the version the client addressed.
#[tokio::test]
async fn deletecollection_shows_an_exact_webhook_the_old_object_at_the_requested_version() {
    for (k, a) in [(HPA, HPA.gvs[0]), (EVENT, EVENT.gvs[1])] {
        let c = Cluster::new().await;
        c.create(&k.uri(a, None), k.body(a, "o")).await;
        let hook = spawn_hook(|_| json!({"allowed": true})).await;
        register_webhook_for(
            &c.store,
            false,
            "w",
            &hook.url,
            a.0,
            a.1,
            Some("Exact"),
            &[k.plural],
            &["DELETE"],
        )
        .await;
        let (status, resp) = c
            .call("DELETE", &k.uri(a, None), "application/json", Value::Null)
            .await;
        assert!(status.is_success(), "{}: {status} {resp}", k.kind);
        let reqs = hook.requests();
        assert_eq!(reqs.len(), 1, "{}: {reqs:?}", k.kind);
        assert!(
            k.shaped(a, &reqs[0]["oldObject"]),
            "{}: stored row must be converted to {}: {}",
            k.kind,
            a.api_version(),
            reqs[0]
        );
    }
}

/// A PATCH reads the old object straight from storage for admission; an Exact webhook must see
/// it at the version the client addressed, not as the storage version's shape under another
/// version's `kind`.
#[tokio::test]
async fn patch_shows_an_exact_webhook_the_old_object_at_the_requested_version() {
    for (k, a, patch) in [
        (HPA, HPA.gvs[0], json!({"spec": {"maxReplicas": 9}})),
        (
            EVENT,
            EVENT.gvs[1],
            json!({"series": {"count": 2, "lastObservedTime": "2026-12-09T00:00:01.000000Z"}}),
        ),
    ] {
        let c = Cluster::new().await;
        c.create(&k.uri(a, None), k.body(a, "o")).await;
        let hook = spawn_hook(|_| json!({"allowed": true})).await;
        register_webhook_for(
            &c.store,
            false,
            "w",
            &hook.url,
            a.0,
            a.1,
            Some("Exact"),
            &[k.plural],
            &["UPDATE"],
        )
        .await;
        let (status, resp) = c
            .call(
                "PATCH",
                &k.uri(a, Some("o")),
                "application/merge-patch+json",
                patch,
            )
            .await;
        assert!(status.is_success(), "{}: {status} {resp}", k.kind);
        let reqs = hook.requests();
        assert_eq!(reqs.len(), 1, "{}: {reqs:?}", k.kind);
        assert!(
            k.shaped(a, &reqs[0]["oldObject"]) && k.shaped(a, &reqs[0]["object"]),
            "{}: object and oldObject must both be at {}: {}",
            k.kind,
            a.api_version(),
            reqs[0]
        );
    }
}
