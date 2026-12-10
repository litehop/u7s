//! The two selector forms the HPA meets: the `status.selector` string of a scale subresource,
//! which `labels.Parse` reads, and the `LabelSelector` of a metric, which
//! `LabelSelectorAsSelector` turns into a string for the metrics APIs.

use crate::selector::{Op, Selector};
use serde_json::Value;
use std::collections::BTreeSet;

const LABEL_KEY_FMT: &str = "([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9]";
const LABEL_KEY_ERR: &str = "must consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character";
const LABEL_VALUE_ERR: &str = "a valid label must be an empty string or consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character";
const DNS_LABEL_FMT: &str = "[a-z0-9]([-a-z0-9]*[a-z0-9])?";
const DNS_SUBDOMAIN_ERR: &str = "a lowercase RFC 1123 subdomain must consist of lower case alphanumeric characters, '-' or '.', and must start and end with an alphanumeric character";

/// `content.RegexError`.
fn regex_error(msg: &str, re: &str, examples: &[&str]) -> String {
    let mut out = format!("{msg} (e.g. ");
    for (i, e) in examples.iter().enumerate() {
        if i > 0 {
            out.push_str(" or ");
        }
        out.push_str(&format!("'{e}', "));
    }
    out.push_str(&format!("regex used for validation is '{re}')"));
    out
}

/// `[A-Za-z0-9]([-A-Za-z0-9_.]*[A-Za-z0-9])?`
fn matches_label_name(s: &str) -> bool {
    let b = s.as_bytes();
    let (Some(first), Some(last)) = (b.first(), b.last()) else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && last.is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

/// `[a-z0-9]([-a-z0-9]*[a-z0-9])?(\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*`
fn matches_dns_subdomain(s: &str) -> bool {
    let low = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    s.split('.').all(|l| {
        let b = l.as_bytes();
        matches!((b.first(), b.last()), (Some(f), Some(e)) if low(f) && low(e))
            && b.iter().all(|c| low(c) || *c == b'-')
    })
}

/// `content.IsLabelKey`.
fn label_key_errs(k: &str) -> Vec<String> {
    let mut errs = Vec::new();
    let parts: Vec<&str> = k.split('/').collect();
    let name = match parts.as_slice() {
        [name] => name,
        [prefix, name] => {
            if prefix.is_empty() {
                errs.push("prefix part must be non-empty".to_owned());
            } else {
                if prefix.len() > 253 {
                    errs.push("prefix part must be no more than 253 bytes".to_owned());
                }
                if !matches_dns_subdomain(prefix) {
                    let fmt = format!("{DNS_LABEL_FMT}(\\.{DNS_LABEL_FMT})*");
                    errs.push(format!(
                        "prefix part {}",
                        regex_error(DNS_SUBDOMAIN_ERR, &fmt, &["example.com"])
                    ));
                }
            }
            name
        }
        _ => {
            return vec![format!(
                "a valid label key {} with an optional DNS subdomain prefix and '/' (e.g. 'example.com/MyName')",
                regex_error(LABEL_KEY_ERR, LABEL_KEY_FMT, &["MyName", "my.name", "123-abc"])
            )]
        }
    };
    if name.is_empty() {
        errs.push("name part must be non-empty".to_owned());
    } else if name.len() > 63 {
        errs.push("name part must be no more than 63 bytes".to_owned());
    }
    if !matches_label_name(name) {
        errs.push(format!(
            "name part {}",
            regex_error(LABEL_KEY_ERR, LABEL_KEY_FMT, &["MyName", "my.name", "123-abc"])
        ));
    }
    errs
}

/// `content.IsLabelValue`.
fn label_value_errs(v: &str) -> Vec<String> {
    let mut errs = Vec::new();
    if v.len() > 63 {
        errs.push("must be no more than 63 bytes".to_owned());
    }
    if !v.is_empty() && !matches_label_name(v) {
        errs.push(regex_error(
            LABEL_VALUE_ERR,
            &format!("({LABEL_KEY_FMT})?"),
            &["MyValue", "my_value", "12345"],
        ));
    }
    errs
}

fn valid_key(k: &str) -> Result<(), String> {
    match label_key_errs(k) {
        e if e.is_empty() => Ok(()),
        e => Err(format!("invalid label key {k:?}: {}", e.join("; "))),
    }
}

fn valid_value(v: &str) -> Result<(), String> {
    match label_value_errs(v) {
        e if e.is_empty() => Ok(()),
        e => Err(format!("invalid label value {v:?}: {}", e.join("; "))),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tok {
    End,
    ClosedPar,
    Comma,
    Not,
    DoubleEq,
    Eq,
    Gt,
    Ident,
    In,
    Lt,
    NotEq,
    NotIn,
    OpenPar,
}

fn literal_token(s: &str) -> Option<Tok> {
    Some(match s {
        ")" => Tok::ClosedPar,
        "," => Tok::Comma,
        "!" => Tok::Not,
        "==" => Tok::DoubleEq,
        "=" => Tok::Eq,
        ">" => Tok::Gt,
        "in" => Tok::In,
        "<" => Tok::Lt,
        "!=" => Tok::NotEq,
        "notin" => Tok::NotIn,
        "(" => Tok::OpenPar,
        _ => return None,
    })
}

fn is_special(c: u8) -> bool {
    matches!(c, b'=' | b'!' | b'(' | b')' | b',' | b'>' | b'<')
}

fn is_whitespace(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

/// `labels.Lexer`; a NUL byte ends a token like the end of the string does.
struct Lexer<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    fn read(&mut self) -> u8 {
        match self.s.get(self.pos) {
            Some(&c) => {
                self.pos += 1;
                c
            }
            None => 0,
        }
    }

    fn scan_id_or_keyword(&mut self) -> (Tok, String) {
        let mut buf = Vec::new();
        loop {
            match self.read() {
                0 => break,
                c if is_special(c) || is_whitespace(c) => {
                    self.pos -= 1;
                    break;
                }
                c => buf.push(c),
            }
        }
        let s = String::from_utf8_lossy(&buf).into_owned();
        (literal_token(&s).unwrap_or(Tok::Ident), s)
    }

    /// The longest run of special symbols that is a token: `!=`, `==`, `=`, ...
    fn scan_special_symbol(&mut self) -> (Tok, String) {
        let mut last: Option<(Tok, String)> = None;
        let mut buf = Vec::new();
        loop {
            match self.read() {
                0 => break,
                c if is_special(c) => {
                    buf.push(c);
                    let s = String::from_utf8_lossy(&buf).into_owned();
                    if let Some(t) = literal_token(&s) {
                        last = Some((t, s));
                    } else if last.is_some() {
                        self.pos -= 1;
                        break;
                    }
                }
                _ => {
                    self.pos -= 1;
                    break;
                }
            }
        }
        last.expect("every single special symbol is a token")
    }

    fn lex(&mut self) -> (Tok, String) {
        let mut c = self.read();
        while is_whitespace(c) {
            c = self.read();
        }
        match c {
            0 => (Tok::End, String::new()),
            c if is_special(c) => {
                self.pos -= 1;
                self.scan_special_symbol()
            }
            _ => {
                self.pos -= 1;
                self.scan_id_or_keyword()
            }
        }
    }
}

type Req = (String, Op, Vec<String>);

struct Parser {
    items: Vec<(Tok, String)>,
    position: usize,
}

impl Parser {
    fn new(s: &str) -> Parser {
        let mut l = Lexer {
            s: s.as_bytes(),
            pos: 0,
        };
        let mut items = Vec::new();
        loop {
            let item = l.lex();
            let end = item.0 == Tok::End;
            items.push(item);
            if end {
                break;
            }
        }
        Parser { items, position: 0 }
    }

    fn at(&self, i: usize, values: bool) -> (Tok, String) {
        let (tok, lit) = &self.items[i.min(self.items.len() - 1)];
        let tok = match tok {
            Tok::In | Tok::NotIn if values => Tok::Ident,
            t => *t,
        };
        (tok, lit.clone())
    }

    fn lookahead(&self, values: bool) -> (Tok, String) {
        self.at(self.position, values)
    }

    fn consume(&mut self, values: bool) -> (Tok, String) {
        self.position += 1;
        self.at(self.position - 1, values)
    }

    fn parse(&mut self) -> Result<Vec<Req>, String> {
        let mut reqs = Vec::new();
        loop {
            let (tok, lit) = self.lookahead(true);
            match tok {
                Tok::Ident | Tok::Not => {
                    let r = self
                        .requirement()
                        .map_err(|e| format!("unable to parse requirement: {e}"))?;
                    reqs.push(r);
                    let (t, l) = self.consume(true);
                    match t {
                        Tok::End => return Ok(reqs),
                        Tok::Comma => {
                            let (t2, l2) = self.lookahead(true);
                            if t2 != Tok::Ident && t2 != Tok::Not {
                                return Err(format!(
                                    "found '{l2}', expected: identifier after ','"
                                ));
                            }
                        }
                        _ => {
                            return Err(format!("found '{l}', expected: ',' or 'end of string'"))
                        }
                    }
                }
                Tok::End => return Ok(reqs),
                _ => {
                    return Err(format!(
                        "found '{lit}', expected: !, identifier, or 'end of string'"
                    ))
                }
            }
        }
    }

    fn requirement(&mut self) -> Result<Req, String> {
        let (key, inferred) = self.key_and_infer_operator()?;
        if let Some(op) = inferred {
            return new_requirement(key, op, Vec::new());
        }
        let (op, set_based) = self.operator()?;
        let values = if set_based {
            self.values()?
        } else {
            self.exact_value()?
        };
        new_requirement(key, op, values.into_iter().collect())
    }

    fn key_and_infer_operator(&mut self) -> Result<(String, Option<Op>), String> {
        let mut op = None;
        let (mut tok, mut lit) = self.consume(true);
        if tok == Tok::Not {
            op = Some(Op::DoesNotExist);
            (tok, lit) = self.consume(true);
        }
        if tok != Tok::Ident {
            return Err(format!("found '{lit}', expected: identifier"));
        }
        let errs = label_key_errs(&lit);
        if !errs.is_empty() {
            return Err(format!("<nil>: Invalid value: {lit:?}: {}", errs.join("; ")));
        }
        if matches!(self.lookahead(true).0, Tok::End | Tok::Comma) && op.is_none() {
            op = Some(Op::Exists);
        }
        Ok((lit, op))
    }

    /// The operator and whether it takes a value set rather than one exact value.
    fn operator(&mut self) -> Result<(Op, bool), String> {
        let (tok, lit) = self.consume(false);
        Ok(match tok {
            Tok::In => (Op::In, true),
            Tok::NotIn => (Op::NotIn, true),
            Tok::Eq | Tok::DoubleEq => (Op::In, false),
            Tok::NotEq => (Op::NotIn, false),
            Tok::Gt => (Op::Gt, false),
            Tok::Lt => (Op::Lt, false),
            _ => {
                return Err(format!(
                    "found '{lit}', expected: in, notin, =, ==, !=, gt, lt"
                ))
            }
        })
    }

    fn values(&mut self) -> Result<BTreeSet<String>, String> {
        let (tok, lit) = self.consume(true);
        if tok != Tok::OpenPar {
            return Err(format!("found '{lit}' expected: '('"));
        }
        let (tok, lit) = self.lookahead(true);
        match tok {
            Tok::Ident | Tok::Comma => {
                let s = self.identifiers_list()?;
                if self.consume(true).0 != Tok::ClosedPar {
                    return Err(format!("found '{lit}', expected: ')'"));
                }
                Ok(s)
            }
            Tok::ClosedPar => {
                self.consume(true);
                Ok(BTreeSet::from([String::new()]))
            }
            _ => Err(format!("found '{lit}', expected: ',', ')' or identifier")),
        }
    }

    fn identifiers_list(&mut self) -> Result<BTreeSet<String>, String> {
        let mut s = BTreeSet::new();
        loop {
            let (tok, lit) = self.consume(true);
            match tok {
                Tok::Ident => {
                    s.insert(lit);
                    let (t2, l2) = self.lookahead(true);
                    match t2 {
                        Tok::Comma => continue,
                        Tok::ClosedPar => return Ok(s),
                        _ => return Err(format!("found '{l2}', expected: ',' or ')'")),
                    }
                }
                Tok::Comma => {
                    if s.is_empty() {
                        s.insert(String::new());
                    }
                    match self.lookahead(true).0 {
                        Tok::ClosedPar => {
                            s.insert(String::new());
                            return Ok(s);
                        }
                        Tok::Comma => {
                            s.insert(String::new());
                        }
                        _ => {}
                    }
                }
                _ => return Err(format!("found '{lit}', expected: ',', or identifier")),
            }
        }
    }

    fn exact_value(&mut self) -> Result<BTreeSet<String>, String> {
        if matches!(self.lookahead(true).0, Tok::End | Tok::Comma) {
            return Ok(BTreeSet::from([String::new()]));
        }
        let (tok, lit) = self.consume(true);
        if tok == Tok::Ident {
            return Ok(BTreeSet::from([lit]));
        }
        Err(format!("found '{lit}', expected: identifier"))
    }
}

/// `labels.NewRequirement` for the cases the parser can reach: the aggregated field errors of
/// a non-integer `Gt`/`Lt` value or an invalid label value.
fn new_requirement(key: String, op: Op, values: Vec<String>) -> Result<Req, String> {
    let mut errs: Vec<String> = Vec::new();
    let mut push = |e: String| {
        if !errs.contains(&e) {
            errs.push(e);
        }
    };
    if matches!(op, Op::Gt | Op::Lt) {
        for (i, v) in values.iter().enumerate() {
            if v.parse::<i64>().is_err() {
                push(format!(
                    "values[{i}]: Invalid value: {v:?}: for 'Gt', 'Lt' operators, the value must be an integer"
                ));
            }
        }
    }
    for (i, v) in values.iter().enumerate() {
        let e = label_value_errs(v);
        if !e.is_empty() {
            push(format!(
                "values[{i}][{key}]: Invalid value: {v:?}: {}",
                e.join("; ")
            ));
        }
    }
    match errs.len() {
        0 => Ok((key, op, values)),
        1 => Err(errs.remove(0)),
        _ => Err(format!("[{}]", errs.join(", "))),
    }
}

/// `labels.Parse`, with upstream's error texts.
pub fn parse(s: &str) -> Result<Selector, String> {
    Parser::new(s).parse().map(Selector::from_requirements)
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
    use serde_json::json;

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
        for bad in ["a in", "a in (b", "=b", "a=b c=d", "a=b,", "a b", "-a=b", "a=-b"] {
            assert!(parse(bad).is_err(), "{bad:?} must not parse");
        }
    }

    fn reqs(s: &str) -> Result<Vec<(String, Op, Vec<String>)>, String> {
        Parser::new(s).parse()
    }

    fn req(key: &str, op: Op, values: &[&str]) -> (String, Op, Vec<String>) {
        (
            key.to_owned(),
            op,
            values.iter().map(|v| v.to_string()).collect(),
        )
    }

    /// Cases of `TestSelectorParse` and `TestSetSelectorParser` in apimachinery's
    /// `selector_test.go`; a requirement list is the parse result, in input order.
    #[test]
    fn parse_matches_upstream_labels_parse_for_every_operator() {
        use Op::*;
        let ok: Vec<(&str, Vec<Req>)> = vec![
            ("", vec![]),
            ("\rx", vec![req("x", Exists, &[])]),
            ("!x", vec![req("x", DoesNotExist, &[])]),
            ("x= ", vec![req("x", In, &[""])]),
            ("x=,z= ", vec![req("x", In, &[""]), req("z", In, &[""])]),
            ("x==a", vec![req("x", In, &["a"])]),
            ("x>1", vec![req("x", Gt, &["1"])]),
            ("x>1,z<5", vec![req("x", Gt, &["1"]), req("z", Lt, &["5"])]),
            ("x=a,y!=b", vec![req("x", In, &["a"]), req("y", NotIn, &["b"])]),
            ("notin=in", vec![req("notin", In, &["in"])]),
            (
                "this-is-a-dns.domain.com/key-with-dash",
                vec![req("this-is-a-dns.domain.com/key-with-dash", Exists, &[])],
            ),
            (
                "0.1.2.domain/99 notin (10.10.100.1, tick.tack.clock)",
                vec![req("0.1.2.domain/99", NotIn, &["10.10.100.1", "tick.tack.clock"])],
            ),
            ("foo  in\t (abc)", vec![req("foo", In, &["abc"])]),
            ("x notin\n (abc)", vec![req("x", NotIn, &["abc"])]),
            ("x in (abc,)", vec![req("x", In, &["", "abc"])]),
            ("x in (abc,abc)", vec![req("x", In, &["abc"])]),
            ("x in ()", vec![req("x", In, &[""])]),
            ("x in (a,,)", vec![req("x", In, &["", "a"])]),
            ("x in (a,,a,,a,,a,,)", vec![req("x", In, &["", "a"])]),
            (
                "x notin (abc,,def),bar,z in (),w",
                vec![
                    req("x", NotIn, &["", "abc", "def"]),
                    req("bar", Exists, &[]),
                    req("z", In, &[""]),
                    req("w", Exists, &[]),
                ],
            ),
            ("x notin ( )", vec![req("x", NotIn, &[""])]),
            ("x notin (, a)", vec![req("x", NotIn, &["", "a"])]),
            ("a ", vec![req("a", Exists, &[])]),
            (
                "a in (x,y,notin, z,in)",
                vec![req("a", In, &["in", "notin", "x", "y", "z"])],
            ),
            ("a=b,a=c", vec![req("a", In, &["b"]), req("a", In, &["c"])]),
        ];
        for (input, want) in ok {
            assert_eq!(reqs(input), Ok(want), "{input:?}");
        }
        for bad in [
            "x=a||y=b",
            "x==a==b",
            "!x=a",
            "x<a",
            "x,,y",
            ",x,y",
            "x nott in (y)",
            "a in (xyz),",
            "a in (xyz)b notin ()",
            "a in (xyz abc)",
            "a notin(",
            "a (",
            "(",
            "x>",
            "x>1.5",
            "x<-7",
            "x>9223372036854775808",
        ] {
            assert!(reqs(bad).is_err(), "{bad:?} must not parse");
        }
    }

    #[test]
    fn parse_errors_carry_upstream_texts() {
        let bad_key = |k: &str, detail: &str| format!("unable to parse requirement: <nil>: Invalid value: {k:?}: {detail}");
        for (input, want) in [
            ("x=a=b", "found '=', expected: ',' or 'end of string'".to_owned()),
            ("x==a==b", "found '==', expected: ',' or 'end of string'".to_owned()),
            ("!x=a", "found '=', expected: ',' or 'end of string'".to_owned()),
            ("a b", "unable to parse requirement: found 'b', expected: in, notin, =, ==, !=, gt, lt".to_owned()),
            ("a in", "unable to parse requirement: found '' expected: '('".to_owned()),
            ("a=b,", "found '', expected: identifier after ','".to_owned()),
            (",x", "found ',', expected: !, identifier, or 'end of string'".to_owned()),
            ("x=", "".to_owned()),
            ("x in (a b)", "unable to parse requirement: found 'b', expected: ',' or ')'".to_owned()),
            (
                "x<a",
                "unable to parse requirement: values[0]: Invalid value: \"a\": for 'Gt', 'Lt' operators, the value must be an integer".to_owned(),
            ),
            (
                "x=-a",
                "unable to parse requirement: values[0][x]: Invalid value: \"-a\": a valid label must be an empty string or consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character (e.g. 'MyValue',  or 'my_value',  or '12345', regex used for validation is '(([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9])?')".to_owned(),
            ),
            (
                "x>-a",
                "unable to parse requirement: [values[0]: Invalid value: \"-a\": for 'Gt', 'Lt' operators, the value must be an integer, values[0][x]: Invalid value: \"-a\": a valid label must be an empty string or consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character (e.g. 'MyValue',  or 'my_value',  or '12345', regex used for validation is '(([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9])?')]".to_owned(),
            ),
            ("-a", bad_key("-a", "name part must consist of alphanumeric characters, '-', '_' or '.', and must start and end with an alphanumeric character (e.g. 'MyName',  or 'my.name',  or '123-abc', regex used for validation is '([A-Za-z0-9][-A-Za-z0-9_.]*)?[A-Za-z0-9]')")),
            ("/a", bad_key("/a", "prefix part must be non-empty")),
        ] {
            match reqs(input) {
                Ok(_) => assert!(want.is_empty(), "{input:?} must fail with {want:?}"),
                Err(e) => assert_eq!(e, want, "{input:?}"),
            }
        }
    }

    #[test]
    fn key_prefix_must_be_a_lowercase_dns_subdomain_as_upstream_requires() {
        for bad in ["Example.com/key", "ex_ample.com/key", "a..b/key", "a/b/c", "-a.com/key"] {
            assert!(parse(bad).is_err(), "{bad:?}: an uppercase or malformed prefix is rejected upstream");
        }
        let long_label = "a".repeat(64);
        assert!(
            parse(&format!("{long_label}.com/key")).is_ok(),
            "upstream bounds the whole prefix at 253 bytes, not each label"
        );
        assert!(parse(&format!("{}/key", "a".repeat(254))).is_err());
        assert!(parse("example.com/Key_1.x").is_ok());
    }

    #[test]
    fn gt_and_lt_compare_labels_as_integers_and_miss_non_numeric_labels() {
        let gt = parse("x>1").unwrap();
        let lt = parse("x<1").unwrap();
        for (value, gt_want, lt_want) in [("2", true, false), ("1", false, false), ("0", false, true), ("-5", false, true), ("abc", false, false)] {
            let l = labels(json!({ "x": value }));
            assert_eq!(gt.matches(&l), gt_want, "x>1 on {value:?}");
            assert_eq!(lt.matches(&l), lt_want, "x<1 on {value:?}");
        }
        let none = labels(json!({"y": "2"}));
        assert!(!gt.matches(&none) && !lt.matches(&none), "a missing key never satisfies Gt/Lt");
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
