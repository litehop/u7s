use super::*;
use std::fs;

const DIR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/controllers/deployment/template"
);
const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn extract_text() -> String {
    fs::read_to_string(format!("{DIR}/upstream-types.go.txt")).unwrap()
}

/// Rewrites `upstream-types.go.txt` and `table.rs` from the upstream sources cached in
/// `temp/research/` (`core-v1-types-1.37.go` from k8s.io/api v0.37.3 `core/v1/types.go` and
/// `meta-v1-types-1.37.go` from k8s.io/apimachinery v0.37.3 `pkg/apis/meta/v1/types.go`).
#[test]
#[ignore = "regenerates checked-in files from temp/research"]
fn regenerate_template_table() {
    let read = |n: &str| fs::read_to_string(format!("{ROOT}/../../temp/research/{n}")).unwrap();
    let mut defs = gen::parse(&read("meta-v1-types-1.37.go"));
    defs.extend(gen::parse(&read("core-v1-types-1.37.go")));
    let extract = gen::extract(&defs);
    fs::write(format!("{DIR}/upstream-types.go.txt"), &extract).unwrap();
    fs::write(
        format!("{DIR}/table.rs"),
        gen::render(&gen::parse(&extract)),
    )
    .unwrap();
}

#[test]
fn table_is_exactly_what_the_upstream_extract_classifies() {
    let fresh = gen::render(&gen::parse(&extract_text()));
    assert!(
        fresh == include_str!("table.rs"),
        "table.rs drifted from upstream-types.go.txt; run the ignored regenerate_template_table test"
    );
}

#[test]
fn every_field_reachable_from_the_template_is_classified_and_the_table_is_searchable() {
    let defs = gen::parse(&extract_text());
    let paths: Vec<_> = gen::classify(&defs).into_iter().map(|(p, _)| p).collect();
    assert!(
        paths.len() > 500,
        "extract looks truncated: {}",
        paths.len()
    );
    assert!(
        table::FIELDS.windows(2).all(|w| w[0].0 < w[1].0),
        "binary search needs a sorted, duplicate-free table"
    );
    for p in &paths {
        assert!(class(p).is_some(), "{p} is unclassified");
    }
    assert_eq!(paths.len(), table::FIELDS.len());
}

/// The smallest template that has every ancestor of `segs` but not the last segment itself.
fn parent_chain(segs: &[&str]) -> Value {
    match segs.split_first() {
        None | Some((_, [])) => serde_json::json!({}),
        Some((seg, rest)) => match seg.strip_suffix("[]") {
            Some(key) => serde_json::json!({ key: [parent_chain(rest)] }),
            None => serde_json::json!({ *seg: parent_chain(rest) }),
        },
    }
}

fn dig<'a>(v: &'a Value, segs: &[&str]) -> Option<&'a Value> {
    match segs.split_first() {
        None => Some(v),
        Some((seg, rest)) => match seg.strip_suffix("[]") {
            Some(key) => dig(v.get(key)?.as_array()?.first()?, rest),
            None => dig(v.get(*seg)?, rest),
        },
    }
}

/// A stored revision of a template that lacks a `{}` Go would write fails `daemon.Match` and
/// its StatefulSet twin, which compare bytes; every non-pointer struct in the table must be
/// emitted wherever its parent exists, and only there.
#[test]
fn every_value_struct_in_the_table_is_emitted_under_an_existing_parent_only() {
    let value_structs: Vec<_> = table::FIELDS
        .iter()
        .filter(|(_, c)| *c == Class::ValueStruct)
        .map(|(p, _)| *p)
        .collect();
    assert!(value_structs.len() >= 11, "{value_structs:?}");
    for path in value_structs {
        let segs: Vec<_> = path.split('.').collect();
        let mut t = parent_chain(&segs);
        add_value_structs(&mut t);
        assert!(
            dig(&t, &segs).is_some_and(Value::is_object),
            "{path} is not emitted: {t}"
        );
    }
    let mut bare = serde_json::json!({});
    add_value_structs(&mut bare);
    assert_eq!(
        bare,
        serde_json::json!({"metadata": {}, "spec": {}}),
        "a struct below a pointer that is absent must not be conjured"
    );
}
