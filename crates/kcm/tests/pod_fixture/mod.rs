pub fn budget() -> usize {
    include_str!("../../../../scripts/conformance/kcm-pod-bytes.txt")
        .lines()
        .find(|l| !l.starts_with('#') && !l.trim().is_empty())
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Ten replicas per ReplicaSet (the 100-pod rig is 10 Deployments x 10 replicas); each ReplicaSet
/// has its own labels, owner and namespace, and pods spread over three nodes.
pub fn pod(i: usize) -> serde_json::Value {
    let set = i / 10;
    let ns = format!("bench-{}", set % 10);
    let rs = format!("web-{set}");
    serde_json::json!({
        "metadata": {
            "name": format!("{rs}-{i:05}"), "namespace": ns,
            "uid": format!("0b8e3f5a-7d1c-4c55-9b0e-{i:012}"),
            "resourceVersion": (1000 + i).to_string(),
            "creationTimestamp": "2026-11-26T00:00:00Z",
            "labels": {"app": rs, "pod-template-hash": format!("{:010x}", set * 7919)},
            "ownerReferences": [{
                "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": rs,
                "uid": format!("1c9e3f5a-7d1c-4c55-9b0e-{set:012}"),
                "controller": true, "blockOwnerDeletion": true
            }],
            "managedFields": [{"manager": "kube-controller-manager", "operation": "Update",
                "apiVersion": "v1", "fieldsType": "FieldsV1", "fieldsV1": {"f:metadata": {"f:labels": {}}}}]
        },
        "spec": {
            "nodeName": format!("bench-node-{}", i % 3),
            "containers": [
                {"name": "app", "image": "registry.k8s.io/pause:3.10",
                 "ports": [{"name": "http", "containerPort": 8080, "protocol": "TCP"}],
                 "env": [{"name": "A", "value": "1"}, {"name": "B", "value": "2"}],
                 "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}}},
                {"name": "sidecar", "image": "registry.k8s.io/pause:3.10"}
            ],
            "volumes": [{"name": "scratch", "emptyDir": {}}]
        },
        "status": {
            "phase": "Running",
            "hostIP": "192.168.104.5", "hostIPs": [{"ip": "192.168.104.5"}],
            "podIP": format!("10.244.{}.{}", i / 250 % 250, i % 250 + 2),
            "podIPs": [{"ip": format!("10.244.{}.{}", i / 250 % 250, i % 250 + 2)}],
            "startTime": "2026-11-26T00:00:00Z",
            "conditions": [
                {"type": "Initialized", "status": "True", "lastTransitionTime": "2026-11-26T00:00:00Z"},
                {"type": "Ready", "status": "True", "lastTransitionTime": "2026-11-26T00:00:03Z"},
                {"type": "ContainersReady", "status": "True", "lastTransitionTime": "2026-11-26T00:00:03Z"},
                {"type": "PodScheduled", "status": "True", "lastTransitionTime": "2026-11-26T00:00:00Z"}],
            "containerStatuses": [
                {"name": "app", "ready": true, "restartCount": 0, "started": true,
                 "image": "registry.k8s.io/pause:3.10", "imageID": "sha256:0123456789abcdef",
                 "containerID": "cri-o://0123456789abcdef0123456789abcdef",
                 "state": {"running": {"startedAt": "2026-11-26T00:00:02Z"}}},
                {"name": "sidecar", "ready": true, "restartCount": 1, "started": true,
                 "image": "registry.k8s.io/pause:3.10", "imageID": "sha256:0123456789abcdef",
                 "containerID": "cri-o://fedcba9876543210fedcba9876543210",
                 "state": {"running": {"startedAt": "2026-11-26T00:00:02Z"}},
                 "lastState": {"terminated": {"exitCode": 137, "reason": "Error"}}}]
        }
    })
}
