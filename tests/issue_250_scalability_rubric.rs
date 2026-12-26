//! End-to-end verification suite for GitHub issue #250:
//! Rubric — raise Scalability (scripting scope: large inputs, long scripts, long runs) to 8/10.
//!
//! Covers:
//! 1. Large JSON inputs (5,000+ items / 1+ MiB) via the fused stage-1 SIMD/SWAR
//!    `json.get` / `json.has` (and streaming `json.map` / `json.filter`) paths
//!    without full-tree materialization, plus strict `MAX_JSON_BYTES` (16 MiB)
//!    and `MAX_DEPTH` (128) fail-closed limits and duplicate-key rejection in
//!    unvisited sibling branches.
//! 2. `SharedValue` & `SharedBindings` O(1) `Arc::ptr_eq` sharing and
//!    copy-on-write on 1+ MiB payloads (Wave 11 #283), plus `SlotTable` /
//!    `CompiledSlot` / `BindingSlots` O(1) dense lookup and scope restoration
//!    (Wave 12 #285).
//! 3. Bounded loop iteration budgets (`DEFAULT_MAX_LOOP_ITERATIONS` and custom
//!    `RunOptions::max_loop_iterations`) and multi-hundred-step programs
//!    parsing, validating, preparing (`ExecutionPlan`), and executing swiftly.
//! 4. Bounded live-control event history ring (64) (`#[cfg(feature = "live")]`)
//!    exercised end-to-end through the `execute` CLI (`live schema`,
//!    `live serve`, `live update`, `live read /events`, `live control stop`).
//!    Note: `flow::live::state::{EventRing, GraphLiveSummary}` are `pub(crate)`
//!    and therefore tested directly inside `src/live/state.rs`; external
//!    integration tests verify the public `live` event-history contract here.
//! 5. Bounded `KeyedJoin` pending map (`#[cfg(feature = "graph")]`) including
//!    plan limit validation (`0` and `> 65_536`), FIFO 1-to-1 duplicate-key
//!    matching at the exact buffer boundary, and fail-closed overflow on both
//!    `left` and `right` sides.
//! 6. Bounded program discovery walk limits (`ProgramWalkLimits`,
//!    `walk_program_directories`, and `read_bounded_program_file`), including
//!    depth, entry, file, byte, skipped-directory, sorting, and Unix symlink
//!    cycle/escape bounds.

use flow::applets::{execute_with_context, AppletErrorKind, ExecutionContext};
use flow::ast::{SharedValue, Value};
use flow::manifest::Registry;
use flow::parser;
use flow::program_files::{
    read_bounded_program_file, walk_program_directories, ProgramWalkLimits,
    DEFAULT_DISCOVERY_MAX_DEPTH, DEFAULT_DISCOVERY_MAX_ENTRIES, DEFAULT_DISCOVERY_MAX_FILES,
    DEFAULT_DISCOVERY_MAX_FILE_BYTES, MAX_PROGRAM_FILE_BYTES,
};
use flow::runtime::{
    validate, BindingSlots, ExecutionPlan, RunOptions, SharedBindings, SlotTable,
    DEFAULT_MAX_LOOP_ITERATIONS,
};
use serde_json::{json, Map, Value as JsonValue};
use std::borrow::Cow;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ONE_MIB: usize = 1024 * 1024;
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 128;

fn json_args(value: JsonValue) -> Map<String, JsonValue> {
    value.as_object().cloned().expect("args must be an object")
}

/// Build a JSON document with `count` items and a >1 MiB wire size.
fn build_large_json_payload(count: usize, padding_len: usize) -> Vec<u8> {
    let padding = "p".repeat(padding_len);
    let mut out = String::with_capacity(count * (padding_len + 96));
    out.push_str(r#"{"meta":{"version":1,"source":"scalability-test"},"items":["#);
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        let null_field = if idx == count / 2 { "null" } else { "true" };
        out.push_str(&format!(
            r#"{{"id":{idx},"tag":"item-{idx}","flag":{null_field},"keep":{},"pad":"{padding}"}}"#,
            idx == 0 || idx + 1 == count
        ));
    }
    out.push_str(r#"],"tail":{"sentinel":"ok","count":"#);
    out.push_str(&count.to_string());
    out.push_str("}}");
    out.into_bytes()
}

fn nested_array_bytes(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 2 + 1);
    bytes.extend(std::iter::repeat_n(b'[', depth));
    bytes.push(b'0');
    bytes.extend(std::iter::repeat_n(b']', depth));
    bytes
}

#[test]
fn large_json_fused_get_and_has_with_strict_byte_and_depth_limits() {
    const ITEM_COUNT: usize = 5_500;
    let payload = build_large_json_payload(ITEM_COUNT, 192);
    assert!(
        payload.len() > ONE_MIB,
        "expected > 1 MiB JSON payload, got {} bytes",
        payload.len()
    );
    assert!(payload.len() < MAX_JSON_BYTES);

    let cwd = Path::new(".");
    let ctx = ExecutionContext::unrestricted();
    let started = Instant::now();

    // Fused stage-1 SIMD/SWAR `json.get` on raw stdin bytes.
    let first_tag = execute_with_context(
        "json.get",
        &json_args(json!({"pointer": "/items/0/tag"})),
        &payload,
        cwd,
        &ctx,
    )
    .expect("json.get first tag succeeds");
    assert_eq!(first_tag, json!("item-0"));

    let last_id = execute_with_context(
        "json.get",
        &json_args(json!({"pointer": format!("/items/{}/id", ITEM_COUNT - 1)})),
        &payload,
        cwd,
        &ctx,
    )
    .expect("json.get last id succeeds");
    assert_eq!(last_id, json!(ITEM_COUNT - 1));

    let sentinel = execute_with_context(
        "json.get",
        &json_args(json!({"pointer": "/tail/sentinel"})),
        &payload,
        cwd,
        &ctx,
    )
    .expect("json.get tail sentinel succeeds");
    assert_eq!(sentinel, json!("ok"));

    // Multi-pointer lookup skips absent and null values in a single pass.
    let multi = execute_with_context(
        "json.get",
        &json_args(json!({
            "pointers": [
                "/items/999999/id",
                format!("/items/{}/flag", ITEM_COUNT / 2),
                "/tail/count"
            ]
        })),
        &payload,
        cwd,
        &ctx,
    )
    .expect("multi-pointer json.get succeeds");
    assert_eq!(multi, json!(ITEM_COUNT));

    // `args.text` path matches raw stdin bytes.
    let text = String::from_utf8(payload.clone()).expect("payload is UTF-8");
    let from_text = execute_with_context(
        "json.get",
        &json_args(json!({"text": text, "pointer": "/tail/count"})),
        b"",
        cwd,
        &ctx,
    )
    .expect("json.get from args.text succeeds");
    assert_eq!(from_text, json!(ITEM_COUNT));

    // Zero-materialization `json.has` uses `args.path`.
    let has_null = execute_with_context(
        "json.has",
        &json_args(json!({"path": format!("/items/{}/flag", ITEM_COUNT / 2)})),
        &payload,
        cwd,
        &ctx,
    )
    .expect("json.has existing null succeeds");
    assert_eq!(has_null, json!(true));

    let has_missing = execute_with_context(
        "json.has",
        &json_args(json!({"path": "/items/999999/id"})),
        &payload,
        cwd,
        &ctx,
    )
    .expect("json.has missing succeeds");
    assert_eq!(has_missing, json!(false));

    // Streaming `json.map` projects a single field across 5,500 items without holding siblings.
    let mapped = execute_with_context(
        "json.map",
        &json_args(json!({"pointer": "/items", "select": "/id"})),
        &payload,
        cwd,
        &ctx,
    )
    .expect("streaming json.map succeeds");
    let mapped_items = mapped.as_array().expect("mapped result is array");
    assert_eq!(mapped_items.len(), ITEM_COUNT);
    assert_eq!(mapped_items[0], json!(0));
    assert_eq!(mapped_items[ITEM_COUNT - 1], json!(ITEM_COUNT - 1));

    // Streaming `json.filter` keeps only matching items and discards the rest immediately.
    let filtered = execute_with_context(
        "json.filter",
        &json_args(json!({
            "pointer": "/items",
            "where": [{"pointer": "/keep", "equals": true}]
        })),
        &payload,
        cwd,
        &ctx,
    )
    .expect("streaming json.filter succeeds");
    let kept = filtered.as_array().expect("filtered result is array");
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0]["id"], json!(0));
    assert_eq!(kept[1]["id"], json!(ITEM_COUNT - 1));

    assert!(
        started.elapsed() < Duration::from_secs(30),
        "large JSON operations took too long: {:?}",
        started.elapsed()
    );

    // Duplicate key in a skipped sibling branch still fails closed.
    let dup_sibling = format!(
        r#"{{"target":42,"pad":"{}","skipped":{{"k":1,"k":2}}}}"#,
        "x".repeat(256)
    );
    let dup_get_err = execute_with_context(
        "json.get",
        &json_args(json!({"pointer": "/target"})),
        dup_sibling.as_bytes(),
        cwd,
        &ctx,
    )
    .expect_err("duplicate key in skipped sibling must fail json.get");
    assert!(
        dup_get_err.message.contains("duplicate key"),
        "unexpected error: {dup_get_err}"
    );
    let dup_has_err = execute_with_context(
        "json.has",
        &json_args(json!({"path": "/target"})),
        dup_sibling.as_bytes(),
        cwd,
        &ctx,
    )
    .expect_err("duplicate key in skipped sibling must fail json.has");
    assert!(
        dup_has_err.message.contains("duplicate key"),
        "unexpected error: {dup_has_err}"
    );

    // Strict MAX_JSON_BYTES (16 MiB) fail-closed enforcement.
    let mut oversized = Vec::with_capacity(MAX_JSON_BYTES + 16);
    oversized.extend_from_slice(br#"{"a":""#);
    oversized.extend(std::iter::repeat_n(b'x', MAX_JSON_BYTES));
    oversized.extend_from_slice(br#""}"#);
    assert!(oversized.len() > MAX_JSON_BYTES);

    let size_get_err = execute_with_context(
        "json.get",
        &json_args(json!({"pointer": "/a"})),
        &oversized,
        cwd,
        &ctx,
    )
    .expect_err("oversized payload must fail json.get");
    assert_eq!(size_get_err.kind, AppletErrorKind::Permanent);
    assert!(
        size_get_err
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit")),
        "unexpected byte-limit error: {size_get_err}"
    );

    let size_has_err = execute_with_context(
        "json.has",
        &json_args(json!({"path": "/a"})),
        &oversized,
        cwd,
        &ctx,
    )
    .expect_err("oversized payload must fail json.has");
    assert_eq!(size_has_err.kind, AppletErrorKind::Permanent);
    assert!(
        size_has_err
            .message
            .contains(&format!("{MAX_JSON_BYTES}-byte limit")),
        "unexpected byte-limit error: {size_has_err}"
    );

    // Strict MAX_DEPTH (128) fail-closed enforcement.
    let too_deep = nested_array_bytes(MAX_JSON_DEPTH + 1);
    let depth_get_err = execute_with_context(
        "json.get",
        &json_args(json!({"pointer": ""})),
        &too_deep,
        cwd,
        &ctx,
    )
    .expect_err("over-deep payload must fail json.get");
    assert!(
        depth_get_err.message.contains("depth limit")
            || depth_get_err.message.contains("recursion limit"),
        "unexpected depth-limit error: {depth_get_err}"
    );

    let depth_has_err = execute_with_context(
        "json.has",
        &json_args(json!({"path": ""})),
        &too_deep,
        cwd,
        &ctx,
    )
    .expect_err("over-deep payload must fail json.has");
    assert!(
        depth_has_err.message.contains("depth limit")
            || depth_has_err.message.contains("recursion limit"),
        "unexpected depth-limit error: {depth_has_err}"
    );
}

#[test]
fn shared_value_and_shared_bindings_share_1mib_payloads_and_cow_on_write() {
    let payload_len = ONE_MIB + 8_192;
    let big_string = "s".repeat(payload_len);
    let big_ptr = big_string.as_ptr();
    let big_value = Value::String(big_string);
    assert!(big_value.estimated_heap_bytes() >= payload_len);

    // Wave 11 #283: SharedValue clones are O(1) Arc increments with identical pointers.
    let original = SharedValue::from(big_value);
    assert_eq!(original.strong_count(), 1);
    assert!(original.shared_bytes_estimate() >= payload_len);

    let shared_clone = original.clone();
    assert_eq!(original.strong_count(), 2);
    assert!(original.ptr_eq(&shared_clone));
    let Value::String(inner_ref) = shared_clone.as_value() else {
        panic!("expected string payload");
    };
    assert_eq!(inner_ref.as_ptr(), big_ptr);

    // Mutating through `make_mut` performs copy-on-write without touching the original handle.
    let mut cow_copy = shared_clone;
    match cow_copy.make_mut() {
        Value::String(text) => text.push('!'),
        other => panic!("expected string payload, got {other:?}"),
    }
    assert!(!original.ptr_eq(&cow_copy));
    assert_eq!(original.strong_count(), 1);
    assert_eq!(cow_copy.strong_count(), 1);
    match (original.as_value(), cow_copy.as_value()) {
        (Value::String(orig_text), Value::String(mut_text)) => {
            assert_eq!(orig_text.as_ptr(), big_ptr);
            assert_eq!(orig_text.len(), payload_len);
            assert_eq!(mut_text.len(), payload_len + 1);
            assert!(mut_text.ends_with('!'));
        }
        _ => panic!("expected string values"),
    }

    // SharedBindings: O(1) snapshot sharing and CoW map spine preserving untouched 1+ MiB payloads.
    let mut env = SharedBindings::new();
    env.insert_shared("big", original.clone());
    env.insert("counter", Value::Integer(0));
    assert_eq!(env.len(), 2);
    assert!(env.get("big").expect("big present").ptr_eq(&original));

    let snap = env.snapshot();
    assert!(env.ptr_eq(&snap));
    assert_eq!(env.map_strong_count(), 2);

    // Many mutations to a sibling key must copy only the map spine, never the 1+ MiB payload.
    let started = Instant::now();
    for step in 1..=200i64 {
        env.insert("counter", Value::Integer(step));
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "SharedBindings sibling updates took too long: {:?}",
        started.elapsed()
    );
    assert!(!env.ptr_eq(&snap));
    assert_eq!(snap.get_value("counter"), Some(&Value::Integer(0)));
    assert_eq!(env.get_value("counter"), Some(&Value::Integer(200)));
    assert!(
        env.get("big")
            .expect("big in env")
            .ptr_eq(snap.get("big").expect("big in snap")),
        "untouched 1+ MiB binding must stay Arc::ptr_eq across sibling mutations"
    );

    // `resolve_shared` returns an O(1) Arc handle clone for direct references.
    let resolved = env
        .resolve_shared(&Value::Reference("big".into()))
        .expect("resolve_shared succeeds");
    assert!(resolved.ptr_eq(&original));

    // Removing a sibling leaves the 1+ MiB payload allocation shared.
    env.remove("counter");
    assert!(!env.contains_key("counter"));
    assert!(snap.contains_key("counter"));
    assert!(env
        .get("big")
        .expect("big survives remove")
        .ptr_eq(&original));
    assert!(env.estimated_heap_bytes() >= payload_len);
}

#[test]
fn binding_slots_provide_o1_dense_lookup_borrow_and_scope_restore() {
    // Wave 12 #285: SlotTable + CompiledSlot + BindingSlots dense O(1) environment.
    let mut source = String::new();
    for idx in 0..256 {
        source.push_str(&format!("use value \"v{idx}\" as b{idx}\n"));
    }
    source.push_str("then encode b255 as json\n");
    let program = parser::parse(&source).expect("256-binding program parses");
    let table = Arc::new(SlotTable::for_program(&program));
    assert!(table.len() >= 256);

    let mut slots = BindingSlots::with_table(Arc::clone(&table));
    let payload = "z".repeat(ONE_MIB + 1_024);
    let payload_ptr = payload.as_ptr();
    let big_slot = table.get("b0").expect("b0 compiled");
    let count_slot = table.get("b1").expect("b1 compiled");
    let local_slot = table.get("b255").expect("b255 compiled");

    slots.set_slot(big_slot, Value::String(payload));
    slots.set_slot(count_slot, Value::Integer(42));
    assert_eq!(slots.len(), 2);
    assert!(slots.contains_slot(big_slot));
    assert_eq!(slots.get_slot(count_slot), Some(&Value::Integer(42)));

    // `resolve_borrowed_with_slot` borrows the 1+ MiB payload without cloning.
    let big_ref = Value::Reference("b0".into());
    match slots
        .resolve_borrowed_with_slot(&big_ref, Some(big_slot))
        .expect("borrowed slot lookup succeeds")
    {
        Cow::Borrowed(Value::String(text)) => assert_eq!(text.as_ptr(), payload_ptr),
        other => panic!("expected borrowed 1+ MiB string, got {other:?}"),
    }

    // Snapshot and restore drop loop-local slots while retaining outer updates.
    let outer_snapshot = slots.snapshot_active_slots();
    slots.set_slot(local_slot, Value::String("temp-local".into()));
    slots.set_slot(count_slot, Value::Integer(99));
    assert_eq!(slots.len(), 3);
    slots.restore_scope(&outer_snapshot);
    assert_eq!(slots.len(), 2);
    assert!(!slots.contains_slot(local_slot));
    assert_eq!(slots.get_slot(count_slot), Some(&Value::Integer(99)));

    // Exact parity with SharedBindings and BTreeMap.
    let as_shared = slots.to_shared_bindings();
    let roundtrip = BindingSlots::from_shared_bindings(&as_shared);
    assert_eq!(roundtrip.to_btree_map(), slots.to_btree_map());
    assert_eq!(
        roundtrip.get("b1"),
        Some(&Value::Integer(99)),
        "parity across SharedBindings round-trip"
    );

    // Precompiled condition evaluation agrees with typed equality and rejects mismatches.
    let eq_cond = flow::ast::Condition {
        left: Value::Reference("b1".into()),
        right: Value::Integer(99),
        negated: false,
        operator: flow::ast::ConditionOperator::Equals,
    };
    assert!(slots
        .evaluate_condition(&eq_cond, Some(count_slot), None)
        .expect("integer equality succeeds"));

    let mismatch_cond = flow::ast::Condition {
        left: Value::Reference("b1".into()),
        right: Value::String("99".into()),
        negated: false,
        operator: flow::ast::ConditionOperator::Equals,
    };
    assert!(
        slots
            .evaluate_condition(&mismatch_cond, Some(count_slot), None)
            .is_err(),
        "mismatched types must fail closed"
    );

    // Sustained dense lookups stay swift.
    let started = Instant::now();
    for i in 0..50_000i64 {
        slots.set_slot(count_slot, Value::Integer(i));
        let val = slots.get_slot(count_slot).expect("slot populated");
        assert_eq!(val, &Value::Integer(i));
    }
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "dense slot loop took too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn bounded_loop_budgets_and_multi_hundred_step_programs_run_swiftly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::from_sources(&[] as &[&str]).expect("empty registry");

    // Multi-hundred-step program parses, validates, prepares, and executes cleanly.
    const STEP_COUNT: usize = 400;
    let mut source = String::with_capacity(STEP_COUNT * 36);
    for idx in 0..STEP_COUNT {
        source.push_str(&format!("use value \"step-{idx:03}\" as v{idx:03}\n"));
    }
    source.push_str(&format!("then encode v{:03} as json\n", STEP_COUNT - 1));

    let started = Instant::now();
    let program = parser::parse(&source).expect("400-step program parses");
    validate(&program, &registry).expect("400-step program validates");
    let plan = ExecutionPlan::prepare(&program, &registry).expect("400-step plan prepares");
    let options = RunOptions::new(dir.path().to_path_buf());
    let output = plan
        .run(&registry, &options)
        .expect("400-step program runs");
    assert_eq!(
        output.output,
        format!("\"step-{:03}\"", STEP_COUNT - 1).as_bytes()
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "400-step parse/validate/run took too long: {:?}",
        started.elapsed()
    );

    // Custom loop budget enforcement: exact limit succeeds, limit - 1 fails closed.
    let loop_program =
        parser::parse("repeat 500 times\n  use value \"done\"\n").expect("loop parses");
    let allowed = RunOptions {
        max_loop_iterations: 500,
        ..RunOptions::new(dir.path().to_path_buf())
    };
    let ok = flow::runtime::run(&loop_program, &registry, &allowed)
        .expect("repeat 500 within budget of 500");
    assert_eq!(ok.output, b"done");

    let denied = RunOptions {
        max_loop_iterations: 499,
        ..RunOptions::new(dir.path().to_path_buf())
    };
    let err = match flow::runtime::run(&loop_program, &registry, &denied) {
        Ok(_) => panic!("repeat 500 must fail under budget of 499"),
        Err(error) => error,
    };
    assert!(
        format!("{err:#}").contains("budget of 499"),
        "unexpected loop budget error: {err:#}"
    );

    // Default loop iteration ceiling rejects unbounded counts before effects.
    let over_default = parser::parse(&format!(
        "repeat {} times\n  use value \"never\"\n",
        DEFAULT_MAX_LOOP_ITERATIONS + 1
    ))
    .expect("over-default loop parses");
    let default_err = match flow::runtime::run(&over_default, &registry, &options) {
        Ok(_) => panic!("repeat past DEFAULT_MAX_LOOP_ITERATIONS must fail closed"),
        Err(error) => error,
    };
    assert!(
        format!("{default_err:#}").contains(&format!("budget of {DEFAULT_MAX_LOOP_ITERATIONS}")),
        "unexpected default loop budget error: {default_err:#}"
    );
}

#[test]
fn program_discovery_walk_limits_enforce_depth_entries_files_bytes_and_skips() {
    assert_eq!(DEFAULT_DISCOVERY_MAX_DEPTH, 16);
    assert_eq!(DEFAULT_DISCOVERY_MAX_ENTRIES, 4_096);
    assert_eq!(DEFAULT_DISCOVERY_MAX_FILES, 1_024);
    assert_eq!(DEFAULT_DISCOVERY_MAX_FILE_BYTES, MAX_PROGRAM_FILE_BYTES);

    let root = tempfile::tempdir().expect("discovery root");

    // Empty root list fails closed.
    assert!(walk_program_directories(&[], true, ProgramWalkLimits::default()).is_err());

    // Nested layout with skipped directories (`target`, `node_modules`, `.hidden`).
    fs::write(root.path().join("root.program"), "use value \"r\"\n").unwrap();
    fs::create_dir_all(root.path().join("d1/d2/d3")).unwrap();
    fs::write(root.path().join("d1/a.program"), "use value \"a\"\n").unwrap();
    fs::write(root.path().join("d1/d2/b.program"), "use value \"b\"\n").unwrap();
    fs::write(root.path().join("d1/d2/d3/c.program"), "use value \"c\"\n").unwrap();
    for skipped in [".hidden", "target", "node_modules"] {
        fs::create_dir_all(root.path().join(skipped)).unwrap();
        fs::write(
            root.path().join(skipped).join("ignored.program"),
            "use value \"skip\"\n",
        )
        .unwrap();
    }

    // max_depth = 0 returns root entries only and skips special dirs.
    let depth0 = walk_program_directories(
        &[root.path().to_path_buf()],
        true,
        ProgramWalkLimits {
            max_depth: 0,
            ..ProgramWalkLimits::default()
        },
    )
    .expect("depth 0 walk succeeds");
    let rel0: Vec<&str> = depth0
        .files
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    assert_eq!(rel0, vec!["root.program"]);
    assert!(!depth0.truncated);

    // max_depth = 2 stops before d3 and returns deterministically sorted paths.
    let depth2 = walk_program_directories(
        &[root.path().to_path_buf()],
        true,
        ProgramWalkLimits {
            max_depth: 2,
            ..ProgramWalkLimits::default()
        },
    )
    .expect("depth 2 walk succeeds");
    let rel2: Vec<&str> = depth2
        .files
        .iter()
        .map(|entry| entry.relative_path.as_str())
        .collect();
    assert_eq!(
        rel2,
        vec!["d1/a.program", "d1/d2/b.program", "root.program"]
    );
    assert!(!depth2.truncated);

    // Entry and file truncation caps.
    let flat = tempfile::tempdir().expect("flat root");
    for idx in 0..20 {
        fs::write(
            flat.path().join(format!("p{idx:02}.program")),
            "use value \"ok\"\n",
        )
        .unwrap();
    }
    let capped_entries = walk_program_directories(
        &[flat.path().to_path_buf()],
        false,
        ProgramWalkLimits {
            max_entries: 6,
            max_files: 100,
            ..ProgramWalkLimits::default()
        },
    )
    .expect("entry-capped walk succeeds");
    assert!(capped_entries.truncated);
    assert_eq!(capped_entries.files.len(), 6);

    let capped_files = walk_program_directories(
        &[flat.path().to_path_buf()],
        false,
        ProgramWalkLimits {
            max_entries: 100,
            max_files: 5,
            ..ProgramWalkLimits::default()
        },
    )
    .expect("file-capped walk succeeds");
    assert!(capped_files.truncated);
    assert_eq!(capped_files.files.len(), 5);

    // Per-file byte cap rejects oversized files without quoting contents.
    let big_file = flat.path().join("oversized.program");
    let secret_marker = "NEVER_QUOTE_THIS_MARKER";
    let mut big_content = format!("use value \"{secret_marker}\"\n");
    big_content.push_str(&" ".repeat(1_024));
    fs::write(&big_file, &big_content).unwrap();
    let bounded_err = read_bounded_program_file(&big_file, 128)
        .expect_err("oversized program file must be refused");
    let err_text = format!("{bounded_err:#}");
    assert!(err_text.contains("exceeds 128 bytes"), "{err_text}");
    assert!(
        !err_text.contains(secret_marker),
        "error must not quote file contents: {err_text}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().expect("outside dir");
        let outside_file = outside.path().join("escape.program");
        fs::write(&outside_file, "use value \"outside\"\n").unwrap();

        let sym_root = tempfile::tempdir().expect("symlink test root");
        fs::write(
            sym_root.path().join("local.program"),
            "use value \"local\"\n",
        )
        .unwrap();
        let sub = sym_root.path().join("sub");
        fs::create_dir(&sub).unwrap();
        // Cycle back to the discovery root must not loop forever.
        symlink(sym_root.path(), sub.join("loop")).unwrap();
        // Escape symlink outside the discovery root must be refused cleanly.
        symlink(&outside_file, sym_root.path().join("escape.program")).unwrap();

        let walked = walk_program_directories(
            &[sym_root.path().to_path_buf()],
            true,
            ProgramWalkLimits::default(),
        )
        .expect("symlink walk finishes safely");
        assert_eq!(walked.files.len(), 1);
        assert_eq!(walked.files[0].relative_path, "local.program");
        assert!(
            walked
                .errors
                .iter()
                .any(|e| e.error.contains("escaping discovery root")),
            "expected symlink escape refusal error, got {:?}",
            walked.errors
        );
    }
}

#[cfg(feature = "graph")]
mod keyed_join_bounds {
    use flow::ast::{Invocation, Value};
    use flow::contracts::OutputType;
    use flow::graph::{
        EdgeSpec, GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan,
        GraphRunOptions, GraphSession, NodeIo, PortDelivery, PortRef, PortSchema, PortValue,
        RuntimeGraphExecutor, ValueSchema,
    };
    use flow::manifest::Registry;
    use flow::runtime::RunOptions;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn json_schema() -> ValueSchema {
        ValueSchema {
            kind: OutputType::Json,
            scalar_only: false,
            additional_properties: None,
            min_properties: None,
            max_properties: None,
            nonempty: false,
            nullable: false,
            items: None,
            min_items: None,
            fields: BTreeMap::new(),
            required: Vec::new(),
            enum_values: None,
            single_line: false,
            minimum: None,
            pattern: None,
        }
    }

    fn dummy_call(name: &str) -> Invocation {
        Invocation {
            operation: name.to_owned(),
            direct: false,
            discard_stderr: false,
            parameters: BTreeMap::new(),
            binding: None,
            cache: false,
            sensitive_binding: false,
            status_binding: None,
            result_binding: None,
            retry: None,
            timeout_ms: None,
            kill_after_ms: None,
            timeout_signal: None,
        }
    }

    struct JoinHarness {
        left: Vec<Value>,
        right: Vec<Value>,
        inner: RuntimeGraphExecutor,
    }

    impl GraphExecutor for JoinHarness {
        fn execute(
            &self,
            node: &GraphNode,
            io: &mut NodeIo,
            ctx: &GraphContext,
        ) -> anyhow::Result<()> {
            match node.id.as_str() {
                "left_src" => {
                    for record in &self.left {
                        io.emit("out", PortValue::Value(record.clone()))?;
                    }
                    Ok(())
                }
                "right_src" => {
                    for record in &self.right {
                        io.emit("out", PortValue::Value(record.clone()))?;
                    }
                    Ok(())
                }
                _ => self.inner.execute(node, io, ctx),
            }
        }
    }

    fn make_record(id: i64, tag: &str) -> Value {
        Value::Record(BTreeMap::from([
            ("id".to_owned(), Value::Integer(id)),
            ("tag".to_owned(), Value::String(tag.to_owned())),
        ]))
    }

    fn keyed_join_plan(max_pending_per_side: usize) -> GraphPlan {
        let mut plan = GraphPlan::new("keyed_join_bounds");
        plan.add_node(GraphNode::applet(
            "left_src",
            dummy_call("left_src"),
            BTreeMap::new(),
            BTreeMap::from([("out".to_owned(), PortSchema::records(json_schema()))]),
        ))
        .expect("add left_src");
        plan.add_node(GraphNode::applet(
            "right_src",
            dummy_call("right_src"),
            BTreeMap::new(),
            BTreeMap::from([("out".to_owned(), PortSchema::records(json_schema()))]),
        ))
        .expect("add right_src");
        plan.add_node(GraphNode {
            id: "join".to_owned(),
            kind: GraphNodeKind::KeyedJoin {
                key_pointer: "/id".to_owned(),
                max_pending_per_side,
            },
            inputs: BTreeMap::from([
                ("left".to_owned(), PortSchema::records(json_schema())),
                ("right".to_owned(), PortSchema::records(json_schema())),
            ]),
            outputs: BTreeMap::from([(
                "joined".to_owned(),
                PortSchema {
                    schema: json_schema(),
                    delivery: PortDelivery::Records,
                    sensitivity: flow::contracts::Sensitivity::Unknown,
                    required: false,
                    pointer: None,
                    encoding: None,
                },
            )]),
            events: BTreeMap::new(),
            line: None,
        })
        .expect("add join");
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("left_src", "out"),
            PortRef::new("join", "left"),
            32,
        ));
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("right_src", "out"),
            PortRef::new("join", "right"),
            32,
        ));
        plan
    }

    fn run_join(
        max_pending_per_side: usize,
        left: Vec<Value>,
        right: Vec<Value>,
    ) -> anyhow::Result<Vec<Value>> {
        let dir = tempfile::tempdir().expect("tempdir");
        let plan = keyed_join_plan(max_pending_per_side);
        let executor = Arc::new(JoinHarness {
            left,
            right,
            inner: RuntimeGraphExecutor::new(
                Registry::default(),
                RunOptions::new(dir.path().to_path_buf()),
            ),
        });
        let options = GraphRunOptions {
            deadline: Some(Instant::now() + Duration::from_secs(15)),
            ..GraphRunOptions::default()
        };
        let session = GraphSession::start(plan, executor, options)?;
        let result = session.run_to_completion()?;
        Ok(result
            .outputs
            .into_iter()
            .filter_map(|env| match env.payload {
                PortValue::Value(value) => Some(value),
                PortValue::Bytes(_) => None,
            })
            .collect())
    }

    #[test]
    fn keyed_join_validates_bounds_matches_fifo_and_fails_closed_on_overflow() {
        // Static validation rejects 0 and > 65_536.
        assert!(keyed_join_plan(0).validate().is_err());
        assert!(keyed_join_plan(65_537).validate().is_err());
        assert!(keyed_join_plan(65_536).validate().is_ok());

        // Exact pending boundary succeeds with FIFO 1-to-1 matching on duplicate keys.
        let left = vec![
            make_record(1, "l1"),
            make_record(1, "l2"),
            make_record(2, "l3"),
            make_record(3, "l4"),
        ];
        let right = vec![
            make_record(1, "r1"),
            make_record(2, "r2"),
            make_record(3, "r3"),
            make_record(1, "r4"),
        ];
        let joined = run_join(4, left, right).expect("exact-limit join succeeds");
        assert_eq!(joined.len(), 4);

        let mut pairs: Vec<(i64, String, String)> = joined
            .into_iter()
            .map(|entry| {
                let Value::Record(fields) = entry else {
                    panic!("expected joined record");
                };
                let Value::Integer(key) = fields["key"] else {
                    panic!("expected integer key");
                };
                let Value::Record(l) = &fields["left"] else {
                    panic!("expected left record");
                };
                let Value::Record(r) = &fields["right"] else {
                    panic!("expected right record");
                };
                let Value::String(lt) = &l["tag"] else {
                    panic!("expected left tag");
                };
                let Value::String(rt) = &r["tag"] else {
                    panic!("expected right tag");
                };
                (key, lt.clone(), rt.clone())
            })
            .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (1, "l1".into(), "r1".into()),
                (1, "l2".into(), "r4".into()),
                (2, "l3".into(), "r2".into()),
                (3, "l4".into(), "r3".into()),
            ]
        );

        // Overflow on left side fails closed with an explicit error.
        let overflow_left = (0..4).map(|i| make_record(i, "l")).collect();
        let err_left = run_join(3, overflow_left, Vec::new())
            .expect_err("left pending overflow must fail closed");
        let msg_left = format!("{err_left:#}");
        assert!(
            msg_left.contains("left pending buffer overflow (limit 3)"),
            "unexpected left overflow error: {msg_left}"
        );

        // Overflow on right side fails closed with an explicit error.
        let overflow_right = (0..4).map(|i| make_record(i, "r")).collect();
        let err_right = run_join(3, Vec::new(), overflow_right)
            .expect_err("right pending overflow must fail closed");
        let msg_right = format!("{err_right:#}");
        assert!(
            msg_right.contains("right pending buffer overflow (limit 3)"),
            "unexpected right overflow error: {msg_right}"
        );
    }
}

#[cfg(feature = "live")]
mod live_event_ring_bounds {
    use serde_json::Value as JsonValue;
    use std::io::{BufRead, BufReader};
    use std::path::Path;
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn execute(args: &[&str], cwd: &Path) -> Output {
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .args(args)
            .current_dir(cwd)
            .env_remove("EXECUTE_MODELS_OFFLINE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("invoke execute binary")
    }

    fn parse_stdout_json(output: &Output) -> JsonValue {
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "expected JSON stdout ({error}); stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    struct LiveServerGuard {
        child: Child,
        socket: std::path::PathBuf,
    }

    impl Drop for LiveServerGuard {
        fn drop(&mut self) {
            if self.child.try_wait().ok().flatten().is_none() {
                let socket_str = self.socket.to_string_lossy().into_owned();
                let _ = Command::new(env!("CARGO_BIN_EXE_execute"))
                    .args(["live", "control", "stop", "--socket", socket_str.as_str()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    #[test]
    fn live_control_event_history_ring_is_bounded_at_64() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Schema advertises the 64-entry event history bound.
        let schema_out = execute(&["live", "schema"], dir.path());
        assert!(schema_out.status.success(), "{:?}", schema_out.stderr);
        let schema = parse_stdout_json(&schema_out);
        assert_eq!(schema["limits"]["event_history"], serde_json::json!(64));

        // Start a real paused live session and drive > 64 mutations through it.
        let program_path = dir.path().join("counter.program");
        std::fs::write(&program_path, "use value \"idle\"\n").unwrap();
        let socket = dir.path().join("live.sock");
        let socket_str = socket.to_string_lossy().into_owned();
        let program_str = program_path.to_string_lossy().into_owned();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("restrict live socket directory permissions to 0700");
        }
        let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
            .args([
                "live",
                "serve",
                program_str.as_str(),
                "--socket",
                socket_str.as_str(),
                "--paused",
                "--allow-unauthenticated",
            ])
            .current_dir(dir.path())
            .env_remove("EXECUTE_MODELS_OFFLINE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn live serve");

        let stdout_pipe = child.stdout.take().expect("stdout pipe");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout_pipe).lines().map_while(Result::ok) {
                if line.contains("\"event\":\"ready\"") {
                    let _ = tx.send(line);
                    break;
                }
            }
        });
        let _guard = LiveServerGuard {
            child,
            socket: socket.clone(),
        };

        rx.recv_timeout(Duration::from_secs(15))
            .expect("live serve did not emit ready event");

        // 1 create + 89 updates = 90 mutations (> 64 ring capacity).
        let create = execute(
            &[
                "live",
                "create",
                "/user/counter",
                "--json",
                "0",
                "--socket",
                socket_str.as_str(),
            ],
            dir.path(),
        );
        assert!(create.status.success(), "{:?}", parse_stdout_json(&create));

        for step in 1..90u64 {
            let value = step.to_string();
            let update = execute(
                &[
                    "live",
                    "update",
                    "/user/counter",
                    "--json",
                    value.as_str(),
                    "--socket",
                    socket_str.as_str(),
                ],
                dir.path(),
            );
            assert!(
                update.status.success(),
                "update {step} failed: {}",
                String::from_utf8_lossy(&update.stdout)
            );
        }

        let read_events = execute(
            &["live", "read", "/events", "--socket", socket_str.as_str()],
            dir.path(),
        );
        assert!(read_events.status.success());
        let reply = parse_stdout_json(&read_events);
        assert_eq!(reply["ok"], serde_json::json!(true));
        let final_revision = reply["revision"]
            .as_u64()
            .expect("reply carries numeric revision");
        assert!(
            final_revision >= 90,
            "expected at least 90 revisions, got {final_revision}"
        );
        let events = reply["result"]
            .as_array()
            .expect("events result is an array");
        assert_eq!(events.len(), 64, "event history ring must cap at 64");

        let expected_first = final_revision - 63;
        for (offset, entry) in events.iter().enumerate() {
            assert_eq!(
                entry["revision"].as_u64(),
                Some(expected_first + offset as u64),
                "ring entries must be contiguous newest 64 revisions"
            );
        }
    }
}
