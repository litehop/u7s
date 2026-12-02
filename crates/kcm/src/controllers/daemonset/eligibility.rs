//! Which nodes a DaemonSet's pods belong on, as pure functions of the pod template and a node:
//! upstream's `NodeShouldRunDaemonPod` with its node-affinity matching (nodeName, nodeSelector,
//! required node affinity) and taint toleration, including the tolerations every daemon pod gets.
//!
//! Tolerations compare as upstream does with `TaintTolerationComparisonOperators` off (its
//! default): `Lt` and `Gt` never tolerate. Label and value syntax is not re-validated; the
//! apiserver rejected a template that violates it.

use crate::narrow::Node;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

const NOT_READY: &str = "node.kubernetes.io/not-ready";
const UNREACHABLE: &str = "node.kubernetes.io/unreachable";
const DISK_PRESSURE: &str = "node.kubernetes.io/disk-pressure";
const MEMORY_PRESSURE: &str = "node.kubernetes.io/memory-pressure";
const PID_PRESSURE: &str = "node.kubernetes.io/pid-pressure";
const UNSCHEDULABLE: &str = "node.kubernetes.io/unschedulable";
const NETWORK_UNAVAILABLE: &str = "node.kubernetes.io/network-unavailable";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Toleration {
    pub key: String,
    pub operator: String,
    pub value: String,
    pub effect: String,
    pub toleration_seconds: Option<i64>,
}

impl Toleration {
    fn exists(key: &str, effect: &str) -> Toleration {
        Toleration {
            key: key.into(),
            operator: "Exists".into(),
            effect: effect.into(),
            ..Toleration::default()
        }
    }

    /// Same `<key,effect,operator,value>`: upstream's `MatchToleration`.
    fn same_identity(&self, o: &Toleration) -> bool {
        self.key == o.key
            && self.effect == o.effect
            && self.operator == o.operator
            && self.value == o.value
    }

    fn tolerates(&self, taint: &Taint<'_>) -> bool {
        if !self.effect.is_empty() && self.effect != taint.effect {
            return false;
        }
        if !self.key.is_empty() && self.key != taint.key {
            return false;
        }
        match self.operator.as_str() {
            "" | "Equal" => self.value == taint.value,
            "Exists" => true,
            _ => false,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({});
        for (k, s) in [
            ("key", &self.key),
            ("operator", &self.operator),
            ("value", &self.value),
            ("effect", &self.effect),
        ] {
            if !s.is_empty() {
                v[k] = json!(s);
            }
        }
        if let Some(s) = self.toleration_seconds {
            v["tolerationSeconds"] = json!(s);
        }
        v
    }
}

/// The tolerations every daemon pod carries so node problems do not evict it or keep it off:
/// upstream's `AddOrUpdateDaemonPodTolerations`. A toleration of the same identity is replaced
/// by the default (which has no `tolerationSeconds`).
pub fn with_default_tolerations(
    mut tolerations: Vec<Toleration>,
    host_network: bool,
) -> Vec<Toleration> {
    let mut defaults = vec![
        Toleration::exists(NOT_READY, "NoExecute"),
        Toleration::exists(UNREACHABLE, "NoExecute"),
        Toleration::exists(DISK_PRESSURE, "NoSchedule"),
        Toleration::exists(MEMORY_PRESSURE, "NoSchedule"),
        Toleration::exists(PID_PRESSURE, "NoSchedule"),
        Toleration::exists(UNSCHEDULABLE, "NoSchedule"),
    ];
    if host_network {
        defaults.push(Toleration::exists(NETWORK_UNAVAILABLE, "NoSchedule"));
    }
    for d in defaults {
        let mut found = false;
        for t in tolerations.iter_mut().filter(|t| t.same_identity(&d)) {
            *t = d.clone();
            found = true;
        }
        if !found {
            tolerations.push(d);
        }
    }
    tolerations
}

struct Taint<'a> {
    key: &'a str,
    value: &'a str,
    effect: &'a str,
}

fn node_taints(n: &Node) -> impl Iterator<Item = Taint<'_>> {
    n.spec
        .iter()
        .flat_map(|s| s.taints.iter().flatten())
        .map(|t| Taint {
            key: &t.key,
            value: t.value.as_deref().unwrap_or(""),
            effect: t.effect.as_deref().unwrap_or(""),
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    In,
    NotIn,
    Exists,
    DoesNotExist,
    Gt,
    Lt,
}

#[derive(Clone, Debug)]
struct Requirement {
    key: String,
    op: Op,
    values: Vec<String>,
    /// The comparison value of `Gt` and `Lt`.
    bound: i64,
}

impl Requirement {
    /// `None` for a requirement the label selector parser rejects.
    fn parse(r: &RawRequirement) -> Option<Requirement> {
        let values = r.values.clone().unwrap_or_default();
        let (op, ok) = match r.operator.as_str() {
            "In" => (Op::In, !values.is_empty()),
            "NotIn" => (Op::NotIn, !values.is_empty()),
            "Exists" => (Op::Exists, values.is_empty()),
            "DoesNotExist" => (Op::DoesNotExist, values.is_empty()),
            "Gt" => (Op::Gt, values.len() == 1),
            "Lt" => (Op::Lt, values.len() == 1),
            _ => return None,
        };
        let bound = if matches!(op, Op::Gt | Op::Lt) && ok {
            values[0].parse::<i64>().ok()?
        } else {
            0
        };
        ok.then(|| Requirement {
            key: r.key.clone(),
            op,
            values,
            bound,
        })
    }

    fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        let have = labels.get(&self.key);
        match self.op {
            Op::In => have.is_some_and(|v| self.values.contains(v)),
            Op::NotIn => !have.is_some_and(|v| self.values.contains(v)),
            Op::Exists => have.is_some(),
            Op::DoesNotExist => have.is_none(),
            Op::Gt => have
                .and_then(|v| v.parse::<i64>().ok())
                .is_some_and(|v| v > self.bound),
            Op::Lt => have
                .and_then(|v| v.parse::<i64>().ok())
                .is_some_and(|v| v < self.bound),
        }
    }
}

/// A field requirement: `metadata.name` is the only field a node exposes, so any other key
/// compares against the empty string.
#[derive(Clone, Debug)]
struct FieldRequirement {
    key: String,
    equal: bool,
    value: String,
}

impl FieldRequirement {
    fn parse(r: &RawRequirement) -> Option<FieldRequirement> {
        let equal = match r.operator.as_str() {
            "In" => true,
            "NotIn" => false,
            _ => return None,
        };
        match r.values.as_deref() {
            Some([v]) => Some(FieldRequirement {
                key: r.key.clone(),
                equal,
                value: v.clone(),
            }),
            _ => None,
        }
    }

    fn matches(&self, node_name: &str) -> bool {
        let have = if self.key == "metadata.name" {
            node_name
        } else {
            ""
        };
        (have == self.value) == self.equal
    }
}

#[derive(Clone, Debug)]
struct Term {
    exprs: Vec<Requirement>,
    fields: Vec<FieldRequirement>,
}

#[derive(Deserialize, Default, Clone)]
struct RawRequirement {
    #[serde(default)]
    key: String,
    #[serde(default)]
    operator: String,
    values: Option<Vec<String>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawTerm {
    match_expressions: Vec<RawRequirement>,
    match_fields: Vec<RawRequirement>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RawSpec {
    node_name: String,
    node_selector: BTreeMap<String, String>,
    tolerations: Vec<Toleration>,
    host_network: bool,
}

impl Term {
    /// `None` for an empty term (selects nothing) and for one with a requirement that fails to
    /// parse (never matches).
    fn parse(t: &RawTerm) -> Option<Term> {
        if t.match_expressions.is_empty() && t.match_fields.is_empty() {
            return None;
        }
        Some(Term {
            exprs: t
                .match_expressions
                .iter()
                .map(Requirement::parse)
                .collect::<Option<_>>()?,
            fields: t
                .match_fields
                .iter()
                .map(FieldRequirement::parse)
                .collect::<Option<_>>()?,
        })
    }

    fn matches(&self, node: &Node) -> bool {
        let empty = BTreeMap::new();
        let labels = node.metadata.labels.as_ref().unwrap_or(&empty);
        self.exprs.iter().all(|r| r.matches(labels))
            && (node.metadata.name.is_empty()
                || self.fields.iter().all(|f| f.matches(&node.metadata.name)))
    }
}

/// What a DaemonSet's pod template says about where its pods may run.
#[derive(Clone, Debug)]
pub struct Constraints {
    node_name: String,
    node_selector: BTreeMap<String, String>,
    /// `None` when the template has no required node affinity; `Some` of no usable terms
    /// matches no node.
    required: Option<Vec<Term>>,
    tolerations: Vec<Toleration>,
}

impl Constraints {
    /// Reads `spec.template`. The default tolerations are included.
    pub fn from_template(template: &Value) -> Constraints {
        let spec = template.get("spec").cloned().unwrap_or(Value::Null);
        let raw: RawSpec = serde_json::from_value(spec.clone()).unwrap_or_default();
        let required = spec
            .pointer("/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution")
            .filter(|v| !v.is_null())
            .map(|sel| {
                sel.get("nodeSelectorTerms")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        Term::parse(&serde_json::from_value::<RawTerm>(t.clone()).ok()?)
                    })
                    .collect()
            });
        Constraints {
            node_name: raw.node_name,
            node_selector: raw.node_selector,
            required,
            tolerations: with_default_tolerations(raw.tolerations, raw.host_network),
        }
    }

    fn fits_affinity(&self, node: &Node) -> bool {
        let empty = BTreeMap::new();
        let labels = node.metadata.labels.as_ref().unwrap_or(&empty);
        if !self
            .node_selector
            .iter()
            .all(|(k, v)| labels.get(k) == Some(v))
        {
            return false;
        }
        self.required
            .as_ref()
            .is_none_or(|terms| terms.iter().any(|t| t.matches(node)))
    }

    fn untolerated(&self, node: &Node, effects: &[&str]) -> bool {
        node_taints(node)
            .filter(|t| effects.contains(&t.effect))
            .any(|t| !self.tolerations.iter().any(|tol| tol.tolerates(&t)))
    }

    /// `(should_run, should_continue_running)`: whether a pod belongs on `node` if none runs
    /// there, and whether one already running should stay. A pod that tolerates `NoExecute`
    /// taints keeps running on a node it would not be newly scheduled to.
    pub fn node_should_run(&self, node: &Node) -> (bool, bool) {
        if !self.node_name.is_empty() && self.node_name != node.metadata.name {
            return (false, false);
        }
        if !self.fits_affinity(node) {
            return (false, false);
        }
        if self.untolerated(node, &["NoExecute", "NoSchedule"]) {
            return (false, !self.untolerated(node, &["NoExecute"]));
        }
        (true, true)
    }

    pub fn tolerations(&self) -> &[Toleration] {
        &self.tolerations
    }
}

/// A node's inputs to `node_should_run` differ: only labels and taints matter, so a heartbeat
/// does not wake every DaemonSet.
pub fn scheduling_inputs_changed(old: &Node, new: &Node) -> bool {
    let labels = |n: &Node| n.metadata.labels.clone().unwrap_or_default();
    let taints = |n: &Node| {
        n.spec
            .as_ref()
            .and_then(|s| s.taints.clone())
            .unwrap_or_default()
    };
    labels(old) != labels(new) || taints(old) != taints(new)
}

/// Pins `spec` to `node` with a required node affinity on `metadata.name`, replacing any
/// existing required terms: upstream's `ReplaceDaemonSetPodNodeNameNodeAffinity`.
pub fn pin_to_node(spec: &mut Value, node: &str) {
    let selector = json!({"nodeSelectorTerms": [{"matchFields": [
        {"key": "metadata.name", "operator": "In", "values": [node]}]}]});
    if !spec["affinity"].is_object() {
        spec["affinity"] = json!({});
    }
    if !spec["affinity"]["nodeAffinity"].is_object() {
        spec["affinity"]["nodeAffinity"] = json!({});
    }
    spec["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"] = selector;
}

#[cfg(test)]
mod tests;
