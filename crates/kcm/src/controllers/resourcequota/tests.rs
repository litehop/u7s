use super::{logic::*, types::Quota};
use crate::narrow::Pod;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const NOW: i64 = 1_796_292_000;

fn quota(spec: Value, status: Value) -> Quota {
    serde_json::from_value(json!({
        "metadata": {"name": "q", "namespace": "ns", "uid": "u",
                     "managedFields": [{"manager": "kubectl"}], "annotations": {"a": "b"}},
        "spec": spec,
        "status": status,
    }))
    .unwrap()
}

fn pod(phase: &str, deleted_at: Option<&str>, grace: i64) -> Pod {
    let mut meta = json!({"name": "p", "namespace": "ns"});
    if let Some(t) = deleted_at {
        meta["deletionTimestamp"] = json!(t);
        meta["deletionGracePeriodSeconds"] = json!(grace);
    }
    serde_json::from_value(json!({"metadata": meta, "status": {"phase": phase}})).unwrap()
}

fn measured(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect()
}

#[test]
fn cached_quota_drops_managed_fields_so_the_cache_stays_small() {
    let q = quota(json!({"hard": {"pods": "1"}}), json!({}));
    assert_eq!(q.key(), "ns/q");
    assert_eq!(q.uid(), "u");
    assert!(
        q.doc["metadata"].get("managedFields").is_none() && q.doc["metadata"].get("annotations").is_none(),
        "managedFields grow with every writer and nothing here reads them"
    );
    assert_eq!(q.doc["spec"]["hard"]["pods"], "1");
}

#[test]
fn equal_quantities_compare_by_value_not_spelling() {
    assert!(
        quantities_equal(&json!({"memory": "1024Mi", "cpu": "1"}), &json!({"memory": "1Gi", "cpu": "1000m"})),
        "status.hard is rewritten in canonical form; comparing spellings would rewrite status on every sync"
    );
    assert!(!quantities_equal(&json!({"pods": "1"}), &json!({"pods": "2"})));
    assert!(!quantities_equal(&json!({"pods": "1"}), &json!({"pods": "1", "cpu": "1"})));
    assert!(quantities_equal(&Value::Null, &json!({})));
}

#[test]
fn quota_with_limits_missing_from_status_syncs_ahead_of_the_backlog() {
    let fresh = quota(json!({"hard": {"pods": "2"}}), json!({}));
    assert!(
        needs_priority(&fresh.doc),
        "a user waiting on a new quota's status must not queue behind routine recalculations"
    );
    let no_usage = quota(json!({"hard": {"pods": "2"}}), json!({"hard": {"pods": "2"}}));
    assert!(needs_priority(&no_usage.doc));
    let settled = quota(
        json!({"hard": {"pods": "2"}}),
        json!({"hard": {"pods": "2"}, "used": {"pods": "1"}}),
    );
    assert!(!needs_priority(&settled.doc));
    let unmeasurable = quota(
        json!({"hard": {"example.com/thing": "2"}}),
        json!({"hard": {"example.com/thing": "2"}}),
    );
    assert!(
        !needs_priority(&unmeasurable.doc),
        "a limit nothing can measure would otherwise jump the queue forever"
    );
}

#[test]
fn only_quotas_limiting_pod_resources_are_replenished_by_pod_changes() {
    let pods = quota(json!({"hard": {"requests.cpu": "1"}}), json!({"hard": {"requests.cpu": "1"}}));
    let services = quota(json!({"hard": {"services": "1"}}), json!({"hard": {"services": "1"}}));
    assert!(tracks_pods(&pods.doc));
    assert!(
        !tracks_pods(&services.doc),
        "recalculating a services-only quota on every pod delete would list its namespace for nothing"
    );
}

#[test]
fn recalculation_keeps_keys_it_cannot_measure_and_drops_keys_no_longer_limited() {
    let live = json!({
        "spec": {"hard": {"pods": "5", "example.com/thing": "3"}},
        "status": {"used": {"pods": "4", "example.com/thing": "2", "services": "9"}},
    });
    let status = status_of(&live, &measured(&[("pods", "1")]));
    assert_eq!(
        status["used"],
        json!({"pods": "1", "example.com/thing": "2"}),
        "a value another writer set for a limit this controller cannot measure must survive; \
         a key spec.hard no longer names must go"
    );
    assert_eq!(status["hard"], json!({"pods": "5", "example.com/thing": "3"}));
}

#[test]
fn a_quota_without_limits_gets_a_status_with_no_null_or_empty_lists() {
    for live in [
        json!({"metadata": {"name": "q"}}),
        json!({"spec": {}, "status": {}}),
        json!({"spec": {"hard": {}}}),
    ] {
        let status = status_of(&live, &measured(&[]));
        assert_eq!(
            status,
            json!({}),
            "upstream omits empty hard/used; a null hard in the status PUT is rejected or stored as garbage: {live}"
        );
    }
}

#[test]
fn status_is_dirty_only_when_something_would_change() {
    let spec = json!({"hard": {"pods": "2"}});
    let settled = quota(spec.clone(), json!({"hard": {"pods": "2"}, "used": {"pods": "1"}}));
    assert!(
        !is_dirty(&settled.doc, &measured(&[("pods", "1")])),
        "an unchanged usage must not be written back: each write is a watch event for every consumer"
    );
    assert!(is_dirty(&settled.doc, &measured(&[("pods", "2")])));
    assert!(is_dirty(&quota(spec.clone(), json!({})).doc, &measured(&[("pods", "0")])));
    let stale_limit = quota(spec, json!({"hard": {"pods": "1"}, "used": {"pods": "1"}}));
    assert!(
        is_dirty(&stale_limit.doc, &measured(&[("pods", "1")])),
        "a changed spec.hard must reach status.hard even when usage is unchanged"
    );
}

#[test]
fn pod_finishing_or_stuck_terminating_releases_quota_but_a_running_update_does_not() {
    let running = pod("Running", None, 0);
    assert!(
        pod_released(&running, &pod("Succeeded", None, 0), NOW),
        "a completed pod no longer counts against `pods`; without a recalculation the namespace stays full"
    );
    assert!(pod_released(&running, &pod("Failed", None, 0), NOW));
    assert!(
        !pod_released(&pod("Succeeded", None, 0), &pod("Failed", None, 0), NOW),
        "a pod that already released its quota must not trigger a recalculation again"
    );
    assert!(
        !pod_released(&running, &pod("Running", None, 0), NOW),
        "every status heartbeat of a running pod would otherwise list the namespace"
    );
    let deleting = pod("Running", Some("2026-12-03T10:00:00Z"), 30);
    assert!(
        !pod_released(&running, &deleting, NOW - 100),
        "a pod inside its grace period still holds quota"
    );
    assert!(
        pod_released(&running, &deleting, NOW + 100),
        "a pod stuck terminating past its grace period stops blocking replacements"
    );
}

#[test]
fn a_quota_without_spec_or_status_keeps_them_absent_in_the_status_write_body() {
    let q: Quota = serde_json::from_value(json!({"metadata": {"name": "q", "namespace": "ns"}}))
        .unwrap();
    assert!(
        q.doc.get("spec").is_none() && q.doc.get("status").is_none(),
        "doc is the PUT body of the status write; a null spec would be sent to the apiserver"
    );
}

#[test]
fn a_status_written_by_status_of_is_not_dirty_so_resync_does_not_put_again() {
    for spec in [json!({}), json!({"hard": {"example.com/thing": "3"}})] {
        let live = json!({"metadata": {"name": "q"}, "spec": spec});
        let stored = json!({"spec": spec, "status": status_of(&live, &measured(&[]))});
        assert!(
            !is_dirty(&stored, &measured(&[])),
            "an omitted empty hard/used is what upstream stores; treating it as dirty PUTs every resync: {spec}"
        );
    }
}

#[test]
fn quota_with_no_status_syncs_once_and_real_changes_are_dirty() {
    assert!(
        is_dirty(&json!({"spec": {}}), &measured(&[])),
        "a never-synced quota must get its first status"
    );
    let stored = |hard: Value, used: Value| {
        json!({"spec": {"hard": {"pods": "2"}}, "status": {"hard": hard, "used": used}})
    };
    assert!(is_dirty(&stored(json!({"pods": "1"}), json!({"pods": "1"})), &measured(&[("pods", "1")])));
    assert!(is_dirty(&stored(json!({"pods": "2"}), json!({"pods": "0"})), &measured(&[("pods", "1")])));
}
