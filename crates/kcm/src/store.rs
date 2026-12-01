//! Object cache partitioned by namespace: a per-namespace lookup is a single
//! map hit, and the namespace index cannot drift from the objects because it
//! is the primary structure. Cluster-scoped objects live under namespace "".

use crate::informer::Object;
use std::{collections::HashMap, sync::Arc};

pub struct Store<T> {
    by_ns: HashMap<String, HashMap<String, Arc<T>>>,
    len: usize,
}

impl<T> Default for Store<T> {
    fn default() -> Self {
        Store {
            by_ns: HashMap::new(),
            len: 0,
        }
    }
}

impl<T: Object> Store<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `obj`, returning the object it replaced.
    pub fn insert(&mut self, obj: Arc<T>) -> Option<Arc<T>> {
        let old = self
            .by_ns
            .entry(obj.namespace().to_owned())
            .or_default()
            .insert(obj.name().to_owned(), obj);
        if old.is_none() {
            self.len += 1;
        }
        old
    }

    pub fn remove(&mut self, ns: &str, name: &str) -> Option<Arc<T>> {
        let names = self.by_ns.get_mut(ns)?;
        let old = names.remove(name)?;
        if names.is_empty() {
            self.by_ns.remove(ns);
        }
        self.len -= 1;
        Some(old)
    }

    pub fn get_arc(&self, ns: &str, name: &str) -> Option<&Arc<T>> {
        self.by_ns.get(ns)?.get(name)
    }

    pub fn get(&self, ns: &str, name: &str) -> Option<&T> {
        self.get_arc(ns, name).map(|o| &**o)
    }

    pub fn contains(&self, ns: &str, name: &str) -> bool {
        self.get_arc(ns, name).is_some()
    }

    /// Only that namespace's objects; no scan of the other namespaces.
    pub fn in_namespace<'a>(&'a self, ns: &str) -> impl Iterator<Item = &'a T> + 'a {
        self.by_ns
            .get(ns)
            .into_iter()
            .flat_map(|m| m.values().map(|o| &**o))
    }

    pub fn in_namespace_arc<'a>(&'a self, ns: &str) -> impl Iterator<Item = &'a Arc<T>> + 'a {
        self.by_ns.get(ns).into_iter().flat_map(|m| m.values())
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.by_ns.values().flat_map(|m| m.values().map(|o| &**o))
    }

    pub fn iter_arc(&self) -> impl Iterator<Item = &Arc<T>> {
        self.by_ns.values().flat_map(|m| m.values())
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<T: Object> FromIterator<T> for Store<T> {
    fn from_iter<I: IntoIterator<Item = T>>(it: I) -> Self {
        let mut s = Store::new();
        for o in it {
            s.insert(Arc::new(o));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct O {
        ns: String,
        name: String,
        v: u32,
    }

    impl Object for O {
        fn namespace(&self) -> &str {
            &self.ns
        }
        fn name(&self) -> &str {
            &self.name
        }
    }

    fn o(ns: &str, name: &str, v: u32) -> Arc<O> {
        Arc::new(O {
            ns: ns.into(),
            name: name.into(),
            v,
        })
    }

    fn names(s: &Store<O>, ns: &str) -> Vec<String> {
        let mut n: Vec<_> = s.in_namespace(ns).map(|o| o.name.clone()).collect();
        n.sort();
        n
    }

    #[test]
    fn namespace_lookup_returns_only_that_namespaces_objects() {
        let mut s = Store::new();
        s.insert(o("a", "x", 1));
        s.insert(o("a", "y", 1));
        s.insert(o("b", "x", 1));
        s.insert(o("", "node", 1));
        assert_eq!(
            names(&s, "a"),
            ["x", "y"],
            "a namespace-scoped sync must not see another namespace's objects (or same-named ones)"
        );
        assert_eq!(names(&s, "b"), ["x"]);
        assert_eq!(names(&s, ""), ["node"]);
        assert!(names(&s, "none").is_empty());
        assert_eq!(s.len(), 4);
    }

    #[test]
    fn namespace_index_stays_correct_across_update_and_delete() {
        let mut s = Store::new();
        s.insert(o("a", "x", 1));
        s.insert(o("a", "y", 1));
        let old = s
            .insert(o("a", "x", 2))
            .expect("update returns the old object");
        assert_eq!(old.v, 1, "update events need the previous object");
        assert_eq!(s.get("a", "x").unwrap().v, 2);
        assert_eq!(s.len(), 2, "an update is not a new object");
        assert_eq!(names(&s, "a"), ["x", "y"]);

        assert!(s.remove("a", "x").is_some());
        assert!(
            s.remove("a", "x").is_none(),
            "double delete must not corrupt len"
        );
        assert_eq!(
            names(&s, "a"),
            ["y"],
            "deleted object must leave the namespace index"
        );
        assert!(!s.contains("a", "x"));
        assert_eq!(s.len(), 1);

        s.remove("a", "y");
        assert!(names(&s, "a").is_empty());
        assert!(s.is_empty());
        assert_eq!(s.iter().count(), 0, "emptied namespaces must not linger");
    }
}
