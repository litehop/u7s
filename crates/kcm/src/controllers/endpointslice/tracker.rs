//! Remembers the generation of every slice this controller wrote, so a cache that has not yet
//! caught up with those writes is recognised as stale. Without it a lagging cache plus
//! `generateName` makes the next sync create a second slice for endpoints that already have one.

use super::types::Slice;
use std::collections::HashMap;

const DELETION_EXPECTED: i64 = -1;

type Generations = HashMap<String, i64>;

#[derive(Default)]
pub struct Tracker {
    by_service: HashMap<(String, String), Generations>,
}

fn service_key(s: &Slice) -> (String, String) {
    (
        s.metadata.namespace.clone().unwrap_or_default(),
        s.service_name().unwrap_or_default().to_owned(),
    )
}

fn uid(s: &Slice) -> &str {
    s.metadata.uid.as_deref().unwrap_or("")
}

fn generation(s: &Slice) -> i64 {
    s.metadata.generation.unwrap_or(0)
}

impl Tracker {
    pub fn has(&self, s: &Slice) -> bool {
        self.by_service
            .get(&service_key(s))
            .is_some_and(|g| g.contains_key(uid(s)))
    }

    /// False once the cached slice has caught up with what this controller wrote.
    pub fn should_sync(&self, s: &Slice) -> bool {
        match self
            .by_service
            .get(&service_key(s))
            .and_then(|g| g.get(uid(s)))
        {
            None => true,
            Some(&g) => generation(s) > g,
        }
    }

    /// True when `cached` (the service's non-deleting slices) lags this controller's writes: a
    /// slice older than written, one expected gone, or a written one missing.
    pub fn stale_slices(&self, ns: &str, service: &str, cached: &[&Slice]) -> bool {
        let Some(gens) = self.by_service.get(&(ns.to_owned(), service.to_owned())) else {
            return false;
        };
        for s in cached {
            if let Some(&g) = gens.get(uid(s)) {
                if g == DELETION_EXPECTED || g > generation(s) {
                    return true;
                }
            }
        }
        gens.iter()
            .any(|(u, &g)| g != DELETION_EXPECTED && !cached.iter().any(|s| uid(s) == u))
    }

    pub fn update(&mut self, s: &Slice) {
        self.by_service
            .entry(service_key(s))
            .or_default()
            .insert(uid(s).to_owned(), generation(s));
    }

    pub fn expect_deletion(&mut self, s: &Slice) {
        self.by_service
            .entry(service_key(s))
            .or_default()
            .insert(uid(s).to_owned(), DELETION_EXPECTED);
    }

    /// False if the deletion was not one this controller asked for.
    pub fn handle_deletion(&mut self, s: &Slice) -> bool {
        let Some(gens) = self.by_service.get_mut(&service_key(s)) else {
            return true;
        };
        !matches!(gens.remove(uid(s)), Some(g) if g != DELETION_EXPECTED)
    }

    pub fn delete_service(&mut self, ns: &str, service: &str) {
        self.by_service.remove(&(ns.to_owned(), service.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(uid: &str, generation: i64) -> Slice {
        let mut s = Slice::default();
        s.metadata.namespace = Some("d".into());
        s.metadata.uid = Some(uid.into());
        s.metadata.generation = Some(generation);
        s.metadata
            .labels
            .insert(super::super::types::LABEL_SERVICE_NAME.into(), "svc".into());
        s
    }

    #[test]
    fn a_cache_missing_a_slice_we_just_created_is_stale() {
        let mut t = Tracker::default();
        t.update(&slice("u1", 1));
        assert!(
            t.stale_slices("d", "svc", &[]),
            "syncing against a cache that lacks our own create would generateName a duplicate"
        );
        assert!(!t.stale_slices("d", "svc", &[&slice("u1", 1)]));
    }

    #[test]
    fn a_cache_older_than_our_update_is_stale() {
        let mut t = Tracker::default();
        t.update(&slice("u1", 3));
        assert!(t.stale_slices("d", "svc", &[&slice("u1", 2)]));
        assert!(!t.stale_slices("d", "svc", &[&slice("u1", 3)]));
    }

    #[test]
    fn a_slice_we_deleted_still_cached_is_stale_and_its_removal_is_expected() {
        let mut t = Tracker::default();
        t.expect_deletion(&slice("u1", 1));
        assert!(t.stale_slices("d", "svc", &[&slice("u1", 1)]));
        assert!(
            !t.stale_slices("d", "svc", &[]),
            "a deleted slice must not be awaited forever"
        );
        assert!(
            t.handle_deletion(&slice("u1", 1)),
            "our own delete must not requeue the service"
        );
    }

    #[test]
    fn an_unexpected_deletion_is_reported_so_the_service_is_resynced() {
        let mut t = Tracker::default();
        t.update(&slice("u1", 1));
        assert!(!t.handle_deletion(&slice("u1", 1)));
        assert!(!t.has(&slice("u1", 1)));
    }

    #[test]
    fn unknown_or_newer_slices_need_a_sync() {
        let mut t = Tracker::default();
        assert!(
            t.should_sync(&slice("u1", 1)),
            "adopt slices we never wrote"
        );
        t.update(&slice("u1", 2));
        assert!(
            !t.should_sync(&slice("u1", 2)),
            "our own write echoing back"
        );
        assert!(t.should_sync(&slice("u1", 3)), "someone else changed it");
    }

    #[test]
    fn deleting_a_service_forgets_its_slices() {
        let mut t = Tracker::default();
        t.update(&slice("u1", 1));
        t.delete_service("d", "svc");
        assert!(!t.stale_slices("d", "svc", &[]));
    }
}
