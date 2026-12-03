use super::*;
use crate::api::{api_error, namespace_terminating};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[tokio::test]
async fn a_systematic_create_failure_costs_one_request_not_hundreds() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (ok, err) = slow_start_batch(100, 1, move || {
        let c = c.clone();
        async move {
            c.fetch_add(1, SeqCst);
            Err::<(), _>("exceeded quota".to_owned())
        }
    })
    .await;
    assert_eq!((ok, err.as_deref()), (0, Some("exceeded quota")));
    assert_eq!(
        calls.load(SeqCst),
        1,
        "a quota rejection must stop the burst after the first batch"
    );
}

#[tokio::test]
async fn creates_ramp_up_in_doubling_batches_and_all_succeed_when_healthy() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (ok, err) = slow_start_batch(7, 1, move || {
        let c = c.clone();
        async move {
            c.fetch_add(1, SeqCst);
            Ok(())
        }
    })
    .await;
    assert_eq!((ok, err), (7, None), "batches 1+2+4 cover 7 creates");
    assert_eq!(calls.load(SeqCst), 7);
}

#[tokio::test]
async fn a_failure_midway_skips_the_remaining_batches_and_reports_the_successes() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (ok, err) = slow_start_batch(10, 1, move || {
        let n = c.fetch_add(1, SeqCst);
        async move {
            if n == 1 {
                Err("boom".to_owned())
            } else {
                Ok(())
            }
        }
    })
    .await;
    assert_eq!(err.as_deref(), Some("boom"));
    assert_eq!(
        ok, 2,
        "the caller lowers expectations for creates never made: 1 + (2-1) done"
    );
    assert_eq!(
        calls.load(SeqCst),
        3,
        "batch of 1, then batch of 2, then stop"
    );
}

#[test]
fn a_terminating_namespace_is_recognised_so_its_rejected_pods_are_not_reported_as_failures() {
    let body = r#"{"kind":"Status","details":{"causes":[{"reason":"NamespaceTerminating"}]}}"#;
    assert!(namespace_terminating(body));
    assert!(!namespace_terminating(
        r#"{"kind":"Status","details":{"causes":[{"reason":"FieldValueInvalid"}]}}"#
    ));
    assert!(!namespace_terminating("not json"));
}

#[test]
fn the_apiserver_message_reaches_the_replica_failure_condition() {
    let body = r#"{"kind":"Status","message":"pods \"x\" is forbidden: exceeded quota: q"}"#;
    assert_eq!(
        api_error("POST /pods", StatusCode::FORBIDDEN, body),
        "pods \"x\" is forbidden: exceeded quota: q"
    );
    assert!(api_error("POST /pods", StatusCode::BAD_GATEWAY, "oops").contains("502"));
}

#[test]
fn each_kind_is_read_and_written_through_its_own_api_group() {
    assert_eq!(
        ReplicationController::KIND.path("ns", "rc"),
        "/api/v1/namespaces/ns/replicationcontrollers/rc"
    );
    assert_eq!(ReplicaSet::KIND.collection(), "/apis/apps/v1/replicasets");
}

#[test]
fn a_failed_adoption_is_an_error_so_the_pod_is_not_counted_as_owned() {
    for st in [StatusCode::NOT_FOUND, StatusCode::UNPROCESSABLE_ENTITY] {
        assert!(
            patch_outcome("/p", st, "", false).is_err(),
            "{st}: an adopt that did not land counted as owned makes the set under-create"
        );
        assert!(
            patch_outcome("/p", st, "", true).is_ok(),
            "{st}: releasing a pod that is gone is already the desired state"
        );
    }
    assert!(patch_outcome("/p", StatusCode::OK, "", false).is_ok());
    assert!(patch_outcome("/p", StatusCode::INTERNAL_SERVER_ERROR, "", true).is_err());
}

#[test]
fn creates_never_attempted_after_a_failed_batch_do_not_wedge_the_set_for_five_minutes() {
    let e = Expectations::default();
    e.expect_creations("ns/rs", 5);
    settle_creates(&e, "ns/rs", 5, 2);
    assert!(
        !e.satisfied("ns/rs"),
        "the two created pods are still awaited"
    );
    e.creation_observed("ns/rs");
    e.creation_observed("ns/rs");
    assert!(
        e.satisfied("ns/rs"),
        "the three unattempted creates were not lowered; the watch never reports them"
    );
}

#[test]
fn a_failed_delete_is_not_awaited_so_the_set_is_not_wedged_for_five_minutes() {
    let e = Expectations::default();
    e.expect_deletions("ns/rs", ["ns/a".to_owned()]);
    let err = settle_delete(&e, "ns/rs", "ns/a", Err("boom".into()));
    assert_eq!(err.as_deref(), Some("boom"));
    assert!(
        e.satisfied("ns/rs"),
        "a delete that failed never reaches the watch"
    );
}

#[test]
fn a_delete_answered_404_is_not_awaited_so_the_set_is_not_wedged_for_five_minutes() {
    let e = Expectations::default();
    e.expect_deletions("ns/rs", ["ns/a".to_owned()]);
    assert_eq!(settle_delete(&e, "ns/rs", "ns/a", Ok(false)), None);
    assert!(
        e.satisfied("ns/rs"),
        "an already-gone pod emits no new delete event"
    );
}

#[test]
fn a_successful_delete_stays_expected_until_the_watch_reports_it() {
    let e = Expectations::default();
    e.expect_deletions("ns/rs", ["ns/a".to_owned()]);
    assert_eq!(settle_delete(&e, "ns/rs", "ns/a", Ok(true)), None);
    assert!(
        !e.satisfied("ns/rs"),
        "lowering early would let a stale cache over-delete"
    );
}

#[tokio::test]
async fn a_conflicting_status_write_is_retried_once_so_a_stale_read_does_not_stall_the_status() {
    let puts = AtomicUsize::new(0);
    let gets = AtomicUsize::new(0);
    let owner = rs().0;
    let run = |conflicts: usize| {
        let owner = &owner;
        puts.store(0, SeqCst);
        gets.store(0, SeqCst);
        let (puts, gets) = (&puts, &gets);
        async move {
            put_status(
                "/s",
                owner,
                &types::Status::default(),
                || async {
                    gets.fetch_add(1, SeqCst);
                    Ok(Some(serde_json::json!({"metadata": {"uid": "u1"}})))
                },
                |_| async move {
                    let n = puts.fetch_add(1, SeqCst);
                    let st = if n < conflicts {
                        StatusCode::CONFLICT
                    } else {
                        StatusCode::OK
                    };
                    Ok((st, String::new()))
                },
            )
            .await
        }
    };
    assert_eq!(run(1).await, Ok(()), "one 409 must be absorbed in place");
    assert_eq!(
        (gets.load(SeqCst), puts.load(SeqCst)),
        (2, 2),
        "re-GET then re-PUT"
    );
    assert!(run(2).await.is_err(), "a second 409 is left to the requeue");
    assert_eq!(puts.load(SeqCst), 2, "only one retry");
}

fn rs() -> ReplicaSet {
    serde_json::from_value(serde_json::json!({
        "metadata": {"name": "rs", "namespace": "ns", "uid": "u1"},
        "spec": {"replicas": 2, "selector": {"matchLabels": {"a": "b"}}}
    }))
    .unwrap()
}

fn owned_pod(name: &str, deleting: bool) -> Pod {
    let mut meta = serde_json::json!({
        "name": name, "namespace": "ns", "uid": format!("uid-{name}"),
        "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "rs",
                             "uid": "u1", "controller": true}]
    });
    if deleting {
        meta["deletionTimestamp"] = "2026-01-01T00:00:00Z".into();
    }
    serde_json::from_value(serde_json::json!({"metadata": meta})).unwrap()
}

#[tokio::test]
async fn a_graceful_delete_then_removal_lowers_the_deletion_expectation_once() {
    let c = Arc::new(Controller::<ReplicaSet, ()> {
        client: (),
        owners: Arc::new(Informer::detached()),
        pods: Arc::new(Informer::detached()),
        queue: workqueue::queue(),
        expect: Expectations::default(),
    });
    c.subscribe();
    c.owners.apply(rs());
    c.pods.apply(owned_pod("a", false));
    c.pods.apply(owned_pod("b", false));
    c.expect
        .expect_deletions("ns/rs", ["ns/a".to_owned(), "ns/b".to_owned()]);

    c.pods.apply(owned_pod("a", true));
    c.pods.remove(owned_pod("a", true));
    assert!(
        !c.expect.satisfied("ns/rs"),
        "counting pod a at both the timestamp update and the removal hides that b is alive"
    );
    c.pods.remove(owned_pod("b", true));
    assert!(c.expect.satisfied("ns/rs"));
}
