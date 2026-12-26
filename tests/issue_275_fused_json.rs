//! Issue #275: fused single-pass JSON parsing and pointer lookup parity tests.
//!
//! Covers `json.get` (single `pointer` and multi-pointer `pointers`) and `json.has`
//! across raw stdin, `args.text`, and bound `args.document` paths.
//! Note: `json.type` is not yet registered in `src/applets/mod.rs` (out of scope
//! for this test crate); its zero-materialization fused helper `value_type` is
//! unit-tested directly inside `src/applets/structured.rs`.

use flow::applets::{
    self, AppletError, AppletErrorKind, ExecutionBudgetExceeded, ExecutionContext,
};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::Path;

const MAX_DEPTH: usize = 128;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;

fn run_raw(name: &str, args: Value, input: &[u8]) -> Result<Value, AppletError> {
    let args: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    applets::execute(name, &args, input)
}

fn run_with_context(
    name: &str,
    args: Value,
    input: &[u8],
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let args: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
    applets::execute_with_context(name, &args, input, Path::new("."), context)
}

fn outcome(result: Result<Value, AppletError>) -> Result<Value, (String, String)> {
    result.map_err(|error| (error.code.to_owned(), error.message))
}

fn nested_array_bytes(depth: usize) -> Vec<u8> {
    let mut bytes = vec![b'['; depth];
    bytes.push(b'0');
    bytes.extend(std::iter::repeat_n(b']', depth));
    bytes
}

fn build_large_payload(count: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count * 72 + 128);
    bytes.extend_from_slice(br#"{"items":["#);
    for i in 0..count {
        if i > 0 {
            bytes.push(b',');
        }
        let _ = write!(
            bytes,
            r#"{{"id":{i},"name":"item-{i}","tags":["t0","t1"],"null_field":null}}"#
        );
    }
    bytes.extend_from_slice(br#"],"meta":{"count":"#);
    let _ = write!(bytes, "{count}");
    bytes.extend_from_slice(br#","slash/key":{"tilde~key":"ok"}}}"#);
    bytes
}

#[test]
fn fused_get_single_and_multi_pointer_match_document_path() {
    let raw = br#"{
        "c": "from-c",
        "b": {"nested": [10, {"deep": "yes"}, null]},
        "a": null,
        "a/b": {"m~n": {"": 42}},
        "unicode": {"\u00e9": {"\u65e5": true}},
        "nums": [18446744073709551615, -9223372036854775808, 1.5, -0],
        "obj": {"z": 1, "a": 2}
    }"#;
    let text = std::str::from_utf8(raw).expect("valid utf8");
    let doc: Value = serde_json::from_slice(raw).expect("valid JSON");
    let fallback = json!({"fallback": true});

    for pointer in [
        "",
        "/a",
        "/b",
        "/b/nested/1/deep",
        "/b/nested/2",
        "/b/nested/5",
        "/b/nested/-",
        "/b/nested/name",
        "/b/nested/01",
        "/b/nested/999999999999999999999999",
        "/a~1b/m~0n/",
        "/unicode/é/日",
        "/nums",
        "/obj",
        "/missing",
        "/missing/child",
        "no-leading-slash",
        "/a~2",
    ] {
        for default in [None, Some(fallback.clone())] {
            let mut stdin_args = json!({ "pointer": pointer });
            let mut text_args = json!({ "text": text, "pointer": pointer });
            let mut doc_args = json!({ "document": doc.clone(), "pointer": pointer });
            if let Some(default) = &default {
                stdin_args["default"] = default.clone();
                text_args["default"] = default.clone();
                doc_args["default"] = default.clone();
            }
            let expected = outcome(run_raw("json.get", doc_args, &[]));
            assert_eq!(
                outcome(run_raw("json.get", stdin_args, raw)),
                expected,
                "stdin single pointer={pointer:?} default={default:?}"
            );
            assert_eq!(
                outcome(run_raw("json.get", text_args, &[])),
                expected,
                "text single pointer={pointer:?} default={default:?}"
            );
        }
    }

    for pointers in [
        json!([]),
        json!(["/missing"]),
        json!(["/a"]),
        json!(["/a", "/missing"]),
        json!(["/missing", "/a"]),
        json!(["/a", "/b/nested/1/deep"]),
        json!(["/b/nested/2", "/c"]),
        json!(["/c", "/b/nested/1/deep"]),
        json!(["/b/nested/1/deep", "/b"]),
        json!(["/b", "/b/nested/1/deep"]),
        json!(["/b/nested/01", "/c"]),
        json!(["/c", "/b/nested/01"]),
        json!(["/a", "/b/nested/01"]),
        json!(["/b/nested/01", "/b"]),
        json!(["/b", "/b"]),
        json!(["/a", "/a"]),
        json!(["", "/b/nested/01"]),
        json!(["/b/nested/01", ""]),
        json!(["/a~1b/m~0n/", "/c"]),
        json!(["/b/nested/name", "/b/nested/-", "/b/nested/0"]),
        json!(["/b/nested/99", "/missing", "/c"]),
        json!(["/b", "bad-pointer"]),
        json!(["/b", 123]),
    ] {
        for default in [None, Some(fallback.clone())] {
            let mut stdin_args = json!({ "pointers": pointers.clone() });
            let mut text_args = json!({ "text": text, "pointers": pointers.clone() });
            let mut doc_args = json!({ "document": doc.clone(), "pointers": pointers.clone() });
            if let Some(default) = &default {
                stdin_args["default"] = default.clone();
                text_args["default"] = default.clone();
                doc_args["default"] = default.clone();
            }
            let expected = outcome(run_raw("json.get", doc_args, &[]));
            assert_eq!(
                outcome(run_raw("json.get", stdin_args, raw)),
                expected,
                "stdin pointers={pointers} default={default:?}"
            );
            assert_eq!(
                outcome(run_raw("json.get", text_args, &[])),
                expected,
                "text pointers={pointers} default={default:?}"
            );
        }
    }

    // Providing both `pointer` and `pointers` must match the document path error.
    let both_doc = outcome(run_raw(
        "json.get",
        json!({ "document": doc, "pointer": "/c", "pointers": ["/a"] }),
        &[],
    ));
    let both_stdin = outcome(run_raw(
        "json.get",
        json!({ "pointer": "/c", "pointers": ["/a"] }),
        raw,
    ));
    assert_eq!(both_stdin, both_doc);
    assert!(both_stdin
        .unwrap_err()
        .1
        .contains("provide pointer or pointers, not both"));
}

#[test]
fn fused_has_matches_document_path_across_stdin_and_text() {
    let raw = br#"{
        "null_val": null,
        "flag": false,
        "zero": 0,
        "empty_str": "",
        "arr": [1, {"nested": null}],
        "a/b": {"m~n": [true]}
    }"#;
    let text = std::str::from_utf8(raw).expect("valid utf8");
    let doc: Value = serde_json::from_slice(raw).expect("valid JSON");

    for path in [
        "",
        "/null_val",
        "/flag",
        "/zero",
        "/empty_str",
        "/arr",
        "/arr/0",
        "/arr/1/nested",
        "/arr/2",
        "/arr/-",
        "/arr/name",
        "/arr/01",
        "/a~1b/m~0n/0",
        "/missing",
        "/missing/deep",
        "bad-path",
        "/a~2",
    ] {
        let expected = outcome(run_raw(
            "json.has",
            json!({ "document": doc.clone(), "path": path }),
            &[],
        ));
        assert_eq!(
            outcome(run_raw("json.has", json!({ "path": path }), raw)),
            expected,
            "stdin json.has path={path:?}"
        );
        assert_eq!(
            outcome(run_raw(
                "json.has",
                json!({ "text": text, "path": path }),
                &[]
            )),
            expected,
            "text json.has path={path:?}"
        );
    }

    // Omitting path defaults to the root document.
    assert_eq!(run_raw("json.has", json!({}), raw).unwrap(), json!(true));
    assert_eq!(
        run_raw("json.has", json!({ "text": "null" }), &[]).unwrap(),
        json!(true)
    );
}

#[test]
fn fused_paths_reject_duplicate_keys_even_in_skipped_branches() {
    let documents: [&[u8]; 6] = [
        br#"{"a":1,"a":2}"#,
        br#"{"a":1,"skip":{"x":1,"x":2}}"#,
        br#"{"skip":{"x":1,"x":2},"a":1}"#,
        br#"{"a":1,"skip":[{"y":1,"y":2}]}"#,
        br#"{"a":1,"b":{"c":{"d":1,"d":2}}}"#,
        br#"{"k":{"a":1},"k":{"a":1}}"#,
    ];

    for bytes in documents {
        let single_err = run_raw("json.get", json!({ "pointer": "/a" }), bytes)
            .expect_err("single get must reject duplicate key");
        assert!(
            single_err.message.contains("duplicate key"),
            "single get: {}",
            single_err.message
        );

        let multi_err = run_raw("json.get", json!({ "pointers": ["/a", "/b"] }), bytes)
            .expect_err("multi get must reject duplicate key");
        assert!(
            multi_err.message.contains("duplicate key"),
            "multi get: {}",
            multi_err.message
        );

        let has_err = run_raw("json.has", json!({ "path": "/a" }), bytes)
            .expect_err("has must reject duplicate key");
        assert!(
            has_err.message.contains("duplicate key"),
            "has: {}",
            has_err.message
        );
    }

    // Many keys exceeding the linear duplicate-check threshold (>32 keys).
    let mut wide_dup = String::from("{");
    for i in 0..40 {
        if i > 0 {
            wide_dup.push(',');
        }
        wide_dup.push_str(&format!("\"k{i}\":{i}"));
    }
    wide_dup.push_str(",\"k15\":999}");
    let err = run_raw(
        "json.get",
        json!({ "pointers": ["/k0", "/k1"] }),
        wide_dup.as_bytes(),
    )
    .expect_err("wide object duplicate key must fail");
    assert!(err.message.contains("duplicate key \"k15\""), "{err}");

    let err = run_raw("json.has", json!({ "path": "/k0" }), wide_dup.as_bytes())
        .expect_err("wide object duplicate key must fail for json.has");
    assert!(err.message.contains("duplicate key \"k15\""), "{err}");
}

#[test]
fn fused_paths_reject_malformed_syntax_tails_and_enforce_depth_and_size_limits() {
    let malformed: [&[u8]; 7] = [
        br#"{"a":1} trailing"#,
        br#"{"a":1,"b":[1,}"#,
        br#"{"a":1"#,
        br#"{"a":1}}"#,
        br#"{"a":1,"b":1e400}"#,
        b"",
        b"   ",
    ];
    for bytes in malformed {
        assert!(run_raw("json.get", json!({ "pointer": "/a" }), bytes).is_err());
        assert!(run_raw("json.get", json!({ "pointers": ["/a", "/b"] }), bytes).is_err());
        assert!(run_raw("json.has", json!({ "path": "/a" }), bytes).is_err());
    }

    // Valid trailing whitespace and UTF-8 BOM are accepted.
    let bom_doc = b"\xef\xbb\xbf{\"a\":1}   ";
    assert_eq!(
        run_raw(
            "json.get",
            json!({ "pointers": ["/missing", "/a"] }),
            bom_doc
        )
        .unwrap(),
        json!(1)
    );
    assert_eq!(
        run_raw("json.has", json!({ "path": "/a" }), bom_doc).unwrap(),
        json!(true)
    );

    // Invalid JSON takes precedence over malformed pointer arguments.
    assert!(
        run_raw("json.get", json!({ "pointers": "nope" }), br#"{"a":1"#)
            .unwrap_err()
            .message
            .contains("stdin is not valid JSON")
    );
    assert!(run_raw("json.has", json!({ "path": 123 }), br#"{"a":1"#)
        .unwrap_err()
        .message
        .contains("stdin is not valid JSON"));

    // Depth limits match serde_json / full parse.
    assert!(run_raw(
        "json.get",
        json!({ "pointer": "" }),
        &nested_array_bytes(MAX_DEPTH - 1)
    )
    .is_ok());
    assert!(run_raw(
        "json.has",
        json!({ "path": "" }),
        &nested_array_bytes(MAX_DEPTH - 1)
    )
    .is_ok());

    let mut deep_skipped = br#"{"a":1,"deep":"#.to_vec();
    deep_skipped.extend(nested_array_bytes(MAX_DEPTH + 1));
    deep_skipped.push(b'}');
    assert!(run_raw(
        "json.get",
        json!({ "pointers": ["/a", "/b"] }),
        &deep_skipped
    )
    .unwrap_err()
    .message
    .contains("recursion limit"));
    assert!(run_raw("json.has", json!({ "path": "/a" }), &deep_skipped)
        .unwrap_err()
        .message
        .contains("recursion limit"));

    // Raw size limit is enforced on both stdin and text.
    let oversized = format!(r#"{{"a":1,"big":"{}"}}"#, "x".repeat(MAX_JSON_BYTES));
    assert!(run_raw(
        "json.get",
        json!({ "pointers": ["/a", "/b"] }),
        oversized.as_bytes()
    )
    .unwrap_err()
    .message
    .contains(&format!("{MAX_JSON_BYTES}-byte limit")));
    assert!(
        run_raw("json.has", json!({ "path": "/a" }), oversized.as_bytes())
            .unwrap_err()
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit"))
    );
    assert!(
        run_raw("json.has", json!({ "text": oversized, "path": "/a" }), &[])
            .unwrap_err()
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit"))
    );
}

#[test]
fn fused_paths_handle_large_payload_and_cancellation() {
    let raw = build_large_payload(5_000);
    let text = String::from_utf8(raw.clone()).expect("valid utf8");

    // Multi-pointer lookup skipping null and resolving /meta/count without building /items.
    let selected = run_raw(
        "json.get",
        json!({ "pointers": ["/items/0/null_field", "/missing", "/meta/count", "/items"] }),
        &raw,
    )
    .expect("large multi-pointer get succeeds");
    assert_eq!(selected, json!(5_000));

    let escaped = run_raw(
        "json.get",
        json!({ "text": text, "pointers": ["/missing", "/meta/slash~1key/tilde~0key"] }),
        &[],
    )
    .expect("large text multi-pointer get succeeds");
    assert_eq!(escaped, json!("ok"));

    assert_eq!(
        run_raw("json.has", json!({ "path": "/items/4999/tags/1" }), &raw).unwrap(),
        json!(true)
    );
    assert_eq!(
        run_raw("json.has", json!({ "path": "/items/5000" }), &raw).unwrap(),
        json!(false)
    );
    assert_eq!(
        run_raw(
            "json.has",
            json!({ "text": text, "path": "/meta/slash~1key/tilde~0key" }),
            &[]
        )
        .unwrap(),
        json!(true)
    );

    // Cooperative cancellation.
    let cancelled = ExecutionContext::new(&|| Err(ExecutionBudgetExceeded::Cancelled));
    let err = run_with_context(
        "json.get",
        json!({ "pointers": ["/meta/count"] }),
        &raw,
        &cancelled,
    )
    .expect_err("cancelled multi-pointer get must fail");
    assert_eq!(err.kind, AppletErrorKind::Cancelled);

    let err = run_with_context(
        "json.has",
        json!({ "path": "/meta/count" }),
        &raw,
        &cancelled,
    )
    .expect_err("cancelled has must fail");
    assert_eq!(err.kind, AppletErrorKind::Cancelled);
}
