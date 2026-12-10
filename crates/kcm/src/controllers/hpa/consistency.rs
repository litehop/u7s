//! Upstream's `StaleControllerConsistencyHPA` store: the resourceVersion of each status the
//! controller wrote, held until the informer has read at least that version. Reconciling from a
//! cache older than the controller's own write would compute from a status it already replaced
//! and write it back.

use std::collections::HashMap;

/// The informer read `read` while the controller had written `wrote`.
#[derive(Debug, PartialEq, Eq)]
pub struct Stale {
    pub read: String,
    pub wrote: String,
}

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "read version: {} is not as new as written version: {} for group resource horizontalpodautoscalers.autoscaling",
            self.read, self.wrote
        )
    }
}

#[derive(Default)]
pub struct Consistency {
    /// Owner key to the owner's uid and the newest written version.
    writes: HashMap<String, (String, String)>,
}

fn well_formed(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

/// `resourceversion.CompareResourceVersion`: `None` when either side is not a positive integer
/// without leading zeros, which upstream treats as "do not block".
fn compare(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    if !well_formed(a) || !well_formed(b) {
        return None;
    }
    Some(a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
}

impl Consistency {
    /// Records `rv` for `owner`, keeping the newest. A record of another uid is replaced.
    pub fn wrote_at(&mut self, owner: &str, uid: &str, rv: &str) {
        match self.writes.get_mut(owner) {
            Some((u, old)) if u == uid => {
                if compare(old, rv).is_none_or(|o| o.is_lt()) {
                    *old = rv.to_owned();
                }
            }
            _ => {
                self.writes
                    .insert(owner.to_owned(), (uid.to_owned(), rv.to_owned()));
            }
        }
    }

    /// Forgets `owner` when `uid` matches; an empty `uid` forgets it whatever the uid.
    pub fn clear(&mut self, owner: &str, uid: &str) {
        if self
            .writes
            .get(owner)
            .is_some_and(|(u, _)| uid.is_empty() || u == uid)
        {
            self.writes.remove(owner);
        }
    }

    /// Ok once `read` (the informer's last synced version) is at least what was written, and
    /// the record is then dropped. An empty or malformed version never blocks.
    pub fn ensure_ready(&mut self, owner: &str, read: &str) -> Result<(), Stale> {
        let Some((uid, wrote)) = self.writes.get(owner) else {
            return Ok(());
        };
        if read.is_empty() || compare(wrote, read).is_none_or(|o| o.is_le()) {
            let uid = uid.clone();
            self.clear(owner, &uid);
            return Ok(());
        }
        Err(Stale {
            read: read.to_owned(),
            wrote: wrote.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_older_than_the_write_blocks_until_it_catches_up() {
        let mut c = Consistency::default();
        c.wrote_at("ns/a", "u1", "100");
        let e = c.ensure_ready("ns/a", "99").unwrap_err();
        assert_eq!((e.read.as_str(), e.wrote.as_str()), ("99", "100"));
        assert!(
            c.ensure_ready("ns/a", "99").is_err(),
            "a blocked check must keep its record or the next sync would run on the stale cache"
        );
        assert!(c.ensure_ready("ns/a", "100").is_ok());
        assert!(
            c.ensure_ready("ns/a", "1").is_ok(),
            "a satisfied record is dropped, so later reads are never blocked by it"
        );
    }

    #[test]
    fn versions_compare_as_integers_not_as_text() {
        let mut c = Consistency::default();
        c.wrote_at("o", "u", "1000");
        assert!(
            c.ensure_ready("o", "999").is_err(),
            "lexical order would call 999 newer than 1000 and let a stale read through"
        );
        assert!(c.ensure_ready("o", "1001").is_ok());
    }

    #[test]
    fn only_the_newest_write_is_kept() {
        let mut c = Consistency::default();
        c.wrote_at("o", "u", "200");
        c.wrote_at("o", "u", "150");
        assert!(c.ensure_ready("o", "199").is_err());
    }

    #[test]
    fn a_recreated_object_starts_a_fresh_record() {
        let mut c = Consistency::default();
        c.wrote_at("o", "old", "500");
        c.wrote_at("o", "new", "10");
        assert!(
            c.ensure_ready("o", "10").is_ok(),
            "the deleted object's version must not block its same-named successor"
        );
    }

    #[test]
    fn clear_respects_the_uid_unless_it_is_empty() {
        let mut c = Consistency::default();
        c.wrote_at("o", "u", "50");
        c.clear("o", "other");
        assert!(c.ensure_ready("o", "1").is_err());
        c.clear("o", "");
        assert!(c.ensure_ready("o", "1").is_ok());
    }

    #[test]
    fn unreadable_versions_never_block_syncing() {
        let mut c = Consistency::default();
        c.wrote_at("a", "u", "10");
        assert!(c.ensure_ready("a", "").is_ok(), "an informer that has not listed yet");
        c.wrote_at("b", "u", "10");
        assert!(c.ensure_ready("b", "abc").is_ok());
        c.wrote_at("c", "u", "010");
        assert!(c.ensure_ready("c", "5").is_ok());
    }
}
