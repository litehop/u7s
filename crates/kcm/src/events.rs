//! Posts core/v1 Events about an object, like client-go's event recorder with the legacy `source`
//! field. Posting never blocks the caller and a failure only logs: an Event is advice for people
//! reading `kubectl describe`, never a reason to fail a sync. A repeat of the same Event inside
//! `REPEAT_WINDOW` is dropped, where client-go would bump the stored Event's `count`; this stops a
//! sync that runs often from filling the namespace with copies.

use hyper::StatusCode;
use jiff::Timestamp;
use politeia::HyperApiClient;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REPEAT_WINDOW: Duration = Duration::from_secs(600);
const REMEMBERED_MAX: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Warning,
}

/// What an Event is about.
pub struct Subject<'a> {
    pub api_version: &'a str,
    pub kind: &'a str,
    pub namespace: &'a str,
    pub name: &'a str,
    pub uid: &'a str,
}

pub struct Recorder {
    client: Arc<HyperApiClient>,
    component: &'static str,
    repeats: RepeatFilter,
}

#[derive(Default)]
struct RepeatFilter(Mutex<HashMap<String, Instant>>);

impl RepeatFilter {
    fn first_in_window(&self, key: String, now: Instant) -> bool {
        let mut recent = self.0.lock().unwrap();
        if recent.len() >= REMEMBERED_MAX {
            recent.retain(|_, at| now.duration_since(*at) < REPEAT_WINDOW);
        }
        match recent.get(&key) {
            Some(at) if now.duration_since(*at) < REPEAT_WINDOW => false,
            _ => {
                recent.insert(key, now);
                true
            }
        }
    }
}

impl Recorder {
    pub fn new(client: Arc<HyperApiClient>, component: &'static str) -> Self {
        Recorder {
            client,
            component,
            repeats: RepeatFilter::default(),
        }
    }

    /// Posts the Event in the background; must be called inside a tokio runtime.
    pub fn emit(&self, subject: &Subject, kind: Kind, reason: &str, message: String) {
        let dedup = format!("{}/{reason}/{message}", subject.uid);
        if !self.repeats.first_in_window(dedup, Instant::now()) {
            return;
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let body = event_body(
            subject,
            self.component,
            kind,
            reason,
            &message,
            Timestamp::now().as_second(),
            nanos,
        );
        let client = self.client.clone();
        let path = format!("/api/v1/namespaces/{}/events", subject.namespace);
        tokio::spawn(async move {
            match client
                .request(hyper::Method::POST, &path, Some(body.to_string()))
                .await
            {
                Ok((st, _)) if st.is_success() || st == StatusCode::CONFLICT => {}
                Ok((st, b)) => tracing::warn!("POST {path}: HTTP {st}: {b}"),
                Err(e) => tracing::warn!("POST {path}: {e:#}"),
            }
        });
    }
}

/// The Event as client-go's recorder builds it: named `<object>.<unix nanos in hex>`.
pub fn event_body(
    subject: &Subject,
    component: &str,
    kind: Kind,
    reason: &str,
    message: &str,
    now_secs: i64,
    nanos: u128,
) -> Value {
    let when = Timestamp::from_second(now_secs)
        .map(|t| t.to_string())
        .unwrap_or_default();
    json!({
        "apiVersion": "v1", "kind": "Event",
        "metadata": {
            "name": format!("{}.{nanos:x}", subject.name),
            "namespace": subject.namespace,
        },
        "involvedObject": {
            "apiVersion": subject.api_version, "kind": subject.kind,
            "namespace": subject.namespace, "name": subject.name, "uid": subject.uid,
        },
        "reason": reason,
        "message": message,
        "source": {"component": component},
        "firstTimestamp": when,
        "lastTimestamp": when,
        "count": 1,
        "type": match kind { Kind::Normal => "Normal", Kind::Warning => "Warning" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subject() -> Subject<'static> {
        Subject {
            api_version: "batch/v1",
            kind: "CronJob",
            namespace: "ns",
            name: "cj",
            uid: "u1",
        }
    }

    #[test]
    fn event_is_about_the_object_in_its_own_namespace_so_describe_lists_it() {
        let e = event_body(
            &subject(),
            "cronjob-controller",
            Kind::Normal,
            "MissingJob",
            "m",
            0,
            255,
        );
        assert_eq!(e["metadata"]["name"], "cj.ff");
        assert_eq!(e["metadata"]["namespace"], e["involvedObject"]["namespace"]);
        assert_eq!(e["involvedObject"]["uid"], "u1");
        assert_eq!(e["type"], "Normal");
        assert_eq!(e["source"]["component"], "cronjob-controller");
    }

    #[test]
    fn identical_event_inside_the_window_is_dropped_so_a_hot_sync_does_not_flood_the_namespace() {
        let f = RepeatFilter::default();
        let t0 = Instant::now();
        assert!(f.first_in_window("u1/MissSchedule/m".into(), t0));
        assert!(!f.first_in_window("u1/MissSchedule/m".into(), t0 + Duration::from_secs(5)));
        assert!(f.first_in_window("u1/MissSchedule/other".into(), t0));
        assert!(f.first_in_window("u1/MissSchedule/m".into(), t0 + REPEAT_WINDOW));
    }
}
