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
        "metadata": {"name": "j", "namespace": "default", "uid": "uid-1"},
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
