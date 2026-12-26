//! Issue #239: cross-format round trip, BOM/CRLF policy, malformed-input errors,
//! and generalized `then parse FORMAT as name` / `then encode VALUE as FORMAT`
//! grammar across all eight first-class data formats: json, yaml, toml, csv, ini,
//! jsonl, tsv, and env.
//! Portable: no process is spawned and no file is read.

use flow::applets::{execute, AppletError};
use flow::ast::{Connection, StepKind};
use flow::parser;
use serde_json::{json, Map, Value};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn call(operation: &str, arguments: Value, input: &[u8]) -> Result<Value, AppletError> {
    execute(operation, &args(arguments), input)
}

/// Encode `sample` with `<format>.stringify`, then parse the text back with
/// `<format>.parse` (or `env.load` via stdin for `env`), returning the parsed value.
fn round_trip(format: &str, sample: &Value) -> Result<Value, String> {
    // csv.stringify and tsv.stringify take their input as `table`; every other format takes `value`.
    let key = if matches!(format, "csv" | "tsv") {
        "table"
    } else {
        "value"
    };
    let text = call(&format!("{format}.stringify"), json!({ key: sample }), &[])
        .map_err(|error| format!("{format}.stringify failed: {error:?}"))?;
    let text = text
        .as_str()
        .ok_or_else(|| format!("{format}.stringify did not return text"))?;
    if format == "env" {
        call("env.load", json!({}), text.as_bytes())
            .map_err(|error| format!("env.load failed on env.stringify output: {error:?}"))
    } else {
        call(&format!("{format}.parse"), json!({"text": text}), &[])
            .map_err(|error| format!("{format}.parse failed on its own output: {error:?}"))
    }
}

/// Return the path of the first place where `actual` differs from `expected`.
fn first_difference(path: &str, expected: &Value, actual: &Value) -> Option<String> {
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in left {
                let child = format!("{path}.{key}");
                let found = match right.get(key) {
                    Some(other) => first_difference(&child, value, other),
                    None => Some(format!("{child} is missing")),
                };
                if found.is_some() {
                    return found;
                }
            }
            right
                .keys()
                .find(|key| !left.contains_key(*key))
                .map(|key| format!("{path}.{key} is unexpected"))
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => left
            .iter()
            .zip(right)
            .enumerate()
            .find_map(|(index, (l, r))| first_difference(&format!("{path}[{index}]"), l, r)),
        _ if expected == actual => None,
        _ => Some(format!("{path}: expected {expected}, got {actual}")),
    }
}

fn assert_round_trip(format: &str, sample: &Value) {
    let parsed = round_trip(format, sample).unwrap_or_else(|error| panic!("{format}: {error}"));
    if let Some(difference) = first_difference("$", sample, &parsed) {
        panic!("{format} round trip changed the value; first difference at {difference}");
    }
}

fn typed_sample() -> Value {
    json!({
        "name": "execute",
        "count": 3,
        "enabled": true,
        "ratio": 0.5,
        "tags": ["a", "b"],
        "nested": {"port": 8080, "host": "localhost"}
    })
}

#[test]
fn json_round_trips_a_typed_sample() {
    assert_round_trip("json", &typed_sample());
}

#[test]
fn yaml_round_trips_a_typed_sample() {
    assert_round_trip("yaml", &typed_sample());
}

#[test]
fn toml_round_trips_a_typed_sample() {
    assert_round_trip("toml", &typed_sample());
}

#[test]
fn ini_round_trips_a_string_sample() {
    assert_round_trip(
        "ini",
        &json!({"name": "execute", "section": {"key": "value", "other": "1"}}),
    );
}

#[test]
fn csv_round_trips_a_table() {
    assert_round_trip(
        "csv",
        &json!({
            "headers": ["name", "count"],
            "rows": [["execute", "3"], ["flow", "4"]]
        }),
    );
}

#[test]
fn jsonl_round_trips_typed_and_empty_arrays() {
    assert_round_trip(
        "jsonl",
        &json!([
            typed_sample(),
            {"id": 2, "items": [1, true, null, "line\nbreak"]},
            "plain",
            42,
            null
        ]),
    );
    assert_round_trip("jsonl", &json!([]));
}

#[test]
fn tsv_round_trips_tables_including_empty_cells() {
    assert_round_trip(
        "tsv",
        &json!({
            "headers": ["name", "count"],
            "rows": [["execute", "3"], ["", "4"], ["flow", ""]]
        }),
    );
    assert_round_trip(
        "tsv",
        &json!({
            "headers": ["only"],
            "rows": [[""]]
        }),
    );
    assert_round_trip(
        "tsv",
        &json!({
            "headers": [],
            "rows": []
        }),
    );
}

#[test]
fn env_round_trips_plain_and_special_values() {
    assert_round_trip(
        "env",
        &json!({
            "EMPTY": "",
            "NAME": "execute",
            "COUNT": "3",
            "SPACES": "hello world",
            "QUOTES": "a'b \"c\" \\ $HOME `id` #hash"
        }),
    );
    assert_round_trip("env", &json!({}));
}

#[test]
fn all_eight_formats_strip_leading_bom_and_accept_crlf() {
    assert_eq!(
        call("json.parse", json!({"text": "\u{feff}{\"a\":1}\r\n"}), &[]).unwrap(),
        json!({"a": 1})
    );
    assert_eq!(
        call(
            "yaml.parse",
            json!({"text": "\u{feff}a: 1\r\nb: 2\r\n"}),
            &[]
        )
        .unwrap(),
        json!({"a": 1, "b": 2})
    );
    assert_eq!(
        call(
            "toml.parse",
            json!({"text": "\u{feff}a = 1\r\nb = \"x\"\r\n"}),
            &[]
        )
        .unwrap(),
        json!({"a": 1, "b": "x"})
    );
    assert_eq!(
        call("csv.parse", json!({"text": "\u{feff}a,b\r\n1,2\r\n"}), &[]).unwrap(),
        json!({"headers": ["a", "b"], "rows": [["1", "2"]]})
    );
    assert_eq!(
        call(
            "ini.parse",
            json!({"text": "\u{feff}a = 1\r\n[s]\r\nk = v\r\n"}),
            &[]
        )
        .unwrap(),
        json!({"a": "1", "s": {"k": "v"}})
    );
    assert_eq!(
        call(
            "jsonl.parse",
            json!({"text": "\u{feff}{\"a\":1}\r\n\r\n{\"b\":2}\r\n"}),
            &[]
        )
        .unwrap(),
        json!([{"a": 1}, {"b": 2}])
    );
    assert_eq!(
        call(
            "tsv.parse",
            json!({"text": "\u{feff}a\tb\r\n1\t2\r\n\r\n"}),
            &[]
        )
        .unwrap(),
        json!({"headers": ["a", "b"], "rows": [["1", "2"]]})
    );
    assert_eq!(
        call("env.load", json!({}), "\u{feff}A=1\r\nB=2\r\n".as_bytes()).unwrap(),
        json!({"A": "1", "B": "2"})
    );
}

#[test]
fn malformed_inputs_fail_across_all_eight_formats() {
    let cases = [
        ("json.parse", json!({"text": "{bad"}), &[][..]),
        ("json.parse", json!({"text": "{\"a\":1,\"a\":2}"}), &[][..]),
        ("yaml.parse", json!({"text": "a: 1\na: 2\n"}), &[][..]),
        ("toml.parse", json!({"text": "a = 1\na = 2\n"}), &[][..]),
        ("csv.parse", json!({"text": "a,b\n\"open"}), &[][..]),
        ("csv.parse", json!({"text": "a,b\n1,2\r3"}), &[][..]),
        ("ini.parse", json!({"text": "a = 1\na = 2\n"}), &[][..]),
        ("ini.parse", json!({"text": "missing separator\n"}), &[][..]),
        (
            "jsonl.parse",
            json!({"text": "{\"a\":1}\n{bad}\n"}),
            &[][..],
        ),
        (
            "jsonl.parse",
            json!({"text": "{\"a\":1,\"a\":2}\n"}),
            &[][..],
        ),
        (
            "jsonl.parse",
            json!({"text": "{\"a\":1}\n\u{feff}{\"b\":2}\n"}),
            &[][..],
        ),
        (
            "jsonl.stringify",
            json!({"value": {"not": "array"}}),
            &[][..],
        ),
        ("tsv.parse", json!({"text": "a\tb\n1\n"}), &[][..]),
        ("tsv.parse", json!({"text": "a\ta\n1\t2\n"}), &[][..]),
        ("tsv.parse", json!({"text": "a\tb\n1\r2\n"}), &[][..]),
        ("tsv.parse", json!({"text": "a\tb\n1\x01\t2\n"}), &[][..]),
        (
            "tsv.stringify",
            json!({"table": {"headers": ["a", "b"], "rows": [["x\ty", "1"]]}}),
            &[][..],
        ),
        (
            "tsv.stringify",
            json!({"table": {"headers": ["a"], "rows": [["x\ny"]]}}),
            &[][..],
        ),
        (
            "tsv.stringify",
            json!({"table": {"headers": ["a", "a"], "rows": [["1", "2"]]}}),
            &[][..],
        ),
        (
            "tsv.stringify",
            json!({"table": {"headers": ["a", "b"], "rows": [["1"]]}}),
            &[][..],
        ),
        ("env.load", json!({}), b"A=$(id)\n"),
        ("env.load", json!({}), b"A=1\nA=2\n"),
        ("env.load", json!({}), b"9X=1\n"),
        ("env.stringify", json!({"value": {"9X": "1"}}), &[][..]),
        ("env.stringify", json!({"value": {"A": "x\ny"}}), &[][..]),
        ("env.stringify", json!({"value": {"A": "x\ry"}}), &[][..]),
        ("env.stringify", json!({"value": {"A": "x\0y"}}), &[][..]),
        ("env.stringify", json!({"value": {"A": 3}}), &[][..]),
    ];
    for (operation, arguments, input) in cases {
        assert!(
            call(operation, arguments.clone(), input).is_err(),
            "{operation} should reject malformed input {arguments}"
        );
    }
}

#[test]
fn parser_supports_all_eight_formats_and_keeps_json_ast_unchanged() {
    let json_program = parser::parse("then parse json as data\nthen encode data as json\n")
        .expect("json parse/encode should parse");
    assert!(matches!(
        &json_program.steps[0].kind,
        StepKind::ParseJson { binding } if binding == "data"
    ));
    assert!(matches!(
        &json_program.steps[1].kind,
        StepKind::EncodeJson { .. }
    ));

    let formats = [
        ("yaml", "yaml.parse", "yaml.stringify", "value"),
        ("toml", "toml.parse", "toml.stringify", "value"),
        ("csv", "csv.parse", "csv.stringify", "table"),
        ("ini", "ini.parse", "ini.stringify", "value"),
        ("jsonl", "jsonl.parse", "jsonl.stringify", "value"),
        ("tsv", "tsv.parse", "tsv.stringify", "table"),
        ("env", "env.load", "env.stringify", "value"),
    ];
    for (format, parse_op, encode_op, param_key) in formats {
        let source = format!("then parse {format} as data\nthen encode data as {format}\n");
        let program = parser::parse(&source).unwrap_or_else(|err| panic!("{format}: {err}"));
        assert_eq!(program.steps.len(), 2, "{format}");
        match &program.steps[0].kind {
            StepKind::Invoke { call, connection } => {
                assert_eq!(*connection, Connection::Then);
                assert_eq!(call.operation, parse_op);
                assert!(call.parameters.is_empty());
                assert_eq!(call.binding.as_deref(), Some("data"));
            }
            other => panic!("{format} parse lowered to unexpected step: {other:?}"),
        }
        match &program.steps[1].kind {
            StepKind::Invoke { call, connection } => {
                assert_eq!(*connection, Connection::Then);
                assert_eq!(call.operation, encode_op);
                assert!(call.parameters.contains_key(param_key));
                assert!(call.binding.is_none());
            }
            other => panic!("{format} encode lowered to unexpected step: {other:?}"),
        }
    }

    assert!(parser::parse("then parse xml as data\n").is_err());
    assert!(parser::parse("then encode data as xml\n").is_err());
}

#[test]
fn env_parses_a_plain_sample_to_the_expected_value() {
    let parsed = call("env.load", json!({}), b"NAME=execute\nCOUNT=3\n")
        .expect("env.load should parse a plain environment file");
    assert_eq!(parsed, json!({"NAME": "execute", "COUNT": "3"}));
}

#[test]
fn first_difference_names_the_first_mismatched_key() {
    let expected = json!({"a": 1, "b": {"c": "x"}});
    let actual = json!({"a": 1, "b": {"c": "y"}});
    assert_eq!(
        first_difference("$", &expected, &actual).as_deref(),
        Some("$.b.c: expected \"x\", got \"y\"")
    );
    assert_eq!(
        first_difference("$", &expected, &json!({"a": 1})).as_deref(),
        Some("$.b is missing")
    );
}
