use super::*;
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
