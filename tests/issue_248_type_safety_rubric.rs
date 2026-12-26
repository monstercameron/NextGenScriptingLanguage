//! Verification suite for GitHub issue #248 (Type safety rubric: 8/10).
//!
//! Covers:
//! - Typed `accept` declarations (`text`, `integer`, `boolean`, `path`, `file`,
//!   `directory`, `json`, `list of text`, `list of integer`, `list of json`,
//!   `one of [...]`, `matching "schema.json"`) plus `InputDeclaration` support
//!   for `unsigned integer`, `usize`, and their list forms, and all validated
//!   text format helpers in `flow::inputs`.
//! - Typed `produce` declarations and `inputs::describe_with_output` metadata,
//!   plus typed `OutputSchema` / `ValueSchema` validation and assignability.
//! - Typed `take` (`text`, `integer`, `unsigned integer`, `usize`, `boolean`,
//!   `json`, and `list of text|integer|unsigned integer|usize|json`) rejecting
//!   invalid values and mismatched types before any side effect occurs.
//! - Static `check.pointer.unknown` and `check.type_mismatch` against declared
//!   JSON output contracts (Wave 12 #477).
//! - Flow-sensitive closed label-set `check.literal_not_in_set` and
//!   `lint.unreachable` diagnostics (Wave 11 #478), plus unconditional
//!   `exit`/`fail` unreachability.
//! - Typed applet contracts across every bundled manifest under `manifests/`.

use flow::ast::{InputDeclaration, InputType, OutputType as AstOutputType, Value};
use flow::bundled_manifests;
use flow::contracts::{AppletOutput, OutputSchema, ValueSchema};
use flow::diagnostics::{analyze_source, code_info, Diagnostic, DiagnosticSeverity};
use flow::inputs::{
    describe_with_output, parse_cli, parse_cli_pairs, resolve, validate, validate_basename,
    validate_date, validate_datetime, validate_email, validate_ipv4, validate_path_text,
    validate_text_format, validate_url, validate_uuid,
};
use flow::manifest::{ManifestCheck, Registry};
use flow::parser::parse;
use flow::runtime::{self, RunOptions};
use serde_json::{json, Value as JsonValue};
use std::collections::BTreeMap;
use std::path::Path;

fn input_decl(name: &str, kind: InputType) -> InputDeclaration {
    InputDeclaration {
        name: name.to_owned(),
        kind,
        default: None,
        source: None,
        public: false,
        line: 1,
        description: None,
        choices: None,
        schema_path: None,
    }
}

fn classify_output_fixture() -> JsonValue {
    json!({
        "name": "fixture.classify",
        "binary": "fixture-classify",
        "parameters": {
            "question": { "type": "string", "required": true }
        },
        "arguments": [{ "literal": "classify" }, { "parameter": "question" }],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {
                    "label": { "type": "text" },
                    "accepted": { "type": "boolean" },
                    "score": { "type": "integer" },
                    "tags": { "type": "list", "items": { "type": "text" } },
                    "meta": { "type": "record", "additionalProperties": { "type": "text" } },
                    "raw": { "type": "json" },
                    "ab": { "type": "text" },
                    "ac": { "type": "text" }
                },
                "required": ["label", "accepted"]
            },
            "capabilities": ["network.loopback"],
            "effects": ["network.loopback"]
        }
    })
}

fn router_enum_from_param_fixture() -> JsonValue {
    json!({
        "name": "fixture.router",
        "binary": "fixture-router",
        "parameters": {
            "labels": { "type": "list", "items": "string", "required": true }
        },
        "arguments": [{ "literal": "route" }, { "spread": "labels" }],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {
                    "label": { "type": "text" },
                    "status": { "type": "text", "enum": ["ok", "retry", "fail"] }
                },
                "required": ["label", "status"],
                "enum_from_parameter": { "label": "labels" }
            },
            "capabilities": ["network.loopback"],
            "effects": ["network.loopback"]
        }
    })
}

fn jev_judge_fixture() -> JsonValue {
    json!({
        "name": "jev.judge",
        "binary": "fixture-judge",
        "parameters": {},
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": { "kind": "oneshot" },
            "output": {
                "type": "record",
                "encoding": "json",
                "fields": {
                    "decision": { "type": "boolean" },
                    "accepted": { "type": "boolean" }
                },
                "required": ["decision", "accepted"]
            },
            "capabilities": ["network.loopback"],
            "effects": ["network.loopback"]
        }
    })
}

fn diagnostics_with_codes(diagnostics: &[Diagnostic], codes: &[&str]) -> Vec<Diagnostic> {
    diagnostics
        .iter()
        .filter(|diagnostic| codes.contains(&diagnostic.code.as_str()))
        .cloned()
        .collect()
}

fn run_pure_source(source: &str, working_directory: &Path) -> anyhow::Result<runtime::RunResult> {
    let program = parse(source)?;
    let registry = Registry::default();
    let options = RunOptions::new(working_directory.to_path_buf());
    runtime::run(&program, &registry, &options)
}

#[test]
fn published_type_safety_diagnostic_codes_exist() {
    for (code, expected_severity) in [
        ("check.pointer.unknown", DiagnosticSeverity::Error),
        ("check.type_mismatch", DiagnosticSeverity::Error),
        ("check.literal_not_in_set", DiagnosticSeverity::Error),
        ("check.value.constraint", DiagnosticSeverity::Error),
        ("lint.unreachable", DiagnosticSeverity::Warning),
    ] {
        let info = code_info(code).unwrap_or_else(|| panic!("missing diagnostic code {code}"));
        assert_eq!(info.code, code);
        assert_eq!(info.severity, expected_severity, "{code}");
        assert!(!info.meaning.is_empty(), "{code}");
        assert!(!info.typical_fix.is_empty(), "{code}");
    }
}

#[test]
fn typed_accept_declarations_parse_validate_and_resolve() {
    let dir = tempfile::tempdir().expect("tempdir");
    let regular_file = dir.path().join("input.txt");
    let sub_dir = dir.path().join("folder");
    std::fs::write(&regular_file, "hello").expect("write input file");
    std::fs::create_dir(&sub_dir).expect("create subdir");

    let source = concat!(
        "accept title as text\n",
        "accept count as integer\n",
        "accept dry_run as boolean\n",
        "accept dest as path\n",
        "accept source_file as file\n",
        "accept target_dir as directory\n",
        "accept payload as json matching \"schema.json\"\n",
        "accept tags as list of text\n",
        "accept scores as list of integer\n",
        "accept items as list of json\n",
        "accept mode as text one of [\"dev\", \"staging\", \"prod\"] with default \"dev\"\n",
        "use value title\n",
    );
    let program = parse(source).expect("typed accept declarations should parse");
    assert_eq!(program.inputs.len(), 11);

    let kinds: BTreeMap<&str, InputType> = program
        .inputs
        .iter()
        .map(|decl| (decl.name.as_str(), decl.kind))
        .collect();
    assert_eq!(kinds["title"], InputType::Text);
    assert_eq!(kinds["count"], InputType::Integer);
    assert_eq!(kinds["dry_run"], InputType::Boolean);
    assert_eq!(kinds["dest"], InputType::Path);
    assert_eq!(kinds["source_file"], InputType::File);
    assert_eq!(kinds["target_dir"], InputType::Directory);
    assert_eq!(kinds["payload"], InputType::Json);
    assert_eq!(kinds["tags"], InputType::TextList);
    assert_eq!(kinds["scores"], InputType::IntegerList);
    assert_eq!(kinds["items"], InputType::JsonList);
    assert_eq!(kinds["mode"], InputType::Text);

    let payload_decl = program
        .inputs
        .iter()
        .find(|decl| decl.name == "payload")
        .unwrap();
    assert_eq!(payload_decl.schema_path.as_deref(), Some("schema.json"));

    let mode_decl = program
        .inputs
        .iter()
        .find(|decl| decl.name == "mode")
        .unwrap();
    assert_eq!(
        mode_decl.choices.as_deref(),
        Some(&["dev".to_owned(), "staging".to_owned(), "prod".to_owned()][..])
    );

    let cli_values = BTreeMap::from([
        ("title".into(), "release".into()),
        ("count".into(), "-3".into()),
        ("dry_run".into(), "true".into()),
        ("dest".into(), "out/report.txt".into()),
        (
            "source_file".into(),
            regular_file.to_string_lossy().into_owned(),
        ),
        ("target_dir".into(), sub_dir.to_string_lossy().into_owned()),
        ("payload".into(), r#"{"ok":true,"n":2}"#.into()),
        ("tags".into(), r#"["alpha","beta"]"#.into()),
        ("scores".into(), r#"[-1,0,42]"#.into()),
        ("items".into(), r#"[1,"two",true,null]"#.into()),
    ]);
    let parsed_cli = parse_cli(&program.inputs, &cli_values).expect("valid CLI values parse");
    let resolved = resolve(&program.inputs, &parsed_cli, false).expect("valid inputs resolve");
    assert_eq!(resolved["mode"], Value::String("dev".into()));
    assert_eq!(resolved["count"], Value::Integer(-3));
    assert_eq!(resolved["dry_run"], Value::Bool(true));

    // Repeated CLI pairs work for list inputs.
    let pairs = vec![
        ("tags".into(), "one".into()),
        ("tags".into(), "two".into()),
        ("scores".into(), "7".into()),
        ("scores".into(), "8".into()),
    ];
    let parsed_pairs = parse_cli_pairs(&program.inputs, &pairs).expect("repeated list pairs");
    assert_eq!(
        parsed_pairs["tags"],
        Value::List(vec![
            Value::String("one".into()),
            Value::String("two".into())
        ])
    );
    assert_eq!(
        parsed_pairs["scores"],
        Value::List(vec![Value::Integer(7), Value::Integer(8)])
    );

    // Invalid values are rejected at resolve time.
    let mut wrong_file = parsed_cli.clone();
    wrong_file.insert(
        "source_file".into(),
        Value::String(sub_dir.to_string_lossy().into_owned()),
    );
    assert!(resolve(&program.inputs, &wrong_file, false)
        .unwrap_err()
        .to_string()
        .contains("found a directory"));

    let mut wrong_dir = parsed_cli.clone();
    wrong_dir.insert(
        "target_dir".into(),
        Value::String(regular_file.to_string_lossy().into_owned()),
    );
    assert!(resolve(&program.inputs, &wrong_dir, false)
        .unwrap_err()
        .to_string()
        .contains("found a regular file"));

    let mut missing_file = parsed_cli.clone();
    missing_file.insert(
        "source_file".into(),
        Value::String(dir.path().join("nope.txt").to_string_lossy().into_owned()),
    );
    assert!(resolve(&program.inputs, &missing_file, false)
        .unwrap_err()
        .to_string()
        .contains("does not exist"));

    let mut bad_choice = parsed_cli.clone();
    bad_choice.insert("mode".into(), Value::String("canary".into()));
    assert!(resolve(&program.inputs, &bad_choice, false)
        .unwrap_err()
        .to_string()
        .contains("must be one of"));

    let mut nul_text = parsed_cli.clone();
    nul_text.insert("title".into(), Value::String("bad\0text".into()));
    assert!(resolve(&program.inputs, &nul_text, false)
        .unwrap_err()
        .to_string()
        .contains("NUL byte"));

    let mut bad_list_item = parsed_cli.clone();
    bad_list_item.insert(
        "scores".into(),
        Value::List(vec![Value::Integer(1), Value::String("oops".into())]),
    );
    assert!(resolve(&program.inputs, &bad_list_item, false)
        .unwrap_err()
        .to_string()
        .contains("wrong type"));
}

#[test]
fn unsigned_integer_and_usize_input_types_validate_strictly() {
    let unsigned = input_decl("u", InputType::UnsignedInteger);
    let usize_decl = input_decl("sz", InputType::Usize);
    let unsigned_list = input_decl("us", InputType::UnsignedIntegerList);
    let usize_list = input_decl("szs", InputType::UsizeList);

    validate(&[
        unsigned.clone(),
        usize_decl.clone(),
        unsigned_list.clone(),
        usize_list.clone(),
    ])
    .expect("unsigned/usize input declarations validate");

    // Valid values.
    assert_eq!(
        unsigned.parse_cli(&u64::MAX.to_string()).unwrap(),
        Value::Number(u64::MAX.into())
    );
    assert_eq!(
        usize_decl.parse_cli("42").unwrap(),
        Value::Number(42u64.into())
    );
    unsigned.validate_value(&Value::Integer(0)).unwrap();
    usize_decl.validate_value(&Value::Integer(0)).unwrap();
    assert!(unsigned_list
        .parse_cli(&format!("[0, {}]", u64::MAX))
        .is_ok());
    assert!(usize_list.parse_cli("[0, 1, 42]").is_ok());

    // Invalid values.
    assert!(unsigned.parse_cli("-1").is_err());
    assert!(unsigned.validate_value(&Value::Integer(-1)).is_err());
    assert!(unsigned.parse_cli("1.5").is_err());
    assert!(unsigned.parse_cli("text").is_err());
    assert!(usize_decl.parse_cli("-1").is_err());
    assert!(usize_decl.validate_value(&Value::Integer(-5)).is_err());
    assert!(usize_decl.validate_value(&Value::Bool(true)).is_err());
    assert!(unsigned_list.parse_cli("[-1]").is_err());
    assert!(unsigned_list.parse_cli("[1.5]").is_err());
    assert!(usize_list.parse_cli("[\"42\"]").is_err());

    // `accept` grammar rejects unsupported/foreign aliases cleanly.
    assert!(parse("accept n as unsigned integer\n").is_err());
    let alias_diags = analyze_source(
        "accept name as string\naccept count as int\n",
        &Registry::default(),
    );
    assert_eq!(
        diagnostics_with_codes(&alias_diags, &["parse.foreign.type_alias"]).len(),
        2,
        "{alias_diags:#?}"
    );
    assert!(parse("accept mode as integer one of [\"1\"]\n").is_err());
    assert!(parse("accept name as text matching \"schema.json\"\n").is_err());
    assert!(parse("accept mode as text one of []\n").is_err());
    assert!(parse("accept mode as text one of [\"a\", \"a\"]\n").is_err());
    assert!(parse("accept mode as text one of [\"a\", \"b\"] with default \"c\"\n").is_err());
}

#[test]
fn validated_text_format_helpers_accept_valid_and_reject_invalid_values() {
    // Path text
    assert!(validate_path_text("a/b/c.txt").is_ok());
    assert!(validate_path_text("").is_err());
    assert!(validate_path_text("a\0b").is_err());

    // Basename
    assert!(validate_basename("report.txt").is_ok());
    assert!(validate_basename(".hidden").is_ok());
    for bad in ["", ".", "..", "a/b", "a\\b", "bad\nname", "bad\0name"] {
        assert!(
            validate_basename(bad).is_err(),
            "expected basename rejection for {bad:?}"
        );
    }
    assert!(validate_basename(&"x".repeat(256)).is_err());

    // URL
    for ok in [
        "https://example.com",
        "https://example.com:8443/path?a=1#frag",
        "http://127.0.0.1:8080/health",
        "http://[::1]:8080/ok",
        "https://user%20name@example.com/resource",
    ] {
        assert!(
            validate_url(ok).is_ok(),
            "expected URL acceptance for {ok:?}"
        );
    }
    for bad in [
        "",
        "ftp://example.com/file",
        "https://example.com/a b",
        "https://example.com/%ZZ",
        "https://example.com:0",
        "https://example.com:99999",
        "https://999.0.0.1/",
        "https://user\\bad@example.com/",
    ] {
        assert!(
            validate_url(bad).is_err(),
            "expected URL rejection for {bad:?}"
        );
    }

    // Email
    for ok in ["ada@example.com", "a.b+c@sub.example.org"] {
        assert!(
            validate_email(ok).is_ok(),
            "expected email acceptance for {ok:?}"
        );
    }
    for bad in [
        "",
        "no-at.example.com",
        "a@b@c.com",
        ".a@example.com",
        "a.@example.com",
        "a..b@example.com",
        "a@localhost",
        "a@example.1",
        "a@example.c",
        "a b@example.com",
    ] {
        assert!(
            validate_email(bad).is_err(),
            "expected email rejection for {bad:?}"
        );
    }

    // UUID
    for ok in [
        "550e8400-e29b-41d4-a716-446655440000",
        "550E8400-E29B-41D4-A716-446655440000",
    ] {
        assert!(
            validate_uuid(ok).is_ok(),
            "expected UUID acceptance for {ok:?}"
        );
    }
    for bad in [
        "",
        "550e8400e29b41d4a716446655440000",
        "550e8400-e29b-41d4-a716-44665544000g",
        "550e8400_e29b-41d4-a716-446655440000",
    ] {
        assert!(
            validate_uuid(bad).is_err(),
            "expected UUID rejection for {bad:?}"
        );
    }

    // IPv4
    for ok in ["0.0.0.0", "127.0.0.1", "255.255.255.255"] {
        assert!(
            validate_ipv4(ok).is_ok(),
            "expected IPv4 acceptance for {ok:?}"
        );
    }
    for bad in [
        "",
        "1.2.3",
        "1.2.3.4.5",
        "01.2.3.4",
        "256.0.0.1",
        "1.2.3.a",
        " 1.2.3.4",
    ] {
        assert!(
            validate_ipv4(bad).is_err(),
            "expected IPv4 rejection for {bad:?}"
        );
    }

    // ISO 8601 date
    for ok in ["2024-02-29", "2000-02-29", "2026-12-26"] {
        assert!(
            validate_date(ok).is_ok(),
            "expected date acceptance for {ok:?}"
        );
    }
    for bad in [
        "",
        "2023-02-29",
        "1900-02-29",
        "2026-00-01",
        "2026-13-01",
        "2026-04-31",
        "0000-01-01",
        "2026/12/26",
    ] {
        assert!(
            validate_date(bad).is_err(),
            "expected date rejection for {bad:?}"
        );
    }

    // RFC 3339 datetime
    for ok in [
        "2026-12-26T12:34:56Z",
        "2026-12-26t12:34:56.123456789+05:30",
        "2026-12-26T00:00:00-08:00",
    ] {
        assert!(
            validate_datetime(ok).is_ok(),
            "expected datetime acceptance for {ok:?}"
        );
    }
    for bad in [
        "",
        "2026-12-26 12:34:56Z",
        "2026-12-26T12:34:56",
        "2026-12-26T24:00:00Z",
        "2026-12-26T12:60:00Z",
        "2026-12-26T12:34:60Z",
        "2026-12-26T12:34:56.Z",
        "2026-12-26T12:34:56.1234567890Z",
        "2026-12-26T12:34:56+24:00",
    ] {
        assert!(
            validate_datetime(bad).is_err(),
            "expected datetime rejection for {bad:?}"
        );
    }

    // Named format dispatcher
    for (format, value) in [
        ("path", "dir/file.txt"),
        ("basename", "file.txt"),
        ("url", "https://example.com"),
        ("email", "ada@example.com"),
        ("uuid", "550e8400-e29b-41d4-a716-446655440000"),
        ("ipv4", "10.0.0.1"),
        ("date", "2026-12-26"),
        ("datetime", "2026-12-26T12:00:00Z"),
    ] {
        assert!(
            validate_text_format(format, value).is_ok(),
            "{format}: {value}"
        );
    }
    assert!(validate_text_format("semver", "1.0.0").is_err());
}

#[test]
fn typed_produce_declarations_and_output_schema_validation() {
    let text_prog = parse(
        "produce text one of [\"ok\", \"skip\"] described as \"Outcome\"\nuse value \"ok\"\n",
    )
    .unwrap();
    let text_out = text_prog.output.as_ref().expect("output declaration");
    assert_eq!(text_out.kind, AstOutputType::Text);
    assert_eq!(
        text_out.choices.as_deref(),
        Some(&["ok".to_owned(), "skip".to_owned()][..])
    );
    assert_eq!(text_out.description.as_deref(), Some("Outcome"));
    let described =
        describe_with_output(&text_prog.inputs, &BTreeMap::new(), Some(text_out)).unwrap();
    assert_eq!(described["output"]["type"], "text");
    assert_eq!(described["output"]["description"], "Outcome");

    let json_prog = parse(
        "produce json matching \"out.schema.json\" described as \"Result\"\nuse value \"{}\"\n",
    )
    .unwrap();
    let json_out = json_prog.output.as_ref().expect("json output declaration");
    assert_eq!(json_out.kind, AstOutputType::Json);
    assert_eq!(json_out.schema_path.as_deref(), Some("out.schema.json"));

    assert_eq!(
        parse("produce integer\nuse value \"1\"\n")
            .unwrap()
            .output
            .unwrap()
            .kind,
        AstOutputType::Integer
    );
    assert_eq!(
        parse("produce boolean\nuse value \"true\"\n")
            .unwrap()
            .output
            .unwrap()
            .kind,
        AstOutputType::Boolean
    );
    assert_eq!(
        parse("produce list of text\nuse value \"[]\"\n")
            .unwrap()
            .output
            .unwrap()
            .kind,
        AstOutputType::TextList
    );
    assert_eq!(
        parse("produce none\nuse value \"\"\n")
            .unwrap()
            .output
            .unwrap()
            .kind,
        AstOutputType::None
    );

    let without_output = describe_with_output(&[], &BTreeMap::new(), None).unwrap();
    assert!(without_output.get("output").is_none());

    // Unsupported `produce` forms fail closed.
    for bad in [
        "produce path\nuse value \"x\"\n",
        "produce file\nuse value \"x\"\n",
        "produce directory\nuse value \"x\"\n",
        "produce list of integer\nuse value \"[]\"\n",
        "produce list of json\nuse value \"[]\"\n",
        "produce integer one of [\"1\"]\nuse value \"1\"\n",
        "produce text matching \"out.schema.json\"\nuse value \"x\"\n",
    ] {
        assert!(
            parse(bad).is_err(),
            "expected produce rejection for {bad:?}"
        );
    }

    // Typed `OutputSchema::decode` enforces contract boundaries and rejects duplicate keys.
    let schema: OutputSchema = serde_json::from_value(json!({
        "type": "record",
        "encoding": "json",
        "fields": {
            "label": { "type": "text", "enum": ["ok", "fail"] },
            "count": { "type": "integer", "minimum": 0 }
        },
        "required": ["label", "count"]
    }))
    .unwrap();
    let decoded = schema.decode(br#"{"label":"ok","count":3}"#).unwrap();
    assert!(matches!(decoded, AppletOutput::Value(Value::Record(_))));
    assert!(schema.decode(br#"{"label":"unknown","count":3}"#).is_err());
    assert!(schema.decode(br#"{"label":"ok","count":-1}"#).is_err());
    assert!(schema
        .decode(br#"{"label":"ok","count":3,"extra":true}"#)
        .is_err());
    assert!(schema
        .decode(br#"{"label":"ok","label":"fail","count":3}"#)
        .is_err());

    let narrow: ValueSchema = serde_json::from_value(json!({
        "type": "text",
        "enum": ["ok"]
    }))
    .unwrap();
    let wide: ValueSchema = serde_json::from_value(json!({
        "type": "text",
        "enum": ["ok", "fail"]
    }))
    .unwrap();
    assert!(narrow.is_assignable_to(&wide));
    assert!(!wide.is_assignable_to(&narrow));
}

#[test]
fn typed_take_accepts_every_supported_type_and_rejects_mismatches_before_side_effects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let marker = dir.path().join("side-effect.txt");
    let marker_literal = serde_json::to_string(&marker.to_string_lossy().into_owned()).unwrap();

    let payload = json!({
        "s": "hello",
        "i": -7,
        "u": u64::MAX,
        "sz": 42,
        "b": true,
        "j": { "nested": 1 },
        "ts": ["a", "b"],
        "is": [-1, 2],
        "us": [0, u64::MAX],
        "szs": [0, 42],
        "js": [1, "x", true, null]
    })
    .to_string();
    let payload_literal = serde_json::to_string(&payload).unwrap();

    let happy_source = format!(
        concat!(
            "use value {payload}\n",
            "then parse json as doc\n",
            "take text at \"/s\" from doc as s\n",
            "take integer at \"/i\" from doc as i\n",
            "take unsigned integer at \"/u\" from doc as u\n",
            "take usize at \"/sz\" from doc as sz\n",
            "take boolean at \"/b\" from doc as b\n",
            "take json at \"/j\" from doc as j\n",
            "take list of text at \"/ts\" from doc as text_list\n",
            "take list of integer at \"/is\" from doc as int_list\n",
            "take list of unsigned integer at \"/us\" from doc as uint_list\n",
            "take list of usize at \"/szs\" from doc as usize_list\n",
            "take list of json at \"/js\" from doc as json_list\n",
            "use value \"ran\"\n",
            "then save to {marker}\n",
        ),
        payload = payload_literal,
        marker = marker_literal,
    );
    let result = run_pure_source(&happy_source, dir.path()).expect("happy typed take run");
    assert_eq!(
        std::fs::read_to_string(&marker).expect("marker written"),
        "ran"
    );
    for binding in [
        "s",
        "i",
        "u",
        "sz",
        "b",
        "j",
        "text_list",
        "int_list",
        "uint_list",
        "usize_list",
        "json_list",
    ] {
        assert!(
            result.binding_types.contains_key(binding),
            "missing binding {binding} in {:?}",
            result.binding_types
        );
    }

    // Each invalid/mismatched `take` must abort before `then save to`.
    let cases = [
        (
            "text gets integer",
            r#"{"v":1}"#,
            "take text at \"/v\" from doc as x",
        ),
        (
            "text gets NUL byte",
            r#"{"v":"a\u0000b"}"#,
            "take text at \"/v\" from doc as x",
        ),
        (
            "integer gets float",
            r#"{"v":1.5}"#,
            "take integer at \"/v\" from doc as x",
        ),
        (
            "integer gets overflow",
            r#"{"v":9223372036854775808}"#,
            "take integer at \"/v\" from doc as x",
        ),
        (
            "integer gets string",
            r#"{"v":"7"}"#,
            "take integer at \"/v\" from doc as x",
        ),
        (
            "unsigned integer gets negative",
            r#"{"v":-1}"#,
            "take unsigned integer at \"/v\" from doc as x",
        ),
        (
            "unsigned integer gets float",
            r#"{"v":1.5}"#,
            "take unsigned integer at \"/v\" from doc as x",
        ),
        (
            "usize gets negative",
            r#"{"v":-1}"#,
            "take usize at \"/v\" from doc as x",
        ),
        (
            "usize gets boolean",
            r#"{"v":true}"#,
            "take usize at \"/v\" from doc as x",
        ),
        (
            "boolean gets string",
            r#"{"v":"true"}"#,
            "take boolean at \"/v\" from doc as x",
        ),
        (
            "list of text gets int item",
            r#"{"v":["ok",1]}"#,
            "take list of text at \"/v\" from doc as x",
        ),
        (
            "list of integer gets float item",
            r#"{"v":[1,2.5]}"#,
            "take list of integer at \"/v\" from doc as x",
        ),
        (
            "list of unsigned integer gets negative item",
            r#"{"v":[0,-1]}"#,
            "take list of unsigned integer at \"/v\" from doc as x",
        ),
        (
            "list of usize gets string item",
            r#"{"v":[0,"1"]}"#,
            "take list of usize at \"/v\" from doc as x",
        ),
        (
            "list of json gets object",
            r#"{"v":{"a":1}}"#,
            "take list of json at \"/v\" from doc as x",
        ),
        (
            "missing pointer",
            r#"{"v":1}"#,
            "take integer at \"/missing\" from doc as x",
        ),
    ];

    for (label, json_body, take_stmt) in cases {
        let case_marker = dir
            .path()
            .join(format!("blocked-{}.txt", label.replace(' ', "_")));
        let case_marker_lit =
            serde_json::to_string(&case_marker.to_string_lossy().into_owned()).unwrap();
        let body_lit = serde_json::to_string(json_body).unwrap();
        let source = format!(
            "use value {body_lit}\nthen parse json as doc\n{take_stmt}\nuse value \"side-effect\"\nthen save to {case_marker_lit}\n"
        );
        let err = run_pure_source(&source, dir.path())
            .err()
            .unwrap_or_else(|| panic!("{label}: expected runtime rejection"));
        assert!(
            !case_marker.exists(),
            "{label}: side effect ran despite failed take ({err:#})"
        );
    }
}

#[test]
fn wave_12_take_schema_checks_report_unknown_pointers_and_type_mismatches() {
    let registry = Registry::from_sources(&[classify_output_fixture().to_string()]).unwrap();

    // Unambiguous typo -> check.pointer.unknown with single machine-applicable fix.
    let typo = concat!(
        "run fixture.classify with question \"team?\" as raw\n",
        "then parse json as verdict\n",
        "take text at \"/lable\" from verdict as label\n",
    );
    let typo_diags = diagnostics_with_codes(
        &analyze_source(typo, &registry),
        &["check.pointer.unknown", "check.type_mismatch"],
    );
    assert_eq!(typo_diags.len(), 1, "{typo_diags:#?}");
    assert_eq!(typo_diags[0].code, "check.pointer.unknown");
    assert_eq!(typo_diags[0].span.line, 3);
    assert_eq!(typo_diags[0].fixes.len(), 1, "{typo_diags:#?}");
    assert_eq!(typo_diags[0].fixes[0].edits[0].replacement, "\"/label\"");

    // No close field -> no speculative fix.
    let far = concat!(
        "run fixture.classify with question \"team?\" as verdict\n",
        "take text at \"/zzzzzz\" from verdict as missing\n",
    );
    let far_diags =
        diagnostics_with_codes(&analyze_source(far, &registry), &["check.pointer.unknown"]);
    assert_eq!(far_diags.len(), 1, "{far_diags:#?}");
    assert!(far_diags[0].fixes.is_empty(), "{far_diags:#?}");

    // Tie between equidistant fields ("ab" and "ac" for "/ad") -> no fix.
    let tie = concat!(
        "run fixture.classify with question \"team?\" as verdict\n",
        "take text at \"/ad\" from verdict as tied\n",
    );
    let tie_diags =
        diagnostics_with_codes(&analyze_source(tie, &registry), &["check.pointer.unknown"]);
    assert_eq!(tie_diags.len(), 1, "{tie_diags:#?}");
    assert!(tie_diags[0].fixes.is_empty(), "{tie_diags:#?}");

    // Scalar traversal and invalid list index -> check.pointer.unknown.
    for source in [
        "run fixture.classify with question \"q\" as v\ntake text at \"/label/sub\" from v as x\n",
        "run fixture.classify with question \"q\" as v\ntake text at \"/tags/01\" from v as x\n",
        "run fixture.classify with question \"q\" as v\ntake text at \"/tags/abc\" from v as x\n",
    ] {
        let diags = diagnostics_with_codes(
            &analyze_source(source, &registry),
            &["check.pointer.unknown"],
        );
        assert_eq!(diags.len(), 1, "{source}: {diags:#?}");
    }

    // Type mismatches across scalar and list fields -> check.type_mismatch.
    for source in [
        "run fixture.classify with question \"q\" as v\ntake integer at \"/label\" from v as x\n",
        "run fixture.classify with question \"q\" as v\ntake boolean at \"/score\" from v as x\n",
        "run fixture.classify with question \"q\" as v\ntake text at \"/accepted\" from v as x\n",
        "run fixture.classify with question \"q\" as v\ntake list of integer at \"/tags\" from v as x\n",
    ] {
        let diags = diagnostics_with_codes(
            &analyze_source(source, &registry),
            &["check.type_mismatch"],
        );
        assert_eq!(diags.len(), 1, "{source}: {diags:#?}");
    }

    // Propagation through BindValue alias and nested container take.
    let propagated = concat!(
        "run fixture.classify with question \"q\" as v\n",
        "use value v as alias\n",
        "take text at \"/lable\" from alias as bad_alias\n",
        "take json at \"/meta\" from alias as meta\n",
        "take integer at \"/meta/note\" from alias as bad_meta_direct\n",
        "take integer at \"/note\" from meta as bad_meta_nested\n",
    );
    let prop_diags = diagnostics_with_codes(
        &analyze_source(propagated, &registry),
        &["check.pointer.unknown", "check.type_mismatch"],
    );
    assert!(
        prop_diags
            .iter()
            .any(|d| d.code == "check.pointer.unknown" && d.span.line == 3),
        "{prop_diags:#?}"
    );
    assert!(
        prop_diags
            .iter()
            .any(|d| d.code == "check.type_mismatch" && d.span.line == 5),
        "{prop_diags:#?}"
    );
    assert!(
        prop_diags
            .iter()
            .any(|d| d.code == "check.type_mismatch" && d.span.line == 6),
        "{prop_diags:#?}"
    );

    // Valid takes, open-record properties, and unconstrained JSON subtrees pass cleanly.
    let valid = concat!(
        "run fixture.classify with question \"q\" as v\n",
        "take text at \"/label\" from v as label\n",
        "take boolean at \"/accepted\" from v as accepted\n",
        "take integer at \"/score\" from v as score\n",
        "take list of text at \"/tags\" from v as tags\n",
        "take text at \"/meta/anything\" from v as note\n",
        "take integer at \"/raw/anything\" from v as free\n",
    );
    let valid_diags = diagnostics_with_codes(
        &analyze_source(valid, &registry),
        &["check.pointer.unknown", "check.type_mismatch"],
    );
    assert!(valid_diags.is_empty(), "{valid_diags:#?}");
}

#[test]
fn wave_11_closed_label_sets_flag_impossible_comparisons_and_unreachable_branches() {
    let registry = Registry::from_sources(&[
        router_enum_from_param_fixture().to_string(),
        jev_judge_fixture().to_string(),
    ])
    .unwrap();

    // `accept ... one of [...]` typo fix and negated always-matches diagnostic.
    let accept_source = concat!(
        "accept env as text one of [\"dev\", \"staging\", \"prod\"]\n",
        "if env is \"prdo\"\n",
        "  run \"true\"\n",
        "if env is not \"qa\"\n",
        "  run \"true\"\n",
    );
    let accept_diags = diagnostics_with_codes(
        &analyze_source(accept_source, &registry),
        &["check.literal_not_in_set"],
    );
    assert_eq!(accept_diags.len(), 2, "{accept_diags:#?}");
    assert_eq!(accept_diags[0].span.line, 2);
    assert_eq!(accept_diags[0].fixes.len(), 1, "{accept_diags:#?}");
    assert_eq!(accept_diags[0].fixes[0].edits[0].replacement, "\"prod\"");
    assert_eq!(accept_diags[1].span.line, 4);
    assert!(accept_diags[1].message.contains("always matches"));

    // Duplicate branch and exhausted `otherwise` on closed `accept` set.
    let duplicate_branch = concat!(
        "accept env as text one of [\"dev\", \"prod\"]\n",
        "if env is \"dev\"\n",
        "  run \"true\"\n",
        "otherwise if env is \"dev\"\n",
        "  run \"true\"\n",
    );
    let dup_diags = diagnostics_with_codes(
        &analyze_source(duplicate_branch, &registry),
        &["lint.unreachable"],
    );
    assert_eq!(dup_diags.len(), 1, "{dup_diags:#?}");
    assert_eq!(dup_diags[0].span.line, 4);

    let exhausted = concat!(
        "accept env as text one of [\"dev\", \"prod\"]\n",
        "if env is \"dev\"\n",
        "  run \"true\"\n",
        "otherwise if env is \"prod\"\n",
        "  run \"true\"\n",
        "otherwise\n",
        "  run \"true\"\n",
    );
    let exhausted_diags =
        diagnostics_with_codes(&analyze_source(exhausted, &registry), &["lint.unreachable"]);
    assert_eq!(exhausted_diags.len(), 1, "{exhausted_diags:#?}");
    assert_eq!(exhausted_diags[0].span.line, 6);

    // Narrowing through negated condition.
    let narrowed = concat!(
        "accept env as text one of [\"dev\", \"prod\"]\n",
        "if env is not \"dev\"\n",
        "  if env is \"dev\"\n",
        "    run \"true\"\n",
    );
    let narrowed_diags =
        diagnostics_with_codes(&analyze_source(narrowed, &registry), &["lint.unreachable"]);
    assert_eq!(narrowed_diags.len(), 1, "{narrowed_diags:#?}");
    assert_eq!(narrowed_diags[0].span.line, 3);

    // Manifest `enum_from_parameter`, static `enum`, and `BindValue` alias propagation.
    let router_source = concat!(
        "run fixture.router with labels [\"billing\", \"support\"] as raw\n",
        "then parse json as verdict\n",
        "take text at \"/label\" from verdict as label\n",
        "take text at \"/status\" from verdict as status\n",
        "use value label as alias\n",
        "if alias is \"biling\"\n",
        "  run \"true\"\n",
        "if status is \"pending\"\n",
        "  run \"true\"\n",
    );
    let router_diags = diagnostics_with_codes(
        &analyze_source(router_source, &registry),
        &["check.literal_not_in_set"],
    );
    assert_eq!(router_diags.len(), 2, "{router_diags:#?}");
    assert_eq!(router_diags[0].span.line, 6);
    assert_eq!(router_diags[0].fixes[0].edits[0].replacement, "\"billing\"");
    assert_eq!(router_diags[1].span.line, 8);
    assert!(router_diags[1].message.contains("never matches"));

    // Closed boolean set exhaustion from `jev.judge`.
    let judge_source = concat!(
        "run jev.judge as raw\n",
        "then parse json as verdict\n",
        "take boolean at \"/accepted\" from verdict as accepted\n",
        "take boolean at \"/decision\" from verdict as decision\n",
        "if accepted is true\n",
        "  if decision is true\n",
        "    run \"true\"\n",
        "  otherwise if decision is false\n",
        "    run \"true\"\n",
        "  otherwise\n",
        "    run \"true\"\n",
    );
    let judge_diags = diagnostics_with_codes(
        &analyze_source(judge_source, &registry),
        &["lint.unreachable"],
    );
    assert_eq!(judge_diags.len(), 1, "{judge_diags:#?}");
    assert_eq!(judge_diags[0].span.line, 10);

    // Unconditional `exit` and `fail` also produce `lint.unreachable`.
    for source in [
        "exit with status 0\nrun \"true\"\n",
        "fail with message \"boom\"\nrun \"true\"\n",
    ] {
        let diags =
            diagnostics_with_codes(&analyze_source(source, &registry), &["lint.unreachable"]);
        assert_eq!(diags.len(), 1, "{source}: {diags:#?}");
        assert_eq!(diags[0].span.line, 2);
    }

    // Valid comparisons over closed sets produce zero false positives.
    let valid_closed = concat!(
        "accept env as text one of [\"dev\", \"prod\"]\n",
        "if env is \"dev\"\n",
        "  run \"true\"\n",
        "otherwise if env is \"prod\"\n",
        "  run \"true\"\n",
    );
    let valid_diags = diagnostics_with_codes(
        &analyze_source(valid_closed, &registry),
        &["check.literal_not_in_set", "lint.unreachable"],
    );
    assert!(valid_diags.is_empty(), "{valid_diags:#?}");
}

#[test]
fn all_bundled_manifests_parse_and_validate_typed_contracts() {
    let manifests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let index = bundled_manifests::index().expect("bundled manifest index");
    assert!(
        !index.entries().is_empty(),
        "bundled manifest index is empty"
    );
    assert!(
        bundled_manifests::directory_matches(&manifests_dir, index).expect("directory_matches"),
        "manifests/ directory does not match bundled index"
    );

    let registry = Registry::load_default(&manifests_dir, ManifestCheck::Full)
        .expect("all bundled manifests load cleanly");
    let manifests = registry
        .manifests()
        .expect("all bundled manifests parse cleanly");
    assert_eq!(manifests.len(), index.entries().len());

    let mut contracted_count = 0usize;
    for manifest in &manifests {
        assert!(!manifest.name.is_empty(), "manifest has empty name");
        assert!(
            !manifest.binary.is_empty(),
            "manifest {} has empty binary",
            manifest.name
        );

        let projection = manifest.contract();
        let params_schema = projection
            .get("parameters_schema")
            .expect("parameters_schema projection");
        assert_eq!(params_schema["type"], "object", "{}", manifest.name);
        assert!(params_schema["properties"].is_object(), "{}", manifest.name);
        assert!(params_schema["required"].is_array(), "{}", manifest.name);
        assert_eq!(
            params_schema["additionalProperties"], false,
            "{}",
            manifest.name
        );

        let output_schema = &projection["io"]["output_schema"];
        assert!(
            output_schema.is_null() || output_schema.is_object(),
            "{}: invalid io.output_schema",
            manifest.name
        );

        if let Some(contract) = manifest.execution_contract() {
            contract.validate().unwrap_or_else(|error| {
                panic!("manifest {} contract invalid: {error:#}", manifest.name)
            });
            if let Some(output) = &contract.output {
                let json_schema = output.json_schema();
                assert!(
                    matches!(json_schema["encoding"].as_str(), Some("raw" | "json")),
                    "{}: invalid output encoding in {:?}",
                    manifest.name,
                    json_schema
                );
            }
            contracted_count += 1;
        }
    }
    assert!(
        contracted_count > 0,
        "expected bundled manifests to declare typed execution contracts"
    );

    // Spot-check representative typed manifests.
    let text_format = registry
        .resolve("text.format")
        .expect("text.format manifest");
    let text_format_contract = text_format.contract();
    assert!(
        text_format_contract["parameters_schema"]["properties"]["escape"]["enum"]
            .as_array()
            .is_some_and(|items| items.iter().any(|v| v == "shell")),
        "text.format escape enum missing"
    );
    assert_eq!(
        text_format_contract["io"]["output_schema"]["type"],
        "string"
    );

    let record_make = registry
        .resolve("record.make")
        .expect("record.make manifest");
    assert_eq!(
        record_make.contract()["io"]["output_schema"]["encoding"],
        "json"
    );
}
