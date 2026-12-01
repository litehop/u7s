//! Go's semantic equality of pod templates, applied to JSON. Go decodes a template into typed
//! structs, so `kubectl rollout undo` and other typed clients drop what Go cannot tell from
//! absent: zero plain scalars, `{}` for non-pointer structs, empty slices and maps. A pointer
//! to a zero value (`terminationGracePeriodSeconds: 0`, `emptyDir: {}`) stays a real value.
//!
//! The field classes come from a table generated from the upstream type definitions. A path
//! missing from the table is treated as significant, so a field added upstream causes an extra
//! rollout rather than a swallowed edit.

use serde_json::Value;

mod table;

#[cfg(test)]
mod behavior;
#[cfg(test)]
mod gen;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Class {
    PointerScalar,
    ValueScalar,
    PointerStruct,
    ValueStruct,
    Slice,
    Map,
}

fn class(path: &str) -> Option<Class> {
    table::FIELDS
        .binary_search_by_key(&path, |(p, _)| p)
        .ok()
        .map(|i| table::FIELDS[i].1)
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// Removes from `v` (a pod template) everything Go's equality ignores.
pub fn normalize(v: &mut Value) {
    walk(v, "");
}

fn walk(v: &mut Value, path: &str) {
    match v {
        Value::Object(m) if class(path) == Some(Class::Map) => {
            let child = format!("{path}{{}}");
            m.values_mut().for_each(|x| walk(x, &child));
        }
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                walk(x, &join(path, k));
            }
            m.retain(|k, x| {
                let c = class(&join(path, k));
                match x {
                    Value::Null => false,
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(o) => {
                        !(o.is_empty() && matches!(c, Some(Class::ValueStruct | Class::Map)))
                    }
                    Value::Bool(false) => c != Some(Class::ValueScalar),
                    Value::Number(n) if n.as_f64() == Some(0.0) => c != Some(Class::ValueScalar),
                    Value::String(s) if s.is_empty() => c != Some(Class::ValueScalar),
                    _ => true,
                }
            });
        }
        Value::Array(a) => {
            let child = format!("{path}[]");
            a.iter_mut().for_each(|x| walk(x, &child));
        }
        _ => {}
    }
}
