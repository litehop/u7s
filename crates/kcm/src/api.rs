//! Request and response helpers shared by every controller that writes through the apiserver.

use crate::client::ApiClient;
use crate::expectations::Expectations;
use hyper::{Method, StatusCode};
use serde_json::Value;
use std::future::Future;

pub const STRATEGIC_PATCH: &str = "application/strategic-merge-patch+json";
pub const MERGE_PATCH: &str = "application/merge-patch+json";

/// Attempts of a status write for controllers that, like upstream's `statusUpdateRetries = 1`,
/// retry a conflict once.
pub const STATUS_ATTEMPTS_RETRY_ONCE: usize = 2;
/// Attempts for controllers that use client-go's `retry.RetryOnConflict(DefaultRetry)`.
pub const STATUS_ATTEMPTS_RETRY_ON_CONFLICT: usize = 5;

/// How a POST that may race a cache, a hash collision or a namespace deletion turned out.
#[derive(Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    Created,
    /// The deterministic name is taken: ours from a slow cache, or a hash collision.
    AlreadyExists,
    NamespaceTerminating,
    Failed,
}

pub fn classify_create(status: u16, body: &str) -> CreateOutcome {
    let reason = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["reason"].as_str().map(str::to_owned));
    match status {
        200..=299 => CreateOutcome::Created,
        409 if reason.as_deref() == Some("AlreadyExists") => CreateOutcome::AlreadyExists,
        _ if namespace_terminating(body) => CreateOutcome::NamespaceTerminating,
        _ => CreateOutcome::Failed,
    }
}

/// GETs the live object and PUTs it back with `set_status` applied, at most `attempts` times
/// while the PUT conflicts. A live object that is gone, or whose uid is not `uid`, needs no
/// status. The last conflict is returned as the error.
///
/// The cache holds only the fields a controller reads, so the write is built on the live
/// object; `set_status` decides whether the computed status replaces `status` wholesale (what
/// upstream does for ReplicaSets) or is merged key by key to keep fields the controller does
/// not own (DaemonSet `collisionCount`, StatefulSet `collisionCount`).
pub async fn put_status<G, GF, P, PF>(
    url: &str,
    uid: &str,
    attempts: usize,
    get: G,
    put: P,
    set_status: impl Fn(&mut Value),
) -> Result<(), String>
where
    G: Fn() -> GF,
    GF: Future<Output = Result<Option<Value>, String>>,
    P: Fn(Value) -> PF,
    PF: Future<Output = Result<(StatusCode, String), String>>,
{
    let mut last = String::new();
    for _ in 0..attempts {
        let Some(mut live) = get().await? else {
            return Ok(());
        };
        if live["metadata"]["uid"].as_str().unwrap_or("") != uid {
            return Ok(());
        }
        set_status(&mut live);
        let (st, body) = put(live).await?;
        if st.is_success() || st == StatusCode::NOT_FOUND {
            return Ok(());
        }
        last = api_error(&format!("PUT {url}"), st, &body);
        if st != StatusCode::CONFLICT {
            return Err(last);
        }
    }
    Err(last)
}

/// Copies each key of `computed` onto `live["status"]`, leaving the other status fields alone.
pub fn merge_status(live: &mut Value, computed: &Value) {
    if !live["status"].is_object() {
        live["status"] = Value::Object(Default::default());
    }
    for (k, v) in computed.as_object().into_iter().flatten() {
        live["status"][k] = v.clone();
    }
}

/// Runs `f` `count` times in batches of 1, 2, 4, ... and stops after the first batch with a
/// failure, so a systematic error (quota, admission) costs one request instead of hundreds.
/// Returns how many calls succeeded and the first error.
pub(crate) async fn slow_start_batch<F, Fut>(
    count: usize,
    initial: usize,
    f: F,
) -> (usize, Option<String>)
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<(), String>> + Send + 'static,
{
    let (mut remaining, mut successes) = (count, 0);
    let mut batch = remaining.min(initial);
    while batch > 0 {
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..batch {
            set.spawn(f());
        }
        let mut first_error = None;
        while let Some(done) = set.join_next().await {
            match done {
                Ok(Ok(())) => successes += 1,
                Ok(Err(e)) => {
                    first_error.get_or_insert(e);
                }
                Err(e) => {
                    first_error.get_or_insert(format!("create task: {e}"));
                }
            }
        }
        if first_error.is_some() {
            return (successes, first_error);
        }
        remaining -= batch;
        batch = remaining.min(2 * batch);
    }
    (successes, None)
}

/// A namespace that is being deleted rejects every create, so that is not a failure to report.
/// Like upstream's `HasStatusCause(NamespaceTerminatingCause)`, only the structured cause
/// counts, not the message text or the status code.
pub(crate) fn namespace_terminating(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v["details"]["causes"]
                .as_array()
                .map(|c| c.iter().any(|c| c["reason"] == "NamespaceTerminating"))
        })
        .unwrap_or(false)
}

/// The apiserver's own message where there is one, as upstream surfaces it in the owner's
/// `ReplicaFailure` condition.
pub(crate) fn api_error(what: &str, st: StatusCode, body: &str) -> String {
    match serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned))
    {
        Some(m) => m,
        None => format!("{what}: HTTP {st}: {body}"),
    }
}

pub(crate) fn patch_outcome(
    path: &str,
    st: StatusCode,
    body: &str,
    release: bool,
) -> Result<(), String> {
    let gone = st == StatusCode::NOT_FOUND || st == StatusCode::UNPROCESSABLE_ENTITY;
    if st.is_success() || (release && gone) {
        Ok(())
    } else {
        Err(api_error(&format!("PATCH {path}"), st, body))
    }
}

/// Creates never attempted will not show up on the watch, so nothing is waiting for them.
pub(crate) fn settle_creates(expect: &Expectations, key: &str, wanted: usize, created: usize) {
    for _ in created..wanted {
        expect.creation_observed(key);
    }
}

/// A delete that was already a 404 or failed will never be reported by the watch; returns the
/// failure, if any.
pub(crate) fn settle_delete(
    expect: &Expectations,
    key: &str,
    pod: &str,
    result: Result<bool, String>,
) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => {
            expect.deletion_observed(key, pod);
            None
        }
        Err(e) => {
            expect.deletion_observed(key, pod);
            Some(e)
        }
    }
}

pub(crate) async fn create_pod(client: &ApiClient, path: &str, body: String) -> Result<(), String> {
    let (st, resp) = client
        .request(Method::POST, path, Some(body))
        .await
        .map_err(|e| format!("POST {path}: {e:#}"))?;
    if st.is_success() || namespace_terminating(&resp) {
        Ok(())
    } else {
        Err(api_error(&format!("POST {path}"), st, &resp))
    }
}

/// Whether the pod was deleted; `false` if it was already gone.
pub(crate) async fn delete_pod(client: &ApiClient, ns: &str, name: &str) -> Result<bool, String> {
    let path = format!("/api/v1/namespaces/{ns}/pods/{name}");
    let (st, body) = client
        .request(Method::DELETE, &path, None)
        .await
        .map_err(|e| format!("DELETE {path}: {e:#}"))?;
    if st.is_success() {
        Ok(true)
    } else if st == StatusCode::NOT_FOUND {
        Ok(false)
    } else {
        Err(format!(
            "unable to delete pods: {}",
            api_error(&format!("DELETE {path}"), st, &body)
        ))
    }
}

/// Upstream's Update for controllers whose cache keeps only the fields they read: GETs the object
/// at `path`, applies `mutate` (which pins `metadata.resourceVersion` when the decision was made
/// on a cached copy) and PUTs it to `put_path`, which is `path` or its `/status`. There is no
/// retry here: a 409 is returned as an error for the caller's requeue. `None`: the object is gone;
/// `Some` is the written object, whose resourceVersion a follow-up write must pin.
pub(crate) async fn update_live(
    client: &ApiClient,
    path: &str,
    put_path: &str,
    mutate: impl FnOnce(&mut Value),
) -> Result<Option<Value>, String> {
    let Some(mut obj) = get_json(client, path).await? else {
        return Ok(None);
    };
    mutate_pinned(&mut obj, put_path, mutate)?;
    let (st, body) = client
        .request(Method::PUT, put_path, Some(obj.to_string()))
        .await
        .map_err(|e| format!("PUT {put_path}: {e:#}"))?;
    match st {
        s if s.is_success() => Ok(Some(serde_json::from_str(&body).unwrap_or(Value::Null))),
        StatusCode::NOT_FOUND => Ok(None),
        s => Err(format!("PUT {put_path}: HTTP {s}: {body}")),
    }
}

/// Applies `mutate`. A `/status` write must pin `metadata.resourceVersion` itself: the live copy's
/// version is dropped first, so a call site that loses its pin errors here instead of silently
/// overwriting newer state with the freshly read one.
fn mutate_pinned(
    obj: &mut Value,
    put_path: &str,
    mutate: impl FnOnce(&mut Value),
) -> Result<(), String> {
    let status = put_path.ends_with("/status");
    if status {
        if let Some(m) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
            m.remove("resourceVersion");
        }
    }
    mutate(obj);
    if status {
        require_rv(put_path, obj["metadata"]["resourceVersion"].as_str())?;
    }
    Ok(())
}

/// The resourceVersion a decision was made on. Without one the write could not be pinned and
/// would silently overwrite newer state, so the sync fails and requeues instead.
pub(crate) fn require_rv<'a>(what: &str, rv: Option<&'a str>) -> Result<&'a str, String> {
    rv.ok_or_else(|| format!("{what}: cached object has no resourceVersion"))
}

/// RFC 7386: objects merge key by key, null deletes, anything else replaces.
pub(crate) fn merge_patch(target: &mut Value, patch: &Value) {
    let Some(p) = patch.as_object() else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = Value::Object(Default::default());
    }
    let t = target.as_object_mut().unwrap();
    for (k, v) in p {
        if v.is_null() {
            t.remove(k);
        } else {
            merge_patch(t.entry(k.clone()).or_insert(Value::Null), v);
        }
    }
}

pub(crate) async fn get_json(client: &ApiClient, path: &str) -> Result<Option<Value>, String> {
    let (st, body) = client
        .request(Method::GET, path, None)
        .await
        .map_err(|e| format!("GET {path}: {e:#}"))?;
    if st == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !st.is_success() {
        return Err(format!("GET {path}: HTTP {st}: {body}"));
    }
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| format!("GET {path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    #[test]
    fn a_status_write_on_an_object_without_metadata_does_not_insert_a_null_metadata() {
        let mut obj = json!({"status": {}});
        let err = mutate_pinned(&mut obj, "/x/status", |_| {}).unwrap_err();
        assert!(err.contains("no resourceVersion"), "{err}");
        assert!(
            obj.get("metadata").is_none(),
            "a null metadata would reach the apiserver if the pin check ever moved"
        );
    }

    #[test]
    fn merge_patch_keeps_foreign_fields_and_null_deletes_so_an_update_equals_the_patch_it_replaces()
    {
        let mut live = json!({"metadata": {"labels": {"a": "1"}, "annotations": {"x": "y", "z": "w"}},
            "spec": {"claimRef": {"name": "c", "uid": "u"}, "capacity": {"storage": "1Gi"}}});
        merge_patch(
            &mut live,
            &json!({"metadata": {"annotations": {"x": null}, "resourceVersion": "9"},
                    "spec": {"claimRef": {"uid": ""}}}),
        );
        assert_eq!(
            live,
            json!({"metadata": {"labels": {"a": "1"}, "annotations": {"z": "w"},
                                "resourceVersion": "9"},
                   "spec": {"claimRef": {"name": "c", "uid": ""}, "capacity": {"storage": "1Gi"}}})
        );
        merge_patch(&mut live, &json!({"spec": {"claimRef": null}}));
        assert!(live["spec"].get("claimRef").is_none());
    }

    #[test]
    fn a_status_write_that_drops_its_pin_is_refused() {
        let live = json!({"metadata": {"resourceVersion": "9"}, "status": {}});
        let mut unpinned = live.clone();
        assert!(
            mutate_pinned(&mut unpinned, "/x/status", |o| o["status"]["phase"] =
                json!("Bound"))
            .is_err(),
            "the live read's own version would make the PUT unconditional"
        );
        let mut pinned = live.clone();
        mutate_pinned(&mut pinned, "/x/status", |o| {
            o["metadata"]["resourceVersion"] = json!("7")
        })
        .unwrap();
        assert_eq!(pinned["metadata"]["resourceVersion"], "7");
        let mut spec = live;
        mutate_pinned(&mut spec, "/x", |_| {}).unwrap();
        assert_eq!(
            spec["metadata"]["resourceVersion"], "9",
            "only /status writes must pin"
        );
    }

    #[test]
    fn a_write_without_a_cached_resource_version_is_refused_not_sent_unpinned() {
        assert_eq!(require_rv("claim", Some("7")), Ok("7"));
        assert!(require_rv("claim", None).is_err());
    }

    #[test]
    fn namespace_terminating_reads_the_cause_not_the_message() {
        let cause =
            r#"{"message":"forbidden","details":{"causes":[{"reason":"NamespaceTerminating"}]}}"#;
        assert!(
            namespace_terminating(cause),
            "a wording change in the message must not turn a terminating namespace into a retry loop"
        );
        let mention = r#"{"message":"NamespaceTerminating quota exceeded"}"#;
        assert!(
            !namespace_terminating(mention),
            "a body that merely mentions the word is a real failure"
        );
        assert!(!namespace_terminating("NamespaceTerminating"));
        assert!(!namespace_terminating(""));
    }

    async fn run_put_status(
        attempts: usize,
        conflicts: usize,
        merge: bool,
    ) -> (Result<(), String>, usize, Value) {
        let puts = AtomicUsize::new(0);
        let sent = std::sync::Mutex::new(Value::Null);
        let computed = json!({"replicas": 1});
        let r = put_status(
            "/x/status",
            "u1",
            attempts,
            || async {
                Ok(Some(
                    json!({"metadata": {"uid": "u1"}, "status": {"collisionCount": 4, "stale": true}}),
                ))
            },
            |live| {
                let (puts, sent) = (&puts, &sent);
                async move {
                    *sent.lock().unwrap() = live;
                    let st = if puts.fetch_add(1, SeqCst) < conflicts {
                        StatusCode::CONFLICT
                    } else {
                        StatusCode::OK
                    };
                    Ok((
                        st,
                        r#"{"message":"the object has been modified"}"#.to_owned(),
                    ))
                }
            },
            |live| {
                if merge {
                    merge_status(live, &computed);
                } else {
                    live["status"] = computed.clone();
                }
            },
        )
        .await;
        let sent = sent.into_inner().unwrap();
        (r, puts.load(SeqCst), sent)
    }

    #[tokio::test]
    async fn conflicts_are_retried_exactly_attempts_times_and_the_last_one_is_reported() {
        let (r, puts, _) = run_put_status(STATUS_ATTEMPTS_RETRY_ON_CONFLICT, 99, true).await;
        assert_eq!(puts, 5, "client-go DefaultRetry allows five attempts");
        assert_eq!(
            r.unwrap_err(),
            "the object has been modified",
            "a set that stays conflicted must surface the apiserver's reason, not a private message"
        );
        let (r, puts, _) = run_put_status(STATUS_ATTEMPTS_RETRY_ONCE, 99, true).await;
        assert_eq!((r.is_err(), puts), (true, 2));
        let (r, puts, _) = run_put_status(STATUS_ATTEMPTS_RETRY_ON_CONFLICT, 4, true).await;
        assert_eq!((r, puts), (Ok(()), 5));
    }

    #[tokio::test]
    async fn merge_keeps_status_fields_the_cache_lags_on_and_replace_drops_them() {
        let (_, _, sent) = run_put_status(2, 0, true).await;
        assert_eq!(
            sent["status"]["collisionCount"], 4,
            "merging must not reset a collision bump"
        );
        assert_eq!(sent["status"]["replicas"], 1);
        let (_, _, sent) = run_put_status(2, 0, false).await;
        assert_eq!(
            sent["status"],
            json!({"replicas": 1}),
            "a replaced status must not keep a condition the controller no longer reports"
        );
    }
}
