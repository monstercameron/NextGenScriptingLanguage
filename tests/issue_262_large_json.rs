//! Issue #262: streaming `json.get`, `json.map`, and `json.filter` over raw JSON
//! bytes avoid materializing the full `serde_json::Value` tree, remove the old
//! 100,000-item ceiling, and keep memory overhead far below full-tree parsing.

use flow::applets::{
    self, AppletError, AppletErrorKind, ExecutionBudgetExceeded, ExecutionContext,
};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const LARGE_ITEMS: usize = 120_000;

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

/// Builds the issue #262 benchmark shape:
/// `{"items":[{"id":i,"name":"n<i>","tags":["a","b"],"v":i*1.5},...]}`.
fn build_large_json_bytes(count: usize) -> Vec<u8> {
    // Pre-reserve slightly above the final size (~68 bytes/item) to avoid
    // intermediate reallocations affecting peak-RSS measurements.
    let mut bytes = Vec::with_capacity(count * 72 + 64);
    bytes.extend_from_slice(br#"{"items":["#);
    for i in 0..count {
        if i > 0 {
            bytes.push(b',');
        }
        let v = (i as f64) * 1.5;
        let _ = write!(
            bytes,
            r#"{{"id":{i},"name":"n{i}","tags":["a","b"],"v":{v}}}"#
        );
    }
    bytes.extend_from_slice(br#"]}"#);
    bytes
}

#[test]
fn streaming_json_get_matches_full_parse_on_large_payload() {
    let bytes = build_large_json_bytes(LARGE_ITEMS);
    assert!(bytes.len() > 6_000_000, "unexpected size: {}", bytes.len());
    let text = String::from_utf8(bytes).expect("generated JSON is UTF-8");
    let raw = text.as_bytes();

    let cases = [
        ("/items/0/id", json!(0)),
        ("/items/0/name", json!("n0")),
        ("/items/60000/tags/1", json!("b")),
        ("/items/119999/id", json!(119_999)),
        ("/items/119999/name", json!("n119999")),
        ("/items/119999/v", json!(119_999.0 * 1.5)),
    ];
    for (pointer, expected) in cases {
        let from_stdin = run_raw("json.get", json!({ "pointer": pointer }), raw)
            .expect("stdin streaming json.get should succeed");
        assert_eq!(from_stdin, expected, "stdin pointer {pointer}");

        let from_text = run_raw("json.get", json!({ "text": text, "pointer": pointer }), &[])
            .expect("text streaming json.get should succeed");
        assert_eq!(from_text, expected, "text pointer {pointer}");
    }

    // Missing pointer returns Absence / not_found without a default.
    let err = run_raw("json.get", json!({ "pointer": "/items/120000/id" }), raw)
        .expect_err("out-of-range pointer must fail");
    assert_eq!(err.kind, AppletErrorKind::Absence);
    assert_eq!(err.code, "not_found");

    // Default value is returned on absence.
    let fallback = run_raw(
        "json.get",
        json!({ "pointer": "/items/120000/id", "default": -1 }),
        raw,
    )
    .expect("default should be returned for missing pointer");
    assert_eq!(fallback, json!(-1));

    // Confirm parity with full `document` parse on a representative lookup.
    let parsed = run_raw("json.parse", json!({}), raw).expect("parse should succeed");
    let from_doc = run_raw(
        "json.get",
        json!({ "document": parsed, "pointer": "/items/119999/id" }),
        &[],
    )
    .expect("document json.get should succeed");
    assert_eq!(from_doc, json!(119_999));
}

#[test]
fn streaming_json_get_handles_escapes_defaults_and_errors() {
    let payload = br#"{"a/b":{"m~n":{"":42,"null_key":null}}}"#;

    assert_eq!(
        run_raw("json.get", json!({ "pointer": "/a~1b/m~0n/" }), payload).unwrap(),
        json!(42)
    );
    assert_eq!(
        run_raw(
            "json.get",
            json!({ "pointer": "/a~1b/m~0n/null_key" }),
            payload
        )
        .unwrap(),
        Value::Null
    );
    assert_eq!(
        run_raw(
            "json.get",
            json!({ "pointer": "/a~1b/m~0n/null_key", "default": "fb" }),
            payload
        )
        .unwrap(),
        json!("fb")
    );

    // Invalid pointer syntax.
    let err = run_raw(
        "json.get",
        json!({ "pointer": "no-leading-slash" }),
        payload,
    )
    .expect_err("malformed pointer must fail");
    assert_eq!(err.kind, AppletErrorKind::Permanent);
    assert!(err.message.contains("must be empty or start with '/'"));

    let err = run_raw("json.get", json!({ "pointer": "/a~2b" }), payload)
        .expect_err("invalid escape must fail");
    assert!(err.message.contains("invalid '~' escape"));

    // Invalid JSON and duplicate object keys.
    let err = run_raw("json.get", json!({ "pointer": "/a" }), br#"{"a":1,"a":2}"#)
        .expect_err("duplicate key must fail");
    assert!(err.message.contains("duplicate key"));

    let err = run_raw("json.get", json!({ "pointer": "/a" }), br#"{"a":1"#)
        .expect_err("truncated JSON must fail");
    assert!(err.message.contains("stdin is not valid JSON"));

    let err = run_raw("json.get", json!({ "text": "{bad", "pointer": "/a" }), &[])
        .expect_err("invalid text JSON must fail");
    assert!(err.message.contains("text is not valid JSON"));

    let err = run_raw("json.get", json!({ "text": 123, "pointer": "/a" }), &[])
        .expect_err("non-string text must fail");
    assert!(err.message.contains("args.text must be a string"));

    // Non-string pointer is rejected after JSON validation.
    let err = run_raw("json.get", json!({ "pointer": 123 }), payload)
        .expect_err("non-string pointer must fail");
    assert!(err.message.contains("args.pointer must be a string"));

    let err = run_raw("json.get", json!({ "pointer": 123 }), br#"{bad"#)
        .expect_err("invalid JSON takes precedence over non-string pointer");
    assert!(err.message.contains("stdin is not valid JSON"));
}

#[test]
fn streaming_json_get_honors_cooperative_cancellation() {
    let payload = br#"{"items":[{"id":1},{"id":2}]}"#;
    let cancelled = ExecutionContext::new(&|| Err(ExecutionBudgetExceeded::Cancelled));
    let err = run_with_context(
        "json.get",
        json!({ "pointer": "/items/1/id" }),
        payload,
        &cancelled,
    )
    .expect_err("cancelled json.get must fail");
    assert_eq!(err.kind, AppletErrorKind::Cancelled);
}

#[test]
fn streaming_json_map_and_filter_exceed_old_100k_ceiling() {
    let bytes = build_large_json_bytes(LARGE_ITEMS);
    let text = String::from_utf8(bytes).expect("generated JSON is UTF-8");
    let raw = text.as_bytes();

    // json.map over stdin bytes (120,000 items > old 100,000 limit).
    let mapped_stdin = run_raw(
        "json.map",
        json!({ "pointer": "/items", "select": "/id" }),
        raw,
    )
    .expect("streaming json.map should pass 120,000 items");
    let mapped_items = mapped_stdin.as_array().expect("mapped result is array");
    assert_eq!(mapped_items.len(), LARGE_ITEMS);
    assert_eq!(mapped_items[0], json!(0));
    assert_eq!(mapped_items[LARGE_ITEMS - 1], json!(LARGE_ITEMS - 1));

    // json.map over text parameter matches stdin.
    let mapped_text = run_raw(
        "json.map",
        json!({ "text": text, "pointer": "/items", "select": "/tags/0" }),
        &[],
    )
    .expect("text streaming json.map should pass 120,000 items");
    let tags = mapped_text.as_array().expect("mapped tags is array");
    assert_eq!(tags.len(), LARGE_ITEMS);
    assert_eq!(tags[0], json!("a"));
    assert_eq!(tags[LARGE_ITEMS - 1], json!("a"));

    // json.map with missing select + default.
    let defaults = run_raw(
        "json.map",
        json!({ "pointer": "/items", "select": "/missing", "default": 7 }),
        raw,
    )
    .expect("streaming json.map with default should succeed");
    assert_eq!(defaults.as_array().map(Vec::len), Some(LARGE_ITEMS));
    assert_eq!(defaults[123], json!(7));

    // json.filter keeping a single item out of 120,000.
    let kept_one = run_raw(
        "json.filter",
        json!({
            "pointer": "/items",
            "where": [{ "pointer": "/id", "equals": 119_999 }]
        }),
        raw,
    )
    .expect("streaming json.filter should pass 120,000 items");
    assert_eq!(
        kept_one,
        json!([{
            "id": 119_999,
            "name": "n119999",
            "tags": ["a", "b"],
            "v": 119_999.0 * 1.5
        }])
    );

    // json.filter over text parameter with multiple predicates.
    let kept_all = run_raw(
        "json.filter",
        json!({
            "text": text,
            "pointer": "/items",
            "where": [
                { "pointer": "/name", "exists": true },
                { "pointer": "/v", "type": "number" },
                { "pointer": "/tags/1", "equals": "b" }
            ]
        }),
        &[],
    )
    .expect("text streaming json.filter should succeed");
    assert_eq!(kept_all.as_array().map(Vec::len), Some(LARGE_ITEMS));
}

#[test]
fn streaming_json_map_and_filter_preserve_errors_and_cancellation() {
    let payload = br#"{"items":[{"id":1,"dup_check":true},{"id":2}]}"#;

    // Missing select pointer without default.
    let err = run_raw(
        "json.map",
        json!({ "pointer": "/items", "select": "/id" }),
        br#"{"items":[{"id":1},{"name":"no-id"}]}"#,
    )
    .expect_err("absent select pointer must fail");
    assert_eq!(err.kind, AppletErrorKind::Absence);
    assert!(err
        .message
        .contains("select pointer is absent from array item 1"));

    // Duplicate keys in a skipped sibling object still fail.
    let err = run_raw(
        "json.map",
        json!({ "pointer": "/items", "select": "/id" }),
        br#"{"items":[{"id":1,"extra":{"k":1,"k":2}}]}"#,
    )
    .expect_err("duplicate key inside skipped field must fail");
    assert!(err.message.contains("duplicate key"));

    let err = run_raw(
        "json.filter",
        json!({ "pointer": "/items", "where": [{ "pointer": "/id", "equals": 99 }] }),
        br#"{"items":[{"id":1}],"other":{"k":1,"k":2}}"#,
    )
    .expect_err("duplicate key outside target array must fail");
    assert!(err.message.contains("duplicate key"));

    // Non-array target reports the standard error.
    let err = run_raw(
        "json.map",
        json!({ "pointer": "/items", "select": "/id" }),
        br#"{"items":{"id":1}}"#,
    )
    .expect_err("non-array map target must fail");
    assert!(err
        .message
        .contains("the selected JSON value must be an array"));

    let err = run_raw(
        "json.filter",
        json!({ "pointer": "/items", "where": [] }),
        br#"{"items":"not-an-array"}"#,
    )
    .expect_err("non-array filter target must fail");
    assert!(err
        .message
        .contains("the selected JSON value must be an array"));

    // Malformed array pointer and predicate errors.
    let err = run_raw(
        "json.filter",
        json!({ "pointer": "/items/01", "where": [] }),
        payload,
    )
    .expect_err("leading zero index must fail");
    assert!(err.message.contains("invalid JSON Pointer array index"));

    let err = run_raw(
        "json.filter",
        json!({ "pointer": "/items", "where": [{ "pointer": "/id", "type": "bogus" }] }),
        payload,
    )
    .expect_err("invalid predicate type must fail");
    assert!(err
        .message
        .contains("must be null, boolean, number, string, array, or object"));

    // Cooperative cancellation stops streaming map/filter.
    let cancel_now = AtomicBool::new(true);
    let cancel_check = || {
        if cancel_now.load(Ordering::Relaxed) {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let cancelled = ExecutionContext::new(&cancel_check);
    assert_eq!(
        run_with_context(
            "json.map",
            json!({ "pointer": "/items", "select": "/id" }),
            payload,
            &cancelled
        )
        .unwrap_err()
        .kind,
        AppletErrorKind::Cancelled
    );
    assert_eq!(
        run_with_context(
            "json.filter",
            json!({ "pointer": "/items", "where": [] }),
            payload,
            &cancelled
        )
        .unwrap_err()
        .kind,
        AppletErrorKind::Cancelled
    );
}

#[cfg(target_os = "linux")]
fn proc_statm_rss_bytes() -> usize {
    let text = std::fs::read_to_string("/proc/self/statm").expect("read /proc/self/statm");
    let resident_pages: usize = text
        .split_whitespace()
        .nth(1)
        .expect("resident pages field")
        .parse()
        .expect("resident pages integer");
    resident_pages * 4096
}

#[cfg(target_os = "linux")]
fn proc_status_vm_hwm_bytes() -> usize {
    let text = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kb: usize = rest
                .split_whitespace()
                .next()
                .expect("VmHWM value")
                .parse()
                .expect("VmHWM integer");
            return kb * 1024;
        }
    }
    panic!("VmHWM not found in /proc/self/status");
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_json_get_memory_stays_far_below_full_tree_overhead() {
    // Re-exec in an isolated single-threaded subprocess so sibling test threads
    // cannot perturb /proc/self/statm or VmHWM readings.
    if std::env::var_os("ISSUE_262_MEM_CHILD").is_none() {
        let exe = std::env::current_exe().expect("current test executable");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "streaming_json_get_memory_stays_far_below_full_tree_overhead",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("ISSUE_262_MEM_CHILD", "1")
            .output()
            .expect("spawn isolated memory test subprocess");
        assert!(
            output.status.success(),
            "memory subprocess failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let bytes = build_large_json_bytes(LARGE_ITEMS);
    let input_len = bytes.len();
    let before_rss = proc_statm_rss_bytes();
    let before_hwm = proc_status_vm_hwm_bytes();

    let result = run_raw("json.get", json!({ "pointer": "/items/119999/id" }), &bytes)
        .expect("streaming json.get should succeed");
    assert_eq!(result, json!(119_999));

    let after_stream_rss = proc_statm_rss_bytes();
    let after_stream_hwm = proc_status_vm_hwm_bytes();
    let stream_rss_delta = after_stream_rss.saturating_sub(before_rss);
    let stream_hwm_delta = after_stream_hwm.saturating_sub(before_hwm);

    // Streaming pointer lookup must stay well under 2x the input size.
    assert!(
        stream_hwm_delta < input_len * 2,
        "streaming json.get peak delta ({stream_hwm_delta} B) should stay under 2x input ({} B)",
        input_len * 2
    );

    // Compare against full-tree `json.parse` on the same payload.
    let parsed = run_raw("json.parse", json!({}), &bytes).expect("full parse should succeed");
    let after_full_rss = proc_statm_rss_bytes();
    let full_rss_delta = after_full_rss.saturating_sub(after_stream_rss);
    let from_doc = run_raw(
        "json.get",
        json!({ "document": parsed, "pointer": "/items/119999/id" }),
        &[],
    )
    .expect("document json.get should succeed");
    assert_eq!(from_doc, json!(119_999));
    drop(parsed);

    assert!(
        stream_rss_delta * 4 < full_rss_delta,
        "streaming RSS delta ({stream_rss_delta} B) should be far below full-tree RSS delta ({full_rss_delta} B) on {input_len}-byte input"
    );
}
