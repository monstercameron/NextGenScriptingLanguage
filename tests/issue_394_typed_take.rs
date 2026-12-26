use flow::{ast::StepKind, manifest::Registry, parser, runtime};
use std::{fs, path::Path, time::Duration};

fn options(cwd: &Path) -> runtime::RunOptions {
    runtime::RunOptions {
        max_output_bytes: 1024 * 1024,
        command_timeout: Some(Duration::from_secs(5)),
        ..runtime::RunOptions::new(cwd.into())
    }
}

/// Takes `/n` from `json` as `kind`, then encodes the binding. Returns the encoded bytes,
/// or the runtime error text when the typed take refuses the value.
fn take_outcome(kind: &str, json: &str) -> Result<Vec<u8>, String> {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("input.json"), json).unwrap();
    let source = format!(
        "read \"input.json\"\nthen parse json as doc\ntake {kind} at \"/n\" from doc as n\nthen encode n as json\n"
    );
    let program = parser::parse(&source).unwrap();
    runtime::run(&program, &Registry::default(), &options(dir.path()))
        .map(|result| result.output)
        .map_err(|error| format!("{error:#}"))
}

fn parse_error(source: &str) -> String {
    let err = parser::parse(source).expect_err(&format!("expected parse error for {source:?}"));
    format!("{err:#}")
}

#[test]
fn unsigned_integer_take_accepts_nonnegative_whole_numbers() {
    assert_eq!(
        take_outcome("unsigned integer", r#"{"n": 0}"#).unwrap(),
        b"0"
    );
    assert_eq!(
        take_outcome("unsigned integer", r#"{"n": 4294967296}"#).unwrap(),
        b"4294967296"
    );
}

#[test]
fn unsigned_integer_take_refuses_signed_fractional_and_text_values() {
    for json in [
        r#"{"n": -1}"#,
        r#"{"n": 1.5}"#,
        r#"{"n": "7"}"#,
        r#"{"n": null}"#,
    ] {
        assert!(
            take_outcome("unsigned integer", json).is_err(),
            "unsigned integer accepted {json}"
        );
    }
}

#[test]
fn usize_take_accepts_nonnegative_whole_numbers_and_refuses_the_rest() {
    assert_eq!(take_outcome("usize", r#"{"n": 3}"#).unwrap(), b"3");
    for json in [r#"{"n": -1}"#, r#"{"n": 2.25}"#, r#"{"n": true}"#] {
        assert!(
            take_outcome("usize", json).is_err(),
            "usize accepted {json}"
        );
    }
}

#[test]
fn integer_take_still_refuses_fractional_values() {
    assert_eq!(take_outcome("integer", r#"{"n": -4}"#).unwrap(), b"-4");
    assert!(take_outcome("integer", r#"{"n": 1.5}"#).is_err());
}

#[test]
fn all_supported_scalar_take_types_validate_values() {
    assert_eq!(take_outcome("text", r#"{"n": "ok"}"#).unwrap(), br#""ok""#);
    assert!(take_outcome("text", r#"{"n": 42}"#).is_err());
    assert!(take_outcome("text", r#"{"n": "a\u0000b"}"#).is_err());

    assert_eq!(take_outcome("boolean", r#"{"n": true}"#).unwrap(), b"true");
    assert!(take_outcome("boolean", r#"{"n": "true"}"#).is_err());

    assert_eq!(
        take_outcome("json", r#"{"n": {"k": 1.5}}"#).unwrap(),
        br#"{"k":1.5}"#
    );
    assert_eq!(take_outcome("json", r#"{"n": null}"#).unwrap(), b"null");
}

#[test]
fn all_supported_list_take_types_validate_items() {
    assert_eq!(
        take_outcome("list of text", r#"{"n": ["a", "b"]}"#).unwrap(),
        br#"["a","b"]"#
    );
    assert!(take_outcome("list of text", r#"{"n": ["a", 1]}"#).is_err());
    assert!(take_outcome("list of text", r#"{"n": ["a\u0000b"]}"#).is_err());

    assert_eq!(
        take_outcome("list of integer", r#"{"n": [-1, 0, 7]}"#).unwrap(),
        b"[-1,0,7]"
    );
    assert!(take_outcome("list of integer", r#"{"n": [1, 1.5]}"#).is_err());
    assert!(take_outcome("list of integer", r#"{"n": [1, "2"]}"#).is_err());

    assert_eq!(
        take_outcome("list of unsigned integer", r#"{"n": [0, 4294967296]}"#).unwrap(),
        b"[0,4294967296]"
    );
    assert!(take_outcome("list of unsigned integer", r#"{"n": [0, -1]}"#).is_err());
    assert!(take_outcome("list of unsigned integer", r#"{"n": [0, 1.5]}"#).is_err());

    assert_eq!(
        take_outcome("list of usize", r#"{"n": [0, 3]}"#).unwrap(),
        b"[0,3]"
    );
    assert!(take_outcome("list of usize", r#"{"n": [-1]}"#).is_err());
    assert!(take_outcome("list of usize", r#"{"n": [2.25]}"#).is_err());

    assert_eq!(
        take_outcome("list of json", r#"{"n": [1, "x", true, null, {"a": 1.5}]}"#).unwrap(),
        br#"[1,"x",true,null,{"a":1.5}]"#
    );
    assert!(take_outcome("list of json", r#"{"n": "not-a-list"}"#).is_err());
}

#[test]
fn dynamic_pointer_works_with_supported_take_types() {
    let source = "use value \"/items\" as ptr\ntake list of unsigned integer at ptr from {\"items\": [1, 2]} as counts\n";
    let program = parser::parse(source).unwrap();
    assert!(matches!(
        &program.steps[1].kind,
        StepKind::TakeJsonDynamic { binding, .. } if binding == "counts"
    ));
}

#[test]
fn typed_take_validates_json_input_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let valid = "accept doc as json with default {\"n\": [1, 2]}\ntake list of unsigned integer at \"/n\" from doc as n\nthen encode n as json\n";
    let program = parser::parse(valid).unwrap();
    let result = runtime::run(&program, &Registry::default(), &options(dir.path())).unwrap();
    assert_eq!(result.output, b"[1,2]");

    let invalid = "accept doc as json with default {\"n\": [1, -2]}\ntake list of unsigned integer at \"/n\" from doc as n\nthen encode n as json\n";
    let program = parser::parse(invalid).unwrap();
    assert!(runtime::run(&program, &Registry::default(), &options(dir.path())).is_err());
}

#[test]
fn incomplete_numeric_and_list_type_names_are_parse_errors_with_line_and_guidance() {
    let err = parse_error("take unsigned at \"/n\" from doc as n");
    assert!(err.contains("line 1:"), "{err}");
    assert!(err.contains("integer"), "{err}");

    let err = parse_error("take unsigned text at \"/n\" from doc as n");
    assert!(err.contains("line 1:"), "{err}");
    assert!(err.contains("`text`"), "{err}");

    let err = parse_error("take list text at \"/n\" from doc as n");
    assert!(err.contains("line 1:"), "{err}");
    assert!(err.contains("`of`"), "{err}");

    let err = parse_error("take list of boolean at \"/n\" from doc as n");
    assert!(err.contains("line 1:"), "{err}");
    assert!(
        err.contains("unsupported list element type `boolean`"),
        "{err}"
    );

    let err = parse_error("take list of unsigned at \"/n\" from doc as n");
    assert!(err.contains("line 1:"), "{err}");
    assert!(
        err.contains("list of unsigned") && err.contains("integer"),
        "{err}"
    );

    let err = parse_error("take list of unsigned text at \"/n\" from doc as n");
    assert!(err.contains("line 1:"), "{err}");
    assert!(err.contains("list of unsigned"), "{err}");

    let err = parse_error("take list of");
    assert!(err.contains("line 1:"), "{err}");
    assert!(err.contains("list element type"), "{err}");

    for valid in [
        "take text at \"/n\" from doc as n",
        "take integer at \"/n\" from doc as n",
        "take unsigned integer at \"/n\" from doc as n",
        "take usize at \"/n\" from doc as n",
        "take boolean at \"/n\" from doc as n",
        "take json at \"/n\" from doc as n",
        "take list of text at \"/n\" from doc as n",
        "take list of integer at \"/n\" from doc as n",
        "take list of unsigned integer at \"/n\" from doc as n",
        "take list of usize at \"/n\" from doc as n",
        "take list of json at \"/n\" from doc as n",
    ] {
        assert!(parser::parse(valid).is_ok(), "failed to parse {valid:?}");
    }
}

#[test]
fn unimplemented_issue_394_and_non_json_types_report_clear_errors() {
    for number_kind in ["number", "float"] {
        let source = format!("\ntake {number_kind} at \"/n\" from doc as n");
        let err = parse_error(&source);
        assert!(err.contains("line 2:"), "{err}");
        assert!(err.contains("not yet supported"), "{err}");
        assert!(err.contains("issue #394"), "{err}");
    }

    for fmt in [
        "date", "datetime", "basename", "email", "uuid", "ipv4", "url",
    ] {
        let source = format!("take {fmt} at \"/v\" from doc as v");
        let err = parse_error(&source);
        assert!(err.contains("line 1:"), "{err}");
        assert!(err.contains(fmt), "{err}");
        assert!(err.contains("not yet supported"), "{err}");
        assert!(err.contains("take text"), "{err}");
    }

    for path_kind in ["path", "file", "directory"] {
        let source = format!("take {path_kind} at \"/p\" from doc as p");
        let err = parse_error(&source);
        assert!(err.contains("line 1:"), "{err}");
        assert!(err.contains(path_kind), "{err}");
        assert!(err.contains("take text"), "{err}");
    }

    let err = parse_error("take bytes at \"/b\" from doc as b");
    assert!(err.contains("line 1:"), "{err}");
    assert!(err.contains("raw bytes"), "{err}");
}

#[test]
fn missing_take_clauses_and_invalid_pointers_report_errors_on_right_line() {
    let cases = [
        ("take integer \"/n\" from doc as n", "expected at"),
        ("take integer at 123 from doc as n", "JSON pointer"),
        ("take integer at \"n\" from doc as n", "start with /"),
        ("take integer at \"/n\" doc as n", "expected from"),
        ("take integer at \"/n\" from doc n", "expected as"),
        ("take integer at \"/n\" from doc as true", "JSON binding"),
    ];
    for (stmt, expected) in cases {
        let err = parse_error(&format!("\n\n{stmt}"));
        assert!(err.contains("line 3:"), "for {stmt:?}: {err}");
        assert!(
            err.contains(expected),
            "for {stmt:?}: expected {expected:?} in {err:?}"
        );
    }
}

#[test]
fn grammar_doc_documents_every_supported_take_type() {
    let doc =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/grammar.md")).unwrap();
    let take_rule_start = doc.find("TAKE_TYPE").expect("TAKE_TYPE rule in grammar.md");
    let take_section = &doc[take_rule_start..take_rule_start + 300];
    for quoted in [
        "\"text\"",
        "\"integer\"",
        "\"unsigned\" \"integer\"",
        "\"usize\"",
        "\"boolean\"",
        "\"json\"",
    ] {
        assert!(
            take_section.contains(quoted),
            "grammar.md TAKE_TYPE missing {quoted}: {take_section}"
        );
    }
    assert!(
        doc.contains("list of integer"),
        "grammar.md missing list of integer"
    );
    assert!(
        doc.contains("list of unsigned integer"),
        "grammar.md missing list of unsigned integer"
    );
    assert!(
        doc.contains("list of usize"),
        "grammar.md missing list of usize"
    );
    assert!(
        doc.contains("list of json"),
        "grammar.md missing list of json"
    );
    assert!(
        doc.contains("issue #394"),
        "grammar.md should note remaining issue #394 types"
    );
}
