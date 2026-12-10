//! Per-namespace store of HPA selectors, used to find pods claimed by more than one HPA. Matches
//! upstream's `hpaSelectorStore`, the `HPAOptimizedSelectorStore` implementation.

use crate::{narrow::PackedLabels, selector::Selector};
use std::{
    collections::{HashMap, HashSet},
    sync::RwLock,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub namespace: String,
    pub name: String,
}

#[derive(Default)]
pub struct SelectorStore {
    namespaces: RwLock<HashMap<String, HashMap<Key, Selector>>>,
}

impl SelectorStore {
    /// Inserts only a new key; true if inserted.
    pub fn put_if_absent(&self, namespace: &str, key: Key, selector: Selector) -> bool {
        let mut all = self.namespaces.write().unwrap();
        let ns = all.entry(namespace.to_string()).or_default();
        if ns.contains_key(&key) {
            return false;
        }
        ns.insert(key, selector);
        true
    }

    /// Updates only an existing key; true if updated.
    pub fn put_if_present(&self, namespace: &str, key: &Key, selector: Selector) -> bool {
        let mut all = self.namespaces.write().unwrap();
        match all.get_mut(namespace).and_then(|ns| ns.get_mut(key)) {
            Some(slot) => {
                *slot = selector;
                true
            }
            None => false,
        }
    }

    pub fn delete(&self, namespace: &str, key: &Key) {
        let mut all = self.namespaces.write().unwrap();
        if let Some(ns) = all.get_mut(namespace) {
            ns.remove(key);
            if ns.is_empty() {
                all.remove(namespace);
            }
        }
    }

    /// Keys of the HPAs in `namespace` whose selector matches at least one pod's labels, stopping
    /// at `limit` distinct HPAs when `limit > 0`. Pods sharing a label set are matched once.
    pub fn hpas_matching_pods<'a>(
        &self,
        namespace: &str,
        pod_labels: impl IntoIterator<Item = &'a PackedLabels>,
        limit: usize,
    ) -> Vec<Key> {
        let all = self.namespaces.read().unwrap();
        let Some(selectors) = all.get(namespace).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let unique: Vec<&PackedLabels> = pod_labels
            .into_iter()
            .filter(|l| seen.insert(l.iter().collect::<Vec<_>>()))
            .collect();
        let mut hpas: HashSet<&Key> = HashSet::new();
        for labels in unique {
            for (key, sel) in selectors {
                if sel.matches(labels) {
                    hpas.insert(key);
                    if limit > 0 && hpas.len() >= limit {
                        return hpas.into_iter().cloned().collect();
                    }
                }
            }
        }
        hpas.into_iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selector::{IntoSelector, LabelSelector};
    use serde_json::json;

    fn key(name: &str) -> Key {
        Key {
            namespace: "ns".into(),
            name: name.into(),
        }
    }

    fn sel(labels: serde_json::Value) -> Selector {
        serde_json::from_value::<LabelSelector>(json!({ "matchLabels": labels }))
            .unwrap()
            .into_selector()
            .unwrap()
    }

    fn labels(v: serde_json::Value) -> PackedLabels {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn put_if_absent_never_overwrites_and_put_if_present_never_creates() {
        let s = SelectorStore::default();
        assert!(!s.put_if_present("ns", &key("a"), sel(json!({"app": "x"}))));
        assert!(s.put_if_absent("ns", key("a"), sel(json!({"app": "x"}))));
        assert!(!s.put_if_absent("ns", key("a"), sel(json!({"app": "y"}))));
        let pods = [labels(json!({"app": "x"}))];
        assert_eq!(
            s.hpas_matching_pods("ns", &pods, 0).len(),
            1,
            "the first registration stays"
        );
        assert!(s.put_if_present("ns", &key("a"), sel(json!({"app": "y"}))));
        assert!(
            s.hpas_matching_pods("ns", &pods, 0).is_empty(),
            "an update replaces the selector"
        );
    }

    #[test]
    fn a_deleted_hpa_is_not_resurrected_by_a_late_reconcile() {
        let s = SelectorStore::default();
        s.put_if_absent("ns", key("a"), sel(json!({})));
        s.delete("ns", &key("a"));
        assert!(
            !s.put_if_present("ns", &key("a"), sel(json!({}))),
            "a reconcile racing the delete must not re-register the HPA"
        );
        assert!(
            s.namespaces.read().unwrap().is_empty(),
            "empty namespaces are dropped"
        );
    }

    #[test]
    fn two_hpas_selecting_the_same_pod_are_both_reported() {
        let s = SelectorStore::default();
        s.put_if_absent("ns", key("a"), sel(json!({"app": "x"})));
        s.put_if_absent("ns", key("b"), sel(json!({"tier": "web"})));
        s.put_if_absent("ns", key("c"), sel(json!({"app": "other"})));
        let pods = [labels(json!({"app": "x", "tier": "web"}))];
        let mut got: Vec<_> = s
            .hpas_matching_pods("ns", &pods, 0)
            .into_iter()
            .map(|k| k.name)
            .collect();
        got.sort();
        assert_eq!(
            got,
            ["a", "b"],
            "overlap is how AmbiguousSelector is detected"
        );
    }

    #[test]
    fn limit_short_circuits_and_namespaces_are_isolated() {
        let s = SelectorStore::default();
        for n in ["a", "b", "c"] {
            s.put_if_absent("ns", key(n), sel(json!({"app": "x"})));
        }
        let pods = [labels(json!({"app": "x"})), labels(json!({"app": "x"}))];
        assert_eq!(s.hpas_matching_pods("ns", &pods, 2).len(), 2);
        assert_eq!(s.hpas_matching_pods("ns", &pods, 0).len(), 3);
        assert!(s.hpas_matching_pods("other", &pods, 0).is_empty());
    }
}
