//! What a controller expects to observe on its informers after writing, so a sync that runs on
//! stale cache does not repeat the write: creates are counted, deletes are tracked by key so a
//! graceful delete (deletionTimestamp set, then removed) is counted once.
//!
//! Upstream `UIDTrackingControllerExpectations`: expectations expire after five minutes (a lost
//! event must not wedge a controller forever), and a key nobody set expectations for is
//! always satisfied.

use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
    time::{Duration, Instant},
};

pub const TIMEOUT: Duration = Duration::from_secs(5 * 60);

struct Entry {
    add: i64,
    del: i64,
    /// Pod keys whose deletion is still expected; only these lower `del`.
    pending: HashSet<String>,
    set_at: Instant,
}

#[derive(Default)]
pub struct Expectations(Mutex<HashMap<String, Entry>>);

impl Expectations {
    pub fn satisfied(&self, key: &str) -> bool {
        self.satisfied_at(key, Instant::now())
    }

    fn satisfied_at(&self, key: &str, now: Instant) -> bool {
        match self.0.lock().unwrap().get(key) {
            Some(e) => {
                (e.add <= 0 && e.del <= 0) || now.saturating_duration_since(e.set_at) > TIMEOUT
            }
            None => true,
        }
    }

    pub fn expect_creations(&self, key: &str, n: usize) {
        self.set(key, n as i64, HashSet::new());
    }

    pub fn expect_deletions(&self, key: &str, keys: impl IntoIterator<Item = String>) {
        let pending: HashSet<_> = keys.into_iter().collect();
        self.set(key, 0, pending);
    }

    /// Creates and deletes expected from one sync.
    pub fn expect(&self, key: &str, creations: usize, deletions: impl IntoIterator<Item = String>) {
        self.set(key, creations as i64, deletions.into_iter().collect());
    }

    fn set(&self, key: &str, add: i64, pending: HashSet<String>) {
        self.0.lock().unwrap().insert(
            key.to_owned(),
            Entry {
                add,
                del: pending.len() as i64,
                pending,
                set_at: Instant::now(),
            },
        );
    }

    pub fn creation_observed(&self, key: &str) {
        if let Some(e) = self.0.lock().unwrap().get_mut(key) {
            e.add -= 1;
        }
    }

    /// Counts `object_key` once; later observations of the same object (the delete after the
    /// deletionTimestamp update) are ignored.
    pub fn deletion_observed(&self, key: &str, object_key: &str) {
        if let Some(e) = self.0.lock().unwrap().get_mut(key) {
            if e.pending.remove(object_key) {
                e.del -= 1;
            }
        }
    }

    pub fn delete(&self, key: &str) {
        self.0.lock().unwrap().remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_controller_with_no_expectations_always_syncs() {
        assert!(
            Expectations::default().satisfied("ns/rs"),
            "a new ReplicaSet must be synced before it ever wrote anything"
        );
    }

    #[test]
    fn syncing_waits_until_every_expected_create_is_seen() {
        let e = Expectations::default();
        e.expect_creations("ns/rs", 2);
        assert!(
            !e.satisfied("ns/rs"),
            "a sync on a cache that lacks the pods just created would create them again"
        );
        e.creation_observed("ns/rs");
        assert!(!e.satisfied("ns/rs"));
        e.creation_observed("ns/rs");
        assert!(e.satisfied("ns/rs"));
    }

    #[test]
    fn a_graceful_delete_is_counted_once_not_at_both_the_update_and_the_removal() {
        let e = Expectations::default();
        e.expect_deletions("ns/rs", ["ns/a".into(), "ns/b".into()]);
        e.deletion_observed("ns/rs", "ns/a");
        e.deletion_observed("ns/rs", "ns/a");
        assert!(
            !e.satisfied("ns/rs"),
            "double counting pod a would hide that pod b is still alive and over-delete later"
        );
        e.deletion_observed("ns/rs", "ns/not-expected");
        assert!(!e.satisfied("ns/rs"));
        e.deletion_observed("ns/rs", "ns/b");
        assert!(e.satisfied("ns/rs"));
    }

    #[test]
    fn one_sync_can_expect_creates_and_deletes_together() {
        let e = Expectations::default();
        e.expect("ns/ds", 1, ["ns/old".into()]);
        e.creation_observed("ns/ds");
        assert!(
            !e.satisfied("ns/ds"),
            "a rolling update creates on one node and deletes on another in one sync; the delete must still be awaited"
        );
        e.deletion_observed("ns/ds", "ns/old");
        assert!(e.satisfied("ns/ds"));
    }

    #[test]
    fn lost_events_cannot_wedge_a_controller_forever() {
        let e = Expectations::default();
        e.expect_creations("ns/rs", 1);
        let later = Instant::now() + TIMEOUT + Duration::from_secs(1);
        assert!(
            e.satisfied_at("ns/rs", later),
            "a ReplicaSet whose pod event was lost must resume after the timeout"
        );
    }

    #[test]
    fn a_recreated_replicaset_starts_clean() {
        let e = Expectations::default();
        e.expect_creations("ns/rs", 3);
        e.delete("ns/rs");
        assert!(e.satisfied("ns/rs"));
    }
}
