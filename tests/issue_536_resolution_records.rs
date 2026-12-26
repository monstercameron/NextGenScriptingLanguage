//! Integration tests for issue #536: operator checkpoint resolutions are
//! recorded as structured trace events, redacted, surfaced by `StoredRecord`
//! and `show-run`, and counted in checkpoint status summaries.

#![cfg(all(
    feature = "records",
    feature = "agent-advisory",
    not(target_arch = "wasm32")
))]

use flow::agent::checkpoint::summarize;
use flow::agent::what_if_key::KEY_BYTES;
use flow::manifest::Registry;
use flow::record::{
    resolution_event, show_run_with_key, RecordStart, Recorder, RunSummary, SealKey, StoredRecord,
    RESOLUTION_EVENT, TRACE_FILE,
};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const TEST_KEY: [u8; KEY_BYTES] = [0x53; KEY_BYTES];

fn test_seal() -> SealKey<'static> {
    SealKey::Explicit(&TEST_KEY)
}

fn start_recorder(dir: &Path, registry: &Registry) -> Recorder {
    Recorder::start(RecordStart {
        directory: dir,
        program_source: b"run text.concat with parts []",
        plan: "plan",
        inputs: json!({}),
        registry,
        working_directory: dir,
        audit_key: Some(TEST_KEY),
        capability_policy_path: None,
        data_flow_policy_path: None,
        program_arguments: &[],
        allow: &[],
        what_if_fingerprint: None,
    })
    .expect("start recorder")
}

fn finish_recorder(recorder: &Recorder) {
    recorder
        .finish(&RunSummary {
            ok: true,
            exit_status: Some(0),
            error: None,
            output: Vec::new(),
        })
        .expect("finish recorder");
}

#[test]
fn record_resolution_round_trips_and_does_not_count_as_step() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(dir.path(), &registry);

    let committed = resolution_event(
        "step:deploy#1",
        Some(0),
        "committed",
        "verified charge in ledger",
        "uid:1000(alice)",
        1_700_000_001,
        Some("fp-elem-0"),
    )
    .expect("build committed resolution event");
    let retry = resolution_event(
        "step:notify#2",
        None,
        "retry",
        "timeout before request left host",
        "uid:1000(alice)",
        1_700_000_002,
        None,
    )
    .expect("build retry resolution event");

    recorder
        .record_resolution(&committed)
        .expect("record committed");
    recorder.record_resolution(&retry).expect("record retry");
    finish_recorder(&recorder);

    let stored = StoredRecord::open(dir.path()).expect("open stored record");
    assert!(
        stored.steps.is_empty(),
        "resolution events must not count as steps"
    );
    assert!(
        !stored.trace_count_mismatch,
        "resolution events must not cause trace_count_mismatch"
    );

    let events = stored.resolution_events().expect("read resolution events");
    assert_eq!(events.len(), 2);

    assert_eq!(events[0]["event"], RESOLUTION_EVENT);
    assert_eq!(events[0]["node_id"], "step:deploy#1");
    assert_eq!(events[0]["element"], 0);
    assert_eq!(events[0]["outcome"], "committed");
    assert_eq!(events[0]["reason"], "verified charge in ledger");
    assert_eq!(events[0]["operator"], "uid:1000(alice)");
    assert_eq!(events[0]["timestamp"], 1_700_000_001);
    assert_eq!(events[0]["fingerprint"], "fp-elem-0");

    assert_eq!(events[1]["event"], RESOLUTION_EVENT);
    assert_eq!(events[1]["node_id"], "step:notify#2");
    assert!(events[1].get("element").is_none());
    assert_eq!(events[1]["outcome"], "retry");
    assert_eq!(events[1]["reason"], "timeout before request left host");
    assert_eq!(events[1]["operator"], "uid:1000(alice)");
    assert_eq!(events[1]["timestamp"], 1_700_000_002);
    assert!(events[1]["fingerprint"].is_null());

    let report: Value =
        serde_json::from_str(&show_run_with_key(dir.path(), true, test_seal()).expect("show json"))
            .expect("parse show-run json");
    assert_eq!(report["record_verified"], true);
    assert_eq!(report["steps"], 0);
}

#[test]
fn show_run_omits_resolutions_when_empty_and_displays_when_present() {
    let empty_dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let empty_recorder = start_recorder(empty_dir.path(), &registry);
    finish_recorder(&empty_recorder);

    let empty_json: Value = serde_json::from_str(
        &show_run_with_key(empty_dir.path(), true, test_seal()).expect("empty show json"),
    )
    .expect("parse empty json");
    assert!(
        empty_json.get("resolutions").is_none(),
        "empty record must omit resolutions key to satisfy show-run.v1.schema.json: {empty_json}"
    );
    let empty_text =
        show_run_with_key(empty_dir.path(), false, test_seal()).expect("empty show text");
    assert!(
        !empty_text.contains("resolutions:"),
        "empty record text must not include resolutions section: {empty_text}"
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let recorder = start_recorder(dir.path(), &registry);
    let event = resolution_event(
        "step:charge#1",
        Some(1),
        "committed",
        "manual check\u{202e}ok",
        "uid:42(ops)",
        1_700_000_123,
        Some("fp-123"),
    )
    .expect("build event");
    recorder.record_resolution(&event).expect("record event");
    finish_recorder(&recorder);

    let json_out = show_run_with_key(dir.path(), true, test_seal()).expect("show json");
    let report: Value = serde_json::from_str(&json_out).expect("parse json");
    let resolutions = report["resolutions"]
        .as_array()
        .expect("resolutions array present");
    assert_eq!(resolutions.len(), 1);
    assert_eq!(resolutions[0]["node_id"], "step:charge#1");
    assert_eq!(resolutions[0]["element"], 1);
    assert_eq!(resolutions[0]["outcome"], "committed");
    assert_eq!(resolutions[0]["operator"], "uid:42(ops)");
    assert_eq!(resolutions[0]["timestamp"], 1_700_000_123);
    assert_eq!(resolutions[0]["fingerprint"], "fp-123");

    let text_out = show_run_with_key(dir.path(), false, test_seal()).expect("show text");
    assert!(text_out.contains("resolutions: 1\n"), "{text_out}");
    assert!(
        text_out.contains("committed node=step:charge#1 element=1 operator=uid:42(ops) timestamp=1700000123 fingerprint=fp-123"),
        "{text_out}"
    );
    assert!(
        !text_out.contains('\u{202e}'),
        "raw bidi override must be escaped in show-run text: {text_out:?}"
    );
    assert!(text_out.contains(r"\u{202e}"), "{text_out:?}");
}

#[test]
fn record_resolution_redacts_registered_secrets() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let secret = "super-secret-resolution-token-536";
    flow::security::secret_redactor(&registry)
        .register(secret.as_bytes(), &AtomicBool::new(false), None)
        .expect("register secret");
    let recorder = start_recorder(dir.path(), &registry);

    let event = resolution_event(
        &format!("step:{secret}"),
        Some(2),
        "committed",
        &format!("confirmed with token {secret}"),
        &format!("uid:1000({secret})"),
        1_700_000_536,
        Some(&format!("fp-{secret}")),
    )
    .expect("build event");
    recorder.record_resolution(&event).expect("record event");
    finish_recorder(&recorder);

    let raw_trace = fs::read_to_string(dir.path().join(TRACE_FILE)).expect("read trace.jsonl");
    assert!(
        !raw_trace.contains(secret),
        "secret leaked into trace.jsonl: {raw_trace}"
    );

    let stored = StoredRecord::open(dir.path()).expect("open record");
    let events = stored.resolution_events().expect("read events");
    assert_eq!(events.len(), 1);
    let serialized = serde_json::to_string(&events[0]).expect("serialize");
    assert!(
        !serialized.contains(secret),
        "secret leaked into StoredRecord::resolution_events: {serialized}"
    );
    assert!(
        events[0]["reason"].as_str().unwrap().contains("[REDACTED"),
        "expected redaction marker in reason: {}",
        events[0]["reason"]
    );

    let show_json = show_run_with_key(dir.path(), true, test_seal()).expect("show json");
    let show_text = show_run_with_key(dir.path(), false, test_seal()).expect("show text");
    assert!(
        !show_json.contains(secret),
        "secret leaked into show-run json"
    );
    assert!(
        !show_text.contains(secret),
        "secret leaked into show-run text"
    );
}

#[test]
fn record_resolution_rejects_invalid_events() {
    assert!(resolution_event("", None, "retry", "r", "uid:1", 1, None).is_err());
    assert!(resolution_event("n", None, "skip", "r", "uid:1", 1, None).is_err());
    assert!(resolution_event("n", None, "committed", "r", "   ", 1, None).is_err());

    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(dir.path(), &registry);
    let wrong_kind = json!({
        "event": "log",
        "node_id": "n",
        "outcome": "retry",
        "reason": "wrong event kind",
        "operator": "uid:1",
        "timestamp": 1,
    });
    assert!(recorder.record_resolution(&wrong_kind).is_err());
    finish_recorder(&recorder);
    let stored = StoredRecord::open(dir.path()).expect("open record");
    assert!(stored.resolution_events().expect("read events").is_empty());
}

#[test]
fn record_checkpoint_resolutions_imports_metadata_without_output_or_bindings() {
    let checkpoint = tempfile::tempdir().expect("checkpoint tempdir");
    let record_dir = tempfile::tempdir().expect("record tempdir");
    let registry = Registry::default();
    let sensitive_output = b"PRIVATE_OUTPUT_PAYLOAD_536";
    let hex_output: String = sensitive_output
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let committed_line = json!({
        "version": 1,
        "node": "step:loop#1",
        "element": 0,
        "decision": "committed",
        "reason": "verified externally",
        "actor": "uid:1000(alice)",
        "at": 1_700_000_700,
        "output": hex_output,
        "bindings": { "secret_binding": { "String": "PRIVATE_BINDING_536" } },
        "fingerprint": "fp-elem-0",
    });
    let retry_line = json!({
        "version": 1,
        "node": "step:loop#1",
        "element": 1,
        "decision": "retry",
        "reason": "safe to rerun",
        "actor": "uid:1000(alice)",
        "at": 1_700_000_701,
    });
    let content = format!(
        "{}\n{}\n",
        serde_json::to_string(&committed_line).unwrap(),
        serde_json::to_string(&retry_line).unwrap(),
    );
    fs::write(checkpoint.path().join("resolutions.jsonl"), content).expect("write resolutions");

    let recorder = start_recorder(record_dir.path(), &registry);
    let count = recorder
        .record_checkpoint_resolutions(checkpoint.path(), 1024 * 1024)
        .expect("import checkpoint resolutions");
    assert_eq!(count, 2);
    finish_recorder(&recorder);

    let raw_trace = fs::read_to_string(record_dir.path().join(TRACE_FILE)).expect("read trace");
    assert!(!raw_trace.contains(&hex_output));
    assert!(!raw_trace.contains("PRIVATE_BINDING_536"));

    let stored = StoredRecord::open(record_dir.path()).expect("open record");
    let events = stored.resolution_events().expect("read events");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["outcome"], "committed");
    assert_eq!(events[0]["element"], 0);
    assert_eq!(events[0]["fingerprint"], "fp-elem-0");
    assert_eq!(events[1]["outcome"], "retry");
    assert_eq!(events[1]["element"], 1);
    assert!(events[1]["fingerprint"].is_null());
}

#[test]
fn checkpoint_status_omits_resolutions_count_when_empty_and_reports_details_when_non_empty() {
    let checkpoint = tempfile::tempdir().expect("checkpoint tempdir");
    let journal = json!({
        "data": {
            "version": 6,
            "status": "failed",
            "completed": [],
            "in_flight": {
                "line": 2,
                "start": 0,
                "end": 1,
                "retry_safe": false,
                "step_id": "step:loop#1",
                "element_kind": "for_each",
            },
            "identity": { "mode": "finite" },
        },
    });
    fs::write(
        checkpoint.path().join("journal.json"),
        serde_json::to_vec(&journal).unwrap(),
    )
    .expect("write journal");
    let elements = [
        json!({"kind": "begin", "index": 0, "fingerprint": "fp-0", "uncertain": true}),
        json!({"kind": "begin", "index": 1, "fingerprint": "fp-1", "uncertain": true}),
        json!({"kind": "begin", "index": 2, "fingerprint": "fp-2", "uncertain": true}),
    ];
    let element_log = elements
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(checkpoint.path().join("elements.jsonl"), element_log).expect("write elements");

    let before = summarize(checkpoint.path()).expect("summarize before resolve");
    assert_eq!(before["resolutions"], json!([]));
    assert!(
        before.get("resolutions_count").is_none(),
        "empty resolutions must omit resolutions_count to satisfy checkpoint-status.v1.schema.json: {before}"
    );
    assert_eq!(before["unresolved_uncertain"].as_array().unwrap().len(), 3);

    let resolutions = [
        json!({
            "version": 1,
            "node": "step:loop#1",
            "element": 0,
            "decision": "committed",
            "reason": "effect confirmed",
            "actor": "uid:1000(bob)",
            "at": 1_700_000_800,
            "output": "",
            "bindings": {},
            "fingerprint": "fp-0",
        }),
        json!({
            "version": 1,
            "node": "step:loop#1",
            "element": 1,
            "decision": "retry",
            "reason": "effect did not run",
            "actor": "uid:1000(bob)",
            "at": 1_700_000_801,
        }),
    ];
    let resolution_log = resolutions
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(checkpoint.path().join("resolutions.jsonl"), resolution_log)
        .expect("write resolutions");

    let after = summarize(checkpoint.path()).expect("summarize after resolve");
    assert_eq!(after["resolutions_count"], 2);
    let details = after["resolutions"].as_array().expect("resolutions array");
    assert_eq!(details.len(), 2);
    assert_eq!(details[0]["decision"], "committed");
    assert_eq!(details[0]["element"], 0);
    assert_eq!(details[0]["reason"], "effect confirmed");
    assert_eq!(details[0]["actor"], "uid:1000(bob)");
    assert_eq!(details[1]["decision"], "retry");
    assert_eq!(details[1]["element"], 1);
    assert_eq!(details[1]["reason"], "effect did not run");
    assert_eq!(
        after["unresolved_uncertain"],
        json!([{ "node": "step:loop#1", "element": 2 }])
    );
}
