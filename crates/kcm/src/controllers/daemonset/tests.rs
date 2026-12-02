use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Mutex,
};

fn ds() -> DaemonSet {
    serde_json::from_value(json!({
        "metadata": {"name": "ds", "namespace": "ns", "uid": "u1", "generation": 3},
        "spec": {"selector": {"matchLabels": {"a": "b"}},
            "template": {"metadata": {"labels": {"a": "b"}}, "spec": {"containers": []}}},
    }))
    .unwrap()
}

fn counts() -> types::Status {
    types::Status {
        desired_number_scheduled: 2,
        number_ready: 1,
        observed_generation: 3,
        ..types::Status::default()
    }
}

#[tokio::test]
async fn a_conflicting_status_write_is_retried_once_so_a_stale_read_does_not_stall_the_status() {
    let (puts, gets) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let ds = ds();
    let run = |conflicts: usize| {
        puts.store(0, SeqCst);
        gets.store(0, SeqCst);
        let (puts, gets, ds) = (&puts, &gets, &ds);
        async move {
            put_status(
                ds,
                &counts(),
                || async {
                    gets.fetch_add(1, SeqCst);
                    Ok(Some(json!({"metadata": {"uid": "u1"}})))
                },
                |_| async move {
                    let st = if puts.fetch_add(1, SeqCst) < conflicts {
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
    assert_eq!(run(1).await, Ok(()));
    assert_eq!(
        (gets.load(SeqCst), puts.load(SeqCst)),
        (2, 2),
        "a 409 means the cached resourceVersion was stale: re-GET, then re-PUT"
    );
    assert!(run(2).await.is_err(), "a second 409 is left to the requeue");
    assert_eq!(puts.load(SeqCst), 2, "only one retry");
}

#[tokio::test]
async fn status_goes_onto_the_live_object_and_keeps_its_collision_count() {
    let sent = Mutex::new(None);
    let sent_ref = &sent;
    let ds = ds();
    put_status(
        &ds,
        &counts(),
        || async {
            Ok(Some(json!({
                "metadata": {"uid": "u1"},
                "status": {"collisionCount": 4, "numberReady": 9}})))
        },
        |live| async move {
            *sent_ref.lock().unwrap() = Some(live);
            Ok((StatusCode::OK, String::new()))
        },
    )
    .await
    .unwrap();
    let live = sent.lock().unwrap().take().unwrap();
    assert_eq!(
        live["status"]["collisionCount"], 4,
        "the cache may lag a collision bump; overwriting it would re-use a colliding revision name"
    );
    assert_eq!(live["status"]["numberReady"], 1);
    assert_eq!(live["status"]["observedGeneration"], 3);
}

#[tokio::test]
async fn a_replaced_or_deleted_daemon_set_gets_no_status() {
    let puts = AtomicUsize::new(0);
    let puts_ref = &puts;
    let ds = ds();
    let put = |_| async move {
        puts_ref.fetch_add(1, SeqCst);
        Ok((StatusCode::OK, String::new()))
    };
    put_status(&ds, &counts(), || async { Ok(None) }, put)
        .await
        .unwrap();
    put_status(
        &ds,
        &counts(),
        || async { Ok(Some(json!({"metadata": {"uid": "someone-else"}}))) },
        put,
    )
    .await
    .unwrap();
    assert_eq!(
        puts.load(SeqCst),
        0,
        "writing a recreated DaemonSet's status from the old one's counts would misreport it"
    );
}

#[tokio::test]
async fn a_status_write_failure_is_reported() {
    let ds = ds();
    let err = put_status(
        &ds,
        &counts(),
        || async { Ok(Some(json!({"metadata": {"uid": "u1"}}))) },
        |_| async { Ok((StatusCode::FORBIDDEN, r#"{"message":"nope"}"#.to_owned())) },
    )
    .await
    .unwrap_err();
    assert_eq!(err, "nope");
}

#[test]
fn a_failed_adoption_is_an_error_so_the_pod_is_never_counted_as_owned() {
    assert!(patch_outcome("/p", StatusCode::CONFLICT, "{}", false).is_err());
    assert!(
        patch_outcome("/p", StatusCode::NOT_FOUND, "{}", false).is_err(),
        "a pod that vanished mid-adoption must not be counted"
    );
    assert!(
        patch_outcome("/p", StatusCode::NOT_FOUND, "{}", true).is_ok(),
        "a release of a pod that is gone is already done"
    );
}
