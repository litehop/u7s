//! One test per kind whose `/status` upstream validates: the status upstream refuses must be
//! refused here, and a status a real controller writes must still pass.

use super::status_validation::validate_status_update;
use serde_json::{json, Value};

fn msgs(group: &str, kind: &str, old: Value, new: Value) -> Vec<String> {
    validate_status_update(group, kind, &old, &new)
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn assert_refused(group: &str, kind: &str, old: Value, new: Value, field: &str) {
    let errs = msgs(group, kind, old, new);
    assert!(
        errs.iter().any(|e| e.starts_with(field)),
        "{kind} status upstream rejects at {field} was accepted: {errs:?}"
    );
}

fn assert_accepted(group: &str, kind: &str, old: Value, new: Value) {
    let errs = msgs(group, kind, old, new);
    assert!(errs.is_empty(), "{kind} status upstream accepts: {errs:?}");
}

const TS: &str = "2024-01-01T00:00:00Z";
const FLOWCONTROL: &str = "flowcontrol.apiserver.k8s.io";

#[test]
fn pod_status_ips_must_be_consistent_so_dual_stack_readers_never_see_half_set_ips() {
    assert_refused(
        "",
        "Pod",
        json!({"status": {}}),
        json!({"status": {"podIP": "10.0.0.1"}}),
        "status.podIPs",
    );
    assert_refused(
        "",
        "Pod",
        json!({"status": {}}),
        json!({"status": {"podIP": "10.0.0.1",
            "podIPs": [{"ip": "10.0.0.1"}, {"ip": "10.0.0.2"}]}}),
        "status.podIPs",
    );
    assert_refused(
        "",
        "Pod",
        json!({"status": {"qosClass": "Guaranteed"}}),
        json!({"status": {"qosClass": "Burstable"}}),
        "status.qosClass",
    );
    assert_accepted(
        "",
        "Pod",
        json!({"status": {"qosClass": "Guaranteed"}}),
        json!({"status": {"podIP": "10.0.0.1", "podIPs": [{"ip": "10.0.0.1"}],
            "hostIP": "192.168.0.2", "hostIPs": [{"ip": "192.168.0.2"}],
            "conditions": [{"type": "Ready", "status": "True"}]}}),
    );
}

#[test]
fn node_status_with_negative_allocatable_or_duplicate_addresses_is_refused_before_the_scheduler_sees_it(
) {
    assert_refused(
        "",
        "Node",
        json!({}),
        json!({"status": {"allocatable": {"memory": "-1Gi"}}}),
        "status.allocatable.memory",
    );
    assert_refused(
        "",
        "Node",
        json!({}),
        json!({"status": {"addresses": [
            {"type": "InternalIP", "address": "10.0.0.1"},
            {"type": "InternalIP", "address": "10.0.0.1"}]}}),
        "status.addresses[1]",
    );
    assert_accepted(
        "",
        "Node",
        json!({}),
        json!({"status": {"capacity": {"cpu": "4", "memory": "8Gi", "pods": "110"},
            "addresses": [{"type": "InternalIP", "address": "10.0.0.1"},
                          {"type": "Hostname", "address": "n1"}]}}),
    );
}

#[test]
fn namespace_phase_must_follow_deletion_timestamp_so_kubectl_never_shows_a_contradiction() {
    assert_refused(
        "",
        "Namespace",
        json!({}),
        json!({"metadata": {}, "status": {"phase": "Terminating"}}),
        "status.Phase",
    );
    assert_refused(
        "",
        "Namespace",
        json!({}),
        json!({"metadata": {"deletionTimestamp": TS}, "status": {"phase": "Active"}}),
        "status.Phase",
    );
    assert_accepted(
        "",
        "Namespace",
        json!({}),
        json!({"metadata": {"deletionTimestamp": TS}, "status": {"phase": "Terminating"}}),
    );
}

#[test]
fn persistent_volume_status_is_accepted_because_upstream_validates_only_its_metadata() {
    assert_accepted(
        "",
        "PersistentVolume",
        json!({}),
        json!({"status": {"phase": "Bound"}}),
    );
}

#[test]
fn pvc_status_with_negative_capacity_is_refused_so_volume_expansion_never_records_it() {
    let spec = json!({"accessModes": ["ReadWriteOnce"]});
    assert_refused(
        "",
        "PersistentVolumeClaim",
        json!({}),
        json!({"spec": spec, "status": {"capacity": {"storage": "-1Gi"}}}),
        "status.capacity[storage]",
    );
    assert_accepted(
        "",
        "PersistentVolumeClaim",
        json!({}),
        json!({"spec": spec, "status": {"phase": "Bound", "capacity": {"storage": "1Gi"}}}),
    );
}

#[test]
fn service_status_ingress_is_refused_on_a_cluster_ip_service_and_for_a_bad_ip() {
    assert_refused(
        "",
        "Service",
        json!({}),
        json!({"spec": {"type": "ClusterIP"},
            "status": {"loadBalancer": {"ingress": [{"ip": "203.0.113.1"}]}}}),
        "status.loadBalancer.ingress",
    );
    assert_refused(
        "",
        "Service",
        json!({}),
        json!({"spec": {"type": "LoadBalancer"},
            "status": {"loadBalancer": {"ingress": [{"ip": "not-an-ip"}]}}}),
        "status.loadBalancer.ingress[0].ip",
    );
    assert_accepted(
        "",
        "Service",
        json!({}),
        json!({"spec": {"type": "LoadBalancer"},
            "status": {"loadBalancer": {"ingress": [{"ip": "203.0.113.1", "ipMode": "VIP"}]}}}),
    );
}

#[test]
fn resource_quota_status_with_negative_used_is_refused_so_admission_never_reads_it() {
    assert_refused(
        "",
        "ResourceQuota",
        json!({}),
        json!({"status": {"used": {"pods": "-1"}}}),
        "status.used[pods]",
    );
    assert_accepted(
        "",
        "ResourceQuota",
        json!({}),
        json!({"status": {"hard": {"pods": "10"}, "used": {"pods": "1"}}}),
    );
}

#[test]
fn deployment_status_cannot_report_more_ready_than_replicas_or_decrement_collision_count() {
    assert_refused(
        "apps",
        "Deployment",
        json!({}),
        json!({"status": {"replicas": 1, "readyReplicas": 2}}),
        "status.readyReplicas",
    );
    assert_refused(
        "apps",
        "Deployment",
        json!({"status": {"collisionCount": 3}}),
        json!({"status": {"collisionCount": 2}}),
        "status.collisionCount",
    );
    assert_accepted(
        "apps",
        "Deployment",
        json!({"status": {"collisionCount": 1}}),
        json!({"status": {"replicas": 3, "updatedReplicas": 3, "readyReplicas": 3,
            "availableReplicas": 3, "collisionCount": 1}}),
    );
}

#[test]
fn replica_set_status_cannot_report_more_available_than_ready() {
    assert_refused(
        "apps",
        "ReplicaSet",
        json!({}),
        json!({"status": {"replicas": 3, "readyReplicas": 1, "availableReplicas": 2}}),
        "status.availableReplicas",
    );
    assert_accepted(
        "apps",
        "ReplicaSet",
        json!({}),
        json!({"status": {"replicas": 3, "fullyLabeledReplicas": 3, "readyReplicas": 2,
            "availableReplicas": 2}}),
    );
}

#[test]
fn stateful_set_status_cannot_report_a_negative_count_or_current_above_replicas() {
    assert_refused(
        "apps",
        "StatefulSet",
        json!({}),
        json!({"status": {"replicas": -1}}),
        "status.replicas",
    );
    assert_refused(
        "apps",
        "StatefulSet",
        json!({}),
        json!({"status": {"replicas": 1, "currentReplicas": 2}}),
        "status.currentReplicas",
    );
    assert_accepted(
        "apps",
        "StatefulSet",
        json!({}),
        json!({"status": {"replicas": 2, "readyReplicas": 2, "currentReplicas": 2,
            "updatedReplicas": 2, "availableReplicas": 2}}),
    );
}

#[test]
fn daemon_set_status_cannot_report_a_negative_scheduled_count() {
    assert_refused(
        "apps",
        "DaemonSet",
        json!({}),
        json!({"status": {"numberReady": -1}}),
        "status.numberReady",
    );
    assert_accepted(
        "apps",
        "DaemonSet",
        json!({}),
        json!({"status": {"currentNumberScheduled": 2, "desiredNumberScheduled": 2,
            "numberReady": 2}}),
    );
}

#[test]
fn hpa_status_cannot_report_negative_desired_replicas() {
    assert_refused(
        "autoscaling",
        "HorizontalPodAutoscaler",
        json!({}),
        json!({"status": {"desiredReplicas": -1}}),
        "status.desiredReplicas",
    );
    assert_accepted(
        "autoscaling",
        "HorizontalPodAutoscaler",
        json!({}),
        json!({"status": {"currentReplicas": 2, "desiredReplicas": 3}}),
    );
}

#[test]
fn ingress_status_hostname_must_be_a_dns_name_not_an_ip() {
    assert_refused(
        "networking.k8s.io",
        "Ingress",
        json!({}),
        json!({"status": {"loadBalancer": {"ingress": [{"hostname": "10.0.0.1"}]}}}),
        "status.loadBalancer.ingress[0].hostname",
    );
    assert_accepted(
        "networking.k8s.io",
        "Ingress",
        json!({}),
        json!({"status": {"loadBalancer": {"ingress": [{"ip": "10.0.0.1"},
            {"hostname": "lb.example.com"}]}}}),
    );
}

#[test]
fn pdb_status_conditions_need_a_reason_and_counters_cannot_be_negative() {
    assert_refused(
        "policy",
        "PodDisruptionBudget",
        json!({}),
        json!({"status": {"conditions": [{"type": "DisruptionAllowed", "status": "True"}]}}),
        "status.conditions[0].reason",
    );
    assert_refused(
        "policy",
        "PodDisruptionBudget",
        json!({}),
        json!({"status": {"disruptionsAllowed": -1}}),
        "status.disruptionsAllowed",
    );
    assert_accepted(
        "policy",
        "PodDisruptionBudget",
        json!({}),
        json!({"status": {"disruptionsAllowed": 1, "currentHealthy": 3, "desiredHealthy": 2,
            "expectedPods": 3,
            "conditions": [{"type": "DisruptionAllowed", "status": "True",
                "reason": "SufficientPods", "lastTransitionTime": TS}]}}),
    );
}

#[test]
fn priority_level_status_conditions_must_have_a_type_and_no_duplicates() {
    assert_refused(
        FLOWCONTROL,
        "PriorityLevelConfiguration",
        json!({}),
        json!({"status": {"conditions": [{"status": "True"}]}}),
        "status.conditions[0].type",
    );
    assert_refused(
        FLOWCONTROL,
        "PriorityLevelConfiguration",
        json!({}),
        json!({"status": {"conditions": [{"type": "A"}, {"type": "A"}]}}),
        "status.conditions[1].type",
    );
    assert_accepted(
        FLOWCONTROL,
        "PriorityLevelConfiguration",
        json!({}),
        json!({"status": {"conditions": [{"type": "A"}, {"type": "B"}]}}),
    );
}

#[test]
fn flow_schema_status_conditions_must_have_a_type_and_no_duplicates() {
    assert_refused(
        FLOWCONTROL,
        "FlowSchema",
        json!({}),
        json!({"status": {"conditions": [{"type": "Dangling"}, {"type": "Dangling"}]}}),
        "status.conditions[1].type",
    );
    assert_accepted(
        FLOWCONTROL,
        "FlowSchema",
        json!({}),
        json!({"status": {"conditions": [{"type": "Dangling", "status": "False"}]}}),
    );
}

#[test]
fn validating_admission_policy_status_conditions_need_a_valid_status_value() {
    let group = "admissionregistration.k8s.io";
    assert_refused(
        group,
        "ValidatingAdmissionPolicy",
        json!({}),
        json!({"status": {"conditions": [{"type": "Ready", "status": "Maybe",
            "reason": "R", "lastTransitionTime": TS}]}}),
        "status.conditions[0].status",
    );
    assert_refused(
        group,
        "ValidatingAdmissionPolicy",
        json!({}),
        json!({"status": {"typeChecking": {"expressionWarnings": [{"fieldRef": "spec.x"}]}}}),
        "status.typeChecking.expressionWarnings[0].warning",
    );
    assert_accepted(
        group,
        "ValidatingAdmissionPolicy",
        json!({}),
        json!({"status": {"observedGeneration": 1, "conditions": [{"type": "TypeChecked",
            "status": "True", "reason": "Passed", "lastTransitionTime": TS}]}}),
    );
}

#[test]
fn resource_claim_reserved_for_needs_an_allocation_and_allocation_is_immutable() {
    let group = "resource.k8s.io";
    let consumer = json!({"resource": "pods", "name": "p", "uid": "u1"});
    assert_refused(
        group,
        "ResourceClaim",
        json!({}),
        json!({"status": {"reservedFor": [consumer]}}),
        "status.reservedFor",
    );
    assert_refused(
        group,
        "ResourceClaim",
        json!({"status": {"allocation": {"nodeName": "a"}}}),
        json!({"status": {"allocation": {"nodeName": "b"}}}),
        "status.allocation",
    );
    assert_accepted(
        group,
        "ResourceClaim",
        json!({}),
        json!({"status": {"allocation": {"nodeName": "a"}, "reservedFor": [consumer]}}),
    );
}

#[test]
fn custom_kinds_sharing_a_builtin_name_are_not_validated() {
    assert_accepted(
        "example.com",
        "Deployment",
        json!({}),
        json!({"status": {"replicas": -5}}),
    );
}
