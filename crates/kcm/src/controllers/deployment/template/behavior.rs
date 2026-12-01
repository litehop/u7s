use super::*;
use serde_json::json;

fn norm(mut v: Value) -> Value {
    normalize(&mut v);
    v
}

fn tmpl(spec: Value) -> Value {
    json!({"metadata": {"labels": {"app": "web"}}, "spec": spec})
}

fn without(t: &Value, pointer: &str) -> Value {
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let mut t = t.clone();
    let p = t.pointer_mut(parent).unwrap().as_object_mut().unwrap();
    assert!(p.remove(key).is_some(), "{pointer} not in fixture");
    t
}

fn spec(extra: Value) -> Value {
    let mut s = json!({"containers": [{"name": "c", "image": "v1"}]});
    for (k, v) in extra.as_object().unwrap() {
        s[k] = v.clone();
    }
    s
}

#[test]
fn zero_pointer_scalars_differ_from_absent_so_editing_them_rolls_out() {
    let cases = [
        (
            "/spec/tolerations/0/tolerationSeconds",
            json!({"tolerations": [{"key": "k", "tolerationSeconds": 0}]}),
        ),
        (
            "/spec/volumes/0/fc/lun",
            json!({"volumes": [{"name": "v", "fc": {"lun": 0}}]}),
        ),
        (
            "/spec/volumes/0/csi/readOnly",
            json!({"volumes": [{"name": "v", "csi": {"driver": "d", "readOnly": false}}]}),
        ),
        (
            "/spec/volumes/0/azureDisk/readOnly",
            json!({"volumes": [{"name": "v", "azureDisk": {"diskName": "d", "diskURI": "u", "readOnly": false}}]}),
        ),
        ("/spec/priority", json!({"priority": 0})),
        (
            "/spec/topologySpreadConstraints/0/minDomains",
            json!({"topologySpreadConstraints": [{"topologyKey": "k", "minDomains": 0}]}),
        ),
        (
            "/spec/containers/0/livenessProbe/terminationGracePeriodSeconds",
            json!({"containers": [{"name": "c", "livenessProbe": {"terminationGracePeriodSeconds": 0}}]}),
        ),
        (
            "/spec/volumes/0/secret/defaultUser",
            json!({"volumes": [{"name": "v", "secret": {"defaultUser": 0}}]}),
        ),
        (
            "/spec/volumes/0/secret/items/0/user",
            json!({"volumes": [{"name": "v", "secret": {"items": [{"key": "k", "path": "p", "user": 0}]}}]}),
        ),
        (
            "/spec/volumes/0/projected/sources/0/podCertificate/maxExpirationSeconds",
            json!({"volumes": [{"name": "v", "projected": {"sources": [{"podCertificate": {"maxExpirationSeconds": 0}}]}}]}),
        ),
        ("/spec/runtimeClassName", json!({"runtimeClassName": ""})),
        ("/spec/hostnameOverride", json!({"hostnameOverride": ""})),
        (
            "/spec/dnsConfig/options/0/value",
            json!({"dnsConfig": {"options": [{"name": "n", "value": ""}]}}),
        ),
        (
            "/spec/containers/0/securityContext/runAsUser",
            json!({"containers": [{"name": "c", "securityContext": {"runAsUser": 0}}]}),
        ),
        (
            "/spec/containers/0/securityContext/privileged",
            json!({"containers": [{"name": "c", "securityContext": {"privileged": false}}]}),
        ),
        (
            "/spec/terminationGracePeriodSeconds",
            json!({"terminationGracePeriodSeconds": 0}),
        ),
        (
            "/spec/automountServiceAccountToken",
            json!({"automountServiceAccountToken": false}),
        ),
    ];
    for (ptr, extra) in cases {
        let t = tmpl(spec(extra));
        assert_ne!(
            norm(t.clone()),
            norm(without(&t, ptr)),
            "{ptr}: a pointer to zero differs from nil in Go; ignoring the edit would leave pods on the old template"
        );
    }
}

#[test]
fn pod_level_resources_empty_object_is_a_real_value_but_container_resources_is_not() {
    let base = tmpl(spec(json!({})));
    let mut pod = base.clone();
    pod["spec"]["resources"] = json!({});
    assert_ne!(
        norm(pod),
        norm(base.clone()),
        "PodSpec.resources is a pointer: {{}} enables pod-level resources, absent does not"
    );
    let mut ctr = base.clone();
    ctr["spec"]["containers"][0]["resources"] = json!({});
    assert_eq!(
        norm(ctr),
        norm(base),
        "Container.resources is a plain struct: kubectl's typed round trip always emits {{}} for it"
    );
}

#[test]
fn plain_zero_scalars_and_unset_collections_equal_absent() {
    let base = tmpl(spec(json!({})));
    let mut t = base.clone();
    t["spec"]["hostNetwork"] = json!(false);
    t["spec"]["containers"][0]["tty"] = json!(false);
    t["spec"]["containers"][0]["env"] = json!([]);
    t["spec"]["nodeSelector"] = json!({});
    t["metadata"]["annotations"] = json!({});
    t["spec"]["containers"][0]["resources"] = json!({"limits": {}, "requests": {}});
    assert_eq!(
        norm(t),
        norm(base),
        "typed clients omit these; treating them as edits makes every `rollout undo` create a duplicate ReplicaSet"
    );
}

#[test]
fn map_entries_are_never_dropped_even_when_empty() {
    let base = tmpl(spec(json!({})));
    let mut t = base.clone();
    t["metadata"]["labels"]["empty"] = json!("");
    assert_ne!(
        norm(t),
        norm(base),
        "a label with an empty value is still a label"
    );
}

#[test]
fn a_field_missing_from_the_table_is_significant_so_new_upstream_fields_fail_safe() {
    let base = tmpl(spec(json!({})));
    for v in [json!(0), json!(false), json!(""), json!({})] {
        let mut t = base.clone();
        t["spec"]["futureField"] = v.clone();
        assert_ne!(
            norm(t),
            norm(base.clone()),
            "{v}: an unclassified field must cost an extra rollout, never a swallowed edit"
        );
    }
    let mut t = base.clone();
    t["spec"]["containers"][0]["futureField"] = json!(0);
    assert_ne!(norm(t), norm(base));
}
