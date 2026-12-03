use crate::{pod, service_quota_units, source_of, Source, Usage};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const NOW: i64 = 1_796_292_000;

fn quota_of(hard: Value) -> Value {
    json!({"metadata": {"namespace": "ns", "name": "q"}, "spec": {"hard": hard}})
}

fn used(quota: &Value, feed: &[(Source, Value)]) -> BTreeMap<String, String> {
    let mut u = Usage::new(quota, NOW);
    for (s, item) in feed {
        u.add(s, item);
    }
    u.finish()
}

fn pod_with(phase: &str, requests_cpu: &str) -> Value {
    json!({
        "metadata": {"name": "p"},
        "spec": {"containers": [{"name": "c", "resources": {"requests": {"cpu": requests_cpu}}}]},
        "status": {"phase": phase},
    })
}

fn pvc(class: Option<&str>, storage: &str) -> Value {
    let mut spec = json!({"resources": {"requests": {"storage": storage}}});
    if let Some(c) = class {
        spec["storageClassName"] = json!(c);
    }
    json!({"metadata": {"name": "c"}, "spec": spec})
}

#[test]
fn pvc_usage_is_split_by_storage_class_and_released_when_the_claim_goes() {
    let q = quota_of(json!({
        "persistentvolumeclaims": "10",
        "requests.storage": "100Gi",
        "gold.storageclass.storage.k8s.io/persistentvolumeclaims": "10",
        "gold.storageclass.storage.k8s.io/requests.storage": "100Gi",
        "silver.storageclass.storage.k8s.io/requests.storage": "100Gi",
    }));
    let after_create = used(
        &q,
        &[
            (Source::Pvcs, pvc(Some("gold"), "1Gi")),
            (Source::Pvcs, pvc(None, "2Gi")),
        ],
    );
    assert_eq!(after_create["persistentvolumeclaims"], "2");
    assert_eq!(after_create["requests.storage"], "3Gi");
    assert_eq!(
        after_create["gold.storageclass.storage.k8s.io/persistentvolumeclaims"], "1",
        "a claim of another class (or none) must not be charged to the gold quota"
    );
    assert_eq!(
        after_create["gold.storageclass.storage.k8s.io/requests.storage"],
        "1Gi"
    );
    assert_eq!(
        after_create["silver.storageclass.storage.k8s.io/requests.storage"],
        "0"
    );
    let after_delete = used(&q, &[]);
    assert!(
        after_delete.values().all(|v| v == "0"),
        "usage must fall back to zero for every key once the claims are gone, or the quota never releases: {after_delete:?}"
    );
}

#[test]
fn pvc_requests_storage_is_not_mistaken_for_a_pod_resource() {
    assert_eq!(source_of("requests.storage"), Some(Source::Pvcs));
    assert_eq!(
        source_of("gold.storageclass.storage.k8s.io/requests.storage"),
        Some(Source::Pvcs)
    );
    assert_eq!(source_of("requests.cpu"), Some(Source::Pods));
    assert_eq!(source_of("limits.ephemeral-storage"), Some(Source::Pods));
    assert_eq!(
        pod::quota_to_pod_resource("requests.storage"),
        None,
        "charging claims through the pod path reports requests.storage as 0 forever"
    );
}

#[test]
fn claim_storage_is_rounded_up_to_whole_bytes_and_follows_an_expansion_in_flight() {
    let q = quota_of(json!({"requests.storage": "100Gi"}));
    assert_eq!(
        used(&q, &[(Source::Pvcs, pvc(None, "1500m"))])["requests.storage"],
        "2"
    );
    let mut expanding = pvc(None, "1Gi");
    expanding["status"] = json!({"allocatedResources": {"storage": "2Gi"}});
    assert_eq!(
        used(&q, &[(Source::Pvcs, expanding)])["requests.storage"],
        "2Gi",
        "a claim being expanded holds the larger size, or the quota can be overrun mid-expansion"
    );
}

#[test]
fn finished_pods_release_pods_and_compute_but_still_count_as_objects() {
    let q = quota_of(json!({"pods": "5", "count/pods": "5", "requests.cpu": "4"}));
    let u = used(
        &q,
        &[
            (Source::Pods, pod_with("Running", "1")),
            (Source::Pods, pod_with("Succeeded", "2")),
            (Source::Pods, pod_with("Failed", "1")),
        ],
    );
    assert_eq!(
        u["pods"], "1",
        "finished pods must free `pods`, or a Job namespace fills up and stays full"
    );
    assert_eq!(u["requests.cpu"], "1");
    assert_eq!(
        u["count/pods"], "3",
        "count/pods counts every stored pod, whatever its phase"
    );
}

#[test]
fn pod_stuck_terminating_past_its_grace_period_stops_holding_quota() {
    let mut p = pod_with("Running", "1");
    p["metadata"]["deletionTimestamp"] = json!("2026-12-03T09:00:00Z");
    p["metadata"]["deletionGracePeriodSeconds"] = json!(30);
    let q = quota_of(json!({"pods": "5"}));
    assert_eq!(
        used(&q, &[(Source::Pods, p.clone())])["pods"],
        "0",
        "a pod on a lost node, deleted an hour ago, must not block its replacement"
    );
    p["metadata"]["deletionTimestamp"] = json!("2026-12-03T10:00:00Z");
    assert_eq!(
        used(&q, &[(Source::Pods, p)])["pods"],
        "1",
        "inside its grace period it still counts"
    );
}

#[test]
fn scoped_quota_counts_only_matching_pods_and_nothing_else() {
    let q = json!({"metadata": {"namespace": "ns"}, "spec": {
        "hard": {"pods": "5", "services": "5"}, "scopes": ["NotTerminating"]}});
    let mut deadline = pod_with("Running", "1");
    deadline["spec"]["activeDeadlineSeconds"] = json!(60);
    let u = used(
        &q,
        &[
            (Source::Pods, pod_with("Running", "1")),
            (Source::Pods, deadline),
            (Source::Services, json!({"spec": {"type": "ClusterIP"}})),
        ],
    );
    assert_eq!(
        u["pods"], "1",
        "a Terminating pod must not count against a NotTerminating quota"
    );
    assert_eq!(
        u["services"], "0",
        "no scope exists for services, so a scoped quota never counts them"
    );
}

#[test]
fn volume_attributes_class_scope_selects_claims_by_their_class_names() {
    let q = json!({"metadata": {"namespace": "ns"}, "spec": {
        "hard": {"persistentvolumeclaims": "5", "pods": "5"},
        "scopeSelector": {"matchExpressions": [
            {"scopeName": "VolumeAttributesClass", "operator": "In", "values": ["fast"]}]},
    }});
    let mut fast = pvc(None, "1Gi");
    fast["spec"]["volumeAttributesClassName"] = json!("fast");
    let mut slow = pvc(None, "1Gi");
    slow["spec"]["volumeAttributesClassName"] = json!("slow");
    let u = used(
        &q,
        &[
            (Source::Pvcs, fast),
            (Source::Pvcs, slow),
            (Source::Pvcs, pvc(None, "1Gi")),
            (Source::Pods, pod_with("Running", "1")),
        ],
    );
    assert_eq!(
        u["persistentvolumeclaims"], "1",
        "only the claim referencing class `fast` is in scope"
    );
    assert_eq!(
        u["pods"], "0",
        "a pod can never match a VolumeAttributesClass scope"
    );
}

#[test]
fn init_containers_raise_the_pod_request_to_their_peak_and_sidecars_add_to_it() {
    let peaked = json!({"spec": {
        "containers": [{"name": "a", "resources": {"requests": {"cpu": "1"}}}],
        "initContainers": [
            {"name": "setup", "resources": {"requests": {"cpu": "3"}}},
            {"name": "side", "restartPolicy": "Always", "resources": {"requests": {"cpu": "500m"}}},
        ],
    }});
    assert_eq!(
        pod::pod_resource_milli(Some(&peaked), "requests", "cpu"),
        3000,
        "the init peak (3) exceeds the running total (1 + 0.5 sidecar); summing everything would charge 4.5"
    );
    let busy = json!({"spec": {
        "containers": [{"name": "a", "resources": {"requests": {"cpu": "1"}}}],
        "initContainers": [{"name": "side", "restartPolicy": "Always", "resources": {"requests": {"cpu": "500m"}}}],
    }});
    assert_eq!(
        pod::pod_resource_milli(Some(&busy), "requests", "cpu"),
        1500
    );
}

#[test]
fn limits_overhead_is_added_only_where_the_pod_already_has_a_limit() {
    let with_limit = json!({"spec": {
        "containers": [{"name": "a", "resources": {"limits": {"cpu": "1"}}}],
        "overhead": {"cpu": "250m"},
    }});
    assert_eq!(
        pod::pod_resource_milli(Some(&with_limit), "limits", "cpu"),
        1250
    );
    let none = json!({"spec": {"containers": [{"name": "a"}], "overhead": {"cpu": "250m"}}});
    assert_eq!(pod::pod_resource_milli(Some(&none), "limits", "cpu"), 0);
    assert_eq!(pod::pod_resource_milli(Some(&none), "requests", "cpu"), 250);
}

#[test]
fn loadbalancer_without_node_ports_counts_only_ports_that_name_one() {
    let svc = json!({"spec": {
        "type": "LoadBalancer",
        "allocateLoadBalancerNodePorts": false,
        "ports": [{"port": 80, "nodePort": 30080}, {"port": 81}],
    }});
    assert_eq!(service_quota_units(&svc, "services.nodeports"), 1);
    assert_eq!(service_quota_units(&svc, "services.loadbalancers"), 1);
}

#[test]
fn entries_nothing_can_measure_are_left_out_so_their_current_value_survives() {
    let q = quota_of(json!({"pods": "1", "example.com/thing": "3"}));
    let u = used(&q, &[]);
    assert_eq!(u.keys().collect::<Vec<_>>(), ["pods"]);
}

#[test]
fn counted_resources_use_the_group_and_plural_in_the_entry_name() {
    assert_eq!(
        source_of("count/deployments.apps"),
        Some(Source::Objects {
            group: "apps".into(),
            plural: "deployments".into()
        })
    );
    assert_eq!(
        source_of("count/widgets.example.com"),
        Some(Source::Objects {
            group: "example.com".into(),
            plural: "widgets".into()
        }),
        "splitting on the last dot would look for plural `widgets.example` in group `com`"
    );
    assert_eq!(
        source_of("count/endpoints"),
        Some(Source::Objects {
            group: "".into(),
            plural: "endpoints".into()
        })
    );
    let q = quota_of(json!({"count/widgets.example.com": "9"}));
    let mut u = Usage::new(&q, NOW);
    let s = source_of("count/widgets.example.com").unwrap();
    u.add_count(&s, 4);
    assert_eq!(u.finish()["count/widgets.example.com"], "4");
}
