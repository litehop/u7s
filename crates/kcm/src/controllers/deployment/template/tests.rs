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
