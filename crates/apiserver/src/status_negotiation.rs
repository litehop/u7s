//! Content negotiation for error `Status` bodies, mirroring upstream's
//! `responsewriters.ErrorNegotiated` / `WriteObjectNegotiated`.
//!
//! Handlers, the auth layer and the 404 fallback all build error responses as JSON. This
//! outermost layer re-encodes those `Status` bodies according to the request's `Accept` header,
//! so every error path is negotiated in one place instead of per handler. Only responses
//! carrying the `status::ApiError` marker qualify; proxied backend bodies pass through verbatim:
//!
//! * the first acceptable clause (by `q`, then specificity) among JSON, YAML and protobuf wins;
//!   `*/*` and `application/*` pick JSON, the first serializer upstream registers;
//! * clauses carrying `as=`/`g=`/`v=` (Table, PartialObjectMetadata) are skipped, as
//!   `DefaultEndpointRestrictions` does not allow media-type transforms;
//! * when no clause is acceptable the original status code is kept and the Status is written
//!   as indented JSON, like upstream's `WriteRawJSON` fallback.

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use u7s_proto_generated::k8s::io::apimachinery::pkg::apis::meta::v1 as meta_v1;

const PROTOBUF: &str = "application/vnd.kubernetes.protobuf";
const MAX_ERROR_BODY: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Negotiated {
    Json,
    Protobuf,
    Yaml,
    Unsatisfiable,
}

struct Clause<'a> {
    media: &'a str,
    q: f32,
    specificity: u8,
}

fn negotiate(accept: &str) -> Negotiated {
    if accept.trim().is_empty() {
        return Negotiated::Json;
    }
    let mut clauses: Vec<Clause> = Vec::new();
    for raw in accept.split(',') {
        let mut parts = raw.split(';');
        let media = parts.next().unwrap_or("").trim();
        let mut q = 1.0_f32;
        let mut transform = false;
        for p in parts {
            let Some((k, v)) = p.split_once('=') else {
                continue;
            };
            match k.trim() {
                "q" => q = v.trim().parse().unwrap_or(1.0),
                "as" | "g" | "v" => transform = true,
                _ => {}
            }
        }
        if transform || q <= 0.0 {
            continue;
        }
        let specificity = match media {
            "*/*" => 0,
            m if m.ends_with("/*") => 1,
            _ => 2,
        };
        clauses.push(Clause {
            media,
            q,
            specificity,
        });
    }
    clauses.sort_by(|a, b| {
        b.q.partial_cmp(&a.q)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.specificity.cmp(&a.specificity))
    });
    for c in clauses {
        match c.media {
            PROTOBUF => return Negotiated::Protobuf,
            "application/yaml" => return Negotiated::Yaml,
            "application/json" | "application/*" | "*/*" => return Negotiated::Json,
            _ => {}
        }
    }
    Negotiated::Unsatisfiable
}

fn jstr(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn ji32(v: &serde_json::Value, key: &str) -> Option<i32> {
    v.get(key)
        .and_then(|x| x.as_i64())
        .and_then(|n| i32::try_from(n).ok())
}

fn encode_status_proto(v: &serde_json::Value) -> Vec<u8> {
    use prost::Message;
    let metadata = v.get("metadata").map(|m| meta_v1::ListMeta {
        resource_version: jstr(m, "resourceVersion"),
        r#continue: jstr(m, "continue"),
        remaining_item_count: m.get("remainingItemCount").and_then(|x| x.as_i64()),
        ..Default::default()
    });
    let details = v.get("details").map(|d| meta_v1::StatusDetails {
        name: jstr(d, "name"),
        group: jstr(d, "group"),
        kind: jstr(d, "kind"),
        uid: jstr(d, "uid"),
        causes: d
            .get("causes")
            .and_then(|c| c.as_array())
            .map(|a| {
                a.iter()
                    .map(|c| meta_v1::StatusCause {
                        reason: jstr(c, "reason"),
                        message: jstr(c, "message"),
                        field: jstr(c, "field"),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        retry_after_seconds: ji32(d, "retryAfterSeconds"),
    });
    let status = meta_v1::Status {
        metadata,
        status: jstr(v, "status"),
        message: jstr(v, "message"),
        reason: jstr(v, "reason"),
        details,
        code: ji32(v, "code"),
    };
    crate::proto::encode_k8s_envelope("Status", "v1", status.encode_to_vec())
}

const YAML_BEST_WIDTH: usize = 80;

fn yaml_is_printable(c: char) -> bool {
    matches!(c, '\n' | ' '..='~' | '\u{a0}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}')
        && c != '\u{feff}'
}

fn yaml_is_break(c: char) -> bool {
    matches!(c, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn yaml_is_blank(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

/// go-yaml `resolve("", s)` keeps `s` a string (resolve.go, v2.4.4).
fn yaml_resolves_to_str(s: &str) -> bool {
    const NON_STRING: [&str; 38] = [
        "y", "Y", "yes", "Yes", "YES", "true", "True", "TRUE", "on", "On", "ON", "n", "N", "no",
        "No", "NO", "false", "False", "FALSE", "off", "Off", "OFF", "~", "null", "Null", "NULL",
        ".nan", ".NaN", ".NAN", ".inf", ".Inf", ".INF", "+.inf", "+.Inf", "+.INF", "-.inf",
        "-.Inf", "-.INF",
    ];
    let Some(&first) = s.as_bytes().first() else {
        return false;
    };
    if NON_STRING.contains(&s) {
        return false;
    }
    match first {
        b'.' => s.parse::<f64>().is_err(),
        b'+' | b'-' | b'0'..=b'9' => !(yaml_is_timestamp(s) || yaml_is_number(&s.replace('_', ""))),
        _ => true,
    }
}

fn yaml_is_number(plain: &str) -> bool {
    let (neg, rest) = match plain.as_bytes().first() {
        Some(b'-') => (true, &plain[1..]),
        Some(b'+') => (false, &plain[1..]),
        _ => (false, plain),
    };
    let prefixed = |lower: &str, upper: &str| rest.strip_prefix(lower).or(rest.strip_prefix(upper));
    let (radix, digits) = if let Some(d) = prefixed("0x", "0X") {
        (16, d)
    } else if let Some(d) = prefixed("0b", "0B") {
        (2, d)
    } else if let Some(d) = prefixed("0o", "0O") {
        (8, d)
    } else if rest.len() > 1 && rest.starts_with('0') {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    if !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_alphanumeric())
        && u128::from_str_radix(digits, radix).is_ok_and(|m| {
            if neg {
                m <= 1 << 63
            } else {
                m <= u128::from(u64::MAX)
            }
        })
    {
        return true;
    }
    // ^[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?$
    let b = rest.as_bytes();
    let digits_at = |mut i: usize| {
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        (i, i > start)
    };
    let (mut i, int_digits) = digits_at(0);
    let mut shape_ok = int_digits;
    if b.get(i) == Some(&b'.') {
        let (j, frac_digits) = digits_at(i + 1);
        shape_ok = int_digits || frac_digits;
        i = j;
    }
    if shape_ok && matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        let (k, exp_digits) = digits_at(j);
        shape_ok = exp_digits;
        i = k;
    }
    shape_ok && i == b.len() && plain.parse::<f64>().is_ok_and(f64::is_finite)
}

/// The formats go-yaml accepts (resolve.go `allowedTimestampFormats`), parsed like Go's `time.Parse`.
fn yaml_is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    if !(b.len() > 4 && b[..4].iter().all(u8::is_ascii_digit) && b[4] == b'-') {
        return false;
    }
    fn num(b: &[u8], i: &mut usize, fixed: bool) -> Option<u32> {
        let d = |k: usize| {
            b.get(k)
                .filter(|c| c.is_ascii_digit())
                .map(|c| u32::from(c - b'0'))
        };
        let first = d(*i)?;
        match d(*i + 1) {
            Some(second) => {
                *i += 2;
                Some(first * 10 + second)
            }
            None if fixed => None,
            None => {
                *i += 1;
                Some(first)
            }
        }
    }
    fn eat(b: &[u8], i: &mut usize, c: u8) -> Option<()> {
        (b.get(*i) == Some(&c)).then(|| *i += 1)
    }
    let year: u32 = s[..4].parse().unwrap_or(0);
    let mut i = 5;
    let Some(month) = num(b, &mut i, false).filter(|m| (1..=12).contains(m)) else {
        return false;
    };
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if eat(b, &mut i, b'-').is_none()
        || !num(b, &mut i, false).is_some_and(|d| (1..=days).contains(&d))
    {
        return false;
    }
    if i == b.len() {
        return true;
    }
    let with_zone = match b[i] {
        b'T' | b't' => true,
        b' ' => false,
        _ => return false,
    };
    i += 1;
    let clock = (|| {
        num(b, &mut i, false).filter(|h| *h < 24)?;
        eat(b, &mut i, b':')?;
        num(b, &mut i, false).filter(|m| *m < 60)?;
        eat(b, &mut i, b':')?;
        num(b, &mut i, false).filter(|s| *s < 60)?;
        Some(())
    })();
    if clock.is_none() {
        return false;
    }
    if matches!(b.get(i), Some(b'.' | b',')) && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if !with_zone {
        return i == b.len();
    }
    if b.get(i) == Some(&b'Z') {
        return i + 1 == b.len();
    }
    if !matches!(b.get(i), Some(b'+' | b'-')) {
        return false;
    }
    i += 1;
    let zone = (|| {
        num(b, &mut i, true).filter(|h| *h <= 24)?;
        eat(b, &mut i, b':')?;
        num(b, &mut i, true).filter(|m| *m <= 60)?;
        Some(())
    })();
    zone.is_some() && i == b.len()
}

/// go-yaml `isBase60Float`: `^[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+(?:\.[0-9_]*)?$`.
fn yaml_is_base60_float(s: &str) -> bool {
    let b = s.strip_prefix(['-', '+']).unwrap_or(s).as_bytes();
    if !b.first().is_some_and(u8::is_ascii_digit) {
        return false;
    }
    let mut i = 1;
    while b.get(i).is_some_and(|c| c.is_ascii_digit() || *c == b'_') {
        i += 1;
    }
    let mut groups = 0;
    while b.get(i) == Some(&b':') {
        i += 1;
        match (b.get(i), b.get(i + 1)) {
            (Some(x), Some(y)) if (b'0'..=b'5').contains(x) && y.is_ascii_digit() => i += 2,
            (Some(x), _) if x.is_ascii_digit() => i += 1,
            _ => return false,
        }
        groups += 1;
    }
    if groups == 0 {
        return false;
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(|c| c.is_ascii_digit() || *c == b'_') {
            i += 1;
        }
    }
    i == b.len()
}

#[derive(PartialEq)]
enum YamlStyle {
    Plain,
    Single,
    Double,
    Literal,
}

/// emitterc.go `yaml_emitter_analyze_scalar` + `yaml_emitter_select_scalar_style`, with the
/// style go-yaml's `stringv` requests.
fn yaml_scalar_style(s: &str, simple_key: bool) -> YamlStyle {
    let chars: Vec<char> = s.chars().collect();
    let mut block_indicators = s.starts_with("---") || s.starts_with("...");
    let mut line_breaks = false;
    let mut special = false;
    let (mut leading_space, mut leading_break) = (false, false);
    let (mut trailing_space, mut trailing_break) = (false, false);
    let (mut break_space, mut space_break) = (false, false);
    let (mut prev_space, mut prev_break) = (false, false);
    let mut preceded_by_blank = true;
    for (i, &c) in chars.iter().enumerate() {
        let last = i + 1 == chars.len();
        let followed_by_blank = last || yaml_is_blank(chars[i + 1]);
        if i == 0 {
            match c {
                '#' | ',' | '[' | ']' | '{' | '}' | '&' | '*' | '!' | '|' | '>' | '\'' | '"'
                | '%' | '@' | '`' => block_indicators = true,
                '?' | ':' | '-' => block_indicators |= followed_by_blank,
                _ => {}
            }
        } else {
            match c {
                ':' => block_indicators |= followed_by_blank,
                '#' => block_indicators |= preceded_by_blank,
                _ => {}
            }
        }
        if !yaml_is_printable(c) {
            special = true;
        }
        if c == ' ' {
            leading_space |= i == 0;
            trailing_space |= last;
            break_space |= prev_break;
            (prev_space, prev_break) = (true, false);
        } else if yaml_is_break(c) {
            line_breaks = true;
            leading_break |= i == 0;
            trailing_break |= last;
            space_break |= prev_space;
            (prev_space, prev_break) = (false, true);
        } else {
            (prev_space, prev_break) = (false, false);
        }
        preceded_by_blank = yaml_is_blank(c) || yaml_is_break(c);
    }

    let plain_allowed = !(leading_space
        || leading_break
        || trailing_space
        || trailing_break
        || break_space
        || space_break
        || special
        || line_breaks
        || block_indicators);
    let single_allowed = !(break_space || space_break || special);
    let block_allowed = !(trailing_space || space_break || special);
    let requested = if s.contains('\n') {
        YamlStyle::Literal
    } else if yaml_resolves_to_str(s) && !yaml_is_base60_float(s) {
        YamlStyle::Plain
    } else {
        YamlStyle::Double
    };
    if simple_key && line_breaks {
        return YamlStyle::Double;
    }
    match requested {
        YamlStyle::Plain if !plain_allowed && single_allowed => YamlStyle::Single,
        YamlStyle::Plain if !plain_allowed => YamlStyle::Double,
        YamlStyle::Literal if !block_allowed => YamlStyle::Double,
        other => other,
    }
}

struct YamlSink<'a> {
    out: &'a mut String,
    col: usize,
}

impl YamlSink<'_> {
    fn push_char(&mut self, c: char) {
        self.out.push(c);
        self.col += 1;
    }

    fn push_break(&mut self) {
        self.out.push('\n');
        self.col = 0;
    }

    fn write_break(&mut self, c: char) {
        if c == '\n' {
            self.push_break();
        } else {
            self.out.push(c);
            self.col = 0;
        }
    }

    fn write_indent(&mut self, indent: usize, indention: bool) {
        if !indention || self.col > indent {
            self.push_break();
        }
        while self.col < indent {
            self.push_char(' ');
        }
    }

    fn can_fold(&self, allow_breaks: bool, spaces: bool) -> bool {
        allow_breaks && !spaces && self.col > YAML_BEST_WIDTH
    }

    fn plain(&mut self, s: &str, indent: usize, allow_breaks: bool) {
        let chars: Vec<char> = s.chars().collect();
        let mut spaces = false;
        for (i, &c) in chars.iter().enumerate() {
            if c == ' ' {
                if self.can_fold(allow_breaks, spaces) && chars.get(i + 1) != Some(&' ') {
                    self.write_indent(indent, false);
                } else {
                    self.push_char(c);
                }
                spaces = true;
            } else {
                self.push_char(c);
                spaces = false;
            }
        }
    }

    fn single_quoted(&mut self, s: &str, indent: usize, allow_breaks: bool) {
        let chars: Vec<char> = s.chars().collect();
        self.push_char('\'');
        let (mut spaces, mut breaks, mut indention) = (false, false, false);
        for (i, &c) in chars.iter().enumerate() {
            if c == ' ' {
                if self.can_fold(allow_breaks, spaces)
                    && i > 0
                    && i + 1 < chars.len()
                    && chars[i + 1] != ' '
                {
                    self.write_indent(indent, indention);
                    indention = true;
                } else {
                    self.push_char(c);
                }
                spaces = true;
            } else if yaml_is_break(c) {
                if !breaks && c == '\n' {
                    self.push_break();
                }
                self.write_break(c);
                indention = true;
                breaks = true;
            } else {
                if breaks {
                    self.write_indent(indent, indention);
                }
                if c == '\'' {
                    self.push_char('\'');
                }
                self.push_char(c);
                indention = false;
                spaces = false;
                breaks = false;
            }
        }
        self.push_char('\'');
    }

    fn double_quoted(&mut self, s: &str, indent: usize, allow_breaks: bool) {
        let chars: Vec<char> = s.chars().collect();
        self.push_char('"');
        let mut spaces = false;
        let mut indention = false;
        for (i, &c) in chars.iter().enumerate() {
            if !yaml_is_printable(c) || yaml_is_break(c) || c == '"' || c == '\\' {
                self.push_char('\\');
                let v = c as u32;
                match v {
                    0x00 => self.push_char('0'),
                    0x07 => self.push_char('a'),
                    0x08 => self.push_char('b'),
                    0x09 => self.push_char('t'),
                    0x0a => self.push_char('n'),
                    0x0b => self.push_char('v'),
                    0x0c => self.push_char('f'),
                    0x0d => self.push_char('r'),
                    0x1b => self.push_char('e'),
                    0x22 => self.push_char('"'),
                    0x5c => self.push_char('\\'),
                    0x85 => self.push_char('N'),
                    0x2028 => self.push_char('L'),
                    0x2029 => self.push_char('P'),
                    _ => {
                        let (marker, width) = match v {
                            0..=0xff => ('x', 2),
                            0x100..=0xffff => ('u', 4),
                            _ => ('U', 8),
                        };
                        self.push_char(marker);
                        for d in format!("{v:0width$X}").chars() {
                            self.push_char(d);
                        }
                    }
                }
                spaces = false;
            } else if c == ' ' {
                if self.can_fold(allow_breaks, spaces) && i > 0 && i + 1 < chars.len() {
                    self.write_indent(indent, indention);
                    indention = true;
                    if chars[i + 1] == ' ' {
                        self.push_char('\\');
                    }
                } else {
                    self.push_char(c);
                }
                spaces = true;
            } else {
                self.push_char(c);
                spaces = false;
            }
        }
        self.push_char('"');
    }

    fn literal(&mut self, s: &str, indent: usize) {
        let chars: Vec<char> = s.chars().collect();
        self.push_char('|');
        if chars.first().is_some_and(|&c| c == ' ' || yaml_is_break(c)) {
            self.push_char('2');
        }
        match chars.as_slice() {
            [.., last] if !yaml_is_break(*last) => self.push_char('-'),
            [only] if yaml_is_break(*only) => self.push_char('+'),
            [.., prev, last] if yaml_is_break(*last) && yaml_is_break(*prev) => self.push_char('+'),
            _ => {}
        }
        self.push_break();
        let (mut breaks, mut indention) = (true, true);
        for &c in &chars {
            if yaml_is_break(c) {
                self.write_break(c);
                indention = true;
                breaks = true;
            } else {
                if breaks {
                    self.write_indent(indent, indention);
                }
                self.push_char(c);
                indention = false;
                breaks = false;
            }
        }
    }
}

/// Writes `s` as go-yaml would. `indent` is the enclosing block's indent; continuation lines of a
/// scalar sit two columns deeper.
fn yaml_scalar(s: &str, indent: usize, simple_key: bool, out: &mut String) {
    let col = out
        .rfind('\n')
        .map_or(out.chars().count(), |nl| out[nl + 1..].chars().count());
    let mut sink = YamlSink { out, col };
    let (indent, allow_breaks) = (indent + 2, !simple_key);
    match yaml_scalar_style(s, simple_key) {
        YamlStyle::Plain => sink.plain(s, indent, allow_breaks),
        YamlStyle::Single => sink.single_quoted(s, indent, allow_breaks),
        YamlStyle::Double => sink.double_quoted(s, indent, allow_breaks),
        YamlStyle::Literal => sink.literal(s, indent),
    }
}

fn end_line(out: &mut String) {
    if !out.ends_with('\n') {
        out.push('\n');
    }
}

fn yaml_inline(v: &serde_json::Value, indent: usize, out: &mut String) {
    use serde_json::Value;
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(&b.to_string()),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => yaml_scalar(s, indent, false, out),
        Value::Array(_) => out.push_str("[]"),
        Value::Object(_) => out.push_str("{}"),
    }
}

fn yaml_block(v: &serde_json::Value, indent: usize, out: &mut String) {
    use serde_json::Value;
    let pad = " ".repeat(indent);
    match v {
        Value::Object(m) if !m.is_empty() => {
            let mut keys: Vec<_> = m.keys().collect();
            keys.sort();
            for k in keys {
                out.push_str(&pad);
                yaml_scalar(k, indent, true, out);
                out.push(':');
                match &m[k] {
                    Value::Object(c) if !c.is_empty() => {
                        out.push('\n');
                        yaml_block(&m[k], indent + 2, out);
                    }
                    Value::Array(c) if !c.is_empty() => {
                        out.push('\n');
                        yaml_block(&m[k], indent, out);
                    }
                    scalar => {
                        out.push(' ');
                        yaml_inline(scalar, indent, out);
                        end_line(out);
                    }
                }
            }
        }
        Value::Array(a) if !a.is_empty() => {
            for item in a {
                out.push_str(&pad);
                out.push_str("- ");
                match item {
                    Value::Object(m) if !m.is_empty() => {
                        let mut buf = String::new();
                        yaml_block(item, indent + 2, &mut buf);
                        out.push_str(&buf[indent + 2..]);
                    }
                    _ => {
                        yaml_inline(item, indent, out);
                        end_line(out);
                    }
                }
            }
        }
        _ => {
            out.push_str(&pad);
            yaml_inline(v, indent, out);
            end_line(out);
        }
    }
}

/// Mirrors sigs.k8s.io/yaml `JSONToYAML` (go-yaml v2.4.4): sorted keys, 2-space maps, unindented
/// sequences, go-yaml's scalar quoting and 80-column folding.
///
/// yaml-rust2's `YamlEmitter` cannot be used: it emits a `---` header, indents sequences, keeps
/// insertion order, leaves `1_000`/`2020-01-01`/`1:30` plain, writes multi-line text as escaped
/// double-quoted strings and never folds.
///
/// Not ported (never occur in a Status): go-yaml's natural key ordering, `? ` complex keys
/// (multi-line or >128-byte keys) and the `...` end marker after a trailing `|+` scalar.
fn encode_status_yaml(v: &serde_json::Value) -> Vec<u8> {
    let mut out = String::new();
    yaml_block(v, 0, &mut out);
    out.into_bytes()
}

pub(crate) async fn negotiate_errors(req: Request, next: Next) -> Response {
    let accept = req
        .headers()
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    let negotiated = negotiate(&accept);
    let resp = next.run(req).await;
    if negotiated == Negotiated::Json
        || !resp.status().is_client_error() && !resp.status().is_server_error()
        || resp.extensions().get::<crate::status::ApiError>().is_none()
    {
        return resp;
    }
    if hyper::body::Body::size_hint(resp.body())
        .upper()
        .is_none_or(|n| n > MAX_ERROR_BODY as u64)
    {
        return resp;
    }
    let (mut parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_ERROR_BODY)
        .await
        .expect("body size was bounded by its size hint");
    let Ok(status) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let (content_type, out) = match negotiated {
        Negotiated::Protobuf => (PROTOBUF, encode_status_proto(&status)),
        Negotiated::Yaml => ("application/yaml", encode_status_yaml(&status)),
        _ => (
            "application/json",
            serde_json::to_vec_pretty(&status).expect("a parsed JSON value serializes"),
        ),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    Response::from_parts(parts, Body::from(out))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::status::Status;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use prost::Message;
    use tower::ServiceExt as _;

    async fn missing() -> crate::status::StatusError {
        Status::not_found("", "pods", "web")
    }

    async fn throttled() -> crate::status::StatusError {
        Status::too_many_requests_retry_after("slow down".into(), 7)
    }

    fn app() -> Router {
        Router::new()
            .route("/missing", get(missing))
            .route("/throttled", get(throttled))
            .layer(axum::middleware::from_fn(negotiate_errors))
    }

    async fn call(
        path: &str,
        accept: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut b = HttpRequest::builder().uri(path);
        if let Some(a) = accept {
            b = b.header("accept", a);
        }
        let resp = app().oneshot(b.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = resp.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (parts.status, parts.headers, bytes.to_vec())
    }

    fn decode_status(body: &[u8]) -> meta_v1::Status {
        assert_eq!(
            &body[..4],
            &[0x6b, 0x38, 0x73, 0x00],
            "k8s protobuf magic prefix"
        );
        #[derive(prost::Message)]
        struct TypeMeta {
            #[prost(string, optional, tag = "1")]
            api_version: Option<String>,
            #[prost(string, optional, tag = "2")]
            kind: Option<String>,
        }
        #[derive(prost::Message)]
        struct Unknown {
            #[prost(message, optional, tag = "1")]
            type_meta: Option<TypeMeta>,
            #[prost(bytes = "vec", optional, tag = "2")]
            raw: Option<Vec<u8>>,
        }
        let u = Unknown::decode(&body[4..]).expect("Unknown envelope decodes");
        let tm = u.type_meta.unwrap();
        assert_eq!(tm.kind.as_deref(), Some("Status"));
        assert_eq!(tm.api_version.as_deref(), Some("v1"));
        meta_v1::Status::decode(u.raw.unwrap().as_slice()).expect("Status decodes")
    }

    pub(crate) async fn assert_oversize_status_is_protobuf(resp: Response) {
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            PROTOBUF,
            "a protobuf client must get a protobuf Status, not an empty body"
        );
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let s = decode_status(&body);
        assert_eq!(s.reason.as_deref(), Some("RequestEntityTooLarge"));
        assert_eq!(s.code, Some(413));
        assert_eq!(
            s.message.as_deref(),
            Some(
                format!(
                    "Request entity too large: limit is {}",
                    crate::MAX_BODY_BYTES
                )
                .as_str()
            )
        );
    }

    // A protobuf-only client (client-go configured for protobuf, no JSON fallback) cannot
    // decode a JSON error: it would see a decode failure instead of the NotFound it must match.
    #[tokio::test]
    async fn protobuf_only_client_gets_a_decodable_protobuf_status() {
        let (code, headers, body) =
            call("/missing", Some("application/vnd.kubernetes.protobuf")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
        let s = decode_status(&body);
        assert_eq!(s.reason.as_deref(), Some("NotFound"));
        assert_eq!(s.status.as_deref(), Some("Failure"));
        assert_eq!(s.code, Some(404));
        assert_eq!(s.message.as_deref(), Some("pods \"web\" not found"));
        let d = s.details.unwrap();
        assert_eq!(d.name.as_deref(), Some("web"));
        assert_eq!(d.kind.as_deref(), Some("pods"));
    }

    // The kubelet/client-go default lists protobuf first; the error must follow that preference.
    #[tokio::test]
    async fn protobuf_preferred_over_json_in_accept_list() {
        let (_, headers, body) = call(
            "/missing",
            Some("application/vnd.kubernetes.protobuf, application/json"),
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
        decode_status(&body);
    }

    // q-values rank clauses: a client that prefers JSON must not get protobuf.
    #[tokio::test]
    async fn json_with_higher_q_wins_over_protobuf() {
        let (_, headers, body) = call(
            "/missing",
            Some("application/vnd.kubernetes.protobuf;q=0.5, application/json;q=0.9"),
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["reason"], "NotFound");
    }

    // Retry-After and the retryAfterSeconds field must survive re-encoding, or client-go's
    // rate-limit backoff loses its hint.
    #[tokio::test]
    async fn protobuf_status_keeps_retry_after_header_and_field() {
        let (code, headers, body) =
            call("/throttled", Some("application/vnd.kubernetes.protobuf")).await;
        assert_eq!(code, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers[header::RETRY_AFTER], "7");
        assert_eq!(
            decode_status(&body).details.unwrap().retry_after_seconds,
            Some(7)
        );
    }

    // Wildcards and absent Accept pick JSON, the first serializer upstream registers.
    #[tokio::test]
    async fn wildcard_and_missing_accept_stay_json() {
        for accept in [
            None,
            Some("*/*"),
            Some("application/*"),
            Some("application/json"),
        ] {
            let (_, headers, body) = call("/missing", accept).await;
            assert_eq!(
                headers[header::CONTENT_TYPE],
                "application/json",
                "{accept:?}"
            );
            serde_json::from_slice::<serde_json::Value>(&body).unwrap();
        }
    }

    // Table clauses (`as=`) are not honoured for errors; the next clause decides.
    #[tokio::test]
    async fn transform_clauses_are_skipped_for_errors() {
        let (_, headers, _) = call(
            "/missing",
            Some(
                "application/json;as=Table;g=meta.k8s.io;v=v1, application/vnd.kubernetes.protobuf",
            ),
        )
        .await;
        assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
    }

    // Upstream falls back to indented JSON with the original status code when nothing is
    // acceptable, so the client still sees why the request failed rather than a bare 406.
    #[tokio::test]
    async fn unsatisfiable_accept_keeps_status_and_writes_indented_json() {
        let (code, headers, body) = call("/missing", Some("text/plain")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let text = String::from_utf8(body).unwrap();
        assert!(
            text.contains("\n  \"reason\""),
            "indented like WriteRawJSON: {text}"
        );
    }

    const BACKEND_STATUS: &str =
        r#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404}"#;

    async fn proxied_backend_status() -> axum::response::Response {
        axum::response::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(BACKEND_STATUS))
            .unwrap()
    }

    async fn oversize_error() -> axum::response::Response {
        let body = format!(
            r#"{{"kind":"Status","message":"{}"}}"#,
            "x".repeat(MAX_ERROR_BODY)
        );
        crate::status::mark_api_error(
            axum::response::Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    }

    async fn get_protobuf(app: Router, path: &str) -> axum::response::Response {
        app.oneshot(
            HttpRequest::builder()
                .uri(path)
                .header("accept", "application/vnd.kubernetes.protobuf")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
    }

    // A backend behind the aggregation/pod/service/node proxy owns its error body; re-encoding
    // it would hand a protobuf client bytes the backend never sent.
    #[tokio::test]
    async fn proxied_backend_status_is_passed_through_verbatim_under_protobuf_accept() {
        let app = Router::new()
            .route("/proxied", get(proxied_backend_status))
            .layer(axum::middleware::from_fn(negotiate_errors));
        let resp = get_protobuf(app, "/proxied").await;
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&bytes[..], BACKEND_STATUS.as_bytes());
    }

    // The marker must survive the error constructors, or negotiation silently stops working.
    #[tokio::test]
    async fn apiserver_generated_404_stays_protobuf_under_protobuf_accept() {
        let resp = get_protobuf(app(), "/missing").await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], PROTOBUF);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        decode_status(&bytes);
    }

    // An error body over the cap must reach the client as the original JSON, not an empty 500
    // that hides why the request failed.
    #[tokio::test]
    async fn oversize_error_body_passes_through_unchanged() {
        let app = Router::new()
            .route("/huge", get(oversize_error))
            .layer(axum::middleware::from_fn(negotiate_errors));
        let resp = get_protobuf(app, "/huge").await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(bytes.len() > MAX_ERROR_BODY);
    }

    // `kubectl get -o yaml`-style clients asking for application/yaml must get a YAML Status
    // (sorted keys, unindented sequences) they can parse, not JSON labelled application/json.
    #[tokio::test]
    async fn yaml_client_gets_a_yaml_status_with_yaml_content_type() {
        let (code, headers, body) = call("/missing", Some("application/yaml")).await;
        assert_eq!(code, StatusCode::NOT_FOUND);
        assert_eq!(headers[header::CONTENT_TYPE], "application/yaml");
        let text = String::from_utf8(body).unwrap();
        assert!(
            text.starts_with("apiVersion: v1\ncode: 404\ndetails:\n  kind: pods\n  name: web\n"),
            "{text}"
        );
        assert!(
            text.contains("\nmessage: pods \"web\" not found\n"),
            "{text}"
        );
        assert!(
            text.ends_with("reason: NotFound\nstatus: Failure\n"),
            "{text}"
        );
    }

    #[test]
    fn yaml_encoding_matches_jsontoyaml_shapes() {
        let v = serde_json::json!({
            "kind": "Status",
            "metadata": {},
            "message": "a: b",
            "details": {"causes": [{"reason": "FieldValueInvalid", "field": "x", "message": "true"}]},
            "code": 422,
        });
        assert_eq!(
            String::from_utf8(encode_status_yaml(&v)).unwrap(),
            "code: 422\ndetails:\n  causes:\n  - field: x\n    message: \"true\"\n    reason: FieldValueInvalid\nkind: Status\nmessage: 'a: b'\nmetadata: {}\n"
        );
    }

    // Expected bytes were produced by sigs.k8s.io/yaml v1.6.0 (go.yaml.in/yaml/v2 v2.4.4)
    // `JSONToYAML`. A Status message that sigs.k8s.io/yaml quotes but we leave plain (or the
    // reverse) makes `kubectl -o yaml` output and golden-file diffs disagree with upstream.
    #[test]
    fn yaml_scalars_match_go_yaml_bytes() {
        let long =
            "aaaaaaaaa bbbbbbbbb ccccccccc ddddddddd eeeeeeeee fffffffff ggggggggg hhhhhhhhh";
        let table: Vec<(String, String)> = [
            // resolves to a non-string: go-yaml double-quotes
            ("1_000", "\"1_000\""),
            ("2020-01-01", "\"2020-01-01\""),
            ("2020-1-1", "\"2020-1-1\""),
            ("2001-12-14 21:59:43.10", "\"2001-12-14 21:59:43.10\""),
            ("1:30", "\"1:30\""),
            ("1:30:45.5", "\"1:30:45.5\""),
            ("0x1F", "\"0x1F\""),
            ("0b101", "\"0b101\""),
            ("0o17", "\"0o17\""),
            ("0755", "\"0755\""),
            ("08", "\"08\""),
            ("-0x10", "\"-0x10\""),
            ("+1", "\"+1\""),
            ("1e3", "\"1e3\""),
            ("99999999999999999999", "\"99999999999999999999\""),
            (".5", "\".5\""),
            (".inf", "\".inf\""),
            ("~", "\"~\""),
            ("Null", "\"Null\""),
            ("Yes", "\"Yes\""),
            ("y", "\"y\""),
            ("off", "\"off\""),
            ("", "\"\""),
            // looks special but go-yaml leaves it plain
            ("2001-12-14T21:59:43", "2001-12-14T21:59:43"),
            ("2020-13-01", "2020-13-01"),
            ("1:60", "1:60"),
            ("1e400", "1e400"),
            ("-?x", "-?x"),
            (":x", ":x"),
            ("?x", "?x"),
            (".iNf", ".iNf"),
            ("nULL", "nULL"),
            ("yEs", "yEs"),
            ("<<", "<<"),
            ("a:b", "a:b"),
            ("a#b", "a#b"),
            ("a,b[c]{d}", "a,b[c]{d}"),
            ("1.2.3", "1.2.3"),
            ("--1", "--1"),
            ("é ü", "é ü"),
            // indicator characters force single quotes
            ("- x", "'- x'"),
            ("-", "'-'"),
            (":", "':'"),
            ("#a", "'#a'"),
            ("a #b", "'a #b'"),
            ("a: b", "'a: b'"),
            (" lead", "' lead'"),
            ("trail ", "'trail '"),
            ("[a]", "'[a]'"),
            ("%x", "'%x'"),
            ("'x", "'''x'"),
            ("\"x", "'\"x'"),
            ("it's: ok", "'it''s: ok'"),
            ("---", "'---'"),
            ("日本語: x", "'日本語: x'"),
            // characters go-yaml cannot print force double quotes with escapes
            ("a\tb", "\"a\\tb\""),
            ("a\rb", "\"a\\rb\""),
            ("emoji 😀", "\"emoji \\U0001F600\""),
            ("a \nb", "\"a \\nb\""),
            ("a\nb ", "\"a\\nb \""),
            // multi-line text becomes a literal block, with chomping and indent hints
            ("a\nb", "|-\n  a\n  b"),
            ("a\n", "|\n  a"),
            ("a\n\n", "|+\n  a\n"),
            ("\na", "|2-\n\n  a"),
            (" a\nb", "|2-\n   a\n  b"),
            ("a\n\nb", "|-\n  a\n\n  b"),
        ]
        .into_iter()
        .map(|(i, o)| (i.to_string(), format!("v: {o}\n")))
        .chain([
            // go-yaml folds plain, single- and double-quoted scalars at column 80
            (
                format!("{long} iiiiiiiii jjjjjjjjj kkkkkkkkk"),
                format!("v: {long}\n  iiiiiiiii jjjjjjjjj kkkkkkkkk\n"),
            ),
            (
                format!("{long} iiiiiiiii: jjjjjjjjj kkkkkkkkk lll"),
                format!("v: '{long}\n  iiiiiiiii: jjjjjjjjj kkkkkkkkk lll'\n"),
            ),
            (
                format!("{long} iiiiiiiii\ttab jjjjjjjjj  kkkkkkkkk lll"),
                format!("v: \"{long}\n  iiiiiiiii\\ttab jjjjjjjjj  kkkkkkkkk lll\"\n"),
            ),
        ])
        .collect();
        assert!(table.len() >= 25);
        for (input, want) in table {
            let got =
                String::from_utf8(encode_status_yaml(&serde_json::json!({ "v": input }))).unwrap();
            assert_eq!(got, want, "scalar {input:?}");
        }
    }

    #[test]
    fn yaml_keys_and_nesting_match_go_yaml_bytes() {
        let v = serde_json::json!({
            "details": {"causes": [{"message": "a: b", "field": "1:30"}, {"message": "2020-01-01"}], "kind": "x"},
            "empty": {}, "list": [], "n": null, "t": true, "f": 1.5, "i": -3,
            "seq": ["a: b", "true", "x\ny"],
            "true": "x", "1_000": "y", "-x": 1, "2020-01-01": 3, "": 4, "x: y": 6,
        });
        assert_eq!(
            String::from_utf8(encode_status_yaml(&v)).unwrap(),
            concat!(
                "\"\": 4\n-x: 1\n\"1_000\": \"y\"\n\"2020-01-01\": 3\n",
                "details:\n  causes:\n  - field: \"1:30\"\n    message: 'a: b'\n  - message: \"2020-01-01\"\n  kind: x\n",
                "empty: {}\nf: 1.5\ni: -3\nlist: []\n\"n\": null\nseq:\n- 'a: b'\n- \"true\"\n- |-\n  x\n  y\n",
                "t: true\n\"true\": x\n'x: y': 6\n",
            )
        );
    }

    #[test]
    fn negotiation_table() {
        assert_eq!(negotiate(""), Negotiated::Json);
        assert_eq!(negotiate("application/yaml"), Negotiated::Yaml);
        assert_eq!(negotiate("application/yaml, */*;q=0.1"), Negotiated::Yaml);
        assert_eq!(
            negotiate("application/yaml;q=0.5, application/json"),
            Negotiated::Json
        );
        assert_eq!(negotiate("text/plain"), Negotiated::Unsatisfiable);
        assert_eq!(
            negotiate("*/*, application/vnd.kubernetes.protobuf"),
            Negotiated::Protobuf,
            "an exact match outranks a wildcard at equal q"
        );
    }
}
