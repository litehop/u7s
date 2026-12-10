//! Label selectors, decoded from either wire form and matched against packed pod labels.

use crate::narrow::PackedLabels;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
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
}

/// A pod selector. Built only from a valid API selector: a nil or unparseable one is `None`
/// on the owner, which the controller leaves alone.
#[derive(Clone, Debug, Default)]
pub struct Selector {
    labels: Vec<(String, String)>,
    exprs: Vec<Requirement>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawExpr {
    key: String,
    operator: String,
    values: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LabelSelector {
    match_labels: Option<BTreeMap<String, String>>,
    match_expressions: Option<Vec<RawExpr>>,
}

/// Turns a wire selector into a `Selector`, `None` if it is not a valid one.
pub trait IntoSelector {
    fn into_selector(self) -> Option<Selector>;
}

impl IntoSelector for LabelSelector {
    fn into_selector(self) -> Option<Selector> {
        let mut exprs = Vec::new();
        for e in self.match_expressions.into_iter().flatten() {
            let values = e.values.unwrap_or_default();
            let (op, ok) = match e.operator.as_str() {
                "In" => (Op::In, !values.is_empty()),
                "NotIn" => (Op::NotIn, !values.is_empty()),
                "Exists" => (Op::Exists, values.is_empty()),
                "DoesNotExist" => (Op::DoesNotExist, values.is_empty()),
                _ => return None,
            };
            if !ok {
                return None;
            }
            exprs.push(Requirement {
                key: e.key,
                op,
                values,
            });
        }
        Some(Selector {
            labels: self.match_labels.unwrap_or_default().into_iter().collect(),
            exprs,
        })
    }
}

/// A ReplicationController selector is a plain label map.
impl IntoSelector for BTreeMap<String, String> {
    fn into_selector(self) -> Option<Selector> {
        Some(Selector {
            labels: self.into_iter().collect(),
            exprs: Vec::new(),
        })
    }
}

impl Selector {
    /// `labels.Nothing()`: matches no label set, where the default selector matches every one.
    pub fn nothing() -> Selector {
        Selector {
            labels: Vec::new(),
            exprs: vec![Requirement {
                key: String::new(),
                op: Op::In,
                values: Vec::new(),
            }],
        }
    }

    /// A selector from already validated requirements, as `labels.Parse` builds it.
    pub fn from_requirements(reqs: Vec<(String, Op, Vec<String>)>) -> Selector {
        Selector {
            labels: Vec::new(),
            exprs: reqs
                .into_iter()
                .map(|(key, op, values)| Requirement { key, op, values })
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.labels.is_empty() && self.exprs.is_empty()
    }

    pub fn matches(&self, labels: &PackedLabels) -> bool {
        self.labels
            .iter()
            .all(|(k, v)| labels.get(k) == Some(v.as_str()))
            && self.exprs.iter().all(|r| {
                let have = labels.get(&r.key);
                match r.op {
                    Op::In => have.is_some_and(|v| r.values.iter().any(|w| w == v)),
                    Op::NotIn => !have.is_some_and(|v| r.values.iter().any(|w| w == v)),
                    Op::Exists => have.is_some(),
                    Op::DoesNotExist => have.is_none(),
                    Op::Gt | Op::Lt => {
                        let (Some(have), [want]) = (have, r.values.as_slice()) else {
                            return false;
                        };
                        let (Ok(have), Ok(want)) = (have.parse::<i64>(), want.parse::<i64>())
                        else {
                            return false;
                        };
                        if r.op == Op::Gt {
                            have > want
                        } else {
                            have < want
                        }
                    }
                }
            })
    }
}
