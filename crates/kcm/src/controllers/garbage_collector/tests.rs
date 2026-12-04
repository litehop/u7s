use super::{
    discovery::{self, Resource},
    graph::{AbsentKey, Effects, GcObject, Graph, MAX_OWNER_REFS},
    logic::{self, Action, Classes, LiveMeta},
    AbsentCache, ABSENT_CACHE,
};
use serde_json::{json, Value};
use std::sync::Arc;

fn res(group: &str, resource: &str, kind: &str, namespaced: bool) -> Arc<Resource> {
    let (base, api_version) = match group {
        "" => ("/api/v1".to_owned(), "v1".to_owned()),
        g => (format!("/apis/{g}/v1"), format!("{g}/v1")),
    };
    Arc::new(Resource {
        base,
        resource: resource.into(),
        api_version,
        kind: kind.into(),
        namespaced,
        verbs: vec![],
    })
}

fn rs() -> Arc<Resource> {
    res("apps", "replicasets", "ReplicaSet", true)
}
fn pods() -> Arc<Resource> {
    res("", "pods", "Pod", true)
}
fn nodes() -> Arc<Resource> {
    res("", "nodes", "Node", false)
}

/// `(apiVersion, kind, name, uid, blockOwnerDeletion)`
type Ref = (&'static str, &'static str, &'static str, &'static str, bool);
const RS_REF: Ref = ("apps/v1", "ReplicaSet", "web", "uid-rs", true);

fn object(uid: &str, ns: &str, name: &str, owners: &[Ref], finalizers: &[&str], deleting: bool) -> Arc<GcObject> {
    let mut m = json!({"name": name, "uid": uid, "finalizers": finalizers,
        "ownerReferences": owners.iter().map(|(a, k, n, u, b)|
            json!({"apiVersion": a, "kind": k, "name": n, "uid": u, "blockOwnerDeletion": b}))
            .collect::<Vec<_>>()});
    if !ns.is_empty() {
        m["namespace"] = ns.into();
    }
    if deleting {
        m["deletionTimestamp"] = "2026-12-04T00:00:00Z".into();
    }
    Arc::new(serde_json::from_value(json!({"metadata": m})).unwrap())
}

fn plain(uid: &str, ns: &str, name: &str, owners: &[Ref]) -> Arc<GcObject> {
    object(uid, ns, name, owners, &[], false)
}

fn put(g: &mut Graph, k: &Arc<Resource>, o: Arc<GcObject>) -> Effects {
    g.upsert(k, None, o)
}

fn uids(v: &[Arc<str>]) -> Vec<&str> {
    let mut v: Vec<&str> = v.iter().map(|u| &**u).collect();
    v.sort_unstable();
    v
}

#[test]
fn an_owner_that_was_never_observed_sends_its_dependent_to_a_live_check() {
    let mut g = Graph::default();
    let fx = put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[RS_REF]));
    assert_eq!(
        uids(&fx.delete),
        ["uid-pod"],
        "the graph cannot know the owner is gone, only a live read can; without the check a pod \
         whose ReplicaSet was deleted while the collector was down would live forever"
    );
}

#[test]
fn a_dependent_whose_owner_is_present_costs_no_live_reads() {
    let mut g = Graph::default();
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    let fx = put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[RS_REF]));
    assert!(fx.delete.is_empty());
    assert!(
        g.owners_all_present("uid-pod"),
        "at startup every pod would otherwise be read live, one request per object"
    );
}

#[test]
fn deleting_an_owner_queues_its_dependents_and_remembers_it_absent() {
    let mut g = Graph::default();
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[RS_REF]));
    let fx = g.remove("uid-rs");
    assert_eq!(uids(&fx.delete), ["uid-pod"], "the dependents are what get collected");
    assert_eq!(
        fx.absent,
        [AbsentKey {
            api_version: "apps/v1".into(),
            kind: "ReplicaSet".into(),
            name: "web".into(),
            uid: "uid-rs".into(),
            namespace: "ns".into()
        }],
        "the live check of each dependent would otherwise ask the apiserver again"
    );
}

#[test]
fn a_reference_with_the_right_uid_but_another_name_does_not_make_a_dependent() {
    let mut g = Graph::default();
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    let forged: Ref = ("apps/v1", "ReplicaSet", "not-web", "uid-rs", true);
    let fx = put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[forged]));
    assert!(
        g.blocking_dependents("uid-rs").is_empty(),
        "a tenant who copies an owner's uid into a reference of their own must not hold up the \
         owner's foreground deletion"
    );
    assert!(g.dependents_of("uid-rs").is_empty());
    assert_eq!(uids(&fx.delete), ["uid-pod"], "the forged reference is checked live and found dangling");
    assert!(!g.owners_all_present("uid-pod"));
}

#[test]
fn a_nul_in_a_reference_name_does_not_turn_into_another_name() {
    let mut g = Graph::default();
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    let forged: Ref = ("apps/v1", "ReplicaSet", "web\u{0}x", "uid-rs", true);
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[forged]));
    assert!(
        g.dependents_of("uid-rs").is_empty(),
        "fields are compared whole, never packed into one delimited string"
    );
}

#[test]
fn a_dependent_in_another_namespace_is_neither_blocking_nor_orphaned() {
    let mut g = Graph::default();
    put(&mut g, &rs(), plain("uid-rs", "victim", "web", &[]));
    let fx = put(&mut g, &pods(), plain("uid-pod", "attacker", "p", &[RS_REF]));
    assert!(
        g.dependents_of("uid-rs").is_empty(),
        "a namespaced owner has dependents in its own namespace only: otherwise one tenant's \
         finalizer-holding object pins another tenant's foreground delete, and orphaning the \
         victim rewrites the attacker's object"
    );
    assert_eq!(uids(&fx.delete), ["uid-pod"]);
    assert_eq!(fx.invalid_namespace.len(), 1, "reported as upstream's OwnerRefInvalidNamespace");
}

#[test]
fn an_owner_observed_after_its_dependent_in_another_namespace_is_reported_too() {
    let mut g = Graph::default();
    put(&mut g, &pods(), plain("uid-pod", "attacker", "p", &[RS_REF]));
    let fx = put(&mut g, &rs(), plain("uid-rs", "victim", "web", &[]));
    assert_eq!(uids(&fx.delete), ["uid-pod"], "the bad-child-then-good-parent order is not missed");
    assert_eq!(fx.invalid_namespace.len(), 1);
}

#[test]
fn a_cluster_scoped_owner_serves_dependents_in_any_namespace() {
    let mut g = Graph::default();
    put(&mut g, &nodes(), plain("uid-node", "", "n1", &[]));
    let node_ref: Ref = ("v1", "Node", "n1", "uid-node", false);
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[node_ref]));
    assert_eq!(uids(&g.dependents_of("uid-node").into_iter().map(|d| d.0).collect::<Vec<_>>()), ["uid-pod"]);
}

#[test]
fn an_object_listing_itself_cannot_pin_its_own_foreground_deletion() {
    let mut g = Graph::default();
    let me: Ref = ("v1", "Pod", "p", "uid-pod", true);
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[me]));
    assert!(
        g.blocking_dependents("uid-pod").is_empty(),
        "an object that waits for itself would never be released"
    );
    assert_eq!(g.edges(), 0);
}

#[test]
fn a_dependency_circle_of_two_owners_is_tracked_without_looping() {
    let mut g = Graph::default();
    let a_ref: Ref = ("apps/v1", "ReplicaSet", "a", "uid-a", true);
    let b_ref: Ref = ("apps/v1", "ReplicaSet", "b", "uid-b", true);
    put(&mut g, &rs(), plain("uid-a", "ns", "a", &[b_ref]));
    put(&mut g, &rs(), plain("uid-b", "ns", "b", &[a_ref]));
    assert_eq!(g.blocking_dependents("uid-a"), vec![Arc::<str>::from("uid-b")]);
    assert_eq!(g.blocking_dependents("uid-b"), vec![Arc::<str>::from("uid-a")]);
    assert!(
        g.owners_all_present("uid-a"),
        "each owner of the circle exists, so neither is collected on the graph's say-so; the \
         foreground path breaks the circle instead (see decide)"
    );
}

#[test]
fn an_object_with_more_references_than_the_limit_is_never_tracked_or_collected() {
    let many: Vec<Value> = (0..=MAX_OWNER_REFS)
        .map(|i| json!({"apiVersion": "v1", "kind": "Node", "name": format!("n{i}"), "uid": format!("u{i}")}))
        .collect();
    let o: Arc<GcObject> = Arc::new(
        serde_json::from_value(json!({"metadata": {"name": "p", "uid": "uid-p", "ownerReferences": many}}))
            .unwrap(),
    );
    assert!(o.metadata.unmanaged);
    assert!(
        o.metadata.owners.is_empty(),
        "refs past the limit are not kept, so the object must not look ownerless to the collector"
    );
    let mut g = Graph::default();
    let fx = put(&mut g, &pods(), o);
    assert_eq!((g.edges(), fx.delete.len()), (0, 0));
}

#[test]
fn an_oversized_reference_field_makes_the_object_unmanaged() {
    let long = "x".repeat(600);
    let o: GcObject = serde_json::from_value(json!({"metadata": {"name": "p", "uid": "u",
        "ownerReferences": [{"apiVersion": "v1", "kind": "Node", "name": long, "uid": "n"}]}}))
    .unwrap();
    assert!(
        o.metadata.unmanaged,
        "a megabyte of tenant-chosen strings per object must not accumulate in the graph"
    );
}

#[test]
fn past_the_edge_limit_new_dependents_are_unmanaged_instead_of_growing_the_graph() {
    let mut g = Graph::with_edge_limit(2);
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    for i in 0..4 {
        put(&mut g, &pods(), plain(&format!("uid-pod-{i}"), "ns", &format!("p{i}"), &[RS_REF]));
    }
    assert_eq!(g.edges(), 2, "the graph stops at its bound");
    assert_eq!(g.len(), 5, "the objects stay known; only their edges are dropped");
    assert_eq!(
        g.dependents_of("uid-rs").len(),
        2,
        "an untracked object is not a dependent, so it cannot be orphaned or block"
    );
}

#[test]
fn an_object_left_untracked_by_the_edge_limit_is_not_collected_once_edges_free_up() {
    let mut g = Graph::with_edge_limit(1);
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    let skipped = plain("uid-pod-1", "ns", "p1", &[RS_REF]);
    put(&mut g, &pods(), plain("uid-pod-0", "ns", "p0", &[RS_REF]));
    put(&mut g, &pods(), skipped.clone());
    let rs_before = plain("uid-rs", "ns", "web", &[]);
    let fx = g.upsert(&rs(), Some(&rs_before), object("uid-rs", "ns", "web", &[], &["orphan"], true));
    assert_eq!(uids(&fx.orphan), ["uid-rs"]);
    assert_eq!(
        g.dependents_of("uid-rs").len(),
        1,
        "the skipped pod is invisible to the orphan pass, so its reference stays live"
    );
    g.remove("uid-rs");
    g.remove("uid-pod-0");
    let fx = g.upsert(&pods(), Some(&skipped), skipped.clone());
    assert!(
        fx.delete.is_empty() && g.is_unmanaged("uid-pod-1"),
        "the owner was orphan-deleted while this pod was invisible to the graph; collecting it \
         once edges free up would destroy a pod the user asked to keep"
    );
}

#[test]
fn a_relist_of_a_live_unmanaged_object_keeps_it_unmanaged() {
    // The informer reports a still-live key on relist as Applied with the cached object as
    // `old`, never as Deleted then Applied; the flag must survive that.
    let mut g = Graph::with_edge_limit(1);
    put(&mut g, &rs(), plain("uid-rs", "ns", "web", &[]));
    put(&mut g, &pods(), plain("uid-pod-0", "ns", "p0", &[RS_REF]));
    let skipped = plain("uid-pod-1", "ns", "p1", &[RS_REF]);
    put(&mut g, &pods(), skipped.clone());
    g.remove("uid-pod-0");
    let fx = g.upsert(&pods(), Some(&skipped), skipped.clone());
    assert!(
        g.is_unmanaged("uid-pod-1") && fx.delete.is_empty(),
        "edges freed up before a relist must not make an object the graph missed collectable"
    );
}

#[test]
fn growing_the_references_of_a_tracked_object_cannot_pass_the_edge_limit() {
    let mut g = Graph::with_edge_limit(2);
    let before = plain("uid-pod", "ns", "p", &[RS_REF]);
    put(&mut g, &pods(), before.clone());
    let more: Ref = ("apps/v1", "ReplicaSet", "web2", "uid-rs2", true);
    let more2: Ref = ("apps/v1", "ReplicaSet", "web3", "uid-rs3", true);
    g.upsert(&pods(), Some(&before), plain("uid-pod", "ns", "p", &[RS_REF, more, more2]));
    assert!(g.edges() <= 2, "an update must not make the memory bound soft");
    assert!(g.is_unmanaged("uid-pod"), "a partly recorded object must never be collected");
}

#[test]
fn the_first_event_of_an_orphan_deletion_queues_the_orphan_work_once() {
    let mut g = Graph::default();
    let before = plain("uid-rs", "ns", "web", &[]);
    put(&mut g, &rs(), before.clone());
    let after = object("uid-rs", "ns", "web", &[], &["orphan"], true);
    let fx = g.upsert(&rs(), Some(&before), after.clone());
    assert_eq!(uids(&fx.orphan), ["uid-rs"]);
    let fx = g.upsert(&rs(), Some(&after), after.clone());
    assert!(fx.orphan.is_empty(), "a resync of the same state must not rewrite every dependent again");
}

#[test]
fn foreground_deletion_queues_the_dependents_and_the_owner_itself() {
    let mut g = Graph::default();
    let before = plain("uid-rs", "ns", "web", &[]);
    put(&mut g, &rs(), before.clone());
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[RS_REF]));
    let after = object("uid-rs", "ns", "web", &[], &["foregroundDeletion"], true);
    let fx = g.upsert(&rs(), Some(&before), after);
    assert_eq!(uids(&fx.delete), ["uid-pod", "uid-rs"]);
    assert!(
        !g.owners_all_present("uid-pod"),
        "a pod whose owner waits for dependents must be examined live, or it would never be deleted"
    );
}

#[test]
fn dropping_a_blocking_reference_wakes_the_owner_that_was_waiting_on_it() {
    let mut g = Graph::default();
    let before = plain("uid-pod", "ns", "p", &[RS_REF]);
    put(&mut g, &rs(), object("uid-rs", "ns", "web", &[], &["foregroundDeletion"], true));
    put(&mut g, &pods(), before.clone());
    let fx = g.upsert(&pods(), Some(&before), plain("uid-pod", "ns", "p", &[]));
    assert_eq!(
        uids(&fx.delete),
        ["uid-rs"],
        "an orphaned dependent was the last blocker; the owner would otherwise wait forever"
    );
}

#[test]
fn the_last_blocker_going_away_wakes_the_owner() {
    let mut g = Graph::default();
    put(&mut g, &rs(), object("uid-rs", "ns", "web", &[], &["foregroundDeletion"], true));
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[RS_REF]));
    let fx = g.remove("uid-pod");
    assert_eq!(uids(&fx.delete), ["uid-rs"]);
}

#[test]
fn forgetting_a_resource_drops_its_objects_without_collecting_their_dependents() {
    let mut g = Graph::default();
    let k = rs();
    put(&mut g, &k, plain("uid-rs", "ns", "web", &[]));
    put(&mut g, &pods(), plain("uid-pod", "ns", "p", &[RS_REF]));
    g.forget_kind(&k);
    assert_eq!(g.len(), 1);
    assert!(
        g.get("uid-rs").is_none(),
        "a resource that left discovery is not a deletion of its objects"
    );
}

#[test]
fn the_absent_cache_is_bounded() {
    let mut c = AbsentCache::default();
    let key = |i: usize| AbsentKey {
        api_version: "v1".into(),
        kind: "Node".into(),
        name: format!("n{i}").into(),
        uid: format!("u{i}").into(),
        namespace: "".into(),
    };
    for i in 0..ABSENT_CACHE + 10 {
        c.add(key(i));
    }
    assert!(!c.has(&key(0)), "the oldest entries are evicted: forged references must not grow memory");
    assert!(c.has(&key(ABSENT_CACHE + 9)));
}

fn live(owners: Value, finalizers: &[&str], deleting: bool) -> LiveMeta {
    let mut m = json!({"uid": "uid-x", "resourceVersion": "7", "finalizers": finalizers,
        "ownerReferences": owners});
    if deleting {
        m["deletionTimestamp"] = "2026-12-04T00:00:00Z".into();
    }
    serde_json::from_value(m).unwrap()
}

fn classes(solid: &[&str], dangling: &[&str], waiting: &[&str]) -> Classes {
    let f = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    Classes {
        solid: f(solid),
        dangling: f(dangling),
        waiting: f(waiting),
    }
}

#[test]
fn one_living_owner_keeps_the_object_and_only_the_dead_references_go() {
    let l = live(json!([]), &[], false);
    assert_eq!(logic::decide(&l, &classes(&["a"], &[], &[]), false, false), Action::Nothing);
    assert_eq!(
        logic::decide(&l, &classes(&["a"], &["b"], &["c"]), false, false),
        Action::RemoveRefs(vec!["b".into(), "c".into()]),
        "a reference to an owner waiting on dependents must go, or that owner is never released"
    );
}

#[test]
fn an_object_with_no_living_owner_is_deleted_with_the_propagation_it_asked_for() {
    let none = classes(&[], &["a"], &[]);
    let policy = |l: &LiveMeta| match logic::decide(l, &none, false, false) {
        Action::Delete { policy, .. } => policy,
        a => panic!("{a:?}"),
    };
    assert_eq!(policy(&live(json!([]), &[], false)), "Background");
    assert_eq!(policy(&live(json!([]), &["orphan"], false)), "Orphan", "an orphan request must be honoured, or its dependents are deleted");
    assert_eq!(policy(&live(json!([]), &["foregroundDeletion"], false)), "Foreground");
}

#[test]
fn an_object_under_a_waiting_owner_is_deleted_foreground_and_breaks_a_circle() {
    let l = live(json!([]), &[], false);
    let c = classes(&[], &[], &["a"]);
    assert_eq!(
        logic::decide(&l, &c, true, false),
        Action::Delete { policy: "Foreground", unblock: false }
    );
    assert_eq!(
        logic::decide(&l, &c, true, true),
        Action::Delete { policy: "Foreground", unblock: true },
        "two owners each waiting on the other would block forever: the circle spec"
    );
    assert_eq!(
        logic::decide(&l, &c, false, false),
        Action::Delete { policy: "Background", unblock: false },
        "with no dependents of its own there is nothing to wait for"
    );
}

#[test]
fn every_delete_carries_uid_and_resource_version_preconditions() {
    let body: Value = serde_json::from_str(&logic::delete_body("Background", "u1", Some("9"))).unwrap();
    assert_eq!(body["preconditions"], json!({"uid": "u1", "resourceVersion": "9"}));
    assert_eq!(body["propagationPolicy"], "Background");
    let body: Value = serde_json::from_str(&logic::delete_body("Foreground", "u1", None)).unwrap();
    assert_eq!(body["preconditions"], json!({"uid": "u1"}), "the uid alone still stops a delete of a recreated object");
}

#[test]
fn patches_name_the_uid_and_version_they_were_computed_from() {
    let l = live(
        json!([{"apiVersion": "v1", "kind": "Node", "name": "n", "uid": "gone", "blockOwnerDeletion": true},
               {"apiVersion": "v1", "kind": "Node", "name": "m", "uid": "kept"}]),
        &["orphan", "other"],
        true,
    );
    let rest = logic::without_owners(&l, &["gone"]);
    let p: Value = serde_json::from_str(&logic::owners_patch(&l, &rest)).unwrap();
    assert_eq!(p["metadata"]["uid"], "uid-x");
    assert_eq!(p["metadata"]["resourceVersion"], "7", "a concurrent edit must fail the write, not be overwritten");
    assert_eq!(p["metadata"]["ownerReferences"].as_array().unwrap().len(), 1);
    assert_eq!(p["metadata"]["ownerReferences"][0]["uid"], "kept");
    let none: Value = serde_json::from_str(&logic::owners_patch(&l, &[])).unwrap();
    assert!(none["metadata"]["ownerReferences"].is_null(), "an empty list clears the field");

    let f: Value = serde_json::from_str(&logic::finalizer_patch(&l, "orphan").unwrap()).unwrap();
    assert_eq!(f["metadata"]["finalizers"], json!(["other"]), "only our finalizer is removed");
    assert!(logic::finalizer_patch(&l, "foregroundDeletion").is_none());
    let unblocked = logic::unblocked(&l);
    assert!(unblocked.iter().all(|r| r.block_owner_deletion == Some(false)));
}

fn discovery_doc() -> (Value, Value) {
    let r = |name: &str, kind: &str, scope: &str, verbs: &[&str]| {
        json!({"resource": name, "responseKind": {"kind": kind}, "scope": scope, "verbs": verbs,
            "subresources": [{"subresource": "status", "responseKind": {"kind": kind}, "verbs": ["get"]}]})
    };
    let all = ["get", "list", "watch", "delete"];
    let core = json!({"kind": "APIGroupDiscoveryList", "items": [{"metadata": {"name": ""},
        "versions": [{"version": "v1", "resources": [
            r("pods", "Pod", "Namespaced", &all),
            r("events", "Event", "Namespaced", &all),
            r("nodes", "Node", "Cluster", &all),
            r("bindings", "Binding", "Namespaced", &["create"])]}]}]});
    let apis = json!({"kind": "APIGroupDiscoveryList", "items": [
        {"metadata": {"name": "events.k8s.io"}, "versions": [{"version": "v1", "resources": [
            r("events", "Event", "Namespaced", &all)]}]},
        {"metadata": {"name": "example.com"}, "versions": [
            {"version": "v2", "resources": [r("widgets", "Widget", "Namespaced", &all)]},
            {"version": "v1", "resources": [
                r("widgets", "Widget", "Namespaced", &all),
                r("gadgets", "Gadget", "Cluster", &all)]}]}]});
    (core, apis)
}

#[test]
fn only_resources_that_can_be_listed_watched_and_deleted_are_monitored() {
    let (core, apis) = discovery_doc();
    let d = discovery::parse(&core, &apis);
    let paths: Vec<String> = d.deletable.iter().map(|r| r.path()).collect();
    assert_eq!(
        paths,
        [
            "/api/v1/nodes",
            "/api/v1/pods",
            "/apis/example.com/v1/gadgets",
            "/apis/example.com/v2/widgets",
        ],
        "events are ignored in both groups, bindings cannot be listed, and a resource comes from \
         the preferred version first with the other versions filling gaps"
    );
}

#[test]
fn a_resource_the_preferred_version_cannot_delete_is_not_monitored_from_an_older_one() {
    let r = |verbs: &[&str]| json!({"resource": "widgets", "responseKind": {"kind": "Widget"},
        "scope": "Namespaced", "verbs": verbs});
    let apis = json!({"items": [{"metadata": {"name": "example.com"}, "versions": [
        {"version": "v2", "resources": [r(&["get", "list", "watch"])]},
        {"version": "v1", "resources": [r(&["get", "list", "watch", "delete"])]}]}]});
    let d = discovery::parse(&json!({"items": []}), &apis);
    assert!(
        d.deletable.is_empty(),
        "upstream selects the preferred version before filtering verbs, so the older version must not stand in"
    );
}

#[test]
fn every_served_version_resolves_owner_references_even_if_not_monitored() {
    let (core, apis) = discovery_doc();
    let d = discovery::parse(&core, &apis);
    let old = d.mapper.get(&("example.com/v1".to_owned(), "Widget".to_owned())).unwrap();
    assert_eq!(old.path(), "/apis/example.com/v1/widgets", "a reference may carry an older version");
    assert!(old.namespaced);
    assert!(d.mapper.contains_key(&("v1".to_owned(), "Binding".to_owned())));
    assert!(
        !d.mapper.contains_key(&("v1".to_owned(), "status".to_owned())),
        "subresources are not kinds"
    );
}

#[test]
fn a_reference_name_cannot_steer_the_path_of_the_live_read() {
    let r = res("", "configmaps", "ConfigMap", true);
    assert_eq!(
        r.object_path("ns", "../../secrets/x?y"),
        "/api/v1/namespaces/ns/configmaps/..%2F..%2Fsecrets%2Fx%3Fy",
        "the name is tenant data and must stay one path segment"
    );
    assert_eq!(nodes().object_path("ignored", "n1"), "/api/v1/nodes/n1");
    assert_eq!(
        nodes().object_path("", ".."),
        "/api/v1/nodes/%2E%2E",
        "a dot segment would be resolved by the HTTP stack into the parent path"
    );
}

#[test]
fn uid_less_objects_in_different_namespaces_are_never_merged_or_deleted() {
    let uidless = |ns: &str, owner_uid: &str| -> Arc<GcObject> {
        Arc::new(
            serde_json::from_value(json!({"metadata": {
                "name": "kube-root-ca.crt", "namespace": ns,
                "ownerReferences": [{"apiVersion": "v1", "kind": "Namespace", "name": ns, "uid": owner_uid}]
            }}))
            .expect("a uid-less object must decode, or that resource's monitor never syncs"),
        )
    };
    let mut g = Graph::default();
    let k = res("", "configmaps", "ConfigMap", true);
    let fx_a = put(&mut g, &k, uidless("ns-a", "uid-missing-a"));
    let fx_b = put(&mut g, &k, uidless("ns-b", "uid-missing-b"));
    assert!(
        g.is_empty(),
        "uid-less objects share the \"\" key; tracking one would merge every legacy ConfigMap into one node"
    );
    assert!(
        fx_a.delete.is_empty() && fx_b.delete.is_empty(),
        "an object the GC cannot identify must never be queued for deletion"
    );
}

fn with_stale_group() -> (Value, Value) {
    let all = ["get", "list", "watch", "delete"];
    let r = |name: &str, kind: &str| json!({"resource": name, "responseKind": {"kind": kind},
        "scope": "Namespaced", "verbs": all});
    let core = json!({"items": [{"metadata": {"name": ""},
        "versions": [{"version": "v1", "resources": [r("pods", "Pod")]}]}]});
    let apis = json!({"items": [
        {"metadata": {"name": "broken.example.com"}, "versions": [
            {"version": "v1alpha1", "freshness": "Stale", "resources": []}]},
        {"metadata": {"name": "example.com"}, "versions": [
            {"version": "v1", "freshness": "Current", "resources": [r("widgets", "Widget")]}]}]});
    (core, apis)
}

#[test]
fn stale_version_is_a_failure_with_clientgo_message_and_never_an_empty_group() {
    let (core, apis) = with_stale_group();
    let d = discovery::parse(&core, &apis);
    assert_eq!(
        d.failure().as_deref(),
        Some(
            "unable to retrieve the complete list of server APIs: broken.example.com/v1alpha1: \
             stale GroupVersion discovery: broken.example.com/v1alpha1"
        ),
        "a backend that is down must read as failed, not as a group with no resources"
    );
    let paths: Vec<String> = d.deletable.iter().map(|r| r.path()).collect();
    assert_eq!(paths, ["/api/v1/pods", "/apis/example.com/v1/widgets"], "other groups are unaffected");
}

#[test]
fn owner_in_a_stale_group_keeps_resolving_so_it_is_never_judged_absent() {
    let mut old = discovery::parse(&json!({"items": []}), &json!({"items": [
        {"metadata": {"name": "broken.example.com"}, "versions": [{"version": "v1alpha1",
            "resources": [{"resource": "things", "responseKind": {"kind": "Thing"},
                "scope": "Namespaced", "verbs": ["get", "list", "watch", "delete"]}]}]}]}));
    let (core, apis) = with_stale_group();
    let mut now = discovery::parse(&core, &apis);
    now.keep_failed(&old.mapper);
    assert!(
        now.mapper
            .contains_key(&("broken.example.com/v1alpha1".to_owned(), "Thing".to_owned())),
        "an unmappable owner kind is treated as an error and retried; losing it must not turn \
         into a not-found that deletes the dependents"
    );
    old.failed.clear();
    let mut other = discovery::parse(&core, &apis);
    other.failed.clear();
    other.keep_failed(&old.mapper);
    assert!(other.mapper.len() < now.mapper.len(), "only failed versions are carried over");
}

#[test]
fn monitor_of_a_stale_group_keeps_running_so_its_objects_stay_in_the_graph() {
    let thing = res("broken.example.com", "things", "Thing", true);
    let mut thing = Arc::try_unwrap(thing).unwrap();
    thing.api_version = "broken.example.com/v1alpha1".into();
    let path = "/apis/broken.example.com/v1alpha1/things".to_owned();
    let running = [(&path, &thing)];
    let want = std::collections::HashMap::new();
    let failed = std::collections::BTreeSet::from(["broken.example.com/v1alpha1".to_owned()]);
    assert!(
        super::stopped_monitors(running, &want, &failed).is_empty(),
        "forgetting the group's objects would let an owner be orphaned/finalized without its dependents"
    );
    assert_eq!(
        super::stopped_monitors(running, &want, &Default::default()),
        [path],
        "a group that is genuinely gone is still unmonitored"
    );
}

#[test]
fn a_resource_kept_at_a_stale_version_is_not_also_monitored_at_the_fallback_version() {
    let r = json!({"resource": "things", "responseKind": {"kind": "Thing"},
        "scope": "Namespaced", "verbs": ["get", "list", "watch", "delete"]});
    let doc = |v1_stale: bool| {
        let v1 = if v1_stale {
            json!({"version": "v1", "freshness": "Stale", "resources": []})
        } else {
            json!({"version": "v1", "freshness": "Current", "resources": [r.clone()]})
        };
        json!({"items": [{"metadata": {"name": "example.com"}, "versions": [
            v1, {"version": "v1beta1", "freshness": "Current", "resources": [r.clone()]}]}]})
    };
    let empty = json!({"items": []});
    let before = discovery::parse(&empty, &doc(false));
    let kept = before.deletable[0].clone();
    let path = kept.path();
    assert_eq!(path, "/apis/example.com/v1/things");

    let during = discovery::parse(&empty, &doc(true));
    assert!(during.failed.contains("example.com/v1"));
    let want: std::collections::HashMap<_, _> =
        during.deletable.iter().map(|r| (r.path(), r.clone())).collect();
    assert_eq!(want.len(), 1, "the fallback version is what discovery offers meanwhile");
    assert!(
        super::new_monitors([(&path, &kept)], want).is_empty(),
        "a second monitor of the same resource lists every object into the graph twice"
    );
}

