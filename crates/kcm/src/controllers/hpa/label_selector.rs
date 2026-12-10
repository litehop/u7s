//! The two selector forms the HPA meets: the `status.selector` string of a scale subresource,
//! which `labels.Parse` reads, and the `LabelSelector` of a metric, which
//! `LabelSelectorAsSelector` turns into a string for the metrics APIs.

use crate::selector::{IntoSelector, LabelSelector, Selector};
use serde_json::{json, Value};

fn is_alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

/// `[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?`, at most 63 characters.
fn valid_name(s: &str, max: usize) -> bool {
    let (Some(first), Some(last)) = (s.chars().next(), s.chars().last()) else {
        return false;
    };
    s.len() <= max
        && is_alnum(first)
        && is_alnum(last)
        && s.chars().all(|c| is_alnum(c) || matches!(c, '-' | '_' | '.'))
}

fn valid_key(k: &str) -> Result<(), String> {
    let bad = || format!("invalid label key {k:?}");
    let (prefix, name) = match k.split_once('/') {
        Some((p, n)) => (Some(p), n),
        None => (None, k),
    };
    if !valid_name(name, 63) {
        return Err(bad());
    }
    match prefix {
        Some(p) if p.is_empty() || p.len() > 253 || !p.split('.').all(|l| valid_name(l, 63)) => {
            Err(bad())
        }
        _ => Ok(()),
    }
}

fn valid_value(v: &str) -> Result<(), String> {
    if v.is_empty() || valid_name(v, 63) {
        Ok(())
    } else {
        Err(format!("invalid label value {v:?}"))
    }
}

struct Lexer<'a> {
    rest: &'a str,
}

impl<'a> Lexer<'a> {
    fn skip_ws(&mut self) {
        self.rest = self.rest.trim_start();
    }

    fn eat(&mut self, token: &str) -> bool {
        self.skip_ws();
        match self.rest.strip_prefix(token) {
            Some(r) => {
                self.rest = r;
                true
            }
            None => false,
        }
    }

    /// A run of characters that are neither blanks nor operator symbols; possibly empty.
    fn ident(&mut self) -> &'a str {
        self.skip_ws();
        let end = self
            .rest
            .find(|c: char| c.is_whitespace() || "=!(),<>".contains(c))
            .unwrap_or(self.rest.len());
        let (id, rest) = self.rest.split_at(end);
        self.rest = rest;
        id
    }

    fn at_end(&mut self) -> bool {
        self.skip_ws();
        self.rest.is_empty()
    }

    /// The word `in` or `notin`, only when a blank or `(` follows.
    fn set_operator(&mut self) -> Option<&'static str> {
        self.skip_ws();
        for op in ["notin", "in"] {
            if let Some(r) = self.rest.strip_prefix(op) {
                if r.starts_with(|c: char| c.is_whitespace() || c == '(') {
                    self.rest = r;
                    return Some(op);
                }
            }
        }
        None
    }

    fn values(&mut self) -> Result<Vec<String>, String> {
        if !self.eat("(") {
            return Err("found an operator without its value set".into());
        }
        let mut out = Vec::new();
        if self.eat(")") {
            return Ok(out);
        }
        loop {
            let v = self.ident();
            valid_value(v)?;
            out.push(v.to_owned());
            if self.eat(")") {
                return Ok(out);
            }
            if !self.eat(",") {
                return Err("found a value set that is not closed".into());
            }
        }
    }
}

fn requirement(l: &mut Lexer) -> Result<Value, String> {
    let negated = l.eat("!");
    let key = l.ident();
    if key.is_empty() {
        return Err("found a requirement without a key".into());
    }
    valid_key(key)?;
    let expr = |op: &str, values: Vec<String>| json!({"key": key, "operator": op, "values": values});
    if negated {
        return Ok(json!({"key": key, "operator": "DoesNotExist"}));
    }
    if let Some(op) = l.set_operator() {
        let op = if op == "in" { "In" } else { "NotIn" };
        return Ok(expr(op, l.values()?));
    }
    let single = |l: &mut Lexer, op: &str| -> Result<Value, String> {
        let v = l.ident();
        valid_value(v)?;
        Ok(expr(op, vec![v.to_owned()]))
    };
    if l.eat("!=") {
        return single(l, "NotIn");
    }
    if l.eat("==") || l.eat("=") {
        return single(l, "In");
    }
    if l.eat("<") || l.eat(">") {
        return Err("the '<' and '>' operators are not supported".into());
    }
    Ok(json!({"key": key, "operator": "Exists"}))
}

/// `labels.Parse`. The numeric `<` and `>` operators are not supported: the cached selector
/// has no numeric comparison.
pub fn parse(s: &str) -> Result<Selector, String> {
    let mut l = Lexer { rest: s };
    let mut exprs = Vec::new();
    let mut comma = false;
    while !l.at_end() {
        exprs.push(requirement(&mut l).map_err(|e| format!("unable to parse requirement: {e}"))?);
        comma = l.eat(",");
        if !comma && !l.at_end() {
            return Err(format!(
                "unable to parse requirement: found {:?}, expected: ',' or end of selector",
                l.rest
            ));
        }
    }
    if comma {
        return Err("unable to parse requirement: expected an identifier after ','".into());
    }
    serde_json::from_value::<LabelSelector>(json!({"matchExpressions": exprs}))
        .ok()
        .and_then(IntoSelector::into_selector)
        .ok_or_else(|| format!("unable to parse requirement in {s:?}"))
}

/// `LabelSelectorAsSelector(sel).String()`: requirements sorted by key. A nil selector selects
/// nothing and an empty one everything; both print as the empty string.
pub fn to_query(sel: Option<&Value>) -> Result<String, String> {
    let Some(sel) = sel.filter(|s| !s.is_null()) else {
        return Ok(String::new());
    };
    let mut reqs: Vec<(String, String)> = Vec::new();
    for (k, v) in sel["matchLabels"].as_object().into_iter().flatten() {
        let v = v.as_str().unwrap_or_default();
        valid_key(k)?;
        valid_value(v)?;
        reqs.push((k.clone(), format!("{k}={v}")));
    }
    for e in sel["matchExpressions"].as_array().into_iter().flatten() {
        let key = e["key"].as_str().unwrap_or_default();
        valid_key(key)?;
        let mut values: Vec<&str> = e["values"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let op = e["operator"].as_str().unwrap_or_default();
        let text = match op {
            "In" | "NotIn" if values.is_empty() => {
                return Err("for 'in', 'notin' operators, values set can't be empty".into())
            }
            "Exists" | "DoesNotExist" if !values.is_empty() => {
                return Err(
                    "values set must be empty for exists and does not exist".into()
                )
            }
            "In" | "NotIn" => {
                values.sort_unstable();
                for v in &values {
                    valid_value(v)?;
                }
                let word = if op == "In" { "in" } else { "notin" };
                format!("{key} {word} ({})", values.join(","))
            }
            "Exists" => key.to_owned(),
            "DoesNotExist" => format!("!{key}"),
            _ => return Err(format!("{op:?} is not a valid label selector operator")),
        };
        reqs.push((key.to_owned(), text));
    }
    reqs.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(reqs
        .into_iter()
        .map(|(_, t)| t)
        .collect::<Vec<_>>()
        .join(","))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narrow::PackedLabels;

    fn labels(v: Value) -> PackedLabels {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn scale_selector_strings_select_the_pods_the_apiserver_formats_them_for() {
        let s = parse("app=web,tier in (a,b),!canary,env!=dev,owner").unwrap();
        assert!(s.matches(&labels(json!({"app": "web", "tier": "b", "env": "prod", "owner": "x"}))));
        for (case, l) in [
            ("a value outside the set", json!({"app": "web", "tier": "c", "owner": "x"})),
            ("the negated key present", json!({"app": "web", "tier": "a", "canary": "1", "owner": "x"})),
            ("the != value", json!({"app": "web", "tier": "a", "env": "dev", "owner": "x"})),
            ("the exists key missing", json!({"app": "web", "tier": "a"})),
        ] {
            assert!(
                !s.matches(&labels(l)),
                "{case} must not match, or the HPA would count pods of another workload"
            );
        }
    }

    #[test]
    fn duplicate_equality_keys_are_anded_not_collapsed() {
        let s = parse("a=b,a=c").unwrap();
        assert!(
            !s.matches(&labels(json!({"a": "b"}))) && !s.matches(&labels(json!({"a": "c"}))),
            "labels.Parse keeps both requirements, which no pod can satisfy"
        );
    }

    #[test]
    fn an_empty_value_is_a_value() {
        let s = parse("a=").unwrap();
        assert!(s.matches(&labels(json!({"a": ""}))));
        assert!(!s.matches(&labels(json!({"a": "x"}))));
    }

    #[test]
    fn malformed_selectors_are_rejected_so_the_hpa_reports_invalid_selector() {
        for bad in [
            "a in",
            "a in (b",
            "a in ()",
            "=b",
            "a=b c=d",
            "a=b,",
            "a b",
            "-a=b",
            "a=-b",
            "a>1",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} must not parse");
        }
    }

    #[test]
    fn metric_selectors_print_sorted_as_labels_selector_does() {
        let sel = json!({
            "matchLabels": {"zone": "a"},
            "matchExpressions": [
                {"key": "app", "operator": "In", "values": ["y", "x"]},
                {"key": "gone", "operator": "DoesNotExist"},
                {"key": "tier", "operator": "NotIn", "values": ["t"]},
                {"key": "up", "operator": "Exists"},
            ]
        });
        assert_eq!(
            to_query(Some(&sel)).unwrap(),
            "app in (x,y),!gone,tier notin (t),up,zone=a"
        );
        assert_eq!(to_query(None).unwrap(), "");
        assert_eq!(to_query(Some(&json!({}))).unwrap(), "");
    }

    #[test]
    fn an_invalid_metric_selector_is_an_error_not_a_match_everything_query() {
        for bad in [
            json!({"matchExpressions": [{"key": "a", "operator": "In"}]}),
            json!({"matchExpressions": [{"key": "a", "operator": "Exists", "values": ["x"]}]}),
            json!({"matchExpressions": [{"key": "a", "operator": "Like", "values": ["x"]}]}),
            json!({"matchLabels": {"-a": "b"}}),
        ] {
            assert!(
                to_query(Some(&bad)).is_err(),
                "{bad} would otherwise average an unrelated metric"
            );
        }
    }
}
