use super::logic::*;
use super::*;
use serde_json::{json, Value};

fn pod(spec_claims: Value, statuses: Value, node: &str, phase: &str) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "pod-uid"},
        "spec": {"nodeName": node, "resourceClaims": spec_claims},
        "status": {"phase": phase, "resourceClaimStatuses": statuses},
    }))
    .unwrap()
}

fn template_claim() -> Value {
    json!([{"name": "gpu", "resourceClaimTemplateName": "gpu-tpl"}])
}

fn claim(owner_uid: Option<&str>, allocated: bool, reserved: &[&str]) -> Arc<Claim> {
    let owners = owner_uid.map(|u| {
        json!([{"apiVersion": "v1", "kind": "Pod", "name": "web", "uid": u, "controller": true}])
    });
    let reserved: Vec<_> = reserved
        .iter()
        .map(|u| json!({"resource": "pods", "name": "p", "uid": u}))
        .collect();
    Arc::new(
        serde_json::from_value(json!({
            "metadata": {"name": "web-gpu-x1", "namespace": "ns", "ownerReferences": owners},
            "status": {"allocation": allocated.then(|| json!({})), "reservedFor": reserved},
        }))
        .unwrap(),
    )
}

#[test]
fn template_claim_without_a_status_entry_needs_work_or_the_pod_never_starts() {
    let p = pod(template_claim(), json!([]), "", "Pending");
    assert!(
        pod_needs_work(&p, |_| None),
        "no ResourceClaim is created until a worker handles the pod"
    );
}

#[test]
fn template_claim_not_generated_needs_nothing() {
    let p = pod(template_claim(), json!([{"name": "gpu"}]), "", "Pending");
    assert!(!pod_needs_work(&p, |_| None));
    assert_eq!(
        resolve(p.dra.as_deref().unwrap(), &p.dra.as_ref().unwrap().claims[0]),
        Resolved::NotNeeded
    );
}

#[test]
fn recorded_claim_missing_from_the_cache_is_recreated() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "", "Pending");
    assert!(
        pod_needs_work(&p, |_| None),
        "a claim deleted behind the pod's back must be recreated, else the pod waits forever"
    );
}

#[test]
fn user_claim_missing_is_the_users_to_create() {
    let p = pod(json!([{"name": "gpu", "resourceClaimName": "mine"}]), json!([]), "", "Pending");
    assert!(!pod_needs_work(&p, |_| None));
}

#[test]
fn scheduled_pod_with_allocated_unreserved_claim_needs_a_reservation() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "n1", "Pending");
    assert!(pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), true, &[]))));
    assert!(
        !pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), true, &["pod-uid"]))),
        "already reserved: nothing to do"
    );
    assert!(
        !pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), false, &[]))),
        "an unallocated claim has nothing to reserve"
    );
}

#[test]
fn unscheduled_pod_is_left_to_the_scheduler_for_reservation() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "", "Pending");
    assert!(!pod_needs_work(&p, |_| Some(claim(Some("pod-uid"), true, &[]))));
}

#[test]
fn generated_claim_of_another_pod_is_never_reserved_for_this_one() {
    let p = pod(template_claim(), json!([{"name": "gpu", "resourceClaimName": "web-gpu-x1"}]), "n1", "Pending");
    assert!(
        !pod_needs_work(&p, |_| Some(claim(Some("other"), true, &[]))),
        "reserving a stranger's claim would hand it another pod's devices"
    );
    assert!(!pod_needs_work(&p, |_| Some(claim(None, true, &[]))));
}

#[test]
fn deleting_pod_needs_no_work() {
    let mut p = pod(template_claim(), json!([]), "", "Pending");
    p.metadata.deletion_timestamp = Some(1);
    assert!(!pod_needs_work(&p, |_| None));
}

#[test]
fn pod_without_claims_is_not_tracked() {
    let p: Pod = serde_json::from_value(json!({"metadata": {"name": "p"}, "spec": {}})).unwrap();
    assert!(p.dra.is_none(), "plain pods must not pay for DRA state in the pod cache");
}

#[test]
fn reservations_are_released_only_once_the_pod_can_no_longer_run() {
    let running = pod(template_claim(), json!([]), "n1", "Running");
    assert!(pod_may_run(&running, false));
    assert!(!pod_may_run(&running, true), "a deleted pod frees its claims");
    for phase in ["Succeeded", "Failed"] {
        let done = pod(template_claim(), json!([]), "n1", phase);
        assert!(!pod_may_run(&done, false), "a {phase} pod never runs again");
        assert!(is_pod_done(&done));
    }
    let mut unscheduled = pod(template_claim(), json!([]), "", "Pending");
    unscheduled.metadata.deletion_timestamp = Some(1);
    assert!(is_pod_done(&unscheduled), "deleted before scheduling: it never ran");
    let mut draining = pod(template_claim(), json!([]), "n1", "Running");
    draining.metadata.deletion_timestamp = Some(1);
    assert!(
        !is_pod_done(&draining),
        "a deleting pod on a node may still run its containers"
    );
}

#[test]
fn claims_of_a_pod_include_the_extended_resource_claim() {
    let p: Pod = serde_json::from_value(json!({
        "metadata": {"name": "p", "namespace": "ns"},
        "spec": {"resourceClaims": [{"name": "a", "resourceClaimName": "mine"}]},
        "status": {"extendedResourceClaimStatus": {"resourceClaimName": "ext-1"}},
    }))
    .unwrap();
    assert_eq!(pod_claims(&p), ["mine", "ext-1"]);
    assert!(references_claim(&p, "mine"));
    assert!(!references_claim(&p, "ext-1"), "only spec claims wake the pod on claim changes");
}

#[test]
fn extended_claim_alone_keeps_the_pod_tracked_for_cleanup() {
    let p: Pod = serde_json::from_value(json!({
        "metadata": {"name": "p"}, "spec": {},
        "status": {"extendedResourceClaimStatus": {"resourceClaimName": "ext-1"}},
    }))
    .unwrap();
    assert!(p.dra.is_some());
}

#[test]
fn generated_name_keeps_both_parts_within_the_name_limit() {
    assert_eq!(generate_name("web", "gpu"), "web-gpu-");
    let long = "p".repeat(50);
    let n = generate_name(&long, "gpu-claim-with-a-long-name");
    assert!(n.len() <= 57, "{n}: apiserver adds a hyphen and 5 characters to 63");
    assert!(n.starts_with('p') && n.contains("-gpu"), "{n}: truncating only the end would lose the claim name");
}

#[test]
fn generated_claim_is_controlled_by_the_pod_and_tied_to_the_pod_claim() {
    let p = pod(template_claim(), json!([]), "", "Pending");
    let tpl = json!({
        "metadata": {"labels": {"a": "b"}, "annotations": {"x": "y"}},
        "spec": {"devices": {"requests": [{"name": "r"}]}}});
    let c = claim_body(&p, "gpu", &tpl);
    assert_eq!(c["metadata"]["generateName"], "web-gpu-");
    let o = &c["metadata"]["ownerReferences"][0];
    assert_eq!((&o["kind"], &o["uid"], &o["controller"]), (&json!("Pod"), &json!("pod-uid"), &json!(true)));
    assert_eq!(
        c["metadata"]["annotations"],
        json!({"x": "y", POD_CLAIM_ANNOTATION: "gpu"}),
        "the annotation lets a retry find the claim a failed status update orphaned"
    );
    assert_eq!(c["metadata"]["labels"], json!({"a": "b"}));
    assert_eq!(c["spec"], tpl["spec"]);
}

#[test]
fn status_apply_keeps_recorded_claims_and_drops_ungenerated_ones() {
    let p = pod(
        json!([{"name": "a", "resourceClaimTemplateName": "t"}, {"name": "b", "resourceClaimTemplateName": "t"}, {"name": "c", "resourceClaimTemplateName": "t"}]),
        json!([{"name": "b", "resourceClaimName": "web-b-1"}, {"name": "a"}]),
        "",
        "Pending",
    );
    let body = status_apply_body(&p, &[("c".into(), "web-c-1".into())]);
    assert_eq!(
        body["status"]["resourceClaimStatuses"],
        json!([{"name": "b", "resourceClaimName": "web-b-1"}, {"name": "c", "resourceClaimName": "web-c-1"}]),
        "an apply that omitted recorded claims would release this manager's ownership of them"
    );
    assert_eq!(body["metadata"], json!({"name": "web", "namespace": "ns"}));
}

#[test]
fn claim_shape_reads_owner_annotation_and_reservations() {
    let c: Claim = serde_json::from_value(json!({"metadata": {
        "name": "c", "namespace": "ns", "finalizers": ["x", FINALIZER],
        "annotations": {POD_CLAIM_ANNOTATION: "gpu", "other": "v"},
        "ownerReferences": [{"apiVersion": "v1", "kind": "Pod", "name": "web", "uid": "u", "controller": true}]},
        "status": {"allocation": {"devices": {}}, "reservedFor": [
            {"resource": "pods", "name": "web", "uid": "u"},
            {"apiGroup": "scheduling.k8s.io", "resource": "podgroups", "name": "g", "uid": "g1"}]}}))
    .unwrap();
    assert!(c.metadata.has_finalizer);
    assert_eq!(c.metadata.pod_claim.as_deref(), Some("gpu"));
    assert_eq!(c.owning_pod(), Some(("web", "u")));
    assert!(c.status.allocation.is_some());
    let kinds: Vec<_> = c.status.reserved_for.iter().map(Consumer::is_pod).collect();
    assert_eq!(kinds, [true, false], "only pod consumers are validated; others are kept");
}

#[test]
fn deleted_uid_cache_forgets_the_least_recently_used_first() {
    let mut c = UidCache { tick: 0, seen: HashMap::new() };
    for i in 0..DELETED_UIDS {
        c.add(&format!("u{i}"));
    }
    assert!(c.has("u0"), "a lookup refreshes the entry");
    c.add("new");
    assert!(c.has("u0"), "the refreshed entry outlives older ones");
    assert!(!c.has("u1"), "the least recently used entry is evicted at capacity");
    assert!(c.has("new"));
}
