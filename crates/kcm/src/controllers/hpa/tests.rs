use super::*;
use serde_json::json;

fn hpa(generation: i64) -> Hpa {
    Hpa {
        name: "web".into(),
        namespace: "ns".into(),
        generation,
        ..Default::default()
    }
}

#[test]
fn flag_defaults_are_the_upstream_kcm_ones() {
    let f = Flags::default();
    assert_eq!(f.sync_period, Duration::from_secs(15));
    assert_eq!(f.downscale_stabilization, Duration::from_secs(300));
    assert_eq!(f.tolerance, 0.1);
    assert_eq!(f.cpu_initialization_period, Duration::from_secs(300));
    assert_eq!(f.initial_readiness_delay, Duration::from_secs(30));
    assert_eq!(f.concurrent_syncs, 5);
}

#[test]
fn a_spec_change_reconciles_at_once_but_a_status_only_update_waits_for_the_resync() {
    assert_eq!(
        on_update(&hpa(1), &hpa(2)),
        Enqueue::Now,
        "a user editing minReplicas must not wait up to a resync period to see it applied"
    );
    assert_eq!(
        on_update(&hpa(2), &hpa(2)),
        Enqueue::Later,
        "the controller's own status write comes back as an update; reconciling it at once would loop"
    );
}

#[test]
fn the_cached_hpa_reads_the_fields_the_controller_acts_on() {
    let h: Hpa = serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "u", "generation": 4},
        "spec": {"scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"},
            "maxReplicas": 7,
            "metrics": [{"type": "Resource", "resource": {"name": "cpu",
                "target": {"type": "Utilization", "averageUtilization": 60}}}]},
        "status": {"currentReplicas": 2, "desiredReplicas": 3,
            "conditions": [{"type": "AbleToScale", "status": "True", "reason": "r", "message": "m"}]}
    }))
    .unwrap();
    assert_eq!((h.key().as_str(), h.generation, h.spec.max_replicas), ("ns/web", 4, 7));
    assert_eq!(h.status.desired_replicas, 3);
    assert_eq!(h.spec.metrics.len(), 1, "a dropped metric would disable scaling on it silently");
}

#[test]
fn an_hpa_with_null_lists_still_decodes_so_the_informer_never_stalls_on_it() {
    let h: Hpa = serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "ns"},
        "spec": {"maxReplicas": 3, "metrics": null,
            "behavior": {"scaleDown": {"policies": null}}},
        "status": {"currentMetrics": null, "conditions": null}
    }))
    .unwrap();
    assert!(h.spec.metrics.is_empty() && h.status.conditions.is_empty());
}

#[test]
fn the_ported_controller_name_is_the_one_go_s_controllers_flag_excludes() {
    assert_eq!(NAME, "horizontal-pod-autoscaler-controller");
    assert_eq!(
        crate::clients::service_account(NAME),
        Some("horizontal-pod-autoscaler"),
        "the per-controller token must be the SA bound to system:controller:horizontal-pod-autoscaler"
    );
}
