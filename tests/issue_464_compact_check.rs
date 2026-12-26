//! `render_check_compact` must lose no information: expanding its output back (re-adding
//! the omitted path bytes and edit spans) gives the same value as the full check result.

use flow::diagnostics::{analyze_source_at, render_check_compact};
use flow::manifest::Registry;
use serde_json::{json, Value};
use std::path::Path;

fn fixture_registry() -> Registry {
    Registry::from_sources(&[json!({
        "name": "fixture.reader",
        "binary": "fixture-reader",
        "accepts_stdin": false,
        "cacheable": false,
        "parameters": {
            "arguments": { "type": "string", "required": true }
        },
        "arguments": [{ "parameter": "arguments" }]
    })
    .to_string()])
    .unwrap()
}

/// The full check result, built the way `check --json` builds it. The program file must
/// exist at `path`, because analysis resolves the file it is checked from.
fn full_check_result(path: &Path, source: &str, registry: &Registry) -> Value {
    std::fs::write(path, source).unwrap();
    let diagnostics: Vec<Value> = analyze_source_at(source, Some(path), registry)
        .iter()
        .map(|diagnostic| serde_json::to_value(diagnostic).unwrap())
        .collect();
    let ok = diagnostics
        .iter()
        .all(|diagnostic| diagnostic["severity"] != "error");
    json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": ok,
        "path": path.to_string_lossy(),
        "path_bytes": path.as_os_str().as_encoded_bytes(),
        "diagnostics": diagnostics,
    })
}

/// Each diagnostic as `code/fix-count`, so a failing assertion shows what analysis returned.
fn codes_and_fix_counts(full: &Value) -> Vec<String> {
    full["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| {
            let fixes = diagnostic["fixes"].as_array().map_or(0, Vec::len);
            format!("{}/{fixes}", diagnostic["code"].as_str().unwrap_or("?"))
        })
        .collect()
}

/// Re-adds what the compact form omits: the byte array of a UTF-8 path, and the span of an
/// edit that equals its diagnostic's span.
fn expand(compact: &Value) -> Value {
    let mut full = compact.clone();
    restore_path_bytes(&mut full);
    let Some(diagnostics) = full.get_mut("diagnostics").and_then(Value::as_array_mut) else {
        return full;
    };
    for diagnostic in diagnostics {
        if let Some(span) = diagnostic.get_mut("span") {
            restore_path_bytes(span);
        }
        let diagnostic_span = diagnostic.get("span").cloned();
        let Some(fixes) = diagnostic.get_mut("fixes").and_then(Value::as_array_mut) else {
            continue;
        };
        for fix in fixes {
            let Some(edits) = fix.get_mut("edits").and_then(Value::as_array_mut) else {
                continue;
            };
            for edit in edits {
                match edit.get_mut("span") {
                    Some(span) => restore_path_bytes(span),
                    None => edit["span"] = diagnostic_span.clone().unwrap_or(Value::Null),
                }
            }
        }
    }
    full
}

fn restore_path_bytes(object: &mut Value) {
    if object.get("path_bytes").is_some() {
        return;
    }
    if let Some(path) = object
        .get("path")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        object["path_bytes"] = json!(path.as_bytes());
    }
}

/// Checks the round trip for one check result and reports both sizes on failure only.
fn assert_round_trip(label: &str, full: &Value) -> Value {
    let compact = render_check_compact(full);
    let full_text = serde_json::to_string_pretty(full).unwrap();
    assert!(
        !compact.contains('\n'),
        "{label}: compact form is not one line (compact {} bytes, full {} bytes)",
        compact.len(),
        full_text.len()
    );
    let parsed: Value = serde_json::from_str(&compact).unwrap();
    assert_eq!(
        expand(&parsed),
        *full,
        "{label}: expanded compact form differs (compact {} bytes, full {} bytes)",
        compact.len(),
        full_text.len()
    );
    parsed
}

#[test]
fn a_clean_program_keeps_its_required_keys_and_drops_the_utf8_path_bytes() {
    let registry = fixture_registry();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("clean.program");
    let full = full_check_result(
        &path,
        "run fixture.reader with arguments \"x\"\n",
        &registry,
    );
    let parsed = assert_round_trip("clean", &full);
    assert_eq!(parsed["ok"], json!(true), "FULL {full}");
    assert_eq!(parsed["diagnostics"], json!([]), "FULL {full}");
    assert_eq!(parsed["protocol"], json!("execute.check/1"));
    assert!(parsed.get("path_bytes").is_none(), "{parsed}");
}

#[test]
fn one_error_with_a_fix_expands_back_to_the_full_form() {
    let registry = fixture_registry();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("one-error.program");
    let full = full_check_result(&path, "run fixture.reader with argumens \"x\"\n", &registry);
    assert_eq!(
        codes_and_fix_counts(&full),
        ["applet.parameter.required/0", "applet.parameter.unknown/1"]
    );
    let parsed = assert_round_trip("one error", &full);
    assert_eq!(parsed["ok"], json!(false));
    let fixed = parsed["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["code"] == "applet.parameter.unknown")
        .unwrap();
    // The edit covers the diagnostic's own span, so the compact edit writes no span.
    assert_eq!(fixed["fixes"][0]["edits"][0].get("span"), None);
}

#[test]
fn several_diagnostics_expand_back_to_the_full_form() {
    let registry = fixture_registry();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("several.program");
    let source = "run fixture.reader with argumens \"x\"\n\
                  run fixture.reader with argumens \"y\"\n";
    let full = full_check_result(&path, source, &registry);
    assert_eq!(
        codes_and_fix_counts(&full),
        [
            "applet.parameter.required/0",
            "applet.parameter.unknown/1",
            "applet.parameter.required/0",
            "applet.parameter.unknown/1"
        ]
    );
    assert_round_trip("several", &full);
}

#[cfg(unix)]
#[test]
fn a_path_that_is_not_utf8_keeps_its_byte_array_and_round_trips() {
    use std::os::unix::ffi::OsStrExt;

    let registry = fixture_registry();
    let directory = tempfile::tempdir().unwrap();
    let path = directory
        .path()
        .join(std::ffi::OsStr::from_bytes(b"bad-\xff.program"));
    let full = full_check_result(&path, "run fixture.reader with argumens \"x\"\n", &registry);
    let parsed = assert_round_trip("non-utf8 path", &full);
    assert_eq!(parsed["path_bytes"], full["path_bytes"]);
}

#[test]
fn omission_keeps_required_keys_and_drops_empty_optional_ones() {
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": false,
        "path": "a.program",
        "path_bytes": [97, 46, 112, 114, 111, 103, 114, 97, 109],
        "diagnostics": [{
            "severity": "error",
            "code": "x.y",
            "message": "m",
            "span": {
                "start_byte": 0, "end_byte": 1, "line": 1, "column": 1,
                "end_line": 1, "end_column": 2, "precision": "token"
            },
            "causes": [],
            "related": []
        }]
    });
    let compact: Value = serde_json::from_str(&render_check_compact(&full)).unwrap();
    assert_eq!(compact["ok"], json!(false));
    assert_eq!(compact["diagnostics"].as_array().unwrap().len(), 1);
    assert!(compact.get("path_bytes").is_none(), "{compact}");
    let diagnostic = &compact["diagnostics"][0];
    assert!(diagnostic.get("causes").is_none(), "{diagnostic}");
    assert!(diagnostic.get("related").is_none(), "{diagnostic}");
    assert_eq!(diagnostic["code"], json!("x.y"));
    assert_eq!(diagnostic["span"]["precision"], json!("token"));
}

/// A message that starts with the span's own `line N: ` is written to JSON without it,
/// while the in-memory message (which human output prints) keeps it.
#[test]
fn json_message_drops_the_span_line_prefix_and_the_human_message_keeps_it() {
    let registry = fixture_registry();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("prefix.program");
    let source = "run \"true\"\nbreak\n";
    std::fs::write(&path, source).unwrap();
    let diagnostics = analyze_source_at(source, Some(&path), &registry);
    let prefixed: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| {
            diagnostic
                .message
                .starts_with(&format!("line {}: ", diagnostic.span.line))
        })
        .collect();
    assert!(
        !prefixed.is_empty(),
        "no prefixed message in {diagnostics:?}"
    );
    for diagnostic in prefixed {
        let json = serde_json::to_value(diagnostic).unwrap();
        let message = json["message"].as_str().unwrap();
        assert!(!message.starts_with("line "), "{message}");
        assert!(!message.is_empty(), "{diagnostic:?}");
        assert!(diagnostic.message.ends_with(message), "{diagnostic:?}");
        assert_eq!(json["span"]["line"], json!(diagnostic.span.line));
    }
}

fn contains_null_type(schema: &Value) -> bool {
    match schema {
        Value::Object(map) => {
            if let Some(ty) = map.get("type") {
                match ty {
                    Value::String(name) if name == "null" => return true,
                    Value::Array(items)
                        if items.iter().any(|item| item.as_str() == Some("null")) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            map.values().any(contains_null_type)
        }
        Value::Array(items) => items.iter().any(contains_null_type),
        _ => false,
    }
}

#[test]
fn compact_form_omits_null_false_empty_values_and_keeps_required_defaults() {
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": false,
        "path": "a.program",
        "path_bytes": "a.program".as_bytes(),
        "extra_null": null,
        "extra_false": false,
        "extra_empty_array": [],
        "extra_empty_object": {},
        "diagnostics": [{
            "severity": "error",
            "code": "x.y",
            "message": "m",
            "span": {
                "start_byte": 0, "end_byte": 1, "line": 1, "column": 1,
                "end_line": 1, "end_column": 2, "precision": "token",
                "path": null,
                "path_bytes": null
            },
            "fixes": [{
                "message": "replace",
                "extra_false": false,
                "edits": [{
                    "span": {
                        "start_byte": 0, "end_byte": 1, "line": 1, "column": 1,
                        "end_line": 1, "end_column": 2, "precision": "token"
                    },
                    "replacement": "",
                    "note": null
                }]
            }],
            "causes": ["root cause"],
            "related": []
        }]
    });
    let compact: Value = serde_json::from_str(&render_check_compact(&full)).unwrap();
    assert_eq!(compact["ok"], json!(false));
    assert!(compact.get("path_bytes").is_none(), "{compact}");
    for key in [
        "extra_null",
        "extra_false",
        "extra_empty_array",
        "extra_empty_object",
    ] {
        assert!(compact.get(key).is_none(), "kept {key}: {compact}");
    }
    let diagnostic = &compact["diagnostics"][0];
    assert_eq!(diagnostic["span"]["start_byte"], json!(0));
    assert!(diagnostic["span"].get("path").is_none(), "{diagnostic}");
    assert!(
        diagnostic["span"].get("path_bytes").is_none(),
        "{diagnostic}"
    );
    assert!(diagnostic.get("related").is_none(), "{diagnostic}");
    assert_eq!(diagnostic["causes"], json!(["root cause"]));
    let fix = &diagnostic["fixes"][0];
    assert!(fix.get("extra_false").is_none(), "{fix}");
    assert_eq!(fix["edits"][0]["replacement"], json!(""));
    assert!(fix["edits"][0].get("note").is_none(), "{fix}");
}

#[test]
fn differing_edit_span_is_kept_and_its_utf8_path_bytes_are_dropped() {
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": false,
        "path": "main.program",
        "path_bytes": "main.program".as_bytes(),
        "diagnostics": [{
            "severity": "error",
            "code": "check.undefined_name",
            "message": "undefined name",
            "span": {
                "start_byte": 10, "end_byte": 13, "line": 2, "column": 5,
                "end_line": 2, "end_column": 8, "precision": "token",
                "path": "main.program",
                "path_bytes": "main.program".as_bytes()
            },
            "fixes": [{
                "message": "insert declaration",
                "edits": [{
                    "span": {
                        "start_byte": 0, "end_byte": 0, "line": 1, "column": 1,
                        "end_line": 1, "end_column": 1, "precision": "token",
                        "path": "other.program",
                        "path_bytes": "other.program".as_bytes()
                    },
                    "replacement": "accept nme as text\n"
                }]
            }]
        }]
    });
    let compact = assert_round_trip("differing edit span", &full);
    assert!(compact["diagnostics"][0]["span"]
        .get("path_bytes")
        .is_none());
    let edit_span = compact["diagnostics"][0]["fixes"][0]["edits"][0]
        .get("span")
        .expect("differing edit span must be preserved");
    assert_eq!(edit_span["start_byte"], json!(0));
    assert_eq!(edit_span["path"], json!("other.program"));
    assert!(edit_span.get("path_bytes").is_none(), "{edit_span}");
}

#[test]
fn span_path_bytes_are_dropped_for_utf8_and_kept_for_non_utf8() {
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": false,
        "path": "caller.program",
        "path_bytes": "caller.program".as_bytes(),
        "diagnostics": [
            {
                "severity": "error",
                "code": "check.undefined_name",
                "message": "utf8 callee",
                "span": {
                    "start_byte": 0, "end_byte": 3, "line": 1, "column": 1,
                    "end_line": 1, "end_column": 4, "precision": "token",
                    "path": "callee.program",
                    "path_bytes": "callee.program".as_bytes()
                }
            },
            {
                "severity": "error",
                "code": "check.undefined_name",
                "message": "non-utf8 callee",
                "span": {
                    "start_byte": 0, "end_byte": 3, "line": 1, "column": 1,
                    "end_line": 1, "end_column": 4, "precision": "token",
                    "path": "bad-\u{fffd}.program",
                    "path_bytes": [98, 97, 100, 45, 255, 46, 112, 114, 111, 103, 114, 97, 109]
                }
            }
        ]
    });
    let compact = assert_round_trip("cross-file span path_bytes", &full);
    assert!(compact.get("path_bytes").is_none(), "{compact}");
    let utf8_span = &compact["diagnostics"][0]["span"];
    assert_eq!(utf8_span["path"], json!("callee.program"));
    assert!(utf8_span.get("path_bytes").is_none(), "{utf8_span}");
    let raw_span = &compact["diagnostics"][1]["span"];
    assert_eq!(
        raw_span["path_bytes"],
        json!([98, 97, 100, 45, 255, 46, 112, 114, 111, 103, 114, 97, 109])
    );
}

#[test]
fn stdin_default_path_drops_utf8_path_bytes_and_is_smaller_than_pretty_json() {
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": true,
        "path": "<stdin>",
        "path_bytes": "<stdin>".as_bytes(),
        "diagnostics": []
    });
    let compact_text = render_check_compact(&full);
    let pretty_text = serde_json::to_string_pretty(&full).unwrap();
    assert!(
        compact_text.len() < pretty_text.len(),
        "compact {} bytes should be smaller than pretty {} bytes",
        compact_text.len(),
        pretty_text.len()
    );
    let compact = assert_round_trip("stdin default", &full);
    assert_eq!(compact["path"], json!("<stdin>"));
    assert!(compact.get("path_bytes").is_none(), "{compact}");
}

#[test]
fn diagnostic_without_span_keeps_edit_span_and_non_empty_causes() {
    let full = json!({
        "protocol": "execute.check/1",
        "validation": "static",
        "ok": false,
        "path": "a.program",
        "path_bytes": "a.program".as_bytes(),
        "diagnostics": [{
            "severity": "error",
            "code": "check_failed",
            "message": "failed to load",
            "causes": ["missing file"],
            "fixes": [{
                "message": "insert stub",
                "edits": [{
                    "span": {
                        "start_byte": 0, "end_byte": 0, "line": 1, "column": 1,
                        "end_line": 1, "end_column": 1, "precision": "line"
                    },
                    "replacement": "run \"true\"\n"
                }]
            }]
        }]
    });
    let compact = assert_round_trip("diagnostic without span", &full);
    let diagnostic = &compact["diagnostics"][0];
    assert!(diagnostic.get("span").is_none(), "{diagnostic}");
    assert_eq!(diagnostic["causes"], json!(["missing file"]));
    assert_eq!(
        diagnostic["fixes"][0]["edits"][0]["span"]["precision"],
        json!("line")
    );
}

#[test]
fn json_message_keeps_other_line_prefixes_and_empty_remainder_prefixes() {
    use flow::diagnostics::{Diagnostic, DiagnosticSeverity, SourceSpan, SpanPrecision};

    let make = |line: usize, message: &str| Diagnostic {
        severity: DiagnosticSeverity::Error,
        code: "check.scope".to_owned(),
        message: message.to_owned(),
        span: SourceSpan {
            start_byte: 0,
            end_byte: 1,
            line,
            column: 1,
            end_line: line,
            end_column: 2,
            precision: SpanPrecision::Line,
            path: None,
            path_bytes: None,
        },
        fixes: Vec::new(),
        related: Vec::new(),
    };

    let other_line = serde_json::to_value(make(2, "line 5: declared elsewhere")).unwrap();
    assert_eq!(other_line["message"], json!("line 5: declared elsewhere"));

    let empty_after_prefix = serde_json::to_value(make(2, "line 2: ")).unwrap();
    assert_eq!(empty_after_prefix["message"], json!("line 2: "));

    let matching = serde_json::to_value(make(2, "line 2: break outside loop")).unwrap();
    assert_eq!(matching["message"], json!("break outside loop"));
}

#[test]
fn check_result_schema_matches_compact_stdin_and_multifile_contract() {
    let schema_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/check-result.schema.json");
    let schema: Value =
        serde_json::from_str(&std::fs::read_to_string(schema_path).unwrap()).unwrap();

    assert_eq!(
        schema["$schema"],
        json!("https://json-schema.org/draft/2020-12/schema")
    );
    assert!(
        !contains_null_type(&schema),
        "check-result.schema.json must not allow null bloat"
    );

    let variants = schema["oneOf"].as_array().expect("root oneOf");
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0]["$ref"], json!("#/$defs/check_result"));
    assert_eq!(variants[1]["type"], json!("array"));
    assert_eq!(variants[1]["minItems"], json!(2));
    assert_eq!(variants[1]["items"]["$ref"], json!("#/$defs/check_result"));

    let result_def = &schema["$defs"]["check_result"];
    let required: Vec<&str> = result_def["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(
        required,
        vec!["protocol", "validation", "ok", "path", "diagnostics"]
    );
    assert!(result_def["properties"].get("path_bytes").is_some());
    assert_eq!(
        result_def["allOf"][0]["else"]["properties"]["diagnostics"]["contains"]["properties"]
            ["severity"]["enum"],
        json!(["error", "warning"])
    );

    let diagnostic_props = &schema["$defs"]["diagnostic"]["properties"];
    for key in ["span", "fixes", "related", "causes"] {
        assert!(diagnostic_props.get(key).is_some(), "missing {key}");
    }
    assert_eq!(
        schema["$defs"]["diagnostic"]["allOf"][0]["then"]["properties"]["fixes"]["items"]
            ["properties"]["edits"]["items"]["required"],
        json!(["span"])
    );

    let span_props = &schema["$defs"]["span"]["properties"];
    assert!(span_props.get("path").is_some());
    assert!(span_props.get("path_bytes").is_some());
    assert_eq!(
        schema["$defs"]["fix"]["properties"]["edits"]["items"]["required"],
        json!(["replacement"])
    );
}
