use super::job_validation::{validate_job, validate_job_status_update, validate_job_update};
use crate::handlers::json_patch::{PatchQuery, ReplaceQuery};
use crate::handlers::resource::{patch_namespaced_resource, replace_namespaced_resource};
use crate::handlers::status::{patch_namespaced_resource_status, put_namespaced_resource_status};
use crate::handlers::test_support::{apply_headers, content_type_headers, make_state_with_store};
use crate::status::{FieldError, StatusError};
use serde_json::{json, Value};
use std::sync::Arc;
use u7s_store::{SqliteStore, Store};

const KEY: &str = "/registry/batch/jobs/default/j";

fn job(spec: Value, status: Value) -> Value {
    let mut spec = spec;
    spec["template"] = json!({
        "metadata": {"labels": {"app": "j"}},
        "spec": {"restartPolicy": "Never", "containers": [{"name": "c", "image": "busybox"}]}
    });
    spec["selector"] = json!({"matchLabels": {"app": "j"}});
    spec["manualSelector"] = json!(true);
    let mut obj = json!({
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": "j", "namespace": "default", "uid": "uid-1", "creationTimestamp": "2026-01-01T00:00:00Z"},
        "spec": spec, "status": status
    });
    crate::handlers::defaults::apply_defaults("batch", "jobs", &mut obj);
    obj
}

fn indexed() -> Value {
    job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3}),
        json!({}),
    )
}

fn set(obj: &mut Value, ptr: &str, v: &Value) {
    let (parent, leaf) = ptr.rsplit_once('/').unwrap();
    obj.pointer_mut(parent).unwrap()[leaf] = v.clone();
}

fn causes(e: &StatusError) -> Vec<(String, String)> {
    e.1.details.as_ref().unwrap()["causes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["field"].as_str().unwrap().to_owned(),
                c["message"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn fields(errs: &[FieldError]) -> Vec<&str> {
    errs.iter().map(|e| e.field.as_str()).collect()
}

fn joined(errs: &[FieldError]) -> String {
    errs.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" | ")
}

#[derive(Clone, Copy, Debug)]
enum Write {
    Put,
    Merge,
    Strategic,
    Json,
    Apply,
}
const MAIN_PATHS: [Write; 5] = [
    Write::Put,
    Write::Merge,
    Write::Strategic,
    Write::Json,
    Write::Apply,
];

struct Rig {
    store: Arc<SqliteStore>,
    state: crate::state::AppState,
}

impl Rig {
    async fn seeded(obj: &Value) -> Rig {
        let store = Arc::new(SqliteStore::new(":memory:").unwrap());
        store
            .put(
                KEY,
                bytes::Bytes::from(serde_json::to_vec(obj).unwrap()),
                None,
            )
            .await
            .unwrap();
        let state = make_state_with_store(store.clone());
        Rig { store, state }
    }

    async fn stored(&self) -> Value {
        let mut v: Value =
            serde_json::from_slice(&self.store.get(KEY).await.unwrap().unwrap().value).unwrap();
        v["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("resourceVersion");
        v
    }

    fn user() -> axum::Extension<crate::auth::UserInfo> {
        axum::Extension(crate::auth::UserInfo {
            username: "admin".into(),
            uid: String::new(),
            groups: vec![],
            extra: Default::default(),
        })
    }

    fn path() -> axum::extract::Path<(String, String, String, String, String)> {
        axum::extract::Path((
            "batch".into(),
            "v1".into(),
            "default".into(),
            "jobs".into(),
            "j".into(),
        ))
    }

    async fn main_write(&self, how: Write, edits: &[(&str, Value)]) -> Result<(), StatusError> {
        let state = axum::extract::State(self.state.clone());
        if let Write::Put = how {
            let mut body = self.stored().await;
            for (p, v) in edits {
                set(&mut body, p, v);
            }
            return replace_namespaced_resource(
                state,
                Self::path(),
                axum::extract::Query(ReplaceQuery::default()),
                Self::user(),
                content_type_headers("application/json"),
                bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
            )
            .await
            .map(drop);
        }
        let (headers, body) = if let Write::Json = how {
            (
                content_type_headers("application/json-patch+json"),
                Value::Array(
                    edits
                        .iter()
                        .map(|(p, v)| json!({"op": "add", "path": p, "value": v}))
                        .collect(),
                ),
            )
        } else {
            let mut patch = json!({
                "apiVersion": "batch/v1", "kind": "Job",
                "metadata": {"name": "j", "namespace": "default"}
            });
            for (p, v) in edits {
                let mut cur = &mut patch;
                let segs: Vec<&str> = p.trim_start_matches('/').split('/').collect();
                for s in &segs[..segs.len() - 1] {
                    cur = &mut cur[*s];
                    if cur.is_null() {
                        *cur = json!({});
                    }
                }
                cur[segs[segs.len() - 1]] = v.clone();
            }
            let headers = match how {
                Write::Merge => content_type_headers("application/merge-patch+json"),
                Write::Strategic => content_type_headers("application/strategic-merge-patch+json"),
                _ => apply_headers("m", true),
            };
            (headers, patch)
        };
        patch_namespaced_resource(
            state,
            Self::path(),
            axum::extract::Query(PatchQuery::default()),
            Self::user(),
            headers,
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await
        .map(drop)
    }

    async fn status_put(&self, status: Value) -> Result<(), StatusError> {
        let mut body = self.stored().await;
        body["status"] = status;
        put_namespaced_resource_status(
            axum::extract::State(self.state.clone()),
            Self::path(),
            Some(Self::user()),
            content_type_headers("application/json"),
            bytes::Bytes::from(serde_json::to_vec(&body).unwrap()),
        )
        .await
        .map(drop)
    }

    async fn status_patch(&self, status: Value) -> Result<(), StatusError> {
        patch_namespaced_resource_status(
            axum::extract::State(self.state.clone()),
            Self::path(),
            Some(Self::user()),
            content_type_headers("application/merge-patch+json"),
            bytes::Bytes::from(serde_json::to_vec(&json!({"status": status})).unwrap()),
        )
        .await
        .map(drop)
    }
}

type Rule = (&'static str, Vec<(&'static str, Value)>, &'static str);

fn immutable_edits() -> Vec<Rule> {
    vec![
        (
            "completionMode",
            vec![("/spec/completionMode", json!("NonIndexed"))],
            "spec.completionMode",
        ),
        (
            "completions",
            vec![("/spec/completions", json!(5))],
            "spec.completions",
        ),
        (
            "selector",
            vec![("/spec/selector/matchLabels/extra", json!("x"))],
            "spec.selector",
        ),
        (
            "template",
            vec![("/spec/template/spec/hostname", json!("h"))],
            "spec.template",
        ),
        (
            "podFailurePolicy",
            vec![(
                "/spec/podFailurePolicy",
                json!({"rules": [{"action": "Ignore", "onExitCodes": {"operator": "In", "values": [1]}}]}),
            )],
            "spec.podFailurePolicy",
        ),
        (
            "backoffLimitPerIndex",
            vec![("/spec/backoffLimitPerIndex", json!(1))],
            "spec.backoffLimitPerIndex",
        ),
        (
            "managedBy",
            vec![("/spec/managedBy", json!("example.com/x"))],
            "spec.managedBy",
        ),
        (
            "successPolicy",
            vec![(
                "/spec/successPolicy",
                json!({"rules": [{"succeededCount": 1}]}),
            )],
            "spec.successPolicy",
        ),
    ]
}

/// Changing an immutable field on a live Job would silently orphan or retarget its pods,
/// so every main-resource write path must refuse it with a cause naming the field.
#[tokio::test]
async fn every_main_write_path_rejects_each_immutable_job_field() {
    for how in MAIN_PATHS {
        for (rule, edits, field) in immutable_edits() {
            let rig = Rig::seeded(&indexed()).await;
            let err = rig
                .main_write(how, &edits)
                .await
                .err()
                .unwrap_or_else(|| panic!("{how:?} must reject a {rule} change"));
            assert_eq!(err.1.code, 422, "{how:?}/{rule}");
            assert!(
                causes(&err)
                    .iter()
                    .any(|(f, m)| f == field && (m.contains("immutable") || m.contains("tandem"))),
                "{how:?}/{rule}: {:?}",
                causes(&err)
            );
            assert_eq!(
                rig.stored().await,
                indexed(),
                "{how:?}/{rule}: rejected write must not persist"
            );
        }
    }
}

/// An elastic Indexed Job scales by changing completions and parallelism together; the
/// same write must land through every main path.
#[tokio::test]
async fn indexed_job_completions_scale_in_tandem_with_parallelism_on_every_path() {
    for how in MAIN_PATHS {
        let rig = Rig::seeded(&indexed()).await;
        rig.main_write(
            how,
            &[
                ("/spec/completions", json!(5)),
                ("/spec/parallelism", json!(5)),
            ],
        )
        .await
        .unwrap_or_else(|e| panic!("{how:?}: {e:?}"));
        assert_eq!(rig.stored().await["spec"]["completions"], 5, "{how:?}");
    }
}

/// Scheduling directives of a suspended, never-started Job are how queueing systems place
/// it; they must stay writable on every path.
#[tokio::test]
async fn suspended_unstarted_job_accepts_node_selector_change_on_every_path() {
    for how in MAIN_PATHS {
        let mut j = indexed();
        j["spec"]["suspend"] = json!(true);
        let rig = Rig::seeded(&j).await;
        rig.main_write(
            how,
            &[("/spec/template/spec/nodeSelector", json!({"pool": "gpu"}))],
        )
        .await
        .unwrap_or_else(|e| panic!("{how:?}: {e:?}"));
        assert_eq!(
            rig.stored().await["spec"]["template"]["spec"]["nodeSelector"]["pool"],
            "gpu"
        );
    }
}

/// Only scheduling directives and resources are exempt while suspended: other template
/// edits still change what the Job runs and stay rejected.
#[tokio::test]
async fn suspended_job_still_rejects_non_scheduling_template_change() {
    for how in MAIN_PATHS {
        let mut j = indexed();
        j["spec"]["suspend"] = json!(true);
        let rig = Rig::seeded(&j).await;
        let err = rig
            .main_write(how, &[("/spec/template/spec/hostname", json!("h"))])
            .await
            .err()
            .unwrap_or_else(|| panic!("{how:?}"));
        assert!(
            causes(&err).iter().any(|(f, _)| f == "spec.template.spec"),
            "{how:?}"
        );
    }
}

/// Mutable scheduling directives are tied to the Job being suspended with no active pods: a
/// running Job must refuse them.
#[tokio::test]
async fn running_job_rejects_node_selector_change_on_every_path() {
    for how in MAIN_PATHS {
        let mut j = indexed();
        j["status"] = json!({"startTime": "2026-01-01T00:00:00Z", "active": 2});
        let rig = Rig::seeded(&j).await;
        let err = rig
            .main_write(
                how,
                &[("/spec/template/spec/nodeSelector", json!({"pool": "gpu"}))],
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{how:?}"));
        assert!(
            causes(&err).iter().any(|(f, _)| f == "spec.template"),
            "{how:?}"
        );
    }
}

/// A write that changes nothing but metadata (kcm finalizer/annotation updates) must not trip
/// the immutability rules.
#[tokio::test]
async fn unchanged_spec_update_passes_on_every_path() {
    for how in MAIN_PATHS {
        let rig = Rig::seeded(&indexed()).await;
        rig.main_write(how, &[("/metadata/labels", json!({"a": "b"}))])
            .await
            .unwrap_or_else(|e| panic!("{how:?}: {e:?}"));
    }
}

/// kcm's status writer must keep working on a Job whose stored spec predates a validation
/// rule (backoffLimitPerIndex on NonIndexed): /status validates status only, so neither PUT
/// nor PATCH /status 422s, while a main-resource write to the same Job still does.
#[tokio::test]
async fn status_write_to_legacy_invalid_job_does_not_wedge_the_controller() {
    let legacy = job(
        json!({"backoffLimitPerIndex": 1, "completions": 3, "parallelism": 3}),
        json!({}),
    );
    assert!(
        !validate_job(&legacy).is_empty(),
        "fixture must be spec-invalid"
    );

    let rig = Rig::seeded(&legacy).await;
    rig.status_put(json!({"active": 1, "startTime": "2026-01-01T00:00:00Z"}))
        .await
        .unwrap_or_else(|e| panic!("PUT /status: {e:?}"));
    rig.status_patch(json!({"active": 2}))
        .await
        .unwrap_or_else(|e| panic!("PATCH /status: {e:?}"));
    assert_eq!(rig.stored().await["status"]["active"], 2);

    let err = rig
        .main_write(Write::Merge, &[("/spec/parallelism", json!(3))])
        .await
        .expect_err("main write re-validates the spec, as upstream");
    assert!(causes(&err)
        .iter()
        .any(|(f, _)| f == "spec.backoffLimitPerIndex"));
}

/// Upstream status rules apply on both /status verbs, aggregated into one 422.
#[tokio::test]
async fn invalid_status_is_rejected_on_put_and_patch_with_all_causes() {
    let seeded = job(
        json!({"completions": 3, "parallelism": 3}),
        json!({"succeeded": 2, "failed": 1, "startTime": "2026-01-01T00:00:00Z"}),
    );
    let bad =
        json!({"succeeded": 1, "failed": 0, "active": -1, "startTime": "2026-01-01T00:00:00Z"});
    for put in [true, false] {
        let rig = Rig::seeded(&seeded).await;
        let res = if put {
            rig.status_put(bad.clone()).await
        } else {
            rig.status_patch(bad.clone()).await
        };
        let err = res.expect_err("must reject");
        let got: Vec<_> = causes(&err).into_iter().map(|c| c.0).collect();
        for f in ["status.active", "status.succeeded", "status.failed"] {
            assert!(
                got.contains(&f.to_owned()),
                "put={put}: missing {f} in {got:?}"
            );
        }
        assert_eq!(
            rig.stored().await,
            seeded,
            "put={put}: rejected status must not persist"
        );
    }
}

#[test]
fn create_reports_every_field_error_in_one_status_with_upstream_cause_shape() {
    let mut obj = job(
        json!({"parallelism": -1, "completionMode": "Indexed", "backoffLimitPerIndex": -2}),
        json!({}),
    );
    obj["spec"]["completions"] = Value::Null;
    let errs = validate_job(&obj);
    assert_eq!(
        fields(&errs),
        [
            "spec.parallelism",
            "spec.backoffLimitPerIndex",
            "spec.completions"
        ],
        "one 422 must carry every error, not the first"
    );
    let e = crate::status::Status::invalid_fields("batch", "Job", "j", &errs);
    assert_eq!(e.1.reason, "Invalid");
    assert!(
        e.1.message.starts_with(
            "Job.batch \"j\" is invalid: [spec.parallelism: Invalid value: -1: must be greater than or equal to 0, "
        ),
        "{}",
        e.1.message
    );
    let d = e.1.details.unwrap();
    assert_eq!(
        (d["name"].as_str(), d["group"].as_str(), d["kind"].as_str()),
        (Some("j"), Some("batch"), Some("Job"))
    );
    assert_eq!(d["causes"][0]["reason"], "FieldValueInvalid");
    assert_eq!(d["causes"][0]["field"], "spec.parallelism");
    assert_eq!(
        d["causes"][0]["message"],
        "Invalid value: -1: must be greater than or equal to 0"
    );
    assert_eq!(d["causes"][2]["reason"], "FieldValueRequired");
}

fn create_errors(edits: &[(&str, Value)]) -> Vec<String> {
    let mut obj = indexed();
    for (ptr, v) in edits {
        set(&mut obj, ptr, v);
    }
    validate_job(&obj).iter().map(ToString::to_string).collect()
}

/// Each create-time `ValidateJobSpec` rule must reject its bad input at the upstream field
/// path; a Job that slips through would be stored and then misbehave in the controller (a
/// podFailurePolicy that can never match, a successPolicy naming indexes past completions, a
/// pod template the controller can never run to completion).
#[test]
fn create_time_spec_rules_reject_at_the_upstream_field_path() {
    let exit = |op: &str, values: Value| json!({"rules": [{"action": "FailJob", "onExitCodes": {"operator": op, "values": values}}]});
    type Case<'a> = (&'a str, Vec<(&'a str, Value)>, &'a str);
    let cases: Vec<Case> = vec![
        (
            "restartPolicy Always",
            vec![("/spec/template/spec/restartPolicy", json!("Always"))],
            "spec.template.spec.restartPolicy: Required value: valid values: \"OnFailure\", \"Never\"",
        ),
        (
            "restartPolicy unset",
            vec![("/spec/template/spec/restartPolicy", Value::Null)],
            "spec.template.spec.restartPolicy: Required value",
        ),
        (
            "restartPolicy bogus",
            vec![("/spec/template/spec/restartPolicy", json!("Sometimes"))],
            "spec.template.spec.restartPolicy: Unsupported value: \"Sometimes\"",
        ),
        (
            "podFailurePolicy needs Never",
            vec![
                ("/spec/template/spec/restartPolicy", json!("OnFailure")),
                ("/spec/podReplacementPolicy", json!("Failed")),
                ("/spec/podFailurePolicy", exit("In", json!([1]))),
            ],
            "only \"Never\" is supported when podFailurePolicy is specified",
        ),
        (
            "managedBy not domain-prefixed",
            vec![("/spec/managedBy", json!("nodomain"))],
            "spec.managedBy: Invalid value: \"nodomain\": must be a domain-prefixed path",
        ),
        (
            "managedBy too long",
            vec![("/spec/managedBy", json!(format!("acme.io/{}", "a".repeat(60))))],
            "spec.managedBy: Too long: may not be more than 63 bytes",
        ),
        (
            "managedBy bad host",
            vec![("/spec/managedBy", json!("Bad_Host/x"))],
            "spec.managedBy: Invalid value: \"Bad_Host\"",
        ),
        (
            "action missing",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"onExitCodes": {"operator": "In", "values": [1]}}]}))],
            "spec.podFailurePolicy.rules[0].action: Required value: valid values: [\"Count\" \"FailIndex\" \"FailJob\" \"Ignore\"]",
        ),
        (
            "action unknown",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Nope", "onExitCodes": {"operator": "In", "values": [1]}}]}))],
            "spec.podFailurePolicy.rules[0].action: Unsupported value: \"Nope\"",
        ),
        (
            "FailIndex needs backoffLimitPerIndex",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "FailIndex", "onExitCodes": {"operator": "In", "values": [1]}}]}))],
            "requires the backoffLimitPerIndex to be set",
        ),
        (
            "too many rules",
            vec![("/spec/podFailurePolicy", json!({"rules": vec![json!({"action": "Count", "onExitCodes": {"operator": "In", "values": [1]}}); 21]}))],
            "spec.podFailurePolicy.rules: Too many: 21: must have at most 20 items",
        ),
        (
            "exit code operator unknown",
            vec![("/spec/podFailurePolicy", exit("Maybe", json!([1])))],
            "spec.podFailurePolicy.rules[0].onExitCodes.operator: Unsupported value: \"Maybe\"",
        ),
        (
            "exit code containerName not in template",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Count", "onExitCodes": {"operator": "In", "containerName": "ghost", "values": [1]}}]}))],
            "onExitCodes.containerName: Invalid value: \"ghost\"",
        ),
        (
            "exit codes empty",
            vec![("/spec/podFailurePolicy", exit("In", json!([])))],
            "onExitCodes.values: Invalid value: []: at least one value is required",
        ),
        (
            "In operator rejects 0",
            vec![("/spec/podFailurePolicy", exit("In", json!([0])))],
            "onExitCodes.values[0]: Invalid value: 0: must not be 0 for the In operator",
        ),
        (
            "exit codes duplicate",
            vec![("/spec/podFailurePolicy", exit("In", json!([2, 2])))],
            "onExitCodes.values[1]: Duplicate value: 2",
        ),
        (
            "exit codes unordered",
            vec![("/spec/podFailurePolicy", exit("NotIn", json!([3, 1])))],
            "onExitCodes.values: Invalid value: [3 1]: must be ordered",
        ),
        (
            "exit codes too many",
            vec![("/spec/podFailurePolicy", exit("NotIn", json!((1..=256).collect::<Vec<_>>())))],
            "onExitCodes.values: Too many: 256: must have at most 255 items",
        ),
        (
            "rule needs a requirement",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Count"}]}))],
            "spec.podFailurePolicy.rules[0]: Invalid value: specifying one of OnExitCodes and OnPodConditions is required",
        ),
        (
            "rule rejects both requirements",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Count",
                "onExitCodes": {"operator": "In", "values": [1]},
                "onPodConditions": [{"type": "Ready", "status": "True"}]}]}))],
            "specifying both OnExitCodes and OnPodConditions is not supported",
        ),
        (
            "pod condition type invalid",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Count", "onPodConditions": [{"type": "bad type", "status": "True"}]}]}))],
            "onPodConditions[0].type: Invalid value: \"bad type\"",
        ),
        (
            "pod condition status unknown",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Count", "onPodConditions": [{"type": "Ready", "status": "Maybe"}]}]}))],
            "onPodConditions[0].status: Unsupported value: \"Maybe\": supported values: \"False\", \"True\", \"Unknown\"",
        ),
        (
            "too many pod condition patterns",
            vec![("/spec/podFailurePolicy", json!({"rules": [{"action": "Count", "onPodConditions": vec![json!({"type": "Ready", "status": "True"}); 21]}]}))],
            "onPodConditions: Too many: 21: must have at most 20 items",
        ),
        (
            "successPolicy needs Indexed",
            vec![
                ("/spec/completionMode", json!("NonIndexed")),
                ("/spec/successPolicy", json!({"rules": [{"succeededCount": 1}]})),
            ],
            "spec.successPolicy: Invalid value: {\"rules\":[{\"succeededCount\":1}]}: requires indexed completion mode",
        ),
        (
            "successPolicy needs rules",
            vec![("/spec/successPolicy", json!({"rules": []}))],
            "spec.successPolicy.rules: Required value: at least one rules must be specified",
        ),
        (
            "successPolicy too many rules",
            vec![("/spec/successPolicy", json!({"rules": vec![json!({"succeededCount": 1}); 21]}))],
            "spec.successPolicy.rules: Too many: 21: must have at most 20 items",
        ),
        (
            "successPolicy rule empty",
            vec![("/spec/successPolicy", json!({"rules": [{}]}))],
            "spec.successPolicy.rules[0]: Required value: at least one of succeededCount or succeededIndexes must be specified",
        ),
        (
            "successPolicy index out of range",
            vec![("/spec/successPolicy", json!({"rules": [{"succeededIndexes": "0-5"}]}))],
            "succeededIndexes: Invalid value: \"0-5\": error parsing succeededIndexes: too large index",
        ),
        (
            "successPolicy count above completions",
            vec![("/spec/successPolicy", json!({"rules": [{"succeededCount": 4}]}))],
            "succeededCount: Invalid value: 4: must be less than or equal to 3 (the number of specified completions)",
        ),
        (
            "successPolicy count above listed indexes",
            vec![("/spec/successPolicy", json!({"rules": [{"succeededIndexes": "0-1", "succeededCount": 3}]}))],
            "must be less than or equal to 2 (the number of indexes in the specified succeededIndexes field)",
        ),
        (
            "gang minCount above parallelism",
            vec![("/spec/scheduling", json!({"schedulingPolicy": {"gang": {"minCount": 4}}}))],
            "spec.scheduling.schedulingPolicy.gang.minCount: Invalid value: 4: must not be greater than parallelism (3)",
        ),
        (
            "selector does not match template labels",
            vec![("/spec/selector", json!({"matchLabels": {"app": "other"}}))],
            "spec.template.metadata.labels: Invalid value: {\"app\":\"j\"}: `selector` does not match template `labels`",
        ),
        (
            "selector operator unknown",
            vec![("/spec/selector", json!({"matchExpressions": [{"key": "app", "operator": "Sort"}]}))],
            "spec.selector.matchExpressions[0].operator: Invalid value: \"Sort\": not a valid selector operator",
        ),
        (
            "selector In needs values",
            vec![("/spec/selector", json!({"matchExpressions": [{"key": "app", "operator": "In"}]}))],
            "spec.selector.matchExpressions[0].values: Required value",
        ),
        (
            "selector Exists forbids values",
            vec![("/spec/selector", json!({"matchExpressions": [{"key": "app", "operator": "Exists", "values": ["j"]}]}))],
            "spec.selector.matchExpressions[0].values: Forbidden",
        ),
        (
            "selector label value invalid",
            vec![("/spec/selector", json!({"matchLabels": {"app": "bad value"}}))],
            "spec.selector.matchLabels: Invalid value: \"bad value\"",
        ),
    ];
    for (name, edits, want) in cases {
        let errs = create_errors(&edits);
        assert!(
            errs.iter().any(|e| e.contains(want)),
            "{name}: expected an error containing {want:?}, got {errs:?}"
        );
    }
}

/// The valid counterparts must pass, so the new rules cannot turn into blanket rejections
/// of ordinary Jobs.
#[test]
fn well_formed_policies_pass_create_validation() {
    let ok = |edits: &[(&str, Value)]| {
        let errs = create_errors(edits);
        assert!(errs.is_empty(), "{edits:?} must be valid: {errs:?}");
    };
    ok(&[("/spec/managedBy", json!("example.com/controller"))]);
    ok(&[("/spec/template/spec/restartPolicy", json!("OnFailure"))]);
    ok(&[
        ("/spec/podReplacementPolicy", json!("Failed")),
        (
            "/spec/podFailurePolicy",
            json!({"rules": [
                {"action": "FailJob", "onExitCodes": {"containerName": "c", "operator": "In", "values": [1, 2, 3]}},
                {"action": "Ignore", "onPodConditions": [{"type": "DisruptionTarget", "status": "True"}]}
            ]}),
        ),
    ]);
    ok(&[(
        "/spec/successPolicy",
        json!({"rules": [{"succeededIndexes": "0-1", "succeededCount": 2}, {"succeededCount": 3}]}),
    )]);
    ok(&[(
        "/spec/scheduling",
        json!({"schedulingPolicy": {"gang": {"minCount": 3}}}),
    )]);
    ok(&[(
        "/spec/selector",
        json!({"matchLabels": {"app": "j"}, "matchExpressions": [{"key": "app", "operator": "In", "values": ["j"]}]}),
    )]);
}

#[test]
fn indexed_job_name_must_leave_room_for_the_index_suffix() {
    let mut obj = indexed();
    obj["metadata"]["name"] = json!("a".repeat(62));
    obj["spec"]["completions"] = json!(100);
    assert_eq!(
        fields(&validate_job(&obj)),
        ["metadata.name"],
        "pods get hostname <name>-<index>"
    );
}

#[test]
fn completions_change_rules_follow_completion_mode() {
    let non_indexed = job(json!({"completions": 3, "parallelism": 3}), json!({}));
    let mut new = non_indexed.clone();
    new["spec"]["completions"] = json!(4);
    new["spec"]["parallelism"] = json!(4);
    assert_eq!(
        fields(&validate_job_update(&non_indexed, &new)),
        ["spec.completions"],
        "NonIndexed completions stays immutable even in tandem with parallelism"
    );

    let old = indexed();
    let mut new = old.clone();
    new["spec"]["completions"] = json!(4);
    assert_eq!(
        fields(&validate_job_update(&old, &new)),
        ["spec.completions"]
    );
    new["spec"]["parallelism"] = json!(4);
    assert!(validate_job_update(&old, &new).is_empty());
}

#[test]
fn scheduling_policy_variant_is_frozen_but_gang_min_count_is_not() {
    let mut old = indexed();
    old["spec"]["scheduling"] = json!({"schedulingPolicy": {"basic": {}}});
    let mut new = old.clone();
    new["spec"]["scheduling"] = json!({"schedulingPolicy": {"gang": {"minCount": 1}}});
    assert_eq!(
        fields(&validate_job_update(&old, &new)),
        ["spec.scheduling.schedulingPolicy"]
    );
    let mut gang_old = old.clone();
    gang_old["spec"]["scheduling"] = json!({"schedulingPolicy": {"gang": {"minCount": 1}}});
    let mut gang_new = gang_old.clone();
    gang_new["spec"]["scheduling"]["schedulingPolicy"]["gang"]["minCount"] = json!(2);
    assert!(validate_job_update(&gang_old, &gang_new).is_empty());
}

#[test]
fn suspended_job_may_only_change_container_resources_not_images() {
    let mut old = indexed();
    old["spec"]["suspend"] = json!(true);
    let mut new = old.clone();
    new["spec"]["template"]["spec"]["containers"][0]["resources"] =
        json!({"requests": {"cpu": "1"}});
    assert!(
        validate_job_update(&old, &new).is_empty(),
        "suspended Jobs are resizable"
    );
    new["spec"]["template"]["spec"]["containers"][0]["image"] = json!("other");
    assert_eq!(
        fields(&validate_job_update(&old, &new)),
        ["spec.template.spec"]
    );

    let mut running = old.clone();
    running["status"] = json!({"active": 1, "startTime": "2026-01-01T00:00:00Z"});
    let mut resized = running.clone();
    resized["spec"]["template"]["spec"]["containers"][0]["resources"] =
        json!({"requests": {"cpu": "1"}});
    assert_eq!(
        fields(&validate_job_update(&running, &resized)),
        ["spec.template"],
        "resources are frozen once pods are active"
    );
}

#[test]
fn suspended_job_with_suspended_condition_allows_template_mutation_after_start() {
    let mut old = indexed();
    old["spec"]["suspend"] = json!(true);
    old["status"] = json!({
        "startTime": "2026-01-01T00:00:00Z", "active": 0,
        "conditions": [{"type": "Suspended", "status": "True"}]
    });
    let mut new = old.clone();
    new["spec"]["template"]["spec"]["tolerations"] = json!([{"key": "k", "operator": "Exists"}]);
    assert!(validate_job_update(&old, &new).is_empty());
    old["status"]["conditions"] = json!([]);
    assert_eq!(
        fields(&validate_job_update(&old, &new)),
        ["spec.template"],
        "started without Suspended condition: the whole template is frozen"
    );
}

fn status_errs(old_status: Value, new_status: Value) -> String {
    let old = job(json!({"completions": 3, "parallelism": 3}), old_status);
    let new = job(json!({"completions": 3, "parallelism": 3}), new_status);
    joined(&validate_job_status_update(&old, &new))
}

fn cond(t: &str) -> Value {
    json!({"type": t, "status": "True"})
}

#[test]
fn status_counters_cannot_go_negative_or_decrease() {
    let all = status_errs(
        json!({"failed": 2}),
        json!({"failed": 1, "ready": -1, "terminating": -1, "active": -1, "succeeded": -3}),
    );
    for want in [
        "status.active: Invalid value: -1",
        "status.succeeded: Invalid value: -3",
        "status.ready: Invalid value: -1",
        "status.terminating: Invalid value: -1",
        "status.failed: Invalid value: 1: cannot decrease the failed counter",
    ] {
        assert!(all.contains(want), "missing {want}: {all}");
    }
    assert!(
        status_errs(json!({"succeeded": 2}), json!({"succeeded": 1}))
            .contains("cannot decrease the succeeded counter")
    );
}

#[test]
fn terminal_conditions_cannot_be_disabled_or_mixed() {
    let start = "2026-01-01T00:00:00Z";
    let old = json!({"startTime": start, "completionTime": start, "conditions": [cond("SuccessCriteriaMet"), cond("Complete")]});
    let e = status_errs(old, json!({"startTime": start, "conditions": []}));
    assert!(
        e.contains("cannot disable the terminal Complete=True condition"),
        "{e}"
    );
    assert!(
        e.contains("cannot disable the SuccessCriteriaMet=True condition"),
        "{e}"
    );

    let e = status_errs(
        json!({"startTime": start}),
        json!({"startTime": start, "completionTime": start, "conditions": [cond("Complete"), cond("Failed")]}),
    );
    assert!(
        e.contains("cannot set Complete=True and Failed=true conditions"),
        "{e}"
    );
    assert!(
        e.contains("cannot set Failed=True condition without the FailureTarget=true condition"),
        "{e}"
    );
    assert!(
        e.contains(
            "cannot set Complete=True condition without the SuccessCriteriaMet=true condition"
        ),
        "{e}"
    );
}

#[test]
fn finished_job_requires_start_time_completion_time_and_no_active_or_terminating_pods() {
    let e = status_errs(
        json!({}),
        json!({"active": 1, "terminating": 1, "conditions": [cond("SuccessCriteriaMet"), cond("Complete")]}),
    );
    for want in [
        "status.startTime: Required value",
        "status.completionTime: Required value",
        "status.active: Invalid value: 1: active>0 is invalid for finished job",
        "status.terminating: Invalid value: 1: terminating>0 is invalid for finished job",
    ] {
        assert!(e.contains(want), "missing {want}: {e}");
    }
}

#[test]
fn completion_time_rules() {
    let e = status_errs(
        json!({}),
        json!({"startTime": "2026-01-02T00:00:00Z", "completionTime": "2026-01-01T00:00:00Z"}),
    );
    assert!(e.contains("must be equal to or after `startTime`"), "{e}");
    assert!(
        e.contains("cannot set completionTime when there is no Complete=True condition"),
        "{e}"
    );
    let t = "2026-01-02T00:00:00Z";
    let e = status_errs(
        json!({"startTime": t, "completionTime": t, "conditions": [cond("SuccessCriteriaMet"), cond("Complete")]}),
        json!({"startTime": t, "completionTime": "2026-01-03T00:00:00Z", "conditions": [cond("SuccessCriteriaMet"), cond("Complete")]}),
    );
    assert!(
        e.contains(
            "status.completionTime: Invalid value: \"2026-01-03T00:00:00Z\": field is immutable"
        ),
        "{e}"
    );
}

#[test]
fn start_time_is_immutable_for_unsuspended_jobs_once_set() {
    let e = status_errs(
        json!({"startTime": "2026-01-01T00:00:00Z"}),
        json!({"startTime": "2026-01-02T00:00:00Z"}),
    );
    assert!(
        e.contains("field is immutable for unsuspended job once set"),
        "{e}"
    );
}

#[test]
fn indexes_must_parse_stay_in_range_and_not_overlap() {
    let mut old = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3, "backoffLimitPerIndex": 1}),
        json!({}),
    );
    let errs = |old: &Value, completed: &str, failed: Option<&str>| {
        let mut new = old.clone();
        new["status"]["completedIndexes"] = json!(completed);
        if let Some(f) = failed {
            new["status"]["failedIndexes"] = json!(f);
        }
        joined(&validate_job_status_update(old, &new))
    };
    assert!(errs(&old, "0,2", None).is_empty());
    assert!(errs(&old, "3", None).contains("error parsing completedIndexes: too large index"));
    assert!(errs(&old, "2,0", None).contains("non-increasing order"));
    assert!(errs(&old, "0-1", Some("1-2"))
        .contains("failedIndexes and completedIndexes overlap at index: 1"));
    assert!(errs(&old, "", Some("x")).contains("error parsing failedIndexes"));
    old["spec"]["completionMode"] = json!("NonIndexed");
    assert!(errs(&old, "0", None)
        .contains("cannot set non-empty completedIndexes when non-indexed completion mode"));
    old["spec"]["backoffLimitPerIndex"] = Value::Null;
    assert!(errs(&old, "", Some("0"))
        .contains("cannot set non-null failedIndexes when backoffLimitPerIndex is null"));
}

#[test]
fn ready_cannot_exceed_active_and_uncounted_pods_must_be_unique() {
    let e = status_errs(
        json!({}),
        json!({"active": 1, "ready": 2, "uncountedTerminatedPods": {"succeeded": ["a", "a"], "failed": [""]}}),
    );
    assert!(
        e.contains("status.ready: Invalid value: 2: cannot set more ready pods than active"),
        "{e}"
    );
    assert!(
        e.contains("status.uncountedTerminatedPods.succeeded[1]: Duplicate value: \"a\""),
        "{e}"
    );
    assert!(
        e.contains(
            "status.uncountedTerminatedPods.failed[0]: Invalid value: \"\": must not be empty"
        ),
        "{e}"
    );
}

#[test]
fn unrelated_status_change_ignores_legacy_invalid_status_fields() {
    let old = job(
        json!({"completions": 3, "parallelism": 3}),
        json!({"ready": 5, "active": 1}),
    );
    let mut new = old.clone();
    new["status"]["failed"] = json!(1);
    assert!(
        validate_job_status_update(&old, &new).is_empty(),
        "ready>active already stored; rules fire only when the guarded field changes"
    );
}

#[test]
fn success_policy_job_cannot_complete_without_success_criteria() {
    let mut old = job(
        json!({"completionMode": "Indexed", "completions": 3, "parallelism": 3, "successPolicy": {"rules": [{"succeededCount": 1}]}}),
        json!({"startTime": "2026-01-01T00:00:00Z"}),
    );
    let mut new = old.clone();
    new["status"]["completionTime"] = json!("2026-01-02T00:00:00Z");
    new["status"]["conditions"] = json!([cond("Complete")]);
    let e = joined(&validate_job_status_update(&old, &new));
    assert!(
        e.contains(
            "cannot set Complete=True for Job with SuccessPolicy unless SuccessCriteriaMet=True"
        ),
        "{e}"
    );
    old["status"]["conditions"] = json!([cond("Complete")]);
    new["status"]["conditions"] = json!([cond("Complete"), cond("SuccessCriteriaMet")]);
    assert!(validate_job_status_update(&old, &new)
        .iter()
        .any(|e| e.message.contains("already has Complete=true")));
}

/// A frozen template compares like upstream's `Semantic.DeepEqual` on typed structs: pointer
/// fields distinguish a set zero from absent. `allowPrivilegeEscalation: false` -> unset would
/// silently re-enable privilege escalation (the default for unset is true) and `runAsUser: 0`
/// -> unset changes the identity the pods run as, so both must stay immutable.
#[test]
fn frozen_template_distinguishes_pointer_zero_values_from_absent() {
    for zero in [
        json!({"allowPrivilegeEscalation": false}),
        json!({"runAsUser": 0}),
    ] {
        let mut old = indexed();
        old["spec"]["template"]["spec"]["containers"][0]["securityContext"] = zero.clone();
        let mut unset = old.clone();
        unset["spec"]["template"]["spec"]["containers"][0]["securityContext"] = json!({});
        assert_eq!(
            fields(&validate_job_update(&old, &unset)),
            ["spec.template"],
            "{zero}: set zero -> unset field must be refused"
        );
        let mut dropped = old.clone();
        dropped["spec"]["template"]["spec"]["containers"][0]
            .as_object_mut()
            .unwrap()
            .remove("securityContext");
        assert_eq!(
            fields(&validate_job_update(&old, &dropped)),
            ["spec.template"],
            "{zero}: removing the securityContext must be refused"
        );
        assert!(
            validate_job_update(&old, &old).is_empty(),
            "an unchanged set zero must still pass"
        );
    }
}

/// Non-pointer zero values and empty collections are absent for upstream's typed comparison,
/// so a writer that omits `readOnly: false` or sends `[]` must not hit a spurious immutable
/// error (a controller hot-loop otherwise).
#[test]
fn frozen_template_treats_non_pointer_zero_values_as_absent() {
    let mut old = indexed();
    old["spec"]["template"]["spec"]["containers"][0]["volumeMounts"] =
        json!([{"name": "v", "mountPath": "/v", "readOnly": false}]);
    old["spec"]["template"]["spec"]["containers"][0]["args"] = json!([]);
    old["spec"]["template"]["spec"]["hostNetwork"] = json!(false);
    let mut new = old.clone();
    new["spec"]["template"]["spec"]["containers"][0]["volumeMounts"] =
        json!([{"name": "v", "mountPath": "/v"}]);
    new["spec"]["template"]["spec"]["containers"][0]
        .as_object_mut()
        .unwrap()
        .remove("args");
    new["spec"]["template"]["spec"]
        .as_object_mut()
        .unwrap()
        .remove("hostNetwork");
    assert!(validate_job_update(&old, &new).is_empty());
}

/// `hostProcess: false` -> `{}` flips a Windows pod from explicitly non-HostProcess to
/// unset; typed `*bool` comparison sees that change, so the frozen template must refuse it.
#[test]
fn frozen_template_distinguishes_windows_pointer_zero_values_from_absent() {
    for zero in [
        json!({"hostProcess": false}),
        json!({"runAsUserName": ""}),
        json!({"gmsaCredentialSpec": ""}),
        json!({"gmsaCredentialSpecName": ""}),
    ] {
        let mut old = indexed();
        old["spec"]["template"]["spec"]["securityContext"] = json!({"windowsOptions": zero});
        let mut new = old.clone();
        new["spec"]["template"]["spec"]["securityContext"] = json!({"windowsOptions": {}});
        assert_eq!(
            fields(&validate_job_update(&old, &new)),
            ["spec.template"],
            "{zero}: set zero -> unset Windows option must be refused"
        );
    }
}

fn cronjob(job_spec: Value) -> Value {
    let mut obj = json!({
        "apiVersion": "batch/v1", "kind": "CronJob",
        "metadata": {"name": "cj", "namespace": "default"},
        "spec": {"schedule": "*/1 * * * *", "jobTemplate": {"spec": job_spec}}
    });
    crate::handlers::defaults::apply_defaults("batch", "cronjobs", &mut obj);
    obj
}

fn cronjob_template(restart: Option<&str>) -> Value {
    let mut pod = json!({"containers": [{"name": "c", "image": "busybox"}]});
    if let Some(r) = restart {
        pod["restartPolicy"] = json!(r);
    }
    json!({"template": {"spec": pod}})
}

fn cronjob_causes(res: Result<(), StatusError>) -> Vec<(String, String)> {
    res.map_or_else(|e| causes(&e), |()| Vec::new())
}

/// The CronJob controller copies `jobTemplate.spec` into every child Job unchanged, so a
/// template that the Job rules reject (restartPolicy omitted/Always) would be accepted and
/// then fail every child Job forever. It must be refused at the CronJob itself.
#[test]
fn cronjob_template_is_validated_with_job_rules_at_the_job_template_path() {
    use crate::handlers::defaults::validate_resource_or_invalid as create;
    for restart in [None, Some("Always")] {
        let got = cronjob_causes(create(
            "batch",
            "cronjobs",
            &cronjob(cronjob_template(restart)),
        ));
        assert_eq!(
            got.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            ["spec.jobTemplate.spec.template.spec.restartPolicy"],
            "restartPolicy {restart:?}"
        );
    }
    assert!(create(
        "batch",
        "cronjobs",
        &cronjob(cronjob_template(Some("OnFailure")))
    )
    .is_ok());

    let mut spec = cronjob_template(Some("Never"));
    spec["backoffLimit"] = json!(-1);
    spec["selector"] = json!({"matchLabels": {"a": "b"}});
    spec["manualSelector"] = json!(true);
    let got = cronjob_causes(create("batch", "cronjobs", &cronjob(spec)));
    let mut paths: Vec<_> = got.iter().map(|c| c.0.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [
            "spec.jobTemplate.spec.backoffLimit",
            "spec.jobTemplate.spec.manualSelector",
            "spec.jobTemplate.spec.selector"
        ],
        "selector/manualSelector are rejected, not turned into the Job's selector rules"
    );
}

/// An update that breaks the template goes through the same validation as create.
#[test]
fn cronjob_update_that_breaks_the_template_is_rejected() {
    use crate::handlers::defaults::validate_resource_update_or_invalid as update;
    let old = cronjob(cronjob_template(Some("Never")));
    let new = cronjob(cronjob_template(Some("Always")));
    let got = cronjob_causes(update("batch", "cronjobs", Some(&old), &new));
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        got[0].0,
        "spec.jobTemplate.spec.template.spec.restartPolicy"
    );
    assert!(update("batch", "cronjobs", Some(&old), &old).is_ok());
}
