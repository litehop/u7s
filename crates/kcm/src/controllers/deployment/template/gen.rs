//! Reads the Go type definitions of the pod template (a trimmed extract of upstream
//! `core/v1/types.go` and `meta/v1/types.go`) and classifies every field reachable from
//! `PodTemplateSpec` by JSON path.

use std::collections::{BTreeMap, BTreeSet};

const ROOT: &str = "PodTemplateSpec";
const BUILTIN: &[&str] = &[
    "string", "bool", "int", "int32", "int64", "uint32", "uint64", "float32", "float64", "byte",
];
const SCALAR_EXTERNAL: &[&str] = &[
    "resource.Quantity",
    "intstr.IntOrString",
    "metav1.Time",
    "metav1.MicroTime",
    "metav1.Duration",
    "Time",
    "MicroTime",
    "Duration",
    "types.UID",
];
const OPAQUE_EXTERNAL: &[&str] = &["metav1.ManagedFieldsEntry", "ManagedFieldsEntry"];

pub struct Field {
    /// Empty for an embedded struct whose fields belong to the parent.
    pub json: String,
    pub ty: String,
}

pub enum Def {
    Struct(Vec<Field>),
    Alias(String),
}

pub type Defs = BTreeMap<String, Def>;

pub fn parse(src: &str) -> Defs {
    let mut defs = Defs::new();
    let mut lines = src.lines();
    while let Some(line) = lines.next() {
        let toks: Vec<&str> = line.split_whitespace().collect();
        if toks.len() < 3 || toks[0] != "type" {
            continue;
        }
        let name = toks[1].to_string();
        match toks[2] {
            "struct" if line.trim_end().ends_with('{') => {
                let mut fields = Vec::new();
                let mut block_comment = false;
                for l in lines.by_ref() {
                    if l == "}" {
                        break;
                    }
                    let l = l.trim();
                    if l.starts_with("/*") {
                        block_comment = true;
                    }
                    if block_comment {
                        block_comment = !l.ends_with("*/");
                        continue;
                    }
                    if l.is_empty() || l.starts_with("//") {
                        continue;
                    }
                    fields.extend(parse_field(l));
                }
                defs.insert(name, Def::Struct(fields));
            }
            "interface" => {
                for l in lines.by_ref() {
                    if l == "}" {
                        break;
                    }
                }
            }
            "struct" => {}
            underlying => {
                defs.insert(name, Def::Alias(underlying.to_string()));
            }
        }
    }
    defs
}

/// `None` for fields excluded from JSON (`json:"-"`).
fn parse_field(l: &str) -> Option<Field> {
    let tick = l
        .find('`')
        .unwrap_or_else(|| panic!("field without a tag: {l}"));
    let tag = &l[tick + 1..];
    let tag = &tag[..tag.find('`').expect("unterminated tag")];
    let json = tag
        .split("json:\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .unwrap_or_else(|| panic!("field without a json tag: {l}"));
    let json = json.split(',').next().unwrap();
    if json == "-" {
        return None;
    }
    let toks: Vec<&str> = l[..tick].split_whitespace().collect();
    let ty = match toks.as_slice() {
        [ty] => (*ty).to_string(),
        [_, ty @ ..] => ty.join(" "),
        [] => panic!("empty field: {l}"),
    };
    Some(Field {
        json: json.to_string(),
        ty,
    })
}

fn idents(ty: &str) -> impl Iterator<Item = &str> {
    ty.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .filter(|t| !t.is_empty() && *t != "map")
}

enum Name {
    Scalar,
    Opaque,
    Def(String),
}

fn name_kind(tok: &str, defs: &Defs) -> Name {
    if BUILTIN.contains(&tok) || SCALAR_EXTERNAL.contains(&tok) {
        return Name::Scalar;
    }
    if OPAQUE_EXTERNAL.contains(&tok) {
        return Name::Opaque;
    }
    let bare = tok.strip_prefix("metav1.").unwrap_or(tok);
    if !bare.contains('.') && defs.contains_key(bare) {
        return Name::Def(bare.to_string());
    }
    panic!("type `{tok}` is not defined and not a known external; classify it in gen.rs")
}

/// The definitions reachable from `PodTemplateSpec`, in the shape `parse` reads, sorted by name.
pub fn extract(full: &Defs) -> String {
    let mut seen = BTreeSet::new();
    let mut todo = vec![ROOT.to_string()];
    while let Some(n) = todo.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        let types: Vec<&str> = match full.get(&n) {
            Some(Def::Struct(fs)) => fs.iter().map(|f| f.ty.as_str()).collect(),
            Some(Def::Alias(u)) => vec![u.as_str()],
            None => panic!("{n} is not defined"),
        };
        for t in types {
            for tok in idents(t) {
                if let Name::Def(d) = name_kind(tok, full) {
                    todo.push(d);
                }
            }
        }
    }
    let mut out = String::from(
        "// Reachable from PodTemplateSpec in k8s.io/api core/v1 and k8s.io/apimachinery meta/v1, v0.37.3.\n",
    );
    for n in &seen {
        match &full[n] {
            Def::Struct(fs) => {
                out += &format!("type {n} struct {{\n");
                for f in fs {
                    if f.json.is_empty() {
                        out += &format!("\t{} `json:\"\"`\n", f.ty);
                    } else {
                        out += &format!("\tF {} `json:\"{}\"`\n", f.ty, f.json);
                    }
                }
                out += "}\n";
            }
            Def::Alias(u) => out += &format!("type {n} {u}\n"),
        }
    }
    out
}

#[derive(Clone, Copy)]
enum Shape<'a> {
    Scalar,
    Opaque,
    Struct(&'a str),
    Slice(&'a str),
    Map(&'a str),
}

fn shape<'a>(ty: &'a str, defs: &'a Defs) -> (bool, Shape<'a>) {
    let ptr = ty.starts_with('*');
    let t = ty.trim_start_matches('*');
    if let Some(e) = t.strip_prefix("[]") {
        return (ptr, Shape::Slice(e));
    }
    if let Some(r) = t.strip_prefix("map[") {
        return (ptr, Shape::Map(&r[r.find(']').expect("map type") + 1..]));
    }
    match name_kind(t, defs) {
        Name::Scalar => (ptr, Shape::Scalar),
        Name::Opaque => (ptr, Shape::Opaque),
        Name::Def(d) => {
            let (key, def) = defs.get_key_value(&d).unwrap();
            match def {
                Def::Struct(_) => (ptr, Shape::Struct(key)),
                Def::Alias(u) => {
                    let (p, s) = shape(u, defs);
                    (ptr || p, s)
                }
            }
        }
    }
}

/// `(json path, class)` for every field reachable from the template. Paths are relative to the
/// template (`spec.containers[].resources`); slice elements are `[]` and map values `{}`.
pub fn classify(defs: &Defs) -> Vec<(String, &'static str)> {
    let mut out = BTreeMap::new();
    walk(defs, ROOT, "", &mut Vec::new(), &mut out);
    out.into_iter().collect()
}

fn join(p: &str, n: &str) -> String {
    if p.is_empty() {
        n.to_string()
    } else {
        format!("{p}.{n}")
    }
}

fn walk(
    defs: &Defs,
    name: &str,
    path: &str,
    stack: &mut Vec<String>,
    out: &mut BTreeMap<String, &'static str>,
) {
    assert!(!stack.iter().any(|s| s == name), "recursive type {name}");
    stack.push(name.to_string());
    let Some(Def::Struct(fields)) = defs.get(name) else {
        panic!("{name} is not a struct");
    };
    for f in fields {
        let (ptr, s) = shape(&f.ty, defs);
        if f.json.is_empty() {
            let Shape::Struct(n) = s else {
                panic!("inline field {} is not a struct", f.ty)
            };
            walk(defs, n, path, stack, out);
            continue;
        }
        let p = join(path, &f.json);
        let (class, child) = match s {
            Shape::Scalar => (if ptr { "PointerScalar" } else { "ValueScalar" }, None),
            Shape::Opaque => (if ptr { "PointerStruct" } else { "ValueStruct" }, None),
            Shape::Struct(n) => (
                if ptr { "PointerStruct" } else { "ValueStruct" },
                Some((n, p.clone())),
            ),
            Shape::Slice(e) => ("Slice", elem(e, defs, format!("{p}[]"))),
            Shape::Map(v) => ("Map", elem(v, defs, format!("{p}{{}}"))),
        };
        out.insert(p, class);
        if let Some((n, cp)) = child {
            walk(defs, n, &cp, stack, out);
        }
    }
    stack.pop();
}

fn elem<'a>(ty: &'a str, defs: &'a Defs, path: String) -> Option<(&'a str, String)> {
    match shape(ty, defs).1 {
        Shape::Struct(n) => Some((n, path)),
        _ => None,
    }
}

/// The checked-in `table.rs`.
pub fn render(defs: &Defs) -> String {
    let mut out = String::from(
        "// @generated from upstream-types.go.txt by\n\
         // `cargo test -p u7s-kcm --lib regenerate_template_table -- --ignored`; do not edit.\n\n\
         use super::Class::{self, *};\n\n\
         #[rustfmt::skip]\n\
         pub(super) const FIELDS: &[(&str, Class)] = &[\n",
    );
    for (p, c) in classify(defs) {
        out += &format!("    (\"{p}\", {c}),\n");
    }
    out += "];\n";
    out
}
