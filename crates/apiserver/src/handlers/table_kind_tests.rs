use super::*;
use serde_json::{json, Value};

const CREATED: &str = "2020-01-01T00:00:00Z";

fn table(group: &str, plural: &str, obj: Value) -> (Vec<String>, Vec<Value>) {
    let t = build_table(group, plural, vec![obj]);
    let names: Vec<String> = t["columnDefinitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    let cells = t["rows"][0]["cells"].as_array().unwrap().clone();
    assert_eq!(
        names.len(),
        cells.len(),
        "{plural}: every row must have one cell per column or kubectl misaligns the output"
    );
    (names, cells)
}

fn obj(name: &str, extra: Value) -> Value {
    let mut o = json!({"metadata": {"name": name, "creationTimestamp": CREATED}});
    for (k, v) in extra.as_object().unwrap() {
        o[k] = v.clone();
    }
    o
}

fn assert_age(cell: &Value, kind: &str) {
    assert!(
        cell.as_str().unwrap().ends_with('d'),
        "{kind}: AGE must be derived from creationTimestamp, got {cell}"
    );
}

#[test]
fn every_builder_marks_the_name_column_with_format_name() {
    let cases = [
        ("", "pods"),
        ("", "nodes"),
        ("apps", "deployments"),
        ("", "services"),
        ("apps", "replicasets"),
        ("apps", "statefulsets"),
        ("apps", "daemonsets"),
        ("", "namespaces"),
        ("", "configmaps"),
        ("scheduling.k8s.io", "priorityclasses"),
        ("", "secrets"),
        ("", "serviceaccounts"),
        ("batch", "jobs"),
        ("batch", "cronjobs"),
        ("", "persistentvolumeclaims"),
        ("", "persistentvolumes"),
        ("certificates.k8s.io", "certificatesigningrequests"),
        ("autoscaling", "horizontalpodautoscalers"),
        ("apiregistration.k8s.io", "apiservices"),
        ("", "limitranges"),
        ("", "podtemplates"),
        ("", "replicationcontrollers"),
        ("", "endpoints"),
        ("", "resourcequotas"),
        ("apps", "controllerrevisions"),
        ("policy", "poddisruptionbudgets"),
        ("networking.k8s.io", "ingresses"),
        ("networking.k8s.io", "ingressclasses"),
        ("networking.k8s.io", "networkpolicies"),
        ("networking.k8s.io", "servicecidrs"),
        ("networking.k8s.io", "ipaddresses"),
        ("discovery.k8s.io", "endpointslices"),
        ("rbac.authorization.k8s.io", "rolebindings"),
        ("rbac.authorization.k8s.io", "clusterrolebindings"),
        ("storage.k8s.io", "storageclasses"),
        ("storage.k8s.io", "volumeattributesclasses"),
        ("storage.k8s.io", "volumeattachments"),
        ("storage.k8s.io", "csinodes"),
        ("storage.k8s.io", "csidrivers"),
        ("storage.k8s.io", "csistoragecapacities"),
        ("node.k8s.io", "runtimeclasses"),
        ("coordination.k8s.io", "leases"),
        ("coordination.k8s.io", "leasecandidates"),
        ("flowcontrol.apiserver.k8s.io", "flowschemas"),
        (
            "flowcontrol.apiserver.k8s.io",
            "prioritylevelconfigurations",
        ),
        (
            "admissionregistration.k8s.io",
            "mutatingwebhookconfigurations",
        ),
        (
            "admissionregistration.k8s.io",
            "validatingwebhookconfigurations",
        ),
        (
            "admissionregistration.k8s.io",
            "validatingadmissionpolicies",
        ),
        ("admissionregistration.k8s.io", "mutatingadmissionpolicies"),
        (
            "admissionregistration.k8s.io",
            "validatingadmissionpolicybindings",
        ),
        (
            "admissionregistration.k8s.io",
            "mutatingadmissionpolicybindings",
        ),
        ("certificates.k8s.io", "clustertrustbundles"),
        ("certificates.k8s.io", "podcertificaterequests"),
        ("resource.k8s.io", "deviceclasses"),
        ("resource.k8s.io", "resourceclaims"),
        ("resource.k8s.io", "resourceclaimtemplates"),
        ("resource.k8s.io", "resourceslices"),
        ("resource.k8s.io", "devicetaintrules"),
    ];
    for (group, plural) in cases {
        let t = build_table(group, plural, Vec::<Value>::new());
        assert_eq!(
            t["columnDefinitions"][0]["format"], "name",
            "{plural}: kubectl needs format=name on Name to print kind/name for -o name and to link names"
        );
    }
}

#[test]
fn canonical_quantity_matches_apimachinery_string() {
    for (raw, want) in [
        ("1000m", "1"),
        ("20000m", "20"),
        ("100m", "100m"),
        ("1500m", "1500m"),
        ("0.5", "500m"),
        ("2000", "2k"),
        ("1500", "1500"),
        ("128974848", "128974848"),
        ("129M", "129M"),
        ("5G", "5G"),
        ("1E", "1E"),
        ("0", "0"),
        ("0m", "0"),
        ("-1000m", "-1"),
        ("1e3", "1e3"),
        ("1Ki", "1Ki"),
        ("1024Mi", "1Gi"),
        ("1536Mi", "1536Mi"),
        ("1.5Gi", "1536Mi"),
        ("500Mi", "500Mi"),
        ("0.5Ki", "512"),
        ("1024", "1024"),
        ("not-a-quantity", "not-a-quantity"),
        ("1e2147483647", "1e2147483647"),
        ("1e-2147483648", "1e-2147483648"),
        (
            "0.00000000000000001e-2147483648",
            "0.00000000000000001e-2147483648",
        ),
        ("1E2000000", "1E2000000"),
    ] {
        assert_eq!(
            canonical_quantity(raw),
            want,
            "{raw}: kubectl prints quantities in canonical form, so a PV/quota/HPA cell must too"
        );
    }
}

#[test]
fn pv_capacity_and_quota_cells_print_quantities_canonically() {
    let pv = obj(
        "pv",
        json!({"spec": {"capacity": {"storage": "1024Mi"}}, "status": {}}),
    );
    let (_, cells) = table("", "persistentvolumes", pv);
    assert_eq!(cells[1], "1Gi", "PV CAPACITY must be canonical");

    let quota = obj(
        "q",
        json!({"status": {
            "hard": {"cpu": "2000m", "limits.memory": "1024Mi", "pods": "10"},
            "used": {"cpu": "500m", "limits.memory": "512Mi"}
        }}),
    );
    let (names, cells) = table("", "resourcequotas", quota);
    assert_eq!(
        names,
        ["Name", "Request", "Limit", "Age"],
        "kubectl get resourcequota expects upstream's column order"
    );
    assert_eq!(
        cells[1], "cpu: 500m/2, pods: 0/10",
        "a resource without usage reads 0, and quantities are canonical"
    );
    assert_eq!(
        cells[2], "limits.memory: 512Mi/1Gi",
        "limits.* resources go to LIMIT, not REQUEST"
    );

    let numeric = obj(
        "n",
        json!({"status": {"hard": {"pods": 10, "cpu": "2"}, "used": {"pods": 3, "cpu": "1"}}}),
    );
    let (_, cells) = table("", "resourcequotas", numeric);
    assert_eq!(
        cells[1], "cpu: 1/2, pods: 3/10",
        "a JSON-number used value must print its usage, not 0, or an operator sees a full quota as empty"
    );
}

fn hpa(spec: Value, status: Value) -> String {
    let o = obj("web", json!({"spec": spec, "status": status}));
    let (_, cells) = table("autoscaling", "horizontalpodautoscalers", o);
    cells[2].as_str().unwrap().to_string()
}

/// TARGETS is the one column an operator reads to see whether metrics flow; each metric type
/// has its own branch upstream and a typo in one would only show on that type.
#[test]
fn hpa_targets_cover_every_metric_type_with_and_without_status() {
    let cases = [
        (
            "ContainerResource average value with status",
            json!({"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "app", "target": {"averageValue": "500m"}}}),
            json!({"type": "ContainerResource", "containerResource": {"name": "cpu", "current": {"averageValue": "1000m"}}}),
            "cpu: 1/500m",
        ),
        (
            "ContainerResource utilization with status",
            json!({"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "app", "target": {"averageUtilization": 80}}}),
            json!({"type": "ContainerResource", "containerResource": {"name": "cpu", "current": {"averageUtilization": 40}}}),
            "cpu: 40%/80%",
        ),
        (
            "ContainerResource utilization without status",
            json!({"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "app", "target": {"averageUtilization": 80}}}),
            Value::Null,
            "cpu: <unknown>/80%",
        ),
        (
            "ContainerResource without target utilization",
            json!({"type": "ContainerResource", "containerResource": {"name": "cpu", "container": "app", "target": {}}}),
            Value::Null,
            "cpu: <unknown>/<auto>",
        ),
        (
            "Pods with status",
            json!({"type": "Pods", "pods": {"target": {"averageValue": "1"}}}),
            json!({"type": "Pods", "pods": {"current": {"averageValue": "1500m"}}}),
            "1500m/1",
        ),
        (
            "Pods status without a value",
            json!({"type": "Pods", "pods": {"target": {"averageValue": "1"}}}),
            json!({"type": "Pods", "pods": {"current": {}}}),
            "<nil>/1",
        ),
        (
            "Object value with status",
            json!({"type": "Object", "object": {"target": {"value": "2"}}}),
            json!({"type": "Object", "object": {"current": {"value": "1000m"}}}),
            "1/2",
        ),
        (
            "Object value without status",
            json!({"type": "Object", "object": {"target": {"value": "10"}}}),
            Value::Null,
            "<unknown>/10",
        ),
        (
            "External value with status",
            json!({"type": "External", "external": {"target": {"value": "10"}}}),
            json!({"type": "External", "external": {"current": {"value": "4000m"}}}),
            "4/10",
        ),
        (
            "External value status without a value",
            json!({"type": "External", "external": {"target": {"value": "10"}}}),
            json!({"type": "External", "external": {"current": {}}}),
            "<nil>/10",
        ),
        (
            "External average value with status",
            json!({"type": "External", "external": {"target": {"averageValue": "5"}}}),
            json!({"type": "External", "external": {"current": {"averageValue": "3"}}}),
            "3/5 (avg)",
        ),
        (
            "unknown type",
            json!({"type": "Bogus"}),
            Value::Null,
            "<unknown type>",
        ),
    ];
    for (label, spec, status, want) in cases {
        let statuses = if status.is_null() {
            json!([])
        } else {
            json!([status])
        };
        assert_eq!(
            hpa(
                json!({"metrics": [spec]}),
                json!({"currentMetrics": statuses})
            ),
            want,
            "{label}"
        );
    }
}

#[test]
fn podtemplate_lists_containers_images_and_labels() {
    let o = obj(
        "tmpl",
        json!({"template": {
            "metadata": {"labels": {"b": "2", "a": "1"}},
            "spec": {"containers": [{"name": "app", "image": "nginx"}, {"name": "side", "image": "busybox"}]}
        }}),
    );
    let (names, cells) = table("", "podtemplates", o);
    assert_eq!(
        names,
        ["Name", "Containers", "Images", "Pod Labels"],
        "podtemplate columns must match upstream so kubectl output is identical"
    );
    assert_eq!(
        cells[1], "app,side",
        "containers print comma-joined in template order"
    );
    assert_eq!(
        cells[2], "nginx,busybox",
        "images print in container order, aligned with CONTAINERS"
    );
    assert_eq!(
        cells[3], "a=1,b=2",
        "labels print sorted so output is stable"
    );
}

#[test]
fn pdb_prints_budget_and_allowed_disruptions() {
    let o = obj(
        "pdb",
        json!({"spec": {"minAvailable": "50%"}, "status": {"disruptionsAllowed": 2}}),
    );
    let (names, cells) = table("policy", "poddisruptionbudgets", o);
    assert_eq!(
        names,
        [
            "Name",
            "Min Available",
            "Max Unavailable",
            "Allowed Disruptions",
            "Age"
        ],
        "PDB columns must match upstream so kubectl output is identical"
    );
    assert_eq!(cells[1], "50%", "minAvailable prints as written");
    assert_eq!(
        cells[2], "N/A",
        "an unset side reads N/A, not blank, so the operator sees which knob is in use"
    );
    assert_eq!(
        cells[3], 2,
        "ALLOWED DISRUPTIONS is the integer status.disruptionsAllowed"
    );
    assert_age(&cells[4], "pdb");
    let maxu = obj("pdb", json!({"spec": {"maxUnavailable": 1}}));
    assert_eq!(
        table("policy", "poddisruptionbudgets", maxu).1[2],
        "1",
        "an integer maxUnavailable prints as a string, like an IntOrString"
    );
}

#[test]
fn replicationcontroller_has_replica_counts_and_wide_columns() {
    let o = obj(
        "rc",
        json!({
            "spec": {"replicas": 3, "selector": {"app": "web"},
                     "template": {"spec": {"containers": [{"name": "c", "image": "i"}]}}},
            "status": {"replicas": 2, "readyReplicas": 1}
        }),
    );
    let t = build_table("", "replicationcontrollers", vec![o]);
    let cols: Vec<(&str, i64)> = t["columnDefinitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["priority"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        cols,
        [
            ("Name", 0),
            ("Desired", 0),
            ("Current", 0),
            ("Ready", 0),
            ("Age", 0),
            ("Containers", 1),
            ("Images", 1),
            ("Selector", 1)
        ],
        "CONTAINERS/IMAGES/SELECTOR must be priority 1 so only -o wide shows them"
    );
    let cells = &t["rows"][0]["cells"];
    assert_eq!(
        (&cells[1], &cells[2], &cells[3]),
        (&json!(3), &json!(2), &json!(1)),
        "DESIRED/CURRENT/READY come from spec.replicas, status.replicas, status.readyReplicas"
    );
    assert_eq!(
        (&cells[5], &cells[6], &cells[7]),
        (&json!("c"), &json!("i"), &json!("app=web")),
        "wide cells are containers, images, and the formatted selector map"
    );
}

#[test]
fn endpoints_cell_follows_upstream_format_endpoints() {
    let ep = |subsets: Value| {
        table("", "endpoints", obj("ep", json!({"subsets": subsets}))).1[1].clone()
    };
    assert_eq!(
        ep(json!([])),
        "<none>",
        "a service with no ready pods reads <none>"
    );
    assert_eq!(
        ep(
            json!([{"addresses": [{"ip": "10.0.0.1"}, {"ip": "10.0.0.2"}], "ports": [{"port": 80}]}])
        ),
        "10.0.0.1:80,10.0.0.2:80",
        "each address pairs with each port, comma-joined"
    );
    assert_eq!(
        ep(json!([{"addresses": [{"ip": "10.0.0.1"}]}])),
        "10.0.0.1",
        "headless without ports prints bare IPs"
    );
    assert_eq!(
        ep(json!([{"addresses": [{"ip": "fd00::1"}], "ports": [{"port": 443}]}])),
        "[fd00::1]:443",
        "IPv6 must be bracketed like net.JoinHostPort"
    );
    let five: Vec<Value> = (1..=5)
        .map(|i| json!({"ip": format!("10.0.0.{i}")}))
        .collect();
    assert_eq!(
        ep(json!([{"addresses": five, "ports": [{"port": 80}]}])),
        "10.0.0.1:80,10.0.0.2:80,10.0.0.3:80 + 2 more...",
        "only three endpoints fit; the rest are counted"
    );
}

#[test]
fn event_core_and_events_k8s_io_shapes_print_like_upstream() {
    let core = obj(
        "ev.1",
        json!({
            "type": "Warning", "reason": "BackOff", "message": "  restarting  ",
            "involvedObject": {"kind": "Pod", "name": "web", "fieldPath": "spec.containers{c}"},
            "source": {"component": "kubelet", "host": "node-1"},
            "firstTimestamp": CREATED, "lastTimestamp": CREATED, "count": 7
        }),
    );
    let (names, cells) = table("", "events", core);
    assert_eq!(
        names,
        [
            "Last Seen",
            "Type",
            "Reason",
            "Object",
            "Subobject",
            "Source",
            "Message",
            "First Seen",
            "Count",
            "Name"
        ],
        "event columns must match upstream so kubectl get events output is identical"
    );
    assert_eq!(cells[1], "Warning", "TYPE is the event type verbatim");
    assert_eq!(cells[3], "pod/web", "OBJECT is lower(kind)/name");
    assert_eq!(
        cells[4], "spec.containers{c}",
        "SUBOBJECT is involvedObject.fieldPath"
    );
    assert_eq!(
        cells[5], "kubelet, node-1",
        "SOURCE joins component and host like upstream"
    );
    assert_eq!(cells[6], "restarting", "message is trimmed");
    assert_eq!(cells[8], 7, "COUNT is the legacy count field");
    assert_eq!(cells[9], "ev.1", "wide NAME is metadata.name");
    let t = build_table("", "events", Vec::<Value>::new());
    assert_eq!(
        (
            &t["columnDefinitions"][9]["format"],
            &t["columnDefinitions"][9]["priority"]
        ),
        (&json!("name"), &json!(1)),
        "the wide-only Name column carries format=name"
    );

    let series = obj(
        "ev.2",
        json!({
            "type": "Normal", "reason": "Scheduled", "note": "assigned",
            "regarding": {"kind": "Pod", "name": "web"},
            "reportingController": "default-scheduler", "reportingInstance": "sched-0",
            "eventTime": CREATED, "series": {"count": 4, "lastObservedTime": CREATED}
        }),
    );
    let (_, cells) = table("events.k8s.io", "events", series);
    assert_eq!(
        cells[3], "pod/web",
        "an event written through events.k8s.io keeps regarding/note and must still print"
    );
    assert_eq!(
        cells[5], "default-scheduler, sched-0",
        "events.k8s.io SOURCE is reportingController, reportingInstance"
    );
    assert_eq!(cells[6], "assigned", "events.k8s.io MESSAGE is note");
    assert_eq!(cells[8], 4, "series.count wins over the legacy count");
    assert_age(&cells[0], "event last seen");
    assert_age(&cells[7], "event first seen from eventTime");

    let lone = obj(
        "ev.3",
        json!({"involvedObject": {"kind": "Node"}, "firstTimestamp": CREATED}),
    );
    let (_, cells) = table("", "events", lone);
    assert_eq!(
        cells[3], "node",
        "an involvedObject without a name prints just the kind"
    );
    assert_eq!(cells[8], 1, "a singleton event reads count 1");
    assert_age(&cells[0], "last seen falls back to first seen");
}

#[test]
fn controllerrevision_names_its_controller() {
    let o = obj("web-7d9", json!({"revision": 4}));
    let mut owned = o.clone();
    owned["metadata"]["ownerReferences"] = json!([{"apiVersion": "apps/v1", "kind": "StatefulSet", "name": "web", "controller": true}]);
    let (names, cells) = table("apps", "controllerrevisions", owned);
    assert_eq!(
        names,
        ["Name", "Controller", "Revision", "Age"],
        "controllerrevision columns must match upstream"
    );
    assert_eq!(
        cells[1], "statefulset.apps/web",
        "CONTROLLER is lower(kind).group/name of the controlling owner"
    );
    assert_eq!(cells[2], 4, "REVISION is the integer revision");
    assert_eq!(
        table("apps", "controllerrevisions", o).1[1],
        "<none>",
        "an unowned revision reads <none>"
    );
}

#[test]
fn ingress_prints_class_hosts_address_and_ports() {
    let o = obj(
        "ing",
        json!({
            "spec": {"ingressClassName": "nginx", "tls": [{}],
                     "rules": [{"host": "a.io"}, {"host": "b.io"}, {"host": "c.io"}, {"host": "d.io"}, {}]},
            "status": {"loadBalancer": {"ingress": [{"ip": "5.5.5.5"}, {"hostname": "lb.example"}]}}
        }),
    );
    let (names, cells) = table("networking.k8s.io", "ingresses", o);
    assert_eq!(
        names,
        ["Name", "Class", "Hosts", "Address", "Ports", "Age"],
        "ingress columns must match upstream"
    );
    assert_eq!(cells[1], "nginx", "CLASS is spec.ingressClassName");
    assert_eq!(
        cells[2], "a.io,b.io,c.io + 2 more...",
        "only three hosts fit; the rest are counted"
    );
    assert_eq!(
        cells[3], "5.5.5.5,lb.example",
        "ADDRESS lists load-balancer ips and hostnames"
    );
    assert_eq!(cells[4], "80, 443", "a TLS section opens 443 as well");
    let bare = obj("ing2", json!({"spec": {"rules": [{}]}}));
    let (_, cells) = table("networking.k8s.io", "ingresses", bare);
    assert_eq!(
        (&cells[1], &cells[2], &cells[4]),
        (&json!("<none>"), &json!("*"), &json!("80")),
        "no class reads <none>, a host-less rule reads *, no TLS opens only 80"
    );
}

#[test]
fn ingressclass_marks_default_and_prints_parameters() {
    let mut o = obj(
        "nginx",
        json!({"spec": {"controller": "k8s.io/nginx",
                        "parameters": {"apiGroup": "k8s.example.net", "kind": "IngressParameters", "name": "p"}}}),
    );
    o["metadata"]["annotations"] = json!({"ingressclass.kubernetes.io/is-default-class": "true"});
    let (names, cells) = table("networking.k8s.io", "ingressclasses", o);
    assert_eq!(
        names,
        ["Name", "Controller", "Parameters", "Age"],
        "ingressclass columns must match upstream"
    );
    assert_eq!(
        cells[0], "nginx (default)",
        "the default class is marked in NAME so users see which class is implicit"
    );
    assert_eq!(
        cells[2], "IngressParameters.k8s.example.net/p",
        "PARAMETERS is Kind.apiGroup/name"
    );
    let plain = obj("x", json!({"spec": {"controller": "c"}}));
    assert_eq!(
        table("networking.k8s.io", "ingressclasses", plain).1[2],
        "<none>",
        "a class without parameters reads <none>"
    );
}

#[test]
fn networkpolicy_prints_pod_selector_like_kubectl() {
    let sel = |s: Value| {
        table(
            "networking.k8s.io",
            "networkpolicies",
            obj("np", json!({"spec": {"podSelector": s}})),
        )
        .1[1]
            .clone()
    };
    assert_eq!(
        sel(json!({})),
        "<none>",
        "an empty selector selects every pod"
    );
    assert_eq!(
        sel(
            json!({"matchLabels": {"b": "2", "a": "1"}, "matchExpressions": [
            {"key": "tier", "operator": "In", "values": ["z", "y"]},
            {"key": "dev", "operator": "DoesNotExist"}]})
        ),
        "a=1,b=2,!dev,tier in (y,z)",
        "requirements sort by key with matchLabels and expressions interleaved, as selector.String() does"
    );
    for bad in [
        json!({"matchExpressions": [{"key": "k", "operator": "In"}]}),
        json!({"matchExpressions": [{"key": "k", "operator": "NotIn", "values": []}]}),
        json!({"matchExpressions": [{"key": "k", "operator": "Exists", "values": ["v"]}]}),
        json!({"matchExpressions": [{"key": "k", "operator": "Bogus"}]}),
    ] {
        assert_eq!(
            sel(bad.clone()),
            "<error>",
            "{bad}: upstream FormatLabelSelector prints <error> when the selector is invalid, not a synthesized requirement"
        );
    }
}

#[test]
fn servicecidr_and_ipaddress_cells() {
    let o = obj(
        "kubernetes",
        json!({"spec": {"cidrs": ["10.96.0.0/12", "fd00::/108"]}}),
    );
    let (names, cells) = table("networking.k8s.io", "servicecidrs", o);
    assert_eq!(
        names,
        ["Name", "CIDRs", "Age"],
        "servicecidr columns must match upstream"
    );
    assert_eq!(
        cells[1], "10.96.0.0/12,fd00::/108",
        "CIDRS joins both families with commas"
    );

    let ip = obj(
        "10.96.0.1",
        json!({"spec": {"parentRef": {"group": "", "resource": "Services", "namespace": "default", "name": "kubernetes"}}}),
    );
    let (names, cells) = table("networking.k8s.io", "ipaddresses", ip);
    assert_eq!(
        names,
        ["Name", "ParentRef"],
        "kubectl drops upstream's extra Age cell, so IPAddress has two columns"
    );
    assert_eq!(
        cells[1], "services/default/kubernetes",
        "PARENTREF is resource/namespace/name for a core-group parent"
    );
}

#[test]
fn endpointslice_prints_address_type_ports_and_endpoints() {
    let o = obj(
        "web-abc",
        json!({
            "addressType": "IPv4",
            "ports": [{"port": 80}, {"name": "metrics"}, {}, {"port": 9}],
            "endpoints": [{"addresses": ["10.0.0.1"]}, {"addresses": ["10.0.0.2", "10.0.0.3"]}]
        }),
    );
    let (names, cells) = table("discovery.k8s.io", "endpointslices", o);
    assert_eq!(
        names,
        ["Name", "AddressType", "Ports", "Endpoints", "Age"],
        "endpointslice columns must match upstream"
    );
    assert_eq!(cells[1], "IPv4", "ADDRESSTYPE is addressType verbatim");
    assert_eq!(
        cells[2], "80,metrics,* + 1 more...",
        "ports without number read name, unnamed read *, and only three fit"
    );
    assert_eq!(
        cells[3], "10.0.0.1,10.0.0.2,10.0.0.3",
        "ENDPOINTS flattens addresses across endpoints"
    );
    let empty = obj("e", json!({"addressType": "IPv6"}));
    let (_, cells) = table("discovery.k8s.io", "endpointslices", empty);
    assert_eq!(
        (&cells[2], &cells[3]),
        (&json!("<unset>"), &json!("<unset>")),
        "an empty ports/endpoints list reads <unset>"
    );
}

#[test]
fn rolebinding_prints_role_and_wide_subject_lists() {
    let mut o = obj(
        "rb",
        json!({
            "roleRef": {"kind": "ClusterRole", "name": "admin"},
            "subjects": [
                {"kind": "User", "name": "alice"}, {"kind": "User", "name": "bob"},
                {"kind": "Group", "name": "devs"},
                {"kind": "ServiceAccount", "namespace": "ns", "name": "sa"}]
        }),
    );
    let t = build_table("rbac.authorization.k8s.io", "rolebindings", vec![o.clone()]);
    let wide: Vec<(&str, i64)> = t["columnDefinitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["priority"].as_i64().unwrap()))
        .collect();
    assert_eq!(
        wide,
        [
            ("Name", 0),
            ("Role", 0),
            ("Age", 0),
            ("Users", 1),
            ("Groups", 1),
            ("ServiceAccounts", 1)
        ],
        "USERS/GROUPS/SERVICEACCOUNTS must be priority 1 so only -o wide shows them"
    );
    let cells = &t["rows"][0]["cells"];
    assert_eq!(
        cells[1], "ClusterRole/admin",
        "ROLE is Kind/name of roleRef"
    );
    assert_eq!(
        cells[3], "alice, bob",
        "wide USERS joins User subjects with a comma and space"
    );
    assert_eq!(cells[4], "devs", "wide GROUPS lists Group subjects");
    assert_eq!(cells[5], "ns/sa", "wide SERVICEACCOUNTS is namespace/name");
    o["metadata"]["name"] = json!("crb");
    let (names, _) = table("rbac.authorization.k8s.io", "clusterrolebindings", o);
    assert_eq!(
        names.len(),
        6,
        "ClusterRoleBinding shares the six-column shape"
    );
}

#[test]
fn storageclass_marks_only_the_newest_default_in_a_list() {
    let sc = |name: &str, created: &str, default: bool| {
        let mut o = obj(name, json!({"provisioner": "p"}));
        o["metadata"]["creationTimestamp"] = json!(created);
        if default {
            o["metadata"]["annotations"] =
                json!({"storageclass.kubernetes.io/is-default-class": "true"});
        }
        o
    };
    let items = vec![
        sc("old", "2020-01-01T00:00:00Z", true),
        sc("new", "2021-01-01T00:00:00Z", true),
        sc("plain", "2022-01-01T00:00:00Z", false),
    ];
    let t = build_table("storage.k8s.io", "storageclasses", items.clone());
    let names: Vec<&Value> = (0..3).map(|i| &t["rows"][i]["cells"][0]).collect();
    assert_eq!(
        names,
        [&json!("old"), &json!("new (default)"), &json!("plain")],
        "when several classes are annotated default only the newest is effective"
    );
    let cells = &t["rows"][1]["cells"];
    assert_eq!(
        (&cells[2], &cells[3], &cells[4]),
        (&json!("Delete"), &json!("Immediate"), &json!(false)),
        "unset policy fields print their defaults"
    );
    let single = build_object_table("storage.k8s.io", "storageclasses", items[1].clone());
    assert_eq!(
        single["rows"][0]["cells"][0], "new",
        "upstream's single-object printer has no default marker"
    );
    let names: Vec<&str> = t["columnDefinitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Name",
            "Provisioner",
            "ReclaimPolicy",
            "VolumeBindingMode",
            "AllowVolumeExpansion",
            "Age"
        ],
        "storageclass columns must match upstream"
    );
}

#[test]
fn column_descriptions_are_the_upstream_swagger_doc_text() {
    let desc = |group: &str, plural: &str, column: &str| -> String {
        let t = build_table(group, plural, Vec::<Value>::new());
        t["columnDefinitions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == column)
            .unwrap()["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        desc("", "events", "Type"),
        "Type of this event (Normal, Warning), new types could be added in the future",
        "clients reading Table columnDefinitions must see upstream's SwaggerDoc text, not a paraphrase"
    );
    assert!(
        desc("", "replicationcontrollers", "Desired")
            .starts_with("Replicas is the number of desired replicas."),
        "RC Desired must carry ReplicationControllerSpec.replicas doc"
    );
    assert_eq!(
        desc("rbac.authorization.k8s.io", "clusterrolebindings", "Users"),
        "Users in the clusterRoleBinding",
        "upstream names the kind in camelCase in the wide-column description"
    );
    assert_eq!(
        desc("rbac.authorization.k8s.io", "rolebindings", "Groups"),
        "Groups in the roleBinding",
        "upstream names the kind in camelCase in the wide-column description"
    );
    assert!(
        desc("rbac.authorization.k8s.io", "clusterrolebindings", "Role")
            .starts_with("roleRef can only reference a ClusterRole"),
        "ClusterRoleBinding Role must carry the v1beta1 ClusterRoleBinding.roleRef doc"
    );
}

#[test]
fn storage_driver_attachment_and_capacity_cells() {
    let vac = obj("gold", json!({"driverName": "csi.example"}));
    let (names, cells) = table("storage.k8s.io", "volumeattributesclasses", vac);
    assert_eq!(
        names,
        ["Name", "DriverName", "Age"],
        "volumeattributesclass columns must match upstream"
    );
    assert_eq!(cells[1], "csi.example", "DRIVERNAME is spec driverName");

    let va = obj(
        "va",
        json!({"spec": {"attacher": "csi.example", "nodeName": "n1",
                        "source": {"persistentVolumeName": "pv1"}}, "status": {"attached": true}}),
    );
    let t = build_table("storage.k8s.io", "volumeattachments", vec![va]);
    assert_eq!(
        t["columnDefinitions"][1]["format"], "name",
        "upstream marks Attacher format=name as well"
    );
    assert_eq!(
        t["rows"][0]["cells"].as_array().unwrap()[..5],
        [
            json!("va"),
            json!("csi.example"),
            json!("pv1"),
            json!("n1"),
            json!(true)
        ],
        "volumeattachment cells are name, attacher, PV, node, attached in upstream order"
    );

    let node = obj("n1", json!({"spec": {"drivers": [{}, {}]}}));
    let (names, cells) = table("storage.k8s.io", "csinodes", node);
    assert_eq!(
        (names.as_slice(), &cells[1]),
        (
            &["Name".to_string(), "Drivers".into(), "Age".into()][..],
            &json!(2)
        ),
        "csinode DRIVERS counts registered drivers"
    );

    let cap = obj(
        "cap",
        json!({"storageClassName": "fast", "capacity": "1024Mi"}),
    );
    let (names, cells) = table("storage.k8s.io", "csistoragecapacities", cap);
    assert_eq!(
        names,
        ["Name", "StorageClassName", "Capacity"],
        "csistoragecapacity has no Age column upstream"
    );
    assert_eq!(cells[2], "1Gi", "CAPACITY is a canonical quantity");
    let unset = obj("cap", json!({"storageClassName": "fast"}));
    assert_eq!(
        table("storage.k8s.io", "csistoragecapacities", unset).1[2],
        "<unset>",
        "an unreported capacity reads <unset>"
    );
}

#[test]
fn csidriver_prints_defaults_for_unset_flags() {
    let (names, cells) = table(
        "storage.k8s.io",
        "csidrivers",
        obj("d", json!({"spec": {}})),
    );
    assert_eq!(
        names,
        [
            "Name",
            "AttachRequired",
            "PodInfoOnMount",
            "StorageCapacity",
            "TokenRequests",
            "RequiresRepublish",
            "Modes",
            "Age"
        ],
        "csidriver columns must match upstream"
    );
    assert_eq!(
        cells[1..7],
        [
            json!(true),
            json!(false),
            json!(false),
            json!("<unset>"),
            json!(false),
            json!("<none>")
        ],
        "attachRequired defaults true, everything else false/unset"
    );
    let full = obj(
        "d",
        json!({"spec": {"attachRequired": false, "podInfoOnMount": true,
                        "tokenRequests": [{"audience": "a"}, {"audience": "b"}],
                        "volumeLifecycleModes": ["Persistent", "Ephemeral"]}}),
    );
    let (_, cells) = table("storage.k8s.io", "csidrivers", full);
    assert_eq!(
        cells[4], "a,b",
        "TOKENREQUESTS lists the requested audiences"
    );
    assert_eq!(
        cells[6], "Persistent,Ephemeral",
        "MODES lists volumeLifecycleModes in order"
    );
}

// ---- API groups: node, coordination, flowcontrol, admissionregistration, certificates,
// ---- resource, storagemigration

#[test]
fn runtimeclass_and_lease_cells() {
    let (names, cells) = table(
        "node.k8s.io",
        "runtimeclasses",
        obj("gvisor", json!({"handler": "runsc"})),
    );
    assert_eq!(
        names,
        ["Name", "Handler", "Age"],
        "runtimeclass columns must match upstream"
    );
    assert_eq!(cells[1], "runsc", "HANDLER is the handler field");

    let (names, cells) = table(
        "coordination.k8s.io",
        "leases",
        obj(
            "kube-scheduler",
            json!({"spec": {"holderIdentity": "node-1_abc"}}),
        ),
    );
    assert_eq!(
        names,
        ["Name", "Holder", "Age"],
        "lease columns must match upstream"
    );
    assert_eq!(cells[1], "node-1_abc", "HOLDER is spec.holderIdentity");
    assert_eq!(
        table(
            "coordination.k8s.io",
            "leases",
            obj("l", json!({"spec": {}}))
        )
        .1[1],
        "",
        "a released lease has an empty holder"
    );

    let lc = obj(
        "lc",
        json!({"spec": {"leaseName": "ctl", "binaryVersion": "1.37.0", "emulationVersion": "1.36.0"}}),
    );
    let (names, cells) = table("coordination.k8s.io", "leasecandidates", lc);
    assert_eq!(
        names,
        [
            "Name",
            "LeaseName",
            "BinaryVersion",
            "EmulationVersion",
            "Age"
        ],
        "leasecandidate columns must match upstream"
    );
    assert_eq!(cells[2], "1.37.0", "BINARYVERSION is spec.binaryVersion");
    assert_eq!(
        cells[3], "1.36.0",
        "EMULATIONVERSION is spec.emulationVersion"
    );

    let bare = obj(
        "lc",
        json!({"spec": {"leaseName": "ctl", "binaryVersion": "1.37.0"}}),
    );
    let (_, cells) = table("coordination.k8s.io", "leasecandidates", bare);
    assert_eq!(
        cells[3], "",
        "emulationVersion is optional: unset must print an empty string like upstream, not null, which kubectl renders as <nil>"
    );
}

#[test]
fn flowschema_list_is_sorted_by_precedence_and_flags_dangling_priority_levels() {
    let fs = |name: &str, precedence: i64| {
        obj(
            name,
            json!({"spec": {"matchingPrecedence": precedence, "priorityLevelConfiguration": {"name": "global-default"},
                            "distinguisherMethod": {"type": "ByUser"}},
                   "status": {"conditions": [{"type": "Dangling", "status": "False"}]}}),
        )
    };
    let t = build_table(
        "flowcontrol.apiserver.k8s.io",
        "flowschemas",
        vec![fs("b", 100), fs("z", 1), fs("a", 100)],
    );
    let order: Vec<&str> = (0..3)
        .map(|i| t["rows"][i]["cells"][0].as_str().unwrap())
        .collect();
    assert_eq!(
        order,
        ["z", "a", "b"],
        "kubectl lists FlowSchemas by matching precedence then name"
    );
    let names: Vec<&str> = t["columnDefinitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "Name",
            "PriorityLevel",
            "MatchingPrecedence",
            "DistinguisherMethod",
            "Age",
            "MissingPL"
        ],
        "flowschema columns must match upstream"
    );
    let cells = &t["rows"][0]["cells"];
    assert_eq!(
        cells[1], "global-default",
        "PRIORITYLEVEL is the referenced name"
    );
    assert_eq!(cells[2], 1, "MATCHINGPRECEDENCE is the integer precedence");
    assert_eq!(cells[3], "ByUser", "DISTINGUISHERMETHOD is the method type");
    assert_eq!(
        cells[5], "False",
        "MISSINGPL is the Dangling condition status"
    );
    let bare = obj("f", json!({"spec": {"matchingPrecedence": 5}}));
    let (_, cells) = table("flowcontrol.apiserver.k8s.io", "flowschemas", bare);
    assert_eq!(
        (&cells[3], &cells[5]),
        (&json!("<none>"), &json!("?")),
        "no distinguisher reads <none>; no Dangling condition reads ?"
    );
}

#[test]
fn prioritylevelconfiguration_prints_queuing_or_none_for_exempt() {
    let limited = obj(
        "workload-low",
        json!({"spec": {"type": "Limited", "limited": {"nominalConcurrencyShares": 100,
            "limitResponse": {"type": "Queue", "queuing": {"queues": 128, "handSize": 6, "queueLengthLimit": 50}}}}}),
    );
    let (names, cells) = table(
        "flowcontrol.apiserver.k8s.io",
        "prioritylevelconfigurations",
        limited,
    );
    assert_eq!(
        names,
        [
            "Name",
            "Type",
            "NominalConcurrencyShares",
            "Queues",
            "HandSize",
            "QueueLengthLimit",
            "Age"
        ],
        "prioritylevelconfiguration columns must match upstream"
    );
    assert_eq!(
        cells[1..6],
        [
            json!("Limited"),
            json!(100),
            json!(128),
            json!(6),
            json!(50)
        ],
        "a queuing level prints its shares and queue parameters"
    );
    let reject = obj(
        "reject",
        json!({"spec": {"type": "Limited", "limited": {"nominalConcurrencyShares": 5,
            "limitResponse": {"type": "Reject"}}}}),
    );
    let (_, cells) = table(
        "flowcontrol.apiserver.k8s.io",
        "prioritylevelconfigurations",
        reject,
    );
    assert_eq!(
        cells[1..6],
        [
            json!("Limited"),
            json!(5),
            json!("<none>"),
            json!("<none>"),
            json!("<none>")
        ],
        "a Limited level that rejects has shares but no queuing, so queue columns read <none>"
    );
    let exempt = obj("exempt", json!({"spec": {"type": "Exempt"}}));
    let (_, cells) = table(
        "flowcontrol.apiserver.k8s.io",
        "prioritylevelconfigurations",
        exempt,
    );
    assert_eq!(
        cells[2..6],
        [
            json!("<none>"),
            json!("<none>"),
            json!("<none>"),
            json!("<none>")
        ],
        "an Exempt level has no limit, so every limit column reads <none>"
    );
}

#[test]
fn admission_registration_cells() {
    let wh = obj("hooks", json!({"webhooks": [{}, {}, {}]}));
    for plural in [
        "mutatingwebhookconfigurations",
        "validatingwebhookconfigurations",
    ] {
        let (names, cells) = table("admissionregistration.k8s.io", plural, wh.clone());
        assert_eq!(
            names,
            ["Name", "Webhooks", "Age"],
            "{plural}: webhook configuration columns must match upstream"
        );
        assert_eq!(cells[1], 3, "{plural}: WEBHOOKS counts registered webhooks");
    }

    let vap = obj(
        "p",
        json!({"spec": {"validations": [{}, {}], "paramKind": {"apiVersion": "v1", "kind": "ConfigMap"}}}),
    );
    let (names, cells) = table(
        "admissionregistration.k8s.io",
        "validatingadmissionpolicies",
        vap,
    );
    assert_eq!(
        names,
        ["Name", "Validations", "ParamKind", "Age"],
        "validatingadmissionpolicy columns must match upstream"
    );
    assert_eq!(
        (&cells[1], &cells[2]),
        (&json!(2), &json!("v1/ConfigMap")),
        "VALIDATIONS counts rules; PARAMKIND is apiVersion/kind"
    );
    let map = obj("p", json!({"spec": {"mutations": [{}]}}));
    let (names, cells) = table(
        "admissionregistration.k8s.io",
        "mutatingadmissionpolicies",
        map,
    );
    assert_eq!(
        names[1], "Mutations",
        "the mutating policy names its count column MUTATIONS"
    );
    assert_eq!(
        (&cells[1], &cells[2]),
        (&json!(1), &json!("<unset>")),
        "a policy without paramKind reads <unset>"
    );
}

#[test]
fn admission_policy_binding_param_ref_forms() {
    let param = |param_ref: Value| {
        table(
            "admissionregistration.k8s.io",
            "validatingadmissionpolicybindings",
            obj(
                "b",
                json!({"spec": {"policyName": "pol", "paramRef": param_ref}}),
            ),
        )
        .1[2]
            .clone()
    };
    assert_eq!(
        param(json!({"name": "cfg", "namespace": "ns"})),
        "ns/cfg",
        "a namespaced param prints namespace/name"
    );
    assert_eq!(
        param(json!({"name": "cfg"})),
        "*/cfg",
        "an unnamespaced param could be cluster-scoped, so upstream prints a wildcard namespace"
    );
    assert_eq!(
        param(json!({"selector": {"matchLabels": {"a": "1"}}})),
        "&LabelSelector{MatchLabels:map[string]string{a: 1,},MatchExpressions:[]LabelSelectorRequirement{},}",
        "a selector-only paramRef prints the protobuf String() form upstream uses"
    );
    assert_eq!(
        param(json!({"selector": {"matchExpressions": [
            {"key": "tier", "operator": "In", "values": ["a", "b"]},
            {"key": "dev", "operator": "Exists"}]}})),
        "&LabelSelector{MatchLabels:map[string]string{},MatchExpressions:[]LabelSelectorRequirement{LabelSelectorRequirement{Key:tier,Operator:In,Values:[a b],},LabelSelectorRequirement{Key:dev,Operator:Exists,Values:[],},},}",
        "matchExpressions print as LabelSelectorRequirement structs with space-separated values, in declared order"
    );
    assert_eq!(
        param(json!({})),
        "<unset>",
        "a paramRef with neither name nor selector reads <unset>"
    );
    let (names, cells) = table(
        "admissionregistration.k8s.io",
        "mutatingadmissionpolicybindings",
        obj("b", json!({"spec": {"policyName": "pol"}})),
    );
    assert_eq!(
        names,
        ["Name", "PolicyName", "ParamRef", "Age"],
        "mutatingadmissionpolicybinding columns must match upstream"
    );
    assert_eq!(
        (&cells[1], &cells[2]),
        (&json!("pol"), &json!("<unset>")),
        "POLICYNAME is spec.policyName"
    );
    let mutating = obj(
        "b",
        json!({"spec": {"policyName": "pol", "paramRef": {"selector": {
            "matchLabels": {"z": "1", "a": "2"},
            "matchExpressions": [{"key": "k", "operator": "NotIn", "values": ["v"]}]}}}}),
    );
    let (_, cells) = table(
        "admissionregistration.k8s.io",
        "mutatingadmissionpolicybindings",
        mutating,
    );
    assert_eq!(
        cells[2],
        "&LabelSelector{MatchLabels:map[string]string{a: 2,z: 1,},MatchExpressions:[]LabelSelectorRequirement{LabelSelectorRequirement{Key:k,Operator:NotIn,Values:[v],},},}",
        "the mutating binding shares the selector rendering, with matchLabels sorted by key"
    );
    let (_, cells) = table(
        "admissionregistration.k8s.io",
        "validatingadmissionpolicybindings",
        obj("b", json!({"spec": {}})),
    );
    assert_eq!(
        cells[1], "",
        "policyName is optional: unset must print an empty string like upstream, not null"
    );
}

#[test]
fn certificates_kinds_print_signer_and_request_state() {
    let (names, cells) = table(
        "certificates.k8s.io",
        "clustertrustbundles",
        obj("b", json!({"spec": {"signerName": "example.com/sig"}})),
    );
    assert_eq!(
        names,
        ["Name", "SignerName"],
        "clustertrustbundle has no Age column upstream"
    );
    assert_eq!(cells[1], "example.com/sig", "SIGNERNAME is spec.signerName");
    assert_eq!(
        table(
            "certificates.k8s.io",
            "clustertrustbundles",
            obj("b", json!({"spec": {}}))
        )
        .1[1],
        "<none>",
        "a bundle without a signer reads <none>"
    );

    let pcr = |conds: Value| {
        obj(
            "r",
            json!({"spec": {"podName": "p", "serviceAccountName": "sa", "nodeName": "n", "signerName": "s",
                            "unverifiedUserAnnotations": {"k": "v"}},
                   "status": {"conditions": conds}}),
        )
    };
    let (names, cells) = table(
        "certificates.k8s.io",
        "podcertificaterequests",
        pcr(json!([])),
    );
    assert_eq!(
        names,
        [
            "Name",
            "PodName",
            "ServiceAccountName",
            "NodeName",
            "SignerName",
            "State",
            "UnverifiedUserAnnotations"
        ],
        "podcertificaterequest columns must match upstream"
    );
    assert_eq!(
        (&cells[5], &cells[6]),
        (&json!("Pending"), &json!("k=v")),
        "no terminal condition means Pending; annotations print as k=v"
    );
    for (conds, want) in [
        (json!([{"type": "Denied"}]), "Denied"),
        (json!([{"type": "Issued", "status": "True"}]), "Issued"),
        (json!([{"type": "Failed", "status": "True"}]), "Failed"),
        (json!([{"type": "Issued"}, {"type": "Failed"}]), "Failed"),
    ] {
        let (_, cells) = table(
            "certificates.k8s.io",
            "podcertificaterequests",
            pcr(conds.clone()),
        );
        assert_eq!(
            cells[5], want,
            "{conds}: STATE is the last of Issued/Denied/Failed, so a signer can see why a request ended"
        );
    }
}

#[test]
fn dra_kinds_print_state_pool_and_taint() {
    let (names, cells) = table("resource.k8s.io", "deviceclasses", obj("gpu", json!({})));
    assert_eq!(
        names,
        ["Name", "Age"],
        "deviceclass prints name and age only"
    );
    assert_age(&cells[1], "deviceclass");
    assert_eq!(
        table(
            "resource.k8s.io",
            "resourceclaimtemplates",
            obj("t", json!({}))
        )
        .0,
        ["Name", "Age"],
        "resourceclaimtemplate prints name and age only"
    );

    let claim = |status: Value, deleting: bool| {
        let mut o = obj("c", json!({"status": status}));
        if deleting {
            o["metadata"]["deletionTimestamp"] = json!(CREATED);
        }
        table("resource.k8s.io", "resourceclaims", o).1[1].clone()
    };
    assert_eq!(
        claim(json!({}), false),
        "pending",
        "an unallocated claim is pending"
    );
    assert_eq!(
        claim(json!({"allocation": {}}), false),
        "allocated",
        "an allocation without consumers is allocated"
    );
    assert_eq!(
        claim(json!({"allocation": {}, "reservedFor": [{}]}), false),
        "allocated,reserved",
        "consumers add reserved"
    );
    assert_eq!(
        claim(json!({}), true),
        "deleted",
        "a deleting unallocated claim reads deleted, not pending"
    );

    let slice = obj(
        "s",
        json!({"spec": {"nodeName": "n1", "driver": "gpu.example", "pool": {"name": "pool-a"}}}),
    );
    let (names, cells) = table("resource.k8s.io", "resourceslices", slice);
    assert_eq!(
        names,
        ["Name", "Node", "Driver", "Pool", "Age"],
        "resourceslice columns must match upstream"
    );
    assert_eq!(
        cells[1..4],
        [json!("n1"), json!("gpu.example"), json!("pool-a")],
        "NODE, DRIVER and POOL come from nodeName, driver, pool.name"
    );

    let rule = obj(
        "r",
        json!({"spec": {"taint": {"key": "k", "value": "v", "effect": "NoSchedule", "timeAdded": CREATED}}}),
    );
    let (names, cells) = table("resource.k8s.io", "devicetaintrules", rule);
    assert_eq!(
        names,
        ["Name", "Key", "Value", "Effect", "TimeAdded", "Age"],
        "devicetaintrule columns must match upstream"
    );
    assert_eq!(
        cells[1..4],
        [json!("k"), json!("v"), json!("NoSchedule")],
        "KEY, VALUE, EFFECT come from the taint"
    );
    assert_age(&cells[4], "taint timeAdded");
}

#[test]
fn storageversionmigration_prints_resource_and_status_without_name_format() {
    let svm = |conds: Value| {
        obj(
            "m",
            json!({"spec": {"resource": {"group": "apps", "resource": "deployments"}},
                   "status": {"conditions": conds}}),
        )
    };
    let t = build_table(
        "storagemigration.k8s.io",
        "storageversionmigrations",
        vec![svm(json!([]))],
    );
    assert!(
        t["columnDefinitions"][0].get("format").is_none(),
        "upstream declares this Name column without format"
    );
    assert_eq!(
        t["rows"][0]["cells"][1], "deployments.apps",
        "RESOURCE prints resource.group"
    );
    assert_eq!(
        t["rows"][0]["cells"][2], "Unknown",
        "a migration with no true condition has unknown status"
    );
    let (_, cells) = table(
        "storagemigration.k8s.io",
        "storageversionmigrations",
        svm(
            json!([{"type": "Running", "status": "False"}, {"type": "Succeeded", "status": "True"}]),
        ),
    );
    assert_eq!(cells[2], "Succeeded", "only True conditions count");
}

#[test]
fn column_descriptions_follow_upstream_for_storage_coordination_and_node() {
    let desc = |group: &str, plural: &str, column: &str| -> String {
        let t = build_table(group, plural, Vec::<Value>::new());
        t["columnDefinitions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == column)
            .unwrap()["description"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        desc("storage.k8s.io", "volumeattributesclasses", "DriverName"),
        "driverName is the name of the CSI driver This field is immutable.",
        "clients reading columnDefinitions must see upstream's SwaggerDoc text"
    );
    assert!(
        desc("coordination.k8s.io", "leases", "Holder")
            .ends_with("must be equal to the elected LeaseCandidate.metadata.name field."),
        "Lease Holder carries LeaseSpec.holderIdentity's full doc"
    );
    for (group, plural, column) in [
        ("node.k8s.io", "runtimeclasses", "Handler"),
        ("coordination.k8s.io", "leasecandidates", "BinaryVersion"),
        ("coordination.k8s.io", "leasecandidates", "EmulationVersion"),
    ] {
        assert_eq!(
            desc(group, plural, column),
            "",
            "{plural} {column}: upstream looks the doc up on ObjectMeta, which has no such key, so it is empty"
        );
    }
}

#[test]
fn kinds_without_an_upstream_printer_keep_name_and_age() {
    for (group, plural) in [
        ("", "limitranges"),
        ("rbac.authorization.k8s.io", "roles"),
        ("rbac.authorization.k8s.io", "clusterroles"),
    ] {
        let (names, _) = table(group, plural, obj("x", json!({})));
        assert_eq!(names, ["Name", "Age"], "{plural}");
    }
}
