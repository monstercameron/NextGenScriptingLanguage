use flow::applets::{execute_in_cwd, AppletError};
use flow::manifest::Registry;
use flow::parser;
use flow::runtime::{self, RunOptions};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn cwd() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn outcome(result: Result<Value, AppletError>) -> Result<Value, (String, String)> {
    result.map_err(|error| (error.code.to_owned(), error.message))
}

fn run_both(
    operation: &str,
    document: &Value,
    mut args: Map<String, Value>,
) -> (
    Result<Value, (String, String)>,
    Result<Value, (String, String)>,
) {
    let dir = cwd();
    let bytes = serde_json::to_vec(document).expect("document serializes to JSON");
    let owned = outcome(execute_in_cwd(operation, &args, &bytes, &dir));
    args.insert("document".to_owned(), document.clone());
    let borrowed = outcome(execute_in_cwd(operation, &args, &[], &dir));
    (owned, borrowed)
}

fn assert_same(operation: &str, document: &Value, args: Value) -> Result<Value, (String, String)> {
    let args = args.as_object().cloned().expect("args must be an object");
    let (owned, borrowed) = run_both(operation, document, args.clone());
    assert_eq!(
        owned, borrowed,
        "{operation} owned vs borrowed mismatch for args={args:?}"
    );
    owned
}

fn run_typed_program(source: &str, input: &[u8]) -> Value {
    let dir = cwd();
    let registry = Registry::from_bundled(&dir.join("manifests")).expect("bundled registry");
    let program = parser::parse(source).expect("program parses");
    let options = RunOptions::new(dir);
    let result = runtime::run_with_context(
        &program,
        &registry,
        &options,
        Default::default(),
        input.to_vec(),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("program runs successfully");
    serde_json::from_slice(&result.output).expect("program output is valid JSON")
}

#[test]
fn json_get_pointers_owned_matches_borrowed_across_edge_cases() {
    let large = "p".repeat(128 * 1024);
    let document = serde_json::json!({
        "a": {"nested": [10, {"payload": large.clone()}]},
        "n": null,
        "a/b": {"c~d": {"ok": true}},
        "items": [1, 2, 3],
    });
    let fallback = serde_json::json!({"fallback": [1, 2]});

    let cases = [
        serde_json::json!({"pointers": ["/a/nested/1/payload"]}),
        serde_json::json!({"pointers": ["/a", "/a"]}),
        serde_json::json!({"pointers": ["/missing", "/n", "/a/nested/1/payload", "/a/nested/1/payload"]}),
        serde_json::json!({"pointers": ["/n", "/n"]}),
        serde_json::json!({"pointers": ["/n", "/n"], "default": fallback}),
        serde_json::json!({"pointers": ["/missing", "/missing"]}),
        serde_json::json!({"pointers": ["/missing", "/missing"], "default": fallback}),
        serde_json::json!({"pointers": ["/a~1b/c~0d/ok", "/a"]}),
        serde_json::json!({"pointers": ["/items/name", "/items/-", "/items/1"]}),
        serde_json::json!({"pointers": ["/items/01", "/a"]}),
        serde_json::json!({"pointers": ["/a", "/items/01"]}),
        serde_json::json!({"pointers": ["", "/a"]}),
        serde_json::json!({"pointers": []}),
        serde_json::json!({"pointers": [], "default": fallback}),
        serde_json::json!({"pointers": ["/n", "/items/01"], "default": fallback}),
    ];

    for args in cases {
        let _ = assert_same("json.get", &document, args);
    }

    let got = assert_same(
        "json.get",
        &document,
        serde_json::json!({"pointers": ["/missing", "/n", "/a/nested/1/payload", "/a"]}),
    )
    .expect("large payload found");
    assert_eq!(got, Value::String(large));
}

#[test]
fn json_map_and_filter_owned_match_borrowed_and_typed_paths() {
    let large = "m".repeat(64 * 1024);
    let document = serde_json::json!({
        "items": [
            {"id": 1, "keep": true, "nested": {"payload": large.clone(), "tags": ["x", "y"]}},
            {"id": 2, "keep": false, "nested": {"payload": null, "tags": []}},
            {"id": 3, "keep": true, "nested": {"tags": ["z"]}},
        ],
        "not_array": 42
    });
    let bytes = serde_json::to_vec(&document).expect("document serializes");
    let fallback = serde_json::json!({"missing": true});

    for args in [
        serde_json::json!({"pointer": "/items", "select": "/nested/payload", "default": fallback}),
        serde_json::json!({"pointer": "/items", "select": "/nested/payload"}),
        serde_json::json!({"pointer": "/items", "select": ""}),
        serde_json::json!({"pointer": "/items", "select": "/nested/tags/0", "default": "none"}),
        serde_json::json!({"pointer": "/items", "select": "/nested/tags/01", "default": "none"}),
        serde_json::json!({"pointer": "/not_array", "select": "/id"}),
        serde_json::json!({"pointer": "/missing", "select": "/id"}),
    ] {
        let _ = assert_same("json.map", &document, args);
    }

    for args in [
        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/keep", "equals": true}]}),
        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/nested/payload", "exists": true}]}),
        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/nested/payload", "not_equals": null}]}),
        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/nested/tags", "type": "array"}]}),
        serde_json::json!({"pointer": "/items", "where": []}),
        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/nested/tags/01", "exists": true}]}),
        serde_json::json!({"pointer": "/not_array", "where": []}),
    ] {
        let _ = assert_same("json.filter", &document, args);
    }

    let mapped_owned = assert_same(
        "json.map",
        &document,
        serde_json::json!({"pointer": "/items", "select": "/nested/payload", "default": "fallback"}),
    )
    .expect("map succeeds");
    let mapped_typed = run_typed_program(
        "then parse json as document\nrun json.map with document document and pointer \"/items\" and select \"/nested/payload\" and default \"fallback\" as out\nthen encode out as json\n",
        &bytes,
    );
    assert_eq!(mapped_owned, mapped_typed);

    let filtered_owned = assert_same(
        "json.filter",
        &document,
        serde_json::json!({"pointer": "/items", "where": [{"pointer": "/keep", "equals": true}]}),
    )
    .expect("filter succeeds");
    let filtered_typed = run_typed_program(
        "then parse json as document\nrun json.filter with document document and pointer \"/items\" and where [{\"pointer\":\"/keep\",\"equals\":true}] as out\nthen encode out as json\n",
        &bytes,
    );
    assert_eq!(filtered_owned, filtered_typed);
}

#[test]
fn json_pick_and_omit_owned_match_borrowed_with_duplicates_and_large_payloads() {
    let large = "k".repeat(128 * 1024);
    let document = serde_json::json!({
        "nested": {"arr": [1, {"x": true}], "payload": large},
        "drop": "bye",
        "keep": {"a": 1, "b": 2},
        "empty": null
    });

    for args in [
        serde_json::json!({"keys": ["nested", "nested", "missing", "empty"]}),
        serde_json::json!({"keys": ["missing", "missing"]}),
        serde_json::json!({"keys": []}),
        serde_json::json!({"keys": ["nested", 123]}),
        serde_json::json!({"keys": "nested"}),
    ] {
        let _ = assert_same("json.pick", &document, args.clone());
        let _ = assert_same("json.omit", &document, args);
    }

    let _ = assert_same(
        "json.pick",
        &serde_json::json!([1, 2]),
        serde_json::json!({"keys": ["a"]}),
    );
    let _ = assert_same(
        "json.omit",
        &serde_json::json!([1, 2]),
        serde_json::json!({"keys": ["a"]}),
    );
}

#[test]
fn json_unique_group_and_sort_by_owned_match_borrowed_and_preserve_large_values() {
    let large_a = "a".repeat(64 * 1024);
    let large_b = "b".repeat(64 * 1024);
    let large_c = "c".repeat(64 * 1024);
    let document = serde_json::json!([
        {"meta": {"key": "b", "num": 2}, "payload": large_b, "tags": [1, 2]},
        {"meta": {"key": "a", "num": 1}, "payload": large_a, "tags": [3]},
        {"meta": {"key": "b", "num": 2.0}, "payload": large_c, "tags": [4, 5]},
        {"meta": {"key": "a", "num": 10}, "payload": "small", "tags": []},
    ]);

    for (operation, cases) in [
        (
            "json.unique_by",
            vec![
                serde_json::json!({"pointer": "/meta/key"}),
                serde_json::json!({"pointer": "/meta/num"}),
                serde_json::json!({"pointer": "/missing"}),
                serde_json::json!({"pointer": "/tags/01"}),
            ],
        ),
        (
            "json.group_by",
            vec![
                serde_json::json!({"pointer": "/meta/key"}),
                serde_json::json!({"pointer": "/meta/num"}),
                serde_json::json!({"pointer": "/missing"}),
                serde_json::json!({"pointer": "/tags/01"}),
            ],
        ),
        (
            "json.sort_by",
            vec![
                serde_json::json!({"pointer": "/meta/key"}),
                serde_json::json!({"pointer": "/meta/num", "numeric": true}),
                serde_json::json!({"pointer": "/meta/key", "numeric": true}),
                serde_json::json!({"pointer": "/meta/num", "numeric": false}),
                serde_json::json!({"pointer": "/missing"}),
                serde_json::json!({"pointer": "/tags/01"}),
            ],
        ),
    ] {
        for args in cases {
            let _ = assert_same(operation, &document, args);
        }
        let _ = assert_same(
            operation,
            &serde_json::json!({"not": "an array"}),
            serde_json::json!({"pointer": "/k"}),
        );
    }

    let unique = assert_same(
        "json.unique_by",
        &document,
        serde_json::json!({"pointer": "/meta/key"}),
    )
    .expect("unique_by succeeds");
    assert_eq!(unique.as_array().map(Vec::len), Some(2));
    assert_eq!(unique[0]["payload"], Value::String("b".repeat(64 * 1024)));
    assert_eq!(unique[1]["payload"], Value::String("a".repeat(64 * 1024)));
}
