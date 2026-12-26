//! Issue #477: static validation of `take` pointers and types against declared
//! JSON output contracts.

use flow::diagnostics::{analyze_source, code_info, Diagnostic};
use flow::manifest::Registry;
use serde_json::{json, Value as JsonValue};

fn record_manifest(name: &str, fields: JsonValue, required: JsonValue) -> String {
    json!({
        "name": name,
        "binary": "fixture",
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": fields,
                "required": required
            },
            "capabilities": [],
            "effects": []
        }
    })
    .to_string()
}

fn envelope_manifest(name: &str, fields: JsonValue, required: JsonValue) -> String {
    json!({
        "name": name,
        "binary": "fixture",
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": fields,
                "required": required
            },
            "result_envelope": true,
            "outcomes": [
                { "status": 0, "name": "success", "kind": "success" },
                { "status": 1, "name": "absence", "kind": "absence" }
            ],
            "capabilities": [],
            "effects": []
        }
    })
    .to_string()
}

fn default_registry() -> Registry {
    Registry::from_sources(&[
        record_manifest(
            "fixture.record",
            json!({
                "label": { "type": "text" },
                "accepted": { "type": "boolean" },
                "count": { "type": "integer" },
                "score": { "type": "number" },
                "note": { "type": "text" },
                "tags": { "type": "list", "items": { "type": "text" } },
                "counts": { "type": "list", "items": { "type": "integer" } },
                "records": {
                    "type": "list",
                    "items": {
                        "type": "record",
                        "fields": {
                            "name": { "type": "text" }
                        },
                        "required": ["name"]
                    }
                },
                "nested": {
                    "type": "record",
                    "fields": {
                        "mode": { "type": "text" }
                    },
                    "required": ["mode"]
                },
                "meta": {
                    "type": "record",
                    "additionalProperties": { "type": "text" }
                },
                "extra": { "type": "json" },
                "a/b": { "type": "text" }
            }),
            json!(["label", "accepted", "count", "score", "tags", "counts", "records", "nested"]),
        ),
        record_manifest(
            "fixture.other",
            json!({
                "other_only": { "type": "text" }
            }),
            json!(["other_only"]),
        ),
        record_manifest(
            "fixture.ambiguous",
            json!({
                "bar": { "type": "text" },
                "baz": { "type": "text" },
                "alpha": { "type": "text" }
            }),
            json!(["bar", "baz", "alpha"]),
        ),
        envelope_manifest(
            "fixture.envelope",
            json!({
                "label": { "type": "text" },
                "count": { "type": "integer" }
            }),
            json!(["label", "count"]),
        ),
    ])
    .unwrap()
}

fn take_diagnostics(source: &str, registry: &Registry) -> Vec<Diagnostic> {
    let diagnostics = analyze_source(source, registry);
    for diagnostic in &diagnostics {
        assert!(
            code_info(&diagnostic.code).is_some(),
            "emitted unpublished diagnostic code {:?}: {diagnostic:#?}",
            diagnostic.code
        );
    }
    diagnostics
        .into_iter()
        .filter(|diagnostic| {
            diagnostic.code == "check.pointer.unknown" || diagnostic.code == "check.type_mismatch"
        })
        .collect()
}

#[test]
fn direct_binding_reports_unknown_field_with_unambiguous_fix() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
take text at \"/lable\" from doc as label\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert_eq!(diagnostics[0].span.line, 2);
    assert_eq!(diagnostics[0].fixes.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"/label\"");
}

#[test]
fn direct_binding_reports_type_mismatch_for_required_and_optional_fields() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
take integer at \"/label\" from doc as label\n\
take boolean at \"/note\" from doc as note\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.type_mismatch");
    assert_eq!(diagnostics[0].span.line, 2);
    assert!(diagnostics[0].message.contains("integer"));
    assert!(diagnostics[0].message.contains("text"));
    assert_eq!(diagnostics[1].code, "check.type_mismatch");
    assert_eq!(diagnostics[1].span.line, 3);
    assert!(diagnostics[1].message.contains("boolean"));
    assert!(diagnostics[1].message.contains("text"));
}

#[test]
fn valid_required_optional_open_and_unconstrained_takes_pass() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
take text at \"/label\" from doc as label\n\
take boolean at \"/accepted\" from doc as accepted\n\
take text at \"/note\" from doc as note\n\
take text at \"/meta/anything\" from doc as meta_val\n\
take json at \"/extra\" from doc as extra\n\
take integer at \"/extra/deep/field\" from doc as deep\n\
take integer at \"/score\" from doc as score\n\
take list of text at \"/tags\" from doc as tags\n\
take list of json at \"/tags\" from doc as tags_json\n\
take text at \"/tags/0\" from doc as first_tag\n\
take text at \"/records/0/name\" from doc as first_name\n\
use value \"/label\" as ptr\n\
take text at ptr from doc as dyn_label\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn list_element_type_mismatch_and_invalid_indices_are_reported() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
take list of integer at \"/tags\" from doc as bad_tags\n\
take list of text at \"/counts\" from doc as bad_counts\n\
take text at \"/tags/foo\" from doc as bad_idx_word\n\
take text at \"/tags/-\" from doc as bad_idx_dash\n\
take text at \"/tags/01\" from doc as bad_idx_leading_zero\n\
take text at \"/records/0/nmae\" from doc as bad_record_field\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 6, "{diagnostics:#?}");

    assert_eq!(diagnostics[0].code, "check.type_mismatch");
    assert!(diagnostics[0].message.contains("list of integer"));
    assert!(diagnostics[0].message.contains("list of text"));

    assert_eq!(diagnostics[1].code, "check.type_mismatch");
    assert!(diagnostics[1].message.contains("list of text"));
    assert!(diagnostics[1].message.contains("list of integer"));

    assert_eq!(diagnostics[2].code, "check.pointer.unknown");
    assert_eq!(diagnostics[3].code, "check.pointer.unknown");
    assert_eq!(diagnostics[4].code, "check.pointer.unknown");

    assert_eq!(diagnostics[5].code, "check.pointer.unknown");
    assert_eq!(diagnostics[5].fixes.len(), 1, "{:#?}", diagnostics[5]);
    assert_eq!(
        diagnostics[5].fixes[0].edits[0].replacement,
        "\"/records/0/name\""
    );
}

#[test]
fn scalar_traversal_is_reported() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
take text at \"/label/child\" from doc as bad\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert!(diagnostics[0].fixes.is_empty());
    assert!(diagnostics[0].message.contains("text"));
}

#[test]
fn ambiguous_closest_field_omits_fix_and_lists_candidates() {
    let registry = default_registry();
    let source = "\
run fixture.ambiguous as doc\n\
take text at \"/bat\" from doc as value\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert!(
        diagnostics[0].fixes.is_empty(),
        "ambiguous tie must not emit a fix: {diagnostics:#?}"
    );
    assert!(diagnostics[0].message.contains("\"bar\""));
    assert!(diagnostics[0].message.contains("\"baz\""));
}

#[test]
fn fix_escapes_rfc6901_special_characters_in_field_name() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
take text at \"/a~1c\" from doc as value\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert_eq!(diagnostics[0].fixes.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"/a~1b\"");
}

#[test]
fn bind_value_and_nested_container_take_propagate_schema() {
    let registry = default_registry();
    let source = "\
run fixture.record as doc\n\
use value doc as alias\n\
take text at \"/lable\" from alias as label\n\
take json at \"/nested\" from doc as nested\n\
take integer at \"/mode\" from nested as mode\n\
take json at \"/meta\" from doc as meta\n\
take integer at \"/any_key\" from meta as meta_int\n\
take list of text at \"/tags\" from doc as tags\n\
take integer at \"/0\" from tags as first_tag\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 4, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert_eq!(diagnostics[0].span.line, 3);
    assert_eq!(diagnostics[1].code, "check.type_mismatch");
    assert_eq!(diagnostics[1].span.line, 5);
    assert_eq!(diagnostics[2].code, "check.type_mismatch");
    assert_eq!(diagnostics[2].span.line, 7);
    assert_eq!(diagnostics[3].code, "check.type_mismatch");
    assert_eq!(diagnostics[3].span.line, 9);
}

#[test]
fn control_flow_branches_isolate_and_invalidate_schemas() {
    let registry = default_registry();
    let source = concat!(
        "run fixture.record as doc\n",
        "if true is true\n",
        "  run fixture.other as branch_doc\n",
        "  take text at \"/other_only\" from branch_doc as ok_other\n",
        "otherwise\n",
        "  take text at \"/label\" from doc as ok_orig\n",
        "take text at \"/label\" from doc as after_branch\n",
    );
    let diagnostics = take_diagnostics(source, &registry);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let branch_error = concat!(
        "run fixture.record as doc\n",
        "if true is true\n",
        "  run fixture.other as branch_doc\n",
        "  take text at \"/label\" from branch_doc as bad_other\n",
        "otherwise\n",
        "  take text at \"/lable\" from doc as bad_orig\n",
    );
    let diagnostics = take_diagnostics(branch_error, &registry);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert_eq!(diagnostics[0].span.line, 4);
    assert_eq!(diagnostics[1].code, "check.pointer.unknown");
    assert_eq!(diagnostics[1].span.line, 6);
    assert_eq!(diagnostics[1].fixes[0].edits[0].replacement, "\"/label\"");
}

#[test]
fn try_catch_and_reusable_program_isolate_schemas() {
    let registry = default_registry();
    let source = concat!(
        "define a program named helper\n",
        "  accept doc as json\n",
        "  take text at \"/unconstrained\" from doc as value\n",
        "  use value value\n",
        "run fixture.record as doc\n",
        "run program helper with doc doc as out\n",
        "try\n",
        "  run fixture.other as try_doc\n",
        "  take text at \"/other_only\" from try_doc as inner\n",
        "catch failure\n",
        "  take text at \"/lable\" from doc as recovered\n",
    );
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert_eq!(diagnostics[0].span.line, 11);
    assert_eq!(diagnostics[0].fixes[0].edits[0].replacement, "\"/label\"");
}

#[test]
fn result_envelope_schema_validates_nested_value_and_metadata() {
    let registry = default_registry();
    let source = "\
run fixture.envelope as wrapped\n\
take text at \"/value/lable\" from wrapped as label\n\
take text at \"/status\" from wrapped as status\n\
take text at \"/outcom\" from wrapped as outcome\n\
take integer at \"/value/count\" from wrapped as count\n";
    let diagnostics = take_diagnostics(source, &registry);
    assert_eq!(diagnostics.len(), 3, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, "check.pointer.unknown");
    assert_eq!(
        diagnostics[0].fixes[0].edits[0].replacement,
        "\"/value/label\""
    );
    assert_eq!(diagnostics[1].code, "check.type_mismatch");
    assert_eq!(diagnostics[2].code, "check.pointer.unknown");
    assert_eq!(diagnostics[2].fixes[0].edits[0].replacement, "\"/outcome\"");
}
