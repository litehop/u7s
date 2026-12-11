//! A bounded cache whose entries expire after a per-entry TTL, as the LRU expire caches of the
//! delegated authenticator and authorizer.

use std::{collections::HashMap, sync::Mutex};
use tokio::time::{Duration, Instant};

pub struct TtlCache<V> {
    cap: usize,
    entries: Mutex<HashMap<String, (Instant, V)>>,
}

impl<V: Clone> TtlCache<V> {
    pub fn new(cap: usize) -> Self {
        TtlCache {
            cap,
            entries: Mutex::default(),
        }
    }

    pub fn get(&self, key: &str) -> Option<V> {
        let mut m = self.entries.lock().unwrap();
        match m.get(key) {
            Some((expires, v)) if *expires > Instant::now() => Some(v.clone()),
            Some(_) => {
                m.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn put(&self, key: String, value: V, ttl: Duration) {
        let now = Instant::now();
        let mut m = self.entries.lock().unwrap();
        if m.len() >= self.cap && !m.contains_key(&key) {
            m.retain(|_, (expires, _)| *expires > now);
            if m.len() >= self.cap {
                let oldest = m
                    .iter()
                    .min_by_key(|(_, (e, _))| *e)
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    m.remove(&k);
                }
            }
        }
        m.insert(key, (now + ttl, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_answer_is_served_until_its_ttl_then_asked_again() {
        let c = TtlCache::new(8);
        c.put("k".into(), 1, Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(9)).await;
        assert_eq!(
            c.get("k"),
            Some(1),
            "inside the TTL a scrape must not cost the apiserver a review"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            c.get("k"),
            None,
            "a revoked token or role must stop working within the TTL"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_cache_evicts_the_oldest_entry_instead_of_growing() {
        let c = TtlCache::new(2);
        c.put("a".into(), 1, Duration::from_secs(10));
        tokio::time::advance(Duration::from_secs(1)).await;
        c.put("b".into(), 2, Duration::from_secs(10));
        c.put("c".into(), 3, Duration::from_secs(10));
        assert_eq!(
            c.get("a"),
            None,
            "unbounded token variety must not grow memory"
        );
        assert_eq!((c.get("b"), c.get("c")), (Some(2), Some(3)));
    }
}
