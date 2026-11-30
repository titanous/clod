use super::{eligible_fields, numbers_round_trip, repair};
use crate::request;
use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};
use serde_json::{json, Value};

fn exchange(tools: Value) -> request::Request {
    request::parse(
        json!({"model":"m","max_tokens":64,"stream":true,
            "messages":[{"role":"user","content":"x"}],"tools":tools})
        .to_string()
        .as_bytes(),
        &[],
    )
    .unwrap()
}

fn fields(tools: Value, wire: &str) -> Option<Vec<String>> {
    eligible_fields(&exchange(tools), wire)
}

fn array_schema() -> Value {
    json!({"name":"ask_user_question","input_schema":{"type":"object","properties":{
        "questions":{"type":"array","items":{"type":"object"}}}}})
}

#[test]
fn matches_bare_and_alias_names() {
    let tools = json!([array_schema()]);
    for wire in ["ask_user_question", "mcp__oc__ask_user_question"] {
        assert_eq!(
            fields(tools.clone(), wire),
            Some(vec!["questions".into()]),
            "{wire}"
        );
    }
    assert_eq!(fields(tools, "other"), None);
    assert_eq!(fields(json!([]), "ask_user_question"), None);
}

#[test]
fn zero_or_multiple_matches_are_ambiguous() {
    let duplicate = json!([array_schema(), array_schema()]);
    assert_eq!(fields(duplicate, "ask_user_question"), None);
    // A literal prefixed declaration collides with the generated alias.
    let collision = json!([
        array_schema(),
        {"name":"mcp__oc__ask_user_question","input_schema":{"type":"object","properties":{
            "questions":{"type":"array"}}}}
    ]);
    assert_eq!(
        fields(collision.clone(), "mcp__oc__ask_user_question"),
        None
    );
    // The wire name of the other declaration still matches exactly one tool.
    assert_eq!(
        fields(collision, "ask_user_question"),
        Some(vec!["questions".into()])
    );
}

#[test]
fn only_direct_literal_array_properties_are_eligible() {
    let tools = json!([{"name":"probe","input_schema":{"type":"object","properties":{
        "plain":{"type":"array"},
        "ref":{"$ref":"#/definitions/x","type":"array"},
        "all":{"allOf":[{"type":"array"}]},
        "any":{"anyOf":[{"type":"array"}]},
        "one":{"oneOf":[{"type":"array"}]},
        "neg":{"not":{"type":"array"}},
        "cond":{"if":{"type":"array"},"then":{"type":"array"}},
        "then":{"type":"array"},
        "nested":{"type":"object","properties":{"deep":{"type":"array"}}},
        "string":{"type":"string"},
        "union":{"type":["string","array"]}}}}]);
    assert_eq!(
        fields(tools, "probe"),
        Some(vec!["plain".into(), "then".into()])
    );
}

#[test]
fn skipped_schema_roots_and_dialects() {
    let base = json!({"type":"object","properties":{"questions":{"type":"array"}}});
    for root in [
        json!({"$ref":"#/definitions/o","type":"object","properties":{"questions":{"type":"array"}}}),
        json!({"allOf":[base],"properties":{"questions":{"type":"array"}}}),
        json!({"anyOf":[base]}),
        json!({"oneOf":[base]}),
        json!({"not":{}}),
        json!({"if":base,"then":base}),
        json!({"type":"object","$schema":"https://json-schema.org/draft/2020-12/schema","properties":{"questions":{"type":"array"}}}),
        json!({"type":"object"}),
        json!({"type":"object","properties":{"questions":{"type":"string"}}}),
    ] {
        assert_eq!(
            fields(json!([{"name":"probe","input_schema":root}]), "probe"),
            None,
            "{root}"
        );
    }
    // An explicit draft-07 declaration and an undeclared dialect stay eligible.
    for declared in [
        "http://json-schema.org/draft-07/schema#",
        "https://json-schema.org/draft-07/schema",
    ] {
        let schema =
            json!({"type":"object","$schema":declared,"properties":{"questions":{"type":"array"}}});
        assert_eq!(
            fields(json!([{"name":"probe","input_schema":schema}]), "probe"),
            Some(vec!["questions".into()])
        );
    }
    // A field-level skipped keyword only removes that field.
    let schema = json!({"type":"object","properties":{
        "questions":{"$ref":"#/x","type":"array"},
        "answers":{"type":"array"}}});
    assert_eq!(
        fields(json!([{"name":"probe","input_schema":schema}]), "probe"),
        Some(vec!["answers".into()])
    );
    // A field-level non-draft-07 dialect only removes that field.
    let schema = json!({"type":"object","properties":{
        "questions":{"type":"array","$schema":"https://json-schema.org/draft/2020-12/schema"},
        "answers":{"type":"array"}}});
    assert_eq!(
        fields(json!([{"name":"probe","input_schema":schema}]), "probe"),
        Some(vec!["answers".into()])
    );
}

#[test]
fn repair_decodes_only_strings_decoding_to_arrays() {
    let fields = ["questions".into(), "answers".into()];
    let cases = [
        (
            json!({"questions":"[{\"q\":\"a\"}]", "answers":"[]"}),
            Some(json!({"questions":[{"q":"a"}], "answers":[]})),
        ),
        (json!({"questions":["already"]}), None),
        (json!({"questions":"[\"a\""}), None),
        (json!({"questions":"{\"a\":1}"}), None),
        (json!({"questions":"[1] trailing"}), None),
        (json!({"questions":"null"}), None),
        (json!({"questions":3}), None),
        (json!({"other":"[]"}), None),
        (json!(["not", "an", "object"]), None),
        (json!("string"), None),
    ];
    for (input, expected) in cases {
        assert_eq!(repair(&input, &fields), expected, "{input}");
    }
    // Surrounding whitespace around the whole string is part of the JSON
    // text and decodes once; unrelated fields stay untouched.
    assert_eq!(
        repair(
            &json!({"questions":"  [1]  ","keep":"[]"}),
            &["questions".into()]
        ),
        Some(json!({"questions":[1],"keep":"[]"}))
    );
}

#[test]
fn only_the_standard_draft07_uri_names_a_supported_dialect() {
    // Strings that merely contain "draft-07", other standards, pointer
    // fragments and invalid non-string declarations all skip.
    for declared in [
        json!("https://example.test/custom-draft-07"),
        json!("http://json-schema.org/draft-07/schema#/definitions/base"),
        json!("draft-07"),
        json!(7),
        json!({"uri":"http://json-schema.org/draft-07/schema"}),
    ] {
        let root = json!({"type":"object","$schema":declared,
            "properties":{"questions":{"type":"array"}}});
        assert_eq!(
            fields(json!([{"name":"probe","input_schema":root}]), "probe"),
            None,
            "{declared}"
        );
    }
    // The exact standard forms, with or without the empty fragment, stay
    // eligible in both schemes.
    for declared in [
        "http://json-schema.org/draft-07/schema",
        "http://json-schema.org/draft-07/schema#",
        "https://json-schema.org/draft-07/schema",
        "https://json-schema.org/draft-07/schema#",
    ] {
        let root = json!({"type":"object","$schema":declared,
            "properties":{"questions":{"type":"array"}}});
        assert_eq!(
            fields(json!([{"name":"probe","input_schema":root}]), "probe"),
            Some(vec!["questions".into()]),
            "{declared}"
        );
    }
    // A property-level lookalike or invalid declaration only removes that
    // field.
    let schema = json!({"type":"object","properties":{
        "questions":{"type":"array","$schema":"https://example.test/custom-draft-07"},
        "answers":{"type":"array","$schema":7},
        "extra":{"type":"array"}}});
    assert_eq!(
        fields(json!([{"name":"probe","input_schema":schema}]), "probe"),
        Some(vec!["extra".into()])
    );
}

#[test]
fn numeric_tokens_that_cannot_round_trip_are_not_decoded() {
    let fields = ["questions".into()];
    // Decoding would reserialize these tokens as typed values that differ
    // from the delivered text.
    for text in ["[1.10, 2]", "[18446744073709551617]", "[1e2]"] {
        assert_eq!(repair(&json!({"questions":text}), &fields), None, "{text}");
    }
    // Tokens the configured representation reproduces exactly decode fine.
    for text in ["[1.5, 2]", "[18446744073709551615]", "[]"] {
        let decoded = serde_json::from_str::<Value>(text).unwrap();
        assert_eq!(
            repair(&json!({"questions":text}), &fields),
            Some(json!({"questions":decoded})),
            "{text}"
        );
    }
}

#[test]
fn numeric_scan_ignores_quoted_text() {
    // Digits inside strings are quoted text, not numeric tokens, so a
    // string-encoded array never blocks the outer scan.
    assert!(numbers_round_trip(r#"{"a":"123","b":"x\"1e5\"","c":2}"#));
    assert!(numbers_round_trip(r#"{"q":"[1.10, 2]","c":3}"#));
    // Outer tokens that would not survive a round trip fail the whole text.
    assert!(!numbers_round_trip(r#"{"a":18446744073709551617}"#));
    assert!(!numbers_round_trip(r#"{"a":1.10}"#));
    assert!(!numbers_round_trip(r#"{"a":1e2}"#));
    assert!(!numbers_round_trip(r#"{"a":-0}"#));
    // Exact integers and shortest-repr decimals pass.
    assert!(numbers_round_trip(r#"{"a":0.1,"b":18446744073709551615}"#));
}
