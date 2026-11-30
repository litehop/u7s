use super::build::*;
use super::types::*;
use crate::{
    controllers::{endpointslice::types::Service, endpointslice_mirroring::types::Endpoints},
    narrow::Pod,
};
use serde_json::{json, Value};

fn svc(v: Value) -> Service {
    let mut base = json!({
        "metadata": {"name": "svc", "namespace": "d", "labels": {"app": "a"}},
        "spec": {"selector": {"app": "a"}, "clusterIP": "10.0.0.1", "ipFamilies": ["IPv4"],
                 "ports": [{"name": "http", "protocol": "TCP", "port": 80, "targetPort": 8080}]},
    });
    merge(&mut base, v);
    serde_json::from_value(base).unwrap()
}

fn merge(a: &mut Value, b: Value) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                merge(a.entry(k).or_insert(Value::Null), v);
            }
        }
        (a, b) => *a = b,
    }
}

fn pod(name: &str, ip: &str, ready: bool, extra: Value) -> Pod {
    let mut base = json!({
        "metadata": {"name": name, "namespace": "d", "uid": format!("uid-{name}"),
                     "labels": {"app": "a"}},
        "spec": {"nodeName": "n1"},
        "status": {"phase": "Running", "podIPs": [{"ip": ip}],
                   "conditions": [{"type": "Ready", "status": if ready {"True"} else {"False"}}]},
    });
    merge(&mut base, extra);
    serde_json::from_value(base).unwrap()
}

fn build(s: &Service, pods: &[Pod]) -> Vec<Subset> {
    subsets_for(s, &pods.iter().collect::<Vec<_>>())
}

fn ips(subsets: &[Subset]) -> Vec<&str> {
    subsets
        .iter()
        .flat_map(|s| s.addresses.iter().chain(&s.not_ready_addresses))
        .map(|a| a.ip.as_str())
        .collect()
}

fn many(n: usize, tag: &str) -> Vec<Address> {
    (0..n)
        .map(|i| Address {
            ip: format!("{tag}.{i}"),
            ..Default::default()
        })
        .collect()
}

fn current(s: &Service, subsets: Vec<Subset>, ann: Value) -> Endpoints {
    serde_json::from_value(json!({
        "metadata": {"name": "svc", "namespace": "d", "resourceVersion": "5",
                     "labels": labels_for(s), "annotations": ann},
        "subsets": subsets,
    }))
    .unwrap()
}

#[test]
fn unready_pods_are_listed_as_not_ready_so_clients_stop_sending_traffic() {
    let got = build(
        &svc(json!({})),
        &[
            pod("a", "10.1.0.1", true, json!({})),
            pod("b", "10.1.0.2", false, json!({})),
        ],
    );
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].addresses.len(), 1);
    assert_eq!(got[0].addresses[0].ip, "10.1.0.1");
    assert_eq!(got[0].not_ready_addresses.len(), 1);
    assert_eq!(got[0].not_ready_addresses[0].ip, "10.1.0.2");
    assert_eq!(
        got[0].ports,
        [Port {
            name: "http".into(),
            port: 8080,
            protocol: Some("TCP".into()),
            app_protocol: None
        }]
    );
    let r = got[0].addresses[0].target_ref.as_ref().unwrap();
    assert_eq!(
        (r.kind.as_str(), r.name.as_str(), r.uid.as_str()),
        ("Pod", "a", "uid-a")
    );
}

#[test]
fn terminating_pods_are_dropped_unless_the_service_publishes_not_ready_addresses() {
    let gone = pod(
        "gone",
        "10.1.0.3",
        true,
        json!({"metadata": {"deletionTimestamp": "2026-01-01T00:00:00Z"}}),
    );
    let pods = [pod("up", "10.1.0.1", true, json!({})), gone];
    let dropped = build(&svc(json!({})), &pods);
    assert_eq!(
        ips(&dropped),
        ["10.1.0.1"],
        "a draining pod left in Endpoints keeps receiving new connections"
    );
    let kept = build(
        &svc(json!({"spec": {"publishNotReadyAddresses": true}})),
        &pods,
    );
    assert_eq!(
        ips(&kept),
        ["10.1.0.1", "10.1.0.3"],
        "peer discovery Services need terminating members to stay resolvable"
    );
    assert!(
        kept[0].not_ready_addresses.is_empty(),
        "published addresses are ready"
    );
}

#[test]
fn finished_and_ipless_pods_never_serve() {
    let pods = [
        pod(
            "done",
            "10.1.0.1",
            true,
            json!({"status": {"phase": "Succeeded"}}),
        ),
        pod(
            "failed",
            "10.1.0.2",
            true,
            json!({"status": {"phase": "Failed"}}),
        ),
        pod(
            "pending",
            "10.1.0.3",
            false,
            json!({"status": {"podIPs": []}}),
        ),
    ];
    assert!(build(&svc(json!({})), &pods).is_empty());
}

#[test]
fn a_named_target_port_resolves_per_pod_and_pods_without_it_are_skipped() {
    let s = svc(
        json!({"spec": {"ports": [{"name": "http", "protocol": "TCP", "port": 80, "targetPort": "web"}]}}),
    );
    let with = |n: &str, ip: &str, port: i32| {
        pod(
            n,
            ip,
            true,
            json!({"spec": {"containers": [{"ports": [{"name": "web", "containerPort": port}]}]}}),
        )
    };
    let got = build(
        &s,
        &[
            with("a", "10.1.0.1", 81),
            with("b", "10.1.0.2", 82),
            pod("c", "10.1.0.3", true, json!({})),
        ],
    );
    assert_eq!(
        got.len(),
        2,
        "pods exposing different ports cannot share a subset"
    );
    assert_eq!(ips(&got), ["10.1.0.1", "10.1.0.2"]);
    assert_eq!(got[0].ports[0].port, 81);
    assert_eq!(got[1].ports[0].port, 82);
}

#[test]
fn multiport_services_share_one_subset_so_each_address_lists_all_its_ports() {
    let s = svc(json!({"spec": {"ports": [
        {"name": "a", "protocol": "TCP", "port": 80, "targetPort": 100},
        {"name": "b", "protocol": "TCP", "port": 81, "targetPort": 101}]}}));
    let got = build(&s, &[pod("p", "10.1.0.1", true, json!({}))]);
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].ports.iter().map(|p| p.port).collect::<Vec<_>>(),
        [100, 101]
    );
}

#[test]
fn an_address_not_ready_on_any_port_is_not_ready_in_the_repacked_object() {
    let addr = Address {
        ip: "10.1.0.1".into(),
        target_ref: Some(ObjectRef {
            uid: "u".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let port = |n: i32| Port {
        port: n,
        ..Default::default()
    };
    let got = repack(vec![
        Subset {
            addresses: vec![addr.clone()],
            ports: vec![port(1)],
            ..Default::default()
        },
        Subset {
            not_ready_addresses: vec![addr.clone()],
            ports: vec![port(2)],
            ..Default::default()
        },
    ]);
    let ready: Vec<_> = got.iter().filter(|s| !s.addresses.is_empty()).collect();
    assert_eq!(ready.len(), 1, "ready and not-ready are separate per port");
    assert_eq!(ready[0].ports, [port(1)]);
    assert_eq!(
        got.iter()
            .filter(|s| !s.not_ready_addresses.is_empty())
            .count(),
        1
    );
}

#[test]
fn not_ready_wins_when_the_same_address_is_ready_and_not_ready_on_one_port() {
    let addr = Address {
        ip: "10.1.0.1".into(),
        ..Default::default()
    };
    let ports = vec![Port {
        port: 1,
        ..Default::default()
    }];
    let got = repack(vec![
        Subset {
            addresses: vec![addr.clone()],
            ports: ports.clone(),
            ..Default::default()
        },
        Subset {
            not_ready_addresses: vec![addr],
            ports,
            ..Default::default()
        },
    ]);
    assert_eq!(got.len(), 1);
    assert!(got[0].addresses.is_empty() && got[0].not_ready_addresses.len() == 1);
}

#[test]
fn repack_is_independent_of_pod_order_so_a_resync_never_rewrites_an_unchanged_object() {
    let s = svc(json!({}));
    let ps: Vec<Pod> = (1..=5)
        .map(|i| {
            pod(
                &format!("p{i}"),
                &format!("10.1.0.{i}"),
                i % 2 == 0,
                json!({}),
            )
        })
        .collect();
    let mut rev = ps.clone();
    rev.reverse();
    assert_eq!(build(&s, &ps), build(&s, &rev));
}

#[test]
fn a_headless_service_without_ports_still_lists_its_pods() {
    let s = svc(json!({"spec": {"clusterIP": "None", "ports": null}}));
    let got = build(&s, &[pod("p", "10.1.0.1", true, json!({}))]);
    assert_eq!(
        ips(&got),
        ["10.1.0.1"],
        "headless services resolve pod IPs for DNS"
    );
    assert!(got[0].ports.is_empty());
    let s = svc(json!({"spec": {"ports": null}}));
    assert!(
        build(&s, &[pod("p", "10.1.0.1", true, json!({}))]).is_empty(),
        "a ClusterIP Service without ports has nothing to route"
    );
}

#[test]
fn the_address_family_follows_the_service_not_the_pods_first_ip() {
    let dual = pod(
        "p",
        "10.1.0.1",
        true,
        json!({"status": {"podIPs": [{"ip": "10.1.0.1"}, {"ip": "fd00::1"}]}}),
    );
    let v6 = svc(json!({"spec": {"ipFamilies": ["IPv6"], "clusterIP": "fd00::10"}}));
    assert_eq!(ips(&build(&v6, std::slice::from_ref(&dual))), ["fd00::1"]);
    let v4_only = pod("q", "10.1.0.2", true, json!({}));
    assert!(
        build(&v6, &[v4_only]).is_empty(),
        "a pod with no address of the family is left out"
    );
    assert_eq!(ips(&build(&svc(json!({})), &[dual])), ["10.1.0.1"]);
}

#[test]
fn a_hostname_is_published_only_for_the_services_own_subdomain() {
    let hp = |sub: &str| {
        pod(
            "p",
            "10.1.0.1",
            true,
            json!({"spec": {"hostname": "h", "subdomain": sub}}),
        )
    };
    let s = svc(json!({}));
    assert_eq!(
        build(&s, &[hp("svc")])[0].addresses[0].hostname.as_deref(),
        Some("h")
    );
    assert_eq!(build(&s, &[hp("other")])[0].addresses[0].hostname, None);
}

#[test]
fn truncation_keeps_ready_addresses_first_and_fills_the_rest_with_not_ready() {
    let mut s = vec![Subset {
        addresses: many(900, "r"),
        not_ready_addresses: many(300, "n"),
        ..Default::default()
    }];
    assert!(truncate(&mut s));
    assert_eq!(
        (s[0].addresses.len(), s[0].not_ready_addresses.len()),
        (900, 100)
    );
}

#[test]
fn truncating_ready_addresses_drops_every_not_ready_one_and_splits_by_proportion() {
    let port = |n| {
        vec![Port {
            port: n,
            ..Default::default()
        }]
    };
    let mut s = vec![
        Subset {
            addresses: many(1500, "a"),
            not_ready_addresses: many(5, "x"),
            ports: port(1),
        },
        Subset {
            addresses: many(500, "b"),
            ports: port(2),
            ..Default::default()
        },
    ];
    assert!(truncate(&mut s));
    assert_eq!(s[0].addresses.len(), 750);
    assert_eq!(s[1].addresses.len(), 250);
    assert!(s.iter().all(|s| s.not_ready_addresses.is_empty()));
}

#[test]
fn shares_round_up_and_the_last_subset_takes_only_what_capacity_is_left() {
    let sub = |n, tag, port| Subset {
        addresses: many(n, tag),
        ports: vec![Port {
            port,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut s = vec![sub(400, "a", 1), sub(400, "b", 2), sub(201, "c", 3)];
    assert!(truncate(&mut s));
    let sizes: Vec<_> = s.iter().map(|s| s.addresses.len()).collect();
    assert_eq!(
        sizes,
        [400, 400, 200],
        "rounding up never overshoots 1000 and no subset is starved by rounding down"
    );
}

#[test]
fn exactly_the_capacity_is_not_truncated() {
    let mut s = vec![Subset {
        addresses: many(1000, "r"),
        ..Default::default()
    }];
    assert!(!truncate(&mut s));
    assert_eq!(s[0].addresses.len(), 1000);
}

#[test]
fn the_over_capacity_annotation_is_set_on_truncation_and_removed_when_back_under() {
    let s = svc(json!({}));
    let big = vec![Subset {
        addresses: many(1001, "r"),
        ..Default::default()
    }];
    let b = body(&s, None, big);
    assert_eq!(b["metadata"]["annotations"][OVER_CAPACITY], "truncated");
    assert_eq!(b["subsets"][0]["addresses"].as_array().unwrap().len(), 1000);

    let live = json!({"metadata": {"name": "svc",
                      "annotations": {OVER_CAPACITY: "truncated", "keep": "me"}}});
    let b = body(
        &s,
        Some(live),
        vec![Subset {
            addresses: many(3, "r"),
            ..Default::default()
        }],
    );
    assert_eq!(b["metadata"]["annotations"], json!({"keep": "me"}));
}

#[test]
fn an_endpoints_object_that_already_matches_is_not_rewritten() {
    let s = svc(json!({}));
    let want = build(&s, &[pod("a", "10.1.0.1", true, json!({}))]);
    assert!(up_to_date(&current(&s, want.clone(), json!({})), &s, &want));
    let other = build(&s, &[pod("b", "10.1.0.2", true, json!({}))]);
    assert!(
        !up_to_date(&current(&s, want, json!({})), &s, &other),
        "a changed pod set must be written"
    );
}

#[test]
fn an_object_carrying_the_over_capacity_annotation_is_always_rewritten() {
    let s = svc(json!({}));
    let want = build(&s, &[pod("a", "10.1.0.1", true, json!({}))]);
    let cur = current(&s, want.clone(), json!({OVER_CAPACITY: "truncated"}));
    assert!(
        !up_to_date(&cur, &s, &want),
        "a stale truncation marker would tell clients the list is incomplete"
    );
}

#[test]
fn a_label_change_on_the_service_reaches_its_endpoints() {
    let s = svc(json!({}));
    let want = build(&s, &[pod("a", "10.1.0.1", true, json!({}))]);
    let cur = current(&s, want.clone(), json!({}));
    let relabeled = svc(json!({"metadata": {"labels": {"tier": "x"}}}));
    assert!(!up_to_date(&cur, &relabeled, &want));
    let mut unmanaged = cur.clone();
    unmanaged.metadata.labels.remove(LABEL_MANAGED_BY);
    assert!(
        !up_to_date(&unmanaged, &s, &want),
        "objects not stamped by this controller are adopted"
    );
}

#[test]
fn labels_mirror_the_service_and_mark_headless_and_managed_by() {
    let l = labels_for(&svc(json!({})));
    assert_eq!(
        l.get(LABEL_MANAGED_BY).map(String::as_str),
        Some(CONTROLLER_NAME)
    );
    assert!(!l.contains_key(LABEL_HEADLESS));
    let l = labels_for(&svc(json!({"spec": {"clusterIP": "None"}})));
    assert!(
        l.contains_key(LABEL_HEADLESS),
        "kube-proxy skips headless Services by this label"
    );
    assert_eq!(l.get("app").map(String::as_str), Some("a"));
}

#[test]
fn an_update_keeps_foreign_fields_clears_the_trigger_time_and_drops_emptied_subsets() {
    let live = json!({
        "apiVersion": "v1", "kind": "Endpoints",
        "metadata": {"name": "svc", "resourceVersion": "9", "finalizers": ["x/y"],
                     "labels": {"stale": "1"},
                     "annotations": {LAST_CHANGE_TRIGGER_TIME: "t", "foreign": "keep"}},
        "subsets": [{"addresses": [{"ip": "10.9.9.9"}]}],
    });
    let b = body(&svc(json!({})), Some(live), vec![]);
    assert_eq!(b["metadata"]["finalizers"], json!(["x/y"]));
    assert_eq!(
        b["metadata"]["resourceVersion"], "9",
        "the live version makes a racing writer conflict"
    );
    assert_eq!(b["metadata"]["annotations"], json!({"foreign": "keep"}));
    assert!(
        b.get("subsets").is_none(),
        "a Service with no ready pods must lose its old addresses"
    );
    assert!(b["metadata"]["labels"].get("stale").is_none());
}

#[test]
fn services_without_a_selector_or_of_type_externalname_get_no_endpoints_from_this_controller() {
    assert!(wants_endpoints(&svc(json!({}))));
    let mut manual = svc(json!({}));
    manual.spec.selector = None;
    assert!(
        !wants_endpoints(&manual),
        "selector-less Services (the apiserver's `kubernetes`) own hand-written Endpoints"
    );
    assert!(!wants_endpoints(&svc(
        json!({"spec": {"type": "ExternalName"}})
    )));
}
