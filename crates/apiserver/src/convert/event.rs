//! Event spokes for core/v1 and events.k8s.io/v1.
//!
//! One stored Event is served from two groups. The hub has the core/v1 shape (the storage
//! version), so the core spoke only drops events.k8s.io-only names and the events.k8s.io spoke
//! renames the fields upstream `pkg/apis/events/v1/conversion.go` renames. Each version decodes
//! only its own names, so a field spelled for the other group is dropped as upstream's typed
//! decode would.

use super::{ConvertError, Hub, Spoke};
use serde_json::{Map, Value};

/// `(core/v1 name, events.k8s.io/v1 name)`. `reportingController` is the same Go field as core's
/// `reportingComponent`; the JSON names differ.
const RENAMED: [(&str, &str); 7] = [
    ("involvedObject", "regarding"),
    ("message", "note"),
    ("source", "deprecatedSource"),
    ("firstTimestamp", "deprecatedFirstTimestamp"),
    ("lastTimestamp", "deprecatedLastTimestamp"),
    ("count", "deprecatedCount"),
    ("reportingComponent", "reportingController"),
];

pub(super) static CORE_V1: Spoke = Spoke {
    resource: "events",
    identity: true,
    default: default_core,
    to_hub: core_to_hub,
    from_hub: core_from_hub,
};

pub(super) static EVENTS_V1: Spoke = Spoke {
    resource: "events",
    identity: false,
    default: default_events,
    to_hub: events_to_hub,
    from_hub: events_from_hub,
};

fn default_core(_: &mut Value) {}

/// Second-precision timestamps gain microseconds, as `handlers::defaults` does for the core
/// names; without it a `MicroTime` field re-read by client-go decodes as zero.
fn default_events(obj: &mut Value) {
    for field in ["deprecatedFirstTimestamp", "deprecatedLastTimestamp"] {
        if let Some(s) = obj[field].as_str() {
            obj[field] = Value::String(crate::util::normalize_rfc3339_to_micro(s));
        }
    }
}

fn into_object(v: Value) -> Result<Map<String, Value>, ConvertError> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err(ConvertError("Event is not a JSON object".into())),
    }
}

fn core_to_hub(v: Value) -> Result<Hub, ConvertError> {
    let mut m = into_object(v)?;
    for (_, events_name) in RENAMED {
        m.remove(events_name);
    }
    Ok(Hub(Value::Object(m)))
}

fn core_from_hub(hub: &Hub) -> Value {
    let mut v = hub.0.clone();
    v["apiVersion"] = Value::String("v1".into());
    v
}

fn events_to_hub(v: Value) -> Result<Hub, ConvertError> {
    let mut m = into_object(v)?;
    for (core_name, events_name) in RENAMED {
        m.remove(core_name);
        if let Some(val) = m.remove(events_name).filter(|val| !val.is_null()) {
            m.insert(core_name.to_string(), val);
        }
    }
    Ok(Hub(Value::Object(m)))
}

fn events_from_hub(hub: &Hub) -> Value {
    let mut m = hub.0.as_object().cloned().unwrap_or_default();
    for (core_name, events_name) in RENAMED {
        if let Some(val) = m.remove(core_name) {
            m.insert(events_name.to_string(), val);
        }
    }
    m.insert(
        "apiVersion".into(),
        Value::String("events.k8s.io/v1".into()),
    );
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::super::{read_tail, to_storage};
    use super::*;
    use serde_json::json;

    fn events_v1_body() -> Value {
        json!({
            "apiVersion": "events.k8s.io/v1", "kind": "Event",
            "metadata": {"name": "e", "namespace": "default"},
            "eventTime": "2026-01-01T00:00:00.000000Z",
            "regarding": {"kind": "Pod", "name": "p", "namespace": "default"},
            "note": "scheduled", "reason": "Scheduled", "type": "Normal", "action": "Binding",
            "related": {"kind": "Node", "name": "n"},
            "series": {"count": 2, "lastObservedTime": "2026-01-01T00:00:01.000000Z"},
            "reportingController": "default-scheduler", "reportingInstance": "sched-1",
            "deprecatedSource": {"component": "default-scheduler"},
            "deprecatedFirstTimestamp": "2026-01-01T00:00:00Z",
            "deprecatedLastTimestamp": "2026-01-01T00:00:02Z",
            "deprecatedCount": 3
        })
    }

    fn read(group: &str, api_version: &str, mut row: Value) -> Value {
        read_tail(group, "events", "Event", Some(api_version), &mut row).unwrap();
        row
    }

    const CORE_ONLY: [&str; 7] = [
        "involvedObject",
        "message",
        "source",
        "firstTimestamp",
        "lastTimestamp",
        "count",
        "reportingComponent",
    ];

    #[test]
    fn events_v1_write_reads_back_at_core_with_only_core_names() {
        let mut body = events_v1_body();
        default_events(&mut body);
        let row = to_storage("events.k8s.io", "events", "v1", &body, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            row["apiVersion"], "v1",
            "rows are stored at the core/v1 storage version"
        );

        let core = read("", "v1", row);
        assert_eq!(core["apiVersion"], "v1");
        assert_eq!(core["involvedObject"]["name"], "p");
        assert_eq!(core["message"], "scheduled");
        assert_eq!(core["source"]["component"], "default-scheduler");
        assert_eq!(core["firstTimestamp"], "2026-01-01T00:00:00.000000Z");
        assert_eq!(core["lastTimestamp"], "2026-01-01T00:00:02.000000Z");
        assert_eq!(core["count"], 3);
        assert_eq!(
            core["reportingComponent"], "default-scheduler",
            "core/v1 clients read the controller as reportingComponent"
        );
        for k in [
            "reason",
            "type",
            "action",
            "related",
            "series",
            "reportingInstance",
            "eventTime",
        ] {
            assert_eq!(
                core[k],
                events_v1_body()[k],
                "{k} is spelled the same in both groups"
            );
        }
        for (_, events_name) in RENAMED {
            assert!(
                core.get(events_name).is_none(),
                "core/v1 response must not leak {events_name}"
            );
        }
    }

    #[test]
    fn core_write_reads_back_at_events_v1_with_only_events_names() {
        let core_body = json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"name": "e", "namespace": "default"},
            "involvedObject": {"kind": "Pod", "name": "p"},
            "message": "m", "reason": "r", "type": "Warning",
            "source": {"component": "kubelet"},
            "firstTimestamp": "2026-01-01T00:00:00.000000Z",
            "lastTimestamp": "2026-01-01T00:00:01.000000Z",
            "count": 4, "reportingComponent": "kubelet", "reportingInstance": "n1"
        });
        let row = to_storage("", "events", "v1", &core_body, None)
            .unwrap()
            .unwrap();
        let ev = read("events.k8s.io", "events.k8s.io/v1", row);
        assert_eq!(ev["apiVersion"], "events.k8s.io/v1");
        assert_eq!(ev["regarding"]["name"], "p");
        assert_eq!(ev["note"], "m");
        assert_eq!(ev["deprecatedSource"]["component"], "kubelet");
        assert_eq!(
            ev["deprecatedFirstTimestamp"],
            "2026-01-01T00:00:00.000000Z"
        );
        assert_eq!(ev["deprecatedLastTimestamp"], "2026-01-01T00:00:01.000000Z");
        assert_eq!(ev["deprecatedCount"], 4);
        assert_eq!(ev["reportingController"], "kubelet");
        for core_name in CORE_ONLY {
            assert!(
                ev.get(core_name).is_none(),
                "events.k8s.io response must not leak {core_name}"
            );
        }
    }

    #[test]
    fn a_name_from_the_other_group_is_dropped_not_aliased() {
        // Upstream decodes each version into its own type, so `involvedObject` sent to
        // events.k8s.io never reaches `regarding`; aliasing would let one body write both.
        let mut body = events_v1_body();
        body["involvedObject"] = json!({"name": "other"});
        body["message"] = json!("other");
        let row = to_storage("events.k8s.io", "events", "v1", &body, None)
            .unwrap()
            .unwrap();
        assert_eq!(row["involvedObject"]["name"], "p");
        assert_eq!(row["message"], "scheduled");

        let core = json!({"kind": "Event", "metadata": {"name": "e"},
            "involvedObject": {"name": "p"},
            "regarding": {"name": "x"}, "note": "x", "reportingController": "x"});
        let row = to_storage("", "events", "v1", &core, None)
            .unwrap()
            .unwrap();
        for (_, events_name) in RENAMED {
            assert!(
                row.get(events_name).is_none(),
                "{events_name} stored in a core row"
            );
        }
    }

    #[test]
    fn legacy_events_v1_stamped_row_serves_at_both_groups() {
        let row = json!({
            "apiVersion": "events.k8s.io/v1", "kind": "Event",
            "metadata": {"name": "e"}, "regarding": {"name": "p"}, "note": "n",
            "reportingController": "c"
        });
        let core = read("", "v1", row.clone());
        assert_eq!(core["involvedObject"]["name"], "p");
        assert_eq!(core["reportingComponent"], "c");
        assert!(core.get("regarding").is_none());
        let ev = read("events.k8s.io", "events.k8s.io/v1", row);
        assert_eq!(ev["note"], "n");
    }

    #[test]
    fn null_renamed_fields_do_not_become_hub_keys() {
        let hub = events_to_hub(json!({"note": null, "regarding": null})).unwrap();
        assert_eq!(hub.0, json!({}));
    }
}
