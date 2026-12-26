//! Issue #476: unified syntax tooling across stream, screen, and graph files.
//!
//! Covers:
//! - `flow::ui::syntax::parameter_diagnostics` (unknown applets, unknown/missing parameters, types)
//! - `flow::stream::explain_json` and `flow::ui::syntax::explain_json` sharing the
//!   `execute.explain/2` step row shape and producing deterministic JSON plans
//! - `docs/grammar.md` documentation coverage of all four file kinds and local link validity
//!
//! Note: `flow::graph::syntax::parse_detailed` and `flow::graph::syntax::parameter_diagnostics`
//! are unit-tested inside `src/graph/syntax.rs` because `src/graph/mod.rs` keeps `mod syntax`
//! private; re-exporting them from `src/graph/mod.rs` enables external integration tests.

use flow::agent::explain::PROTOCOL;
use flow::manifest::Registry;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const READER_MANIFEST: &str = r#"{
  "name": "fixture.reader",
  "binary": "cat",
  "accepts_stdin": true,
  "parameters": {
    "text": { "type": "string", "required": true },
    "count": { "type": "integer", "required": false }
  },
  "arguments": [],
  "contract": {
    "version": 1,
    "backend": "command",
    "lifecycle": { "kind": "oneshot" },
    "output": { "type": "text", "encoding": "raw" },
    "capabilities": ["process.exec", "file.read"],
    "effects": ["file.read"]
  }
}"#;

const FILTER_MANIFEST: &str = r#"{
  "name": "fixture.filter",
  "binary": "cat",
  "accepts_stdin": true,
  "parameters": {
    "arguments": { "type": "list", "items": "string" }
  },
  "arguments": [
    {
      "when_present": "arguments",
      "append": [ { "spread": "arguments" } ]
    }
  ],
  "contract": {
    "version": 1,
    "backend": "command",
    "lifecycle": { "kind": "oneshot" },
    "output": { "type": "text", "encoding": "raw" },
    "capabilities": ["process.exec", "process.spawn"],
    "effects": ["process.spawn"]
  }
}"#;

fn fixture_registry() -> Registry {
    Registry::from_sources(&[READER_MANIFEST.to_owned(), FILTER_MANIFEST.to_owned()]).unwrap()
}

fn core_row_keys(value: &serde_json::Value) -> BTreeSet<String> {
    value
        .as_object()
        .expect("explain step row must be an object")
        .keys()
        .filter(|key| key.as_str() != "component" && key.as_str() != "event")
        .cloned()
        .collect()
}

#[test]
fn stream_explain_json_is_deterministic_and_shares_explain_row_shape() {
    let registry = fixture_registry();
    let source = "\
accept word as text described as \"Word to print\"
stream from fixture.reader with text word
pipe to fixture.filter with arguments [\"-n\"]
take the first 5 lines
show each line
";
    let stream = flow::stream::parse(source).unwrap();
    let first = flow::stream::explain_json(&stream, &registry, "demo.program").unwrap();
    let second = flow::stream::explain_json(&stream, &registry, "demo.program").unwrap();
    assert_eq!(first, second, "stream explain_json must be deterministic");
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );

    assert_eq!(first["protocol"], PROTOCOL);
    assert_eq!(first["kind"], "stream");
    assert_eq!(first["program"], "demo.program");
    assert_eq!(first["line_limit"], 5);
    assert_eq!(first["sink"], "show each line");
    assert_eq!(
        first["applets"],
        serde_json::json!(["fixture.filter", "fixture.reader"])
    );
    assert_eq!(
        first["effects"],
        serde_json::json!(["file.read", "process.spawn"])
    );
    assert_eq!(first["bindings"].as_array().unwrap().len(), 1);
    assert_eq!(first["bindings"][0]["name"], "word");
    assert_eq!(first["bindings"][0]["type"], "text");

    let finite_plan =
        flow::agent::explain::explain_json(&stream.pipeline, &registry, "demo.program").unwrap();
    let finite_keys = core_row_keys(&finite_plan["steps"][0]);
    let stream_steps = first["steps"].as_array().unwrap();
    assert_eq!(stream_steps.len(), 2);
    for row in stream_steps {
        assert_eq!(core_row_keys(row), finite_keys);
    }
}

#[cfg(all(feature = "screens", not(target_arch = "wasm32")))]
#[test]
fn screen_parameter_diagnostics_reports_unknown_applet_params_required_and_types() {
    let registry = fixture_registry();
    let source = "\
open a screen titled \"Diagnostics\"
place app on the left
define a program named app
  accept query as text
  show a text field named search labelled \"Search\"
  show a text panel named out
  whenever the program opens
    run fixture.missing as a
    run fixture.reader with txt \"hello\" as b
    run fixture.reader with text \"ok\" and count query as c
    run fixture.reader with text \"ok\" and count \"bad\" as d
    show the result in out
";
    let diagnostics = flow::ui::syntax::parameter_diagnostics(source, &registry);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "applet.unknown" && d.span.line == 8),
        "{diagnostics:#?}"
    );
    let unknown_param = diagnostics
        .iter()
        .find(|d| d.code == "applet.parameter.unknown" && d.span.line == 9)
        .expect("unknown parameter diagnostic");
    assert_eq!(
        &source[unknown_param.span.start_byte..unknown_param.span.end_byte],
        "txt"
    );
    let fix = unknown_param.fixes.first().expect("suggested fix");
    assert_eq!(fix.edits[0].replacement, "text");
    assert_eq!(
        &source[fix.edits[0].span.start_byte..fix.edits[0].span.end_byte],
        "txt"
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "applet.parameter.required" && d.span.line == 9),
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == "applet.parameter.type" && d.span.line == 10),
        "{diagnostics:#?}"
    );
    let literal_type = diagnostics
        .iter()
        .find(|d| d.code == "applet.parameter.type" && d.span.line == 11)
        .expect("literal type mismatch");
    assert_eq!(
        &source[literal_type.span.start_byte..literal_type.span.end_byte],
        "\"bad\""
    );
}

#[cfg(all(feature = "screens", not(target_arch = "wasm32")))]
#[test]
fn screen_parameter_diagnostics_handles_valid_and_unparsable_screens() {
    let registry = fixture_registry();
    let valid = "\
open a screen titled \"Valid\"
place app on the left
define a program named app
  show a text panel named out
  whenever the program opens
    run fixture.reader with text \"ok\" and count 1 as reply
    show the result in out
";
    assert!(flow::ui::syntax::parameter_diagnostics(valid, &registry).is_empty());
    assert!(flow::ui::syntax::parameter_diagnostics("not a screen\n", &registry).is_empty());
}

#[cfg(all(feature = "screens", not(target_arch = "wasm32")))]
#[test]
fn screen_explain_json_is_deterministic_and_shares_explain_row_shape() {
    let registry = fixture_registry();
    let source = "\
open a screen titled \"Greeter\"
place form on the left
place log on the right
give form 40 percent of the width
connect greeting from form to greeting in log
define a program named form
  offer greeting as text
  show a text field named name labelled \"Name\"
  show a button named send labelled \"Send\"
  whenever send is pressed
    run fixture.reader with text \"hi\" as reply
    send the value of name as greeting
define a program named log
  accept greeting as text
  show a text panel named panel with text \"waiting\"
  whenever greeting arrives
    run fixture.filter with arguments [\"-n\"] as cleaned
    show the result in panel
";
    let screen = flow::ui::syntax::parse(source).unwrap();
    let first = flow::ui::syntax::explain_json(&screen, &registry, "greeter.program").unwrap();
    let second = flow::ui::syntax::explain_json(&screen, &registry, "greeter.program").unwrap();
    assert_eq!(first, second, "screen explain_json must be deterministic");
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );

    assert_eq!(first["protocol"], PROTOCOL);
    assert_eq!(first["kind"], "screen");
    assert_eq!(first["title"], "Greeter");
    assert_eq!(first["first_width"], 40);
    assert_eq!(first["placements"], serde_json::json!(["form", "log"]));
    assert_eq!(first["widgets"].as_array().unwrap().len(), 3);
    assert_eq!(first["links"].as_array().unwrap().len(), 1);
    assert_eq!(first["bindings"]["inputs"].as_array().unwrap().len(), 1);
    assert_eq!(first["bindings"]["outputs"].as_array().unwrap().len(), 1);
    assert_eq!(first["bindings"]["widgets"].as_array().unwrap().len(), 1);
    assert_eq!(
        first["applets"],
        serde_json::json!(["fixture.filter", "fixture.reader"])
    );
    assert_eq!(
        first["effects"],
        serde_json::json!(["file.read", "process.spawn"])
    );
    assert_eq!(first["summary"]["components"], 2);
    assert_eq!(first["summary"]["widgets"], 3);
    assert_eq!(first["summary"]["handlers"], 2);
    assert_eq!(first["summary"]["links"], 1);
    assert_eq!(first["summary"]["invocations"], 2);

    let stream =
        flow::stream::parse("stream from fixture.reader with text \"hi\"\nshow each line\n")
            .unwrap();
    let stream_plan = flow::stream::explain_json(&stream, &registry, "greeter.program").unwrap();
    let stream_keys = core_row_keys(&stream_plan["steps"][0]);
    let screen_steps = first["steps"].as_array().unwrap();
    assert_eq!(screen_steps.len(), 2);
    for row in screen_steps {
        assert_eq!(core_row_keys(row), stream_keys);
        assert!(row["component"].is_string());
        assert!(row["event"].is_string());
    }
}

#[test]
fn grammar_doc_documents_all_four_file_kinds_and_has_valid_local_links() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let grammar_path = manifest_dir.join("docs/grammar.md");
    let grammar = fs::read_to_string(&grammar_path).unwrap();

    for expected in [
        "### Stream files",
        "### Screen files",
        "### Graph files",
        "flow::stream::parse_detailed",
        "flow::ui::syntax::parse_detailed",
        "flow::graph::syntax::parse_detailed",
        "flow::stream::parameter_diagnostics",
        "flow::ui::syntax::parameter_diagnostics",
        "flow::graph::syntax::parameter_diagnostics",
        "flow::stream::explain_json",
        "flow::ui::syntax::explain_json",
        "applet.unknown",
        "applet.parameter.unknown",
        "applet.parameter.type",
        "applet.parameter.required",
        "applet.parameter.constraint",
        "parse.syntax",
        "parse.indentation",
        "parse.lexical",
        "check.range",
        "check.duplicate_name",
    ] {
        assert!(
            grammar.contains(expected),
            "docs/grammar.md is missing {expected:?}"
        );
    }

    // Verify every local markdown link in docs/grammar.md points at an existing file.
    let docs_dir = grammar_path.parent().unwrap();
    let mut rest = grammar.as_str();
    let mut checked = 0usize;
    while let Some(open) = rest.find("](") {
        let after = &rest[open + 2..];
        let Some(close) = after.find(')') else {
            break;
        };
        let target = &after[..close];
        rest = &after[close + 1..];
        if target.starts_with("http://")
            || target.starts_with("https://")
            || target.starts_with('#')
        {
            continue;
        }
        let path_part = target.split('#').next().unwrap_or(target);
        if path_part.is_empty() {
            continue;
        }
        let resolved = docs_dir.join(path_part);
        assert!(
            resolved.exists(),
            "broken local doc link {target:?} in docs/grammar.md (resolved: {})",
            resolved.display()
        );
        checked += 1;
    }
    assert!(
        checked > 0,
        "expected at least one local doc link in docs/grammar.md"
    );
}
