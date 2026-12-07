use super::{
    content::{Backend, Content},
    logic::*,
};
use hyper::{Method, StatusCode};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Mutex};

const NS: &str = "ns";
const NOW: i64 = 1_796_292_000;

/// How a collection answers DELETE on the collection.
#[derive(Clone, Copy, PartialEq)]
enum Collection {
    Works,
    NotAllowed,
    Forbidden,
}

struct Coll {
    items: Vec<Value>,
    delete_collection: Collection,
}

/// An apiserver reduced to what the drain touches. An object survives its DELETE when it has
/// finalizers or `lingers` (a pod in its grace period), as on a real server.
#[derive(Default)]
struct Fake {
    /// `(group, version, resources)` in the order the server lists the versions.
    served: Mutex<Vec<(String, String, Vec<Value>)>>,
    discovery_status: Mutex<Option<u16>>,
    /// `group/version`s served `freshness: Stale`, as an unavailable aggregated backend is.
    stale: Mutex<Vec<String>>,
    colls: Mutex<BTreeMap<String, Coll>>,
    log: Mutex<Vec<String>>,
}

fn obj(name: &str, finalizers: &[&str], lingers: bool) -> Value {
    json!({"metadata": {"name": name, "finalizers": finalizers}, "lingers": lingers})
}

fn pod(name: &str, phase: &str, grace: i64, lingers: bool) -> Value {
    let mut p = obj(name, &[], lingers);
    p["status"] = json!({"phase": phase});
    p["spec"] = json!({"terminationGracePeriodSeconds": grace});
    p
}

fn entries(resources: &[(&str, &[&str])], scope: &str) -> Vec<Value> {
    resources
        .iter()
        .map(|(n, verbs)| {
            json!({"resource": n, "responseKind": {"kind": n}, "scope": scope, "verbs": verbs,
                "subresources": [{"subresource": "status", "responseKind": {"kind": n}, "verbs": ["delete"]}]})
        })
        .collect()
}

fn aggregated(served: &[(String, String, Vec<Value>)], stale: &[String], core: bool) -> Value {
    let mut groups: Vec<(&str, Vec<Value>)> = Vec::new();
    for (g, v, rs) in served.iter().filter(|(g, ..)| g.is_empty() == core) {
        let gv = if g.is_empty() { v.clone() } else { format!("{g}/{v}") };
        let freshness = if stale.contains(&gv) { "Stale" } else { "Current" };
        let version = json!({"version": v, "resources": rs, "freshness": freshness});
        match groups.iter_mut().find(|(name, _)| name == g) {
            Some((_, versions)) => versions.push(version),
            None => groups.push((g, vec![version])),
        }
    }
    json!({"kind": "APIGroupDiscoveryList", "items": groups.iter().map(|(g, vs)|
        json!({"metadata": {"name": g}, "versions": vs})).collect::<Vec<_>>()})
}

const ALL: &[&str] = &["list", "delete", "deletecollection"];

impl Fake {
    fn serve(&self, gv: &str, resources: &[(&str, &[&str])]) {
        self.serve_entries(gv, entries(resources, "Namespaced"));
    }

    fn serve_stale(&self, gv: &str) {
        self.serve_entries(gv, Vec::new());
        self.stale.lock().unwrap().push(gv.to_owned());
    }

    fn serve_cluster(&self, gv: &str, resources: &[(&str, &[&str])]) {
        self.serve_entries(gv, entries(resources, "Cluster"));
    }

    fn serve_entries(&self, gv: &str, rs: Vec<Value>) {
        let (g, v) = gv.split_once('/').unwrap_or(("", gv));
        self.served
            .lock()
            .unwrap()
            .push((g.to_owned(), v.to_owned(), rs));
    }

    fn collection(&self, gv: &str, resource: &str, items: Vec<Value>, dc: Collection) {
        let base = match gv.contains('/') {
            true => format!("/apis/{gv}"),
            false => format!("/api/{gv}"),
        };
        self.colls.lock().unwrap().insert(
            format!("{base}/namespaces/{NS}/{resource}"),
            Coll {
                items,
                delete_collection: dc,
            },
        );
    }

    fn requests(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn left(&self, path: &str) -> usize {
        self.colls.lock().unwrap()[path].items.len()
    }
}

fn survives(item: &Value) -> bool {
    item["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|f| !f.is_empty())
        || item["lingers"] == true
}

impl Backend for &Fake {
    async fn call(
        &self,
        method: Method,
        path: &str,
        _body: Option<String>,
        _accept: &str,
    ) -> Result<(StatusCode, String), String> {
        self.log.lock().unwrap().push(format!("{method} {path}"));
        let bare = path.split('?').next().unwrap();
        let ok = |v: Value| Ok((StatusCode::OK, v.to_string()));
        let status = |c: u16| Ok((StatusCode::from_u16(c).unwrap(), json!({"message": format!("http {c}")}).to_string()));
        let mut colls = self.colls.lock().unwrap();
        if method == Method::GET {
            if let Some(c) = colls.get(bare) {
                return ok(json!({"items": c.items}));
            }
            if let Some(code) = *self.discovery_status.lock().unwrap() {
                return status(code);
            }
            let served = self.served.lock().unwrap();
            let stale = self.stale.lock().unwrap();
            return match bare {
                "/api" => ok(aggregated(&served, &stale, true)),
                "/apis" => ok(aggregated(&served, &stale, false)),
                _ => status(404),
            };
        }
        if let Some(c) = colls.get_mut(bare) {
            return match c.delete_collection {
                Collection::Works => {
                    c.items.retain(survives);
                    ok(json!({}))
                }
                Collection::NotAllowed => status(405),
                Collection::Forbidden => status(403),
            };
        }
        let (coll, name) = bare.rsplit_once('/').unwrap();
        let Some(c) = colls.get_mut(coll) else {
            return status(404);
        };
        c.items
            .retain(|i| i["metadata"]["name"] != name || survives(i));
        ok(json!({}))
    }
}

async fn drain(f: &Fake, deleted_ago: i64) -> super::content::Drained {
    Content(f).drain(NS, NOW - deleted_ago, NOW).await
}

fn failing<'a>(d: &'a super::content::Drained, type_: &str) -> Option<&'a Cond> {
    d.conditions.iter().find(|c| c.type_ == type_)
}

fn core(resources: &[(&str, &[&str])]) -> Fake {
    let f = Fake::default();
    f.serve("v1", resources);
    f
}

fn deletes(f: &Fake) -> Vec<String> {
    f.requests()
        .into_iter()
        .filter(|r| r.starts_with("DELETE"))
        .collect()
}

#[tokio::test]
async fn namespace_is_drained_clean_when_every_resource_deletes() {
    let f = core(&[("pods", ALL), ("configmaps", ALL)]);
    f.collection("v1", "pods", vec![pod("p", "Running", 0, false)], Collection::Works);
    f.collection("v1", "configmaps", vec![obj("c", &[], false)], Collection::Works);
    let d = drain(&f, 60).await;
    assert!(
        d.errors.is_empty() && d.estimate == 0 && d.conditions.is_empty(),
        "a drained namespace must report no failure, or it is never released: {d:?}"
    );
    assert_eq!(f.left(&format!("/api/v1/namespaces/{NS}/configmaps")), 0);
}

#[tokio::test]
async fn unreadable_discovery_is_reported_and_blocks_release() {
    let f = core(&[("configmaps", ALL)]);
    f.collection("v1", "configmaps", vec![obj("c", &[], false)], Collection::Works);
    *f.discovery_status.lock().unwrap() = Some(503);
    let d = drain(&f, 60).await;
    let c = failing(&d, DISCOVERY_FAILURE).expect("discovery failure condition");
    assert_eq!(c.reason, "DiscoveryFailed");
    assert_eq!(c.message, "GET /api: HTTP 503 Service Unavailable");
    assert!(
        matches!(next(&d.errors, d.estimate), Next::Retry(_)),
        "content of kinds that could not be discovered may remain, so the namespace must not be released"
    );
    assert!(deletes(&f).is_empty());
}

#[tokio::test]
async fn resource_that_refuses_collection_delete_is_emptied_one_object_at_a_time() {
    let f = core(&[("things", ALL)]);
    f.collection(
        "v1",
        "things",
        vec![obj("a", &[], false), obj("b", &[], false)],
        Collection::NotAllowed,
    );
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "{d:?}");
    assert_eq!(
        f.left(&format!("/api/v1/namespaces/{NS}/things")),
        0,
        "a 405 on deletecollection must fall back to deleting items, or the namespace hangs forever"
    );
    let log = f.requests();
    assert!(log.contains(&format!("DELETE /api/v1/namespaces/{NS}/things/a")));
    assert!(log.contains(&format!("DELETE /api/v1/namespaces/{NS}/things/b")));
}

#[tokio::test]
async fn resource_without_the_deletecollection_verb_skips_straight_to_per_object_delete() {
    let f = core(&[("things", &["list", "delete"])]);
    f.collection("v1", "things", vec![obj("a", &[], false)], Collection::Forbidden);
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "{d:?}");
    assert!(
        !f.requests()
            .contains(&format!("DELETE /api/v1/namespaces/{NS}/things")),
        "discovery says there is no collection delete, so none must be attempted"
    );
    assert_eq!(f.left(&format!("/api/v1/namespaces/{NS}/things")), 0);
}

#[tokio::test]
async fn pods_go_first_and_the_rest_waits_until_none_remain() {
    let f = core(&[("pods", ALL), ("configmaps", ALL)]);
    f.collection("v1", "pods", vec![pod("p", "Running", 30, true)], Collection::Works);
    f.collection("v1", "configmaps", vec![obj("c", &[], false)], Collection::Works);
    let d = drain(&f, 1).await;
    assert_eq!(
        f.left(&format!("/api/v1/namespaces/{NS}/configmaps")),
        1,
        "configmaps (a pod may mount them) must survive while a pod is still terminating"
    );
    assert!(
        !f.requests().iter().any(|r| r.contains("configmaps")),
        "no request may touch other content while pods remain"
    );
    assert_eq!(d.estimate, 30, "the pod's grace period bounds the wait");
    assert!(
        failing(&d, CONTENT_REMAINING).is_none(),
        "upstream reports no remaining-content condition while it waits on pods, so none may be set"
    );
}

#[tokio::test]
async fn graceful_estimate_ignores_finished_pods_and_expires_with_the_namespace_age() {
    let pods = || {
        vec![
            (Some("Running".to_owned()), Some(30)),
            (Some("Succeeded".to_owned()), Some(600)),
            (Some("Failed".to_owned()), Some(600)),
            (None, None),
        ]
    };
    assert_eq!(
        graceful_estimate(pods(), NOW - 5, NOW),
        30,
        "finished pods do not terminate, so their grace period must not delay the namespace"
    );
    assert_eq!(
        graceful_estimate(pods(), NOW - 30, NOW),
        0,
        "once the namespace is older than the grace period a remaining pod is a failure, not a wait"
    );
    assert_eq!(graceful_estimate([], NOW - 1, NOW), 0);
}

#[tokio::test]
async fn object_held_by_a_finalizer_waits_and_names_the_finalizer() {
    let f = core(&[("pods", ALL), ("things", ALL)]);
    f.collection("v1", "pods", vec![], Collection::Works);
    f.collection(
        "v1",
        "things",
        vec![obj("held", &["example.com/hold"], false), obj("gone", &[], false)],
        Collection::Works,
    );
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "a finalizer is a normal wait, not an error: {d:?}");
    assert_eq!(
        d.estimate, FINALIZER_ESTIMATE_SECS,
        "without an estimate the controller would not come back to see the finalizer removed"
    );
    assert_eq!(
        failing(&d, FINALIZERS_REMAINING).unwrap().message,
        "Some content in the namespace has finalizers remaining: example.com/hold in 1 resource instances"
    );
    assert_eq!(
        failing(&d, CONTENT_REMAINING).unwrap().message,
        "Some resources are remaining: things. has 1 resource instances"
    );
    assert_eq!(
        next(&d.errors, d.estimate),
        Next::Wait(15),
        "a namespace holding an object with a custom finalizer must not be released"
    );
}

#[tokio::test]
async fn leftover_without_finalizer_or_grace_is_an_error_not_a_wait() {
    let f = core(&[("things", ALL)]);
    f.collection("v1", "things", vec![obj("stuck", &[], true)], Collection::Works);
    let d = drain(&f, 60).await;
    assert_eq!(d.estimate, 0);
    assert_eq!(d.errors.len(), 1, "{d:?}");
    assert!(d.errors[0].contains("unexpected items still remain in namespace: ns"));
    let c = failing(&d, CONTENT_FAILURE).expect("content failure condition");
    assert_eq!(c.reason, "ContentDeletionFailed");
    assert!(c.message.starts_with("Failed to delete all resource types, 1 remaining: "));
    assert!(matches!(next(&d.errors, d.estimate), Next::Retry(_)));
}

#[tokio::test]
async fn forbidden_delete_is_reported_and_other_resources_are_still_drained() {
    let f = core(&[("a", ALL), ("b", ALL)]);
    f.collection("v1", "a", vec![obj("x", &[], false)], Collection::Forbidden);
    f.collection("v1", "b", vec![obj("y", &[], false)], Collection::Works);
    let d = drain(&f, 60).await;
    assert_eq!(f.left(&format!("/api/v1/namespaces/{NS}/b")), 0);
    assert_eq!(d.errors, ["http 403"]);
    let c = failing(&d, CONTENT_FAILURE).unwrap();
    assert_eq!(c.message, "Failed to delete all resource types, 1 remaining: http 403");
}

#[test]
fn conditions_start_all_false_and_flip_with_a_transition_time_only_on_status_change() {
    let mut conds = Value::Null;
    assert!(update_conditions(&mut conds, &[], "t0"));
    let list = conds.as_array().unwrap();
    assert_eq!(list.len(), 5, "all five types are always present once the controller has looked");
    assert!(list.iter().all(|c| c["status"] == "False" && c["lastTransitionTime"] == "t0"));
    let remaining = |msg: &str| Cond {
        type_: CONTENT_REMAINING,
        status: "True",
        reason: "SomeResourcesRemain",
        message: msg.into(),
    };
    assert!(!update_conditions(&mut conds, &[], "t1"), "an unchanged namespace must cost no write");
    assert!(update_conditions(&mut conds, &[remaining("a")], "t1"));
    let find = |v: &Value| v.as_array().unwrap().iter().find(|c| c["type"] == CONTENT_REMAINING).unwrap().clone();
    assert_eq!(find(&conds)["lastTransitionTime"], "t1");
    assert!(update_conditions(&mut conds, &[remaining("b")], "t2"));
    assert_eq!(
        find(&conds)["lastTransitionTime"], "t1",
        "a new message under the same status is not a transition"
    );
    assert!(update_conditions(&mut conds, &[], "t3"));
    let c = find(&conds);
    assert_eq!(
        (c["status"].as_str(), c["reason"].as_str(), c["message"].as_str()),
        (Some("False"), Some("ContentRemoved"), Some("All content successfully removed"))
    );
}

#[test]
fn release_needs_no_error_and_no_wait() {
    assert_eq!(next(&[], 0), Next::Release);
    assert_eq!(next(&[], 8), Next::Wait(8));
    assert!(
        matches!(next(&["x".into()], 0), Next::Retry(_)),
        "an error with nothing left to wait for must still block release: content of that kind may remain"
    );
}

#[test]
fn only_the_kubernetes_finalizer_is_removed() {
    assert_eq!(
        without_finalizer(&json!(["kubernetes", "example.com/hold", "a.io/x"]), "kubernetes"),
        ["a.io/x", "example.com/hold"],
        "another finalizer on the namespace belongs to someone else and must keep it alive"
    );
    assert!(without_finalizer(&json!(["kubernetes"]), "kubernetes").is_empty());
    assert!(without_finalizer(&Value::Null, "kubernetes").is_empty());
}

#[tokio::test]
async fn resource_served_only_at_a_non_preferred_version_is_still_deleted() {
    let f = core(&[("configmaps", ALL)]);
    f.serve("x.io/v1", &[("widgets", ALL)]);
    f.serve("x.io/v1alpha1", &[("widgets", ALL), ("gadgets", ALL)]);
    f.collection("v1", "configmaps", vec![], Collection::Works);
    f.collection("x.io/v1", "widgets", vec![obj("w", &[], false)], Collection::Works);
    f.collection("x.io/v1alpha1", "widgets", vec![obj("w", &[], false)], Collection::Works);
    f.collection("x.io/v1alpha1", "gadgets", vec![obj("g", &[], false)], Collection::Works);
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "{d:?}");
    assert_eq!(
        f.left(&format!("/apis/x.io/v1alpha1/namespaces/{NS}/gadgets")),
        0,
        "a kind served only at a non-preferred version must be deleted, or the namespace is released with it orphaned"
    );
    assert_eq!(f.left(&format!("/apis/x.io/v1/namespaces/{NS}/widgets")), 0);
    assert_eq!(
        f.left(&format!("/apis/x.io/v1alpha1/namespaces/{NS}/widgets")),
        1,
        "a resource served at the preferred version is deleted there only, as upstream does"
    );
}

#[tokio::test]
async fn resource_the_preferred_version_cannot_delete_is_not_rescued_by_an_older_version() {
    let f = core(&[("configmaps", ALL)]);
    f.serve("x.io/v1", &[("widgets", &["list"])]);
    f.serve("x.io/v1alpha1", &[("widgets", ALL)]);
    f.collection("v1", "configmaps", vec![], Collection::Works);
    f.collection("x.io/v1alpha1", "widgets", vec![obj("w", &[], false)], Collection::Works);
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "{d:?}");
    assert_eq!(
        deletes(&f),
        [format!("DELETE /api/v1/namespaces/{NS}/configmaps")],
        "upstream picks the version first and filters verbs after, so a resource its preferred version cannot delete is skipped even if an older version can"
    );
}

#[tokio::test]
async fn first_listed_version_is_the_preferred_one_whatever_its_name() {
    let f = Fake::default();
    f.serve("x.io/v1beta1", &[("widgets", ALL)]);
    f.serve("x.io/v1", &[("widgets", ALL)]);
    f.collection("x.io/v1beta1", "widgets", vec![obj("w", &[], false)], Collection::Works);
    f.collection("x.io/v1", "widgets", vec![obj("w", &[], false)], Collection::Works);
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "{d:?}");
    assert_eq!(
        deletes(&f),
        [format!("DELETE /apis/x.io/v1beta1/namespaces/{NS}/widgets")],
        "aggregated discovery lists versions in priority order, so a version name that sorts lower must not be demoted"
    );
}

#[tokio::test]
async fn cluster_scoped_and_undeletable_entries_are_not_namespace_content() {
    let f = core(&[("configmaps", ALL), ("bindings", &["create"])]);
    f.serve_cluster("v1", &[("nodes", ALL)]);
    f.collection("v1", "configmaps", vec![], Collection::Works);
    let d = drain(&f, 60).await;
    assert!(d.errors.is_empty(), "{d:?}");
    assert_eq!(
        deletes(&f),
        [format!("DELETE /api/v1/namespaces/{NS}/configmaps")],
        "nodes are cluster-scoped and bindings cannot be deleted"
    );
}

#[tokio::test]
async fn stale_group_blocks_release_and_is_reported_while_other_groups_are_still_drained() {
    let f = core(&[("configmaps", ALL)]);
    f.serve("example.com/v1", &[("widgets", ALL)]);
    f.serve_stale("broken.example.com/v1alpha1");
    f.collection("v1", "configmaps", vec![obj("c", &[], false)], Collection::Works);
    f.collection("example.com/v1", "widgets", vec![obj("w", &[], false)], Collection::Works);
    let d = drain(&f, 60).await;
    assert_eq!(
        f.left(&format!("/api/v1/namespaces/{NS}/configmaps")),
        0,
        "groups that could be read are still emptied"
    );
    assert_eq!(f.left(&format!("/apis/example.com/v1/namespaces/{NS}/widgets")), 0);
    let c = failing(&d, DISCOVERY_FAILURE).expect("an unavailable group is a discovery failure");
    assert_eq!(c.reason, "DiscoveryFailed");
    assert_eq!(
        c.message,
        "Discovery failed for some groups, 1 failing: unable to retrieve the complete list of \
         server APIs: broken.example.com/v1alpha1: stale GroupVersion discovery: \
         broken.example.com/v1alpha1"
    );
    assert!(
        matches!(next(&d.errors, d.estimate), Next::Retry(_)),
        "an unavailable group may still hold content, so releasing the namespace would orphan it"
    );
}

#[tokio::test]
async fn resync_requeues_an_unchanged_terminating_namespace_and_skips_live_ones() {
    use crate::{informer::Informer, narrow::NarrowNs, workqueue};
    use std::{sync::Arc, time::Duration};

    let ns = |name: &str, deleting: bool| -> NarrowNs {
        let mut m = json!({"name": name});
        if deleting {
            m["deletionTimestamp"] = json!("2026-01-01T00:00:00Z");
        }
        serde_json::from_value(json!({"metadata": m})).unwrap()
    };
    let namespaces = Informer::<NarrowNs>::detached();
    namespaces.apply(ns("dying", true));
    namespaces.apply(ns("live", false));
    let queue = workqueue::queue();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let seen = synced.clone();
    let retry = workqueue::Retry {
        base: Duration::from_millis(5),
        max: Duration::from_secs(1),
        qps: 100.0,
        burst: 100.0,
    };
    let _ = tokio::time::timeout(Duration::from_millis(300), async {
        tokio::select! {
            r = super::resync_terminating(&namespaces, &queue, Duration::from_millis(50)) => r,
            r = workqueue::serve("test", queue.clone(), 1, retry, move |k| {
                let seen = seen.clone();
                async move { seen.lock().unwrap().push(k); Ok(()) }
            }) => r,
        }
    })
    .await;
    let synced = synced.lock().unwrap();
    assert!(
        synced.len() >= 2 && synced.iter().all(|k| k == "dying"),
        "an unchanged Terminating namespace must be re-queued every period and a live one never: {synced:?}"
    );
}
