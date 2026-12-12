//! Representative CRD structural-schema shapes validated through `build_schema_validator`.
//! `upstream_valid` is the verdict of upstream apiextensions (go-openapi validation over
//! kube-openapi); a row where ours differs must be listed in `KNOWN_GAPS`, so a gap can
//! neither appear nor silently close.

use serde_json::{json, Value};

#[derive(Debug, PartialEq, Clone, Copy)]
enum Ours {
    Valid,
    Invalid,
    BuildError,
}

struct Row {
    name: &'static str,
    schema: Value,
    instance: Value,
    upstream_valid: bool,
    ours: Ours,
}

fn row(
    name: &'static str,
    schema: Value,
    instance: Value,
    upstream_valid: bool,
    ours: Ours,
) -> Row {
    Row {
        name,
        schema,
        instance,
        upstream_valid,
        ours,
    }
}

fn rows() -> Vec<Row> {
    use Ours::{BuildError, Invalid, Valid};
    vec![
        row(
            "nullable_null",
            json!({"type":"string","nullable":true}),
            json!(null),
            true,
            Valid,
        ),
        row(
            "nullable_nested_property_null",
            json!({"type":"object","properties":{"a":{"type":"object","properties":{"b":{"type":"string","nullable":true}}}}}),
            json!({"a":{"b":null}}),
            true,
            Valid,
        ),
        row(
            "nullable_array_item_null",
            json!({"type":"array","items":{"type":"string","nullable":true}}),
            json!(["x", null]),
            true,
            Valid,
        ),
        row(
            "nullable_additional_properties_value_null",
            json!({"type":"object","additionalProperties":{"type":"string","nullable":true}}),
            json!({"k":null}),
            true,
            Valid,
        ),
        row(
            "nullable_object_null",
            json!({"type":"object","nullable":true,"properties":{"a":{"type":"string"}},"required":["a"]}),
            json!(null),
            true,
            Valid,
        ),
        row(
            "nullable_int_or_string_null",
            json!({"nullable":true,"x-kubernetes-int-or-string":true,"anyOf":[{"type":"integer"},{"type":"string"}]}),
            json!(null),
            true,
            Valid,
        ),
        row(
            "nullable_still_checks_non_null_type",
            json!({"type":"string","nullable":true}),
            json!(5),
            false,
            Invalid,
        ),
        row(
            "nullable_enum_without_null_rejects_null",
            json!({"type":"string","nullable":true,"enum":["a"]}),
            json!(null),
            false,
            Invalid,
        ),
        row(
            "nullable_enum_listing_null_accepts_null",
            json!({"type":"string","nullable":true,"enum":["a",null]}),
            json!(null),
            true,
            Valid,
        ),
        row(
            "nullable_false_rejects_null",
            json!({"type":"string","nullable":false}),
            json!(null),
            false,
            Invalid,
        ),
        row(
            "non_nullable_null",
            json!({"type":"string"}),
            json!(null),
            false,
            Invalid,
        ),
        row(
            "int_or_string_int",
            json!({"x-kubernetes-int-or-string":true,"anyOf":[{"type":"integer"},{"type":"string"}]}),
            json!(5),
            true,
            Valid,
        ),
        row(
            "int_or_string_object",
            json!({"x-kubernetes-int-or-string":true,"anyOf":[{"type":"integer"},{"type":"string"}]}),
            json!({"a":1}),
            false,
            Invalid,
        ),
        row(
            "preserve_unknown_fields",
            json!({"type":"object","x-kubernetes-preserve-unknown-fields":true,"properties":{"a":{"type":"string"}}}),
            json!({"a":"x","b":1}),
            true,
            Valid,
        ),
        row(
            "embedded_resource",
            json!({"type":"object","x-kubernetes-embedded-resource":true,"x-kubernetes-preserve-unknown-fields":true}),
            json!({"kind":"X"}),
            true,
            Valid,
        ),
        row(
            "list_type_map_type_ignored",
            json!({"type":"array","x-kubernetes-list-type":"set","items":{"type":"string"}}),
            json!(["a", "a"]),
            true,
            Valid,
        ),
        row(
            "default_not_validated",
            json!({"type":"object","properties":{"a":{"type":"string","default":5}}}),
            json!({}),
            true,
            Valid,
        ),
        row(
            "required_empty_array",
            json!({"type":"object","required":[]}),
            json!({}),
            true,
            Valid,
        ),
        row(
            "integer_written_as_float",
            json!({"type":"integer"}),
            json!(5.0),
            true,
            Valid,
        ),
        row(
            "additional_properties_false",
            json!({"type":"object","additionalProperties":false,"properties":{"a":{"type":"string"}}}),
            json!({"b":1}),
            false,
            Invalid,
        ),
        row(
            "unique_items",
            json!({"type":"array","uniqueItems":true}),
            json!([1, 1]),
            false,
            Invalid,
        ),
        row(
            "min_length_counts_runes",
            json!({"type":"string","minLength":2}),
            json!("\u{1F600}"),
            false,
            Invalid,
        ),
        row(
            "unknown_format_ignored",
            json!({"type":"string","format":"quantity-ish"}),
            json!("anything"),
            true,
            Valid,
        ),
        row(
            "format_date_time_bad",
            json!({"type":"string","format":"date-time"}),
            json!("yesterday"),
            false,
            Valid,
        ),
        row(
            "format_byte_bad",
            json!({"type":"string","format":"byte"}),
            json!("!!notbase64"),
            false,
            Valid,
        ),
        row(
            "format_int32_out_of_range",
            json!({"type":"integer","format":"int32"}),
            json!(4294967296i64),
            false,
            Invalid,
        ),
        row(
            "format_int32_fractional",
            json!({"type":"integer","format":"int32"}),
            json!(1.5),
            false,
            Invalid,
        ),
        row(
            "format_int32_in_range",
            json!({"type":"integer","format":"int32"}),
            json!(-2147483648i64),
            true,
            Valid,
        ),
        row(
            "format_int32_with_int64_field_unaffected",
            json!({"type":"integer","format":"int64"}),
            json!(4294967296i64),
            true,
            Valid,
        ),
        row(
            "exclusive_minimum_boolean_form",
            json!({"type":"integer","minimum":1,"exclusiveMinimum":true}),
            json!(1),
            false,
            BuildError,
        ),
    ]
}

/// Gaps shared with the previous validator (boon gave identical verdicts on every row).
const KNOWN_GAPS: &[&str] = &[
    "format_date_time_bad",
    "format_byte_bad",
    "exclusive_minimum_boolean_form",
];

#[test]
fn crd_schema_shapes_validate_as_upstream_except_the_documented_gaps() {
    let mut gaps = Vec::new();
    for r in rows() {
        let actual = match super::crd::build_schema_validator(&r.schema) {
            Err(_) => Ours::BuildError,
            Ok(v) if v.iter_errors(&r.instance).next().is_none() => Ours::Valid,
            Ok(_) => Ours::Invalid,
        };
        assert_eq!(
            actual, r.ours,
            "{}: verdict changed; a CR that was rejected may now be admitted, or the reverse",
            r.name
        );
        if actual == Ours::BuildError || (actual == Ours::Valid) != r.upstream_valid {
            gaps.push(r.name);
        }
    }
    assert_eq!(gaps, KNOWN_GAPS, "set of differences from upstream changed");
}

/// kube-openapi `SchemaValidator.Validate(nil)` runs only the type and enum checks, and
/// the type check fires only when `type` is set: a null on a typeless, non-nullable schema
/// is admitted whatever `anyOf`/`oneOf`/`allOf`/`not` say. Rejecting it would refuse CRs
/// (e.g. a null int-or-string array item) that upstream creates.
#[test]
fn null_on_typeless_non_nullable_schema_is_admitted_like_upstream() {
    let combinators = [
        ("none", json!({})),
        (
            "anyOf",
            json!({"x-kubernetes-int-or-string":true,"anyOf":[{"type":"integer"},{"type":"string"}]}),
        ),
        (
            "oneOf",
            json!({"oneOf":[{"type":"integer"},{"type":"string"}]}),
        ),
        ("allOf", json!({"allOf":[{"type":"string"}]})),
        ("not", json!({"not":{"type":"null"}})),
    ];
    type Place = fn(Value) -> (Value, Value);
    let placements: [(&str, Place); 3] = [
        ("array_item", |s| {
            (json!({"type":"array","items":s}), json!([null]))
        }),
        ("object_property", |s| {
            (
                json!({"type":"object","properties":{"a":s}}),
                json!({"a":null}),
            )
        }),
        ("root", |s| (s, json!(null))),
    ];
    let mut cells = 0;
    for (cname, comb) in &combinators {
        for (pname, place) in &placements {
            let (schema, instance) = place(comb.clone());
            let v = super::crd::build_schema_validator(&schema).expect("schema builds");
            assert!(
                v.iter_errors(&instance).next().is_none(),
                "typeless/{cname}/{pname}: upstream admits null here"
            );
            cells += 1;
        }
    }
    assert_eq!(cells, 15);
}

/// The enum check still runs on null upstream, typeless or not.
#[test]
fn null_on_typeless_schema_still_hits_enum_like_upstream() {
    let rejects = super::crd::build_schema_validator(&json!({"enum":["a"]})).unwrap();
    assert!(
        rejects.iter_errors(&json!(null)).next().is_some(),
        "enum without null must still reject null"
    );
    let admits = super::crd::build_schema_validator(&json!({"enum":["a", null]})).unwrap();
    assert!(
        admits.iter_errors(&json!(null)).next().is_none(),
        "enum listing null admits it"
    );
}

/// A typed non-nullable schema still rejects null even with a typeless-looking combinator.
#[test]
fn null_on_typed_non_nullable_schema_with_any_of_is_still_rejected() {
    let v =
        super::crd::build_schema_validator(&json!({"type":"string","anyOf":[{"type":"string"}]}))
            .unwrap();
    assert!(
        v.iter_errors(&json!(null)).next().is_some(),
        "type check fires when type is set and nullable is not"
    );
}
