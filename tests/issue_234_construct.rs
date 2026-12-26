//! Issue #234: record and list construction. The construction implementation is
//! included directly so its core helpers stay testable standalone, while static
//! `check` and playground validation exercise the `flow` crate.

#[path = "../src/applets/construct.rs"]
mod construct;

use flow::bundled_manifests;
use flow::diagnostics::analyze_source;
use flow::manifest::Registry;
use flow::parser;
use serde_json::{json, Map, Value};

fn args(value: Value) -> Map<String, Value> {
    value
        .as_object()
        .cloned()
        .expect("test arguments are an object")
}

fn construct_registry() -> Registry {
    let index = bundled_manifests::index().expect("bundled manifest index loads");
    let sources: Vec<String> = ["record.make", "record.set", "list.make", "list.append"]
        .into_iter()
        .map(|name| {
            let position = index
                .entries()
                .iter()
                .position(|entry| entry.name() == name)
                .unwrap_or_else(|| panic!("missing bundled manifest for {name}"));
            index
                .body(position)
                .expect("bundled manifest body loads")
                .to_owned()
        })
        .collect();
    Registry::from_sources(&sources).expect("construct registry builds")
}

#[test]
fn report_record_is_built_from_bindings_and_encodes_as_valid_json() {
    let failures = construct::list_make(&args(json!({
        "items": ["timeout \"retry\"", "bad\nline"]
    })))
    .expect("list builds");
    let summary = construct::record_make(&args(json!({
        "fields": {"total": 2, "name": "run \"7\"\n", "failures": failures}
    })))
    .expect("record builds");
    let summary = construct::record_set(&args(json!({
        "record": summary, "key": "ok", "value": false
    })))
    .expect("field is set");
    let summary = construct::list_append(&args(json!({
        "list": [summary], "item": {"note": "x\"y"}
    })))
    .expect("item is appended");
    let encoded = serde_json::to_string(&summary).expect("encodes");
    let decoded: Value = serde_json::from_str(&encoded).expect("valid JSON");
    assert_eq!(decoded, summary);
    assert_eq!(
        encoded,
        r#"[{"failures":["timeout \"retry\"","bad\nline"],"name":"run \"7\"\n","ok":false,"total":2},{"note":"x\"y"}]"#
    );
}

#[test]
fn typed_nested_round_trip_builds_without_jq() {
    let base_tags = construct::list_make(&args(json!({
        "items": ["nightly", "42", 42, true, null]
    })))
    .expect("base tags build");
    let tags = construct::list_append(&args(json!({
        "list": base_tags,
        "items": ["release", {"nested": "a\"b\\c"}]
    })))
    .expect("tags append");
    let meta = construct::record_make(&args(json!({
        "fields": {"duration_ms": 125.5, "ok": true, "note": "{\"raw\":true}"}
    })))
    .expect("meta builds");
    let meta = construct::record_set(&args(json!({
        "record": meta,
        "key": "ok",
        "value": false
    })))
    .expect("meta updates");
    let report = construct::record_make(&args(json!({
        "fields": {"meta": meta, "tags": tags, "empty_map": {}, "empty_list": []}
    })))
    .expect("report builds");

    let encoded = serde_json::to_string(&report).expect("report encodes");
    let decoded: Value = serde_json::from_str(&encoded).expect("report parses back");
    assert_eq!(decoded, report);
    assert_eq!(decoded["meta"]["ok"], Value::Bool(false));
    assert_eq!(decoded["meta"]["duration_ms"], json!(125.5));
    assert_eq!(
        decoded["meta"]["note"],
        Value::String("{\"raw\":true}".to_owned())
    );
    assert_eq!(decoded["tags"][1], Value::String("42".to_owned()));
    assert_eq!(decoded["tags"][2], json!(42));
    assert_eq!(decoded["tags"][3], Value::Bool(true));
    assert_eq!(decoded["tags"][4], Value::Null);
}

#[test]
fn unknown_argument_shapes_are_refused_by_name() {
    let error = construct::list_make(&args(json!({"items": [], "flatten": true})))
        .expect_err("flatten is not implemented");
    assert_eq!(error.to_string(), "args.flatten is not implemented");
}

#[test]
fn static_check_accepts_valid_construct_programs_from_bindings() {
    let registry = construct_registry();
    let source = concat!(
        "accept name as text\n",
        "accept total as integer\n",
        "accept failures as list of text\n",
        "run list.make with items [] as empty_items\n",
        "run list.append with list failures and item name as all_failures\n",
        "run list.append with list empty_items and items all_failures as copied\n",
        "run list.append with list copied and item [\"nested\"] as nested\n",
        "run record.make with fields {} as empty_rec\n",
        "run record.make with fields {\"name\": name, \"total\": total, \"failures\": nested} as summary\n",
        "run record.set with record summary and key \"ok\" and value true as updated\n",
        "run record.set with record empty_rec and key \"\" and value null as with_empty_key\n",
        "then encode updated as json\n",
        "then encode with_empty_key as json\n",
    );
    let diagnostics = analyze_source(source, &registry);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn static_check_rejects_invalid_construct_arguments() {
    let registry = construct_registry();
    for (source, expected_code) in [
        (
            "run record.make with fields [1, 2] as r\n",
            "applet.parameter.constraint",
        ),
        (
            "run record.make with fields \"not-a-record\" as r\n",
            "applet.parameter.constraint",
        ),
        (
            "run record.set with record [1] and key \"a\" and value 2 as r\n",
            "applet.parameter.constraint",
        ),
        (
            "run record.set with record {} and key 5 and value 1 as r\n",
            "applet.parameter.type",
        ),
        (
            "run record.set with record {} and key true and value 1 as r\n",
            "applet.parameter.type",
        ),
        (
            "run list.make with items {\"a\": 1} as l\n",
            "applet.parameter.constraint",
        ),
        (
            "run list.make with items [] and flatten true as l\n",
            "applet.parameter.unknown",
        ),
        (
            "run list.append with list {} and item 1 as l\n",
            "applet.parameter.constraint",
        ),
        (
            "run list.append with list [] and items \"x\" as l\n",
            "applet.parameter.constraint",
        ),
        (
            "run list.append with list [] and item 1 and items [2] as l\n",
            "applet.parameter.constraint",
        ),
        (
            "run list.append with list [] as l\n",
            "applet.parameter.constraint",
        ),
        (
            "accept name as text\nrun record.make with fields name as r\n",
            "applet.parameter.constraint",
        ),
        (
            "accept count as integer\nrun record.set with record count and key \"k\" and value 1 as r\n",
            "applet.parameter.constraint",
        ),
        (
            "accept name as text\nrun list.make with items name as l\n",
            "applet.parameter.constraint",
        ),
        (
            "accept name as text\nrun list.append with list name and item 1 as l\n",
            "applet.parameter.constraint",
        ),
    ] {
        let diagnostics = analyze_source(source, &registry);
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == expected_code),
            "expected {expected_code} for {source:?}, got {diagnostics:#?}"
        );
    }
}

#[test]
fn static_check_respects_custom_manifest_dispatch() {
    let custom = json!({
        "name": "record.make",
        "binary": "custom-record-make",
        "parameters": { "fields": { "type": "json", "required": true } },
        "arguments": [{ "literal": "custom" }]
    })
    .to_string();
    let registry = Registry::from_sources(&[custom]).expect("custom registry builds");
    let diagnostics = analyze_source("run record.make with fields [1, 2] as r\n", &registry);
    assert!(
        diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != "applet.parameter.constraint"),
        "{diagnostics:#?}"
    );
}

#[test]
fn playground_examples_parse_and_build_json_without_printf_or_concat() {
    // Note: playground demos currently use `json.set` rather than `record.make`/`list.make`
    // because `src/browser/core.rs`, `tests/lane_g1_values.rs`, and `docs/playground/execute.wasm`
    // do not yet include the construct applets.
    let examples: Value =
        serde_json::from_str(include_str!("../web/examples.json")).expect("valid JSON");
    let examples = examples.as_array().expect("examples array");
    assert!(!examples.is_empty());

    for example in examples {
        let id = example["id"].as_str().expect("example id");
        let source = example["source"].as_str().expect("example source");
        parser::parse(source).unwrap_or_else(|error| panic!("{id} failed to parse: {error:#}"));
        assert!(
            !source.contains("text.concat"),
            "{id} still uses text.concat"
        );
        for line in source.lines() {
            assert!(
                !(line.contains("run \"printf\" with arguments [\"") && line.contains("{\\\"")),
                "{id} builds JSON via printf: {line}"
            );
        }
    }

    for id in [
        "incident-command",
        "launch-control",
        "support-signal",
        "disk-usage",
        "service-health",
        "cert-expiry",
        "inventory-report",
        "ci-triage",
    ] {
        let source = examples
            .iter()
            .find(|example| example["id"].as_str() == Some(id))
            .and_then(|example| example["source"].as_str())
            .unwrap_or_else(|| panic!("missing demo {id}"));
        assert!(
            source.contains("run json.set with document"),
            "{id} should build typed JSON with json.set"
        );
    }
}
