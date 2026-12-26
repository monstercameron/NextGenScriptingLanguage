//! Integration tests for issue #373: model decisions are recorded as redacted,
//! MAC-sealed `model_decision` trace events, read back through
//! `StoredRecord::model_decision_events()`, rendered by `show-run`, and backed
//! by complete `llm.ask` / `llm.extract` manifest contracts.

#![cfg(feature = "records")]

use flow::manifest::Registry;
use flow::record::{
    model_decision_event, model_request_sha256, show_run_with_key, ModelDecisionRequest,
    RecordStart, Recorder, RunSummary, SealKey, StoredRecord, MODEL_DECISION_EVENT, TRACE_FILE,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

const TEST_KEY: [u8; 32] = [0x37; 32];

fn test_seal() -> SealKey<'static> {
    SealKey::Explicit(&TEST_KEY)
}

fn start_recorder(dir: &Path, registry: &Registry) -> Recorder {
    Recorder::start(RecordStart {
        directory: dir,
        program_source: b"run text.concat with parts []\n",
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

fn finish_ok(recorder: &Recorder) {
    recorder
        .finish(&RunSummary {
            ok: true,
            exit_status: Some(0),
            error: None,
            output: Vec::new(),
        })
        .expect("finish recorder");
}

fn classify_result(label: &str, confidence_percent: u8, accepted: bool) -> Value {
    json!({
        "protocol": "execute.model/1",
        "provider": "jev",
        "model": "jev-classifier-1",
        "kind": "classify",
        "transport": "fixture",
        "usage": {
            "input_tokens": 100,
            "output_tokens": 5,
            "total_tokens": 105
        },
        "label": label,
        "confidence_percent": confidence_percent,
        "accepted": accepted,
        "reasoning": "must never appear in trace"
    })
}

#[test]
fn empty_record_omits_model_decisions_text_and_keeps_schema_array() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(dir.path(), &registry);
    finish_ok(&recorder);

    let stored = StoredRecord::open(dir.path()).expect("open stored record");
    assert!(stored.model_decisions.is_empty());
    assert!(stored
        .model_decision_events()
        .expect("read model_decision_events")
        .is_empty());

    let text = show_run_with_key(dir.path(), false, test_seal()).expect("show-run text");
    assert!(
        !text.contains("model decisions:"),
        "empty record must omit model decisions text section: {text}"
    );

    let json_text = show_run_with_key(dir.path(), true, test_seal()).expect("show-run json");
    let report: Value = serde_json::from_str(&json_text).expect("parse show-run json");
    assert_eq!(report["protocol"], "execute.show-run/1");
    assert_eq!(report["record_verified"], true);
    assert_eq!(
        report["model_decisions"],
        json!([]),
        "show-run.v1.schema.json requires model_decisions array"
    );
}

#[test]
fn model_decisions_round_trip_are_not_steps_and_are_sealed_by_record_mac() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(dir.path(), &registry);

    let labels = vec!["approve".to_owned(), "escalate".to_owned()];
    let classify_req = ModelDecisionRequest {
        kind: "classify",
        model: "jev-classifier-1",
        labels: &labels,
        levels: &[],
        minimum: 80,
    };
    let classify_ev = model_decision_event(&classify_result("approve", 92, true), &classify_req)
        .expect("classify event");

    let judge_req = ModelDecisionRequest {
        kind: "judge",
        model: "jev-judge-1",
        labels: &[],
        levels: &[],
        minimum: 75,
    };
    let judge_ev = model_decision_event(
        &json!({
            "protocol": "execute.model/1",
            "provider": "jev",
            "model": "jev-judge-1",
            "kind": "judge",
            "transport": "https",
            "usage": {"input_tokens": 12, "output_tokens": 2, "total_tokens": 14},
            "decision": false,
            "confidence_percent": 60,
            "accepted": false
        }),
        &judge_req,
    )
    .expect("judge event");

    let levels = vec!["low".to_owned(), "mid".to_owned(), "high".to_owned()];
    let score_req = ModelDecisionRequest {
        kind: "score",
        model: "jev-score-1",
        labels: &[],
        levels: &levels,
        minimum: 70,
    };
    let score_ev = model_decision_event(
        &json!({
            "protocol": "execute.model/1",
            "provider": "jev",
            "model": "jev-score-1",
            "kind": "score",
            "transport": "http_loopback",
            "usage": {"input_tokens": 20, "output_tokens": 3, "total_tokens": 23},
            "score": 1.5,
            "confidence_percent": 80,
            "accepted": true
        }),
        &score_req,
    )
    .expect("score event");

    let llm_req = ModelDecisionRequest {
        kind: "generate",
        model: "gpt-6-luna",
        labels: &[],
        levels: &[],
        minimum: 0,
    };
    let llm_ev = json!({
        "event": MODEL_DECISION_EVENT,
        "applet": "llm.ask",
        "model_id": "gpt-6-luna",
        "operation": "generate",
        "transport": "fixture",
        "fixture_used": true,
        "tokens": 42,
        "latency_ms": 17,
        "request_sha256": model_request_sha256(&llm_req)
    });

    let extract_req = ModelDecisionRequest {
        kind: "extract",
        model: "gpt-6-luna",
        labels: &[],
        levels: &[],
        minimum: 0,
    };
    let extract_ev = json!({
        "event": MODEL_DECISION_EVENT,
        "applet": "llm.extract",
        "model_id": "gpt-6-luna",
        "operation": "extract",
        "transport": "https",
        "fixture_used": false,
        "tokens": 88,
        "latency_ms": 120,
        "request_sha256": model_request_sha256(&extract_req)
    });

    for event in [&classify_ev, &judge_ev, &score_ev, &llm_ev, &extract_ev] {
        recorder
            .record_model_decision(event)
            .expect("record model_decision");
    }
    finish_ok(&recorder);

    let stored = StoredRecord::open(dir.path()).expect("open stored record");
    assert!(
        stored.steps.is_empty(),
        "model_decision events must not count as steps"
    );
    assert!(
        !stored.trace_count_mismatch,
        "model_decision events must not cause trace_count_mismatch"
    );
    let events = stored
        .model_decision_events()
        .expect("read model_decision_events");
    assert_eq!(events.len(), 5);
    assert_eq!(events, stored.model_decisions);
    assert_eq!(events[0]["label"], "approve");
    assert_eq!(events[1]["decision"], false);
    assert_eq!(events[2]["score"], 1.5);
    assert_eq!(events[3]["applet"], "llm.ask");
    assert_eq!(events[3]["fixture_used"], true);
    assert_eq!(events[3]["tokens"], 42);
    assert_eq!(events[3]["latency_ms"], 17);
    assert_eq!(events[4]["applet"], "llm.extract");
    assert_eq!(events[4]["operation"], "extract");
    assert_eq!(events[4]["fixture_used"], false);

    let text = show_run_with_key(dir.path(), false, test_seal()).expect("show-run text");
    assert!(text.contains("model decisions: 5"), "{text}");
    assert!(text.contains("label approve of 2 labels"), "{text}");
    assert!(text.contains("decision false"), "{text}");
    assert!(text.contains("score 1.5"), "{text}");
    assert!(text.contains("applet llm.ask"), "{text}");
    assert!(text.contains("operation generate"), "{text}");
    assert!(text.contains("fixture true"), "{text}");
    assert!(text.contains("latency 17 ms"), "{text}");
    assert!(text.contains("applet llm.extract"), "{text}");
    assert!(
        !text.contains("score unknown"),
        "generation/extraction events must not render as score unknown: {text}"
    );
    assert!(
        !text.contains("must never appear in trace"),
        "provider free text must not leak: {text}"
    );

    let report: Value =
        serde_json::from_str(&show_run_with_key(dir.path(), true, test_seal()).expect("json"))
            .expect("parse json");
    assert_eq!(report["record_verified"], true);
    assert_eq!(report["steps"], 0);
    assert_eq!(report["model_decisions"].as_array().unwrap().len(), 5);

    // Tampering with trace.jsonl must break record_mac verification.
    let trace_path = dir.path().join(TRACE_FILE);
    let trace = fs::read_to_string(&trace_path).expect("read trace");
    fs::write(&trace_path, trace.replace("\"approve\"", "\"escalate\"")).expect("tamper trace");
    let tampered: Value =
        serde_json::from_str(&show_run_with_key(dir.path(), true, test_seal()).expect("json"))
            .expect("parse tampered json");
    assert_eq!(
        tampered["record_verified"], false,
        "editing a model_decision event in trace.jsonl must break record_mac"
    );
}

#[test]
fn record_model_decision_redacts_secrets_in_free_text_fields_and_escapes_terminal_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let secret = "sk-issue-373-secret-token";
    flow::security::secret_redactor(&registry)
        .register(secret.as_bytes(), &AtomicBool::new(false), None)
        .expect("register secret");
    let recorder = start_recorder(dir.path(), &registry);

    let event = json!({
        "event": MODEL_DECISION_EVENT,
        "applet": format!("llm.ask-{secret}"),
        "model": format!("model-{secret}"),
        "model_id": format!("model-id-{secret}"),
        "operation": format!("op-{secret}"),
        "label": format!("label-{secret}\u{202e}"),
        "decision": format!("decision-{secret}"),
        "endpoint": format!("https://example.invalid/{secret}"),
        "reason": format!("reason-{secret}"),
        "transport": "fixture",
        "fixture_used": true,
        "tokens": 11,
        "latency_ms": 5,
        "request_sha256": "0".repeat(64)
    });
    recorder
        .record_model_decision(&event)
        .expect("record redacted event");
    finish_ok(&recorder);

    let raw_trace = fs::read_to_string(dir.path().join(TRACE_FILE)).expect("read trace");
    assert!(
        !raw_trace.contains(secret),
        "secret leaked into trace.jsonl"
    );

    let stored = StoredRecord::open(dir.path()).expect("open record");
    let events = stored.model_decision_events().expect("read events");
    assert_eq!(events.len(), 1);
    for field in [
        "applet",
        "model",
        "model_id",
        "operation",
        "label",
        "decision",
        "endpoint",
        "reason",
    ] {
        let value = events[0][field].as_str().expect("string field");
        assert!(!value.contains(secret), "secret leaked in field {field}");
        assert!(
            value.contains("[REDACTED"),
            "expected redaction marker in {field}: {value}"
        );
    }

    let show_json = show_run_with_key(dir.path(), true, test_seal()).expect("show-run json");
    let show_text = show_run_with_key(dir.path(), false, test_seal()).expect("show-run text");
    assert!(
        !show_json.contains(secret),
        "secret leaked in show-run json"
    );
    assert!(
        !show_text.contains(secret),
        "secret leaked in show-run text"
    );
    assert!(
        !show_text.contains('\u{202e}'),
        "raw bidi override must be escaped in show-run text"
    );
}

#[test]
fn invalid_model_decision_events_are_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(dir.path(), &registry);

    for bad in [
        json!({"event": "step"}),
        json!({"event": "log", "level": "info", "message": "not a decision"}),
        json!({"kind": "classify"}),
    ] {
        assert!(
            recorder.record_model_decision(&bad).is_err(),
            "expected rejection for {bad}"
        );
    }
    finish_ok(&recorder);

    let stored = StoredRecord::open(dir.path()).expect("open record");
    assert!(stored
        .model_decision_events()
        .expect("read events")
        .is_empty());

    let labels = vec!["yes".to_owned(), "no".to_owned()];
    let req = ModelDecisionRequest {
        kind: "classify",
        model: "jev-1",
        labels: &labels,
        levels: &[],
        minimum: 80,
    };
    assert!(model_decision_event(&classify_result("maybe", 95, true), &req).is_none());
    assert!(model_decision_event(&classify_result("yes", 79, true), &req).is_none());
    assert!(model_decision_event(&classify_result("yes", 101, true), &req).is_none());
    let mut bad_transport = classify_result("yes", 90, true);
    bad_transport["transport"] = json!("unknown");
    assert!(model_decision_event(&bad_transport, &req).is_none());
    let mut bad_provider = classify_result("yes", 90, true);
    bad_provider["provider"] = json!("openai");
    assert!(model_decision_event(&bad_provider, &req).is_none());
}

#[test]
fn llm_ask_and_extract_manifests_preserve_contracts_parity_and_surface() {
    let surface: Value = serde_json::from_str(include_str!("fixtures/applet-surface.json"))
        .expect("parse applet-surface.json");

    for (name, raw) in [
        ("llm.ask", include_str!("../manifests/llm.ask.json")),
        ("llm.extract", include_str!("../manifests/llm.extract.json")),
    ] {
        let manifest: Value = serde_json::from_str(raw).expect("parse manifest");
        assert_eq!(manifest["name"], name);
        let desc = manifest["description"].as_str().expect("description");
        assert!(desc.contains("env_file"), "{name} description: {desc}");
        assert!(desc.contains("fixture"), "{name} description: {desc}");
        assert!(
            desc.contains("model endpoint"),
            "{name} description: {desc}"
        );

        let caps: BTreeSet<&str> = manifest["contract"]["capabilities"]
            .as_array()
            .expect("capabilities array")
            .iter()
            .map(|v| v.as_str().expect("cap string"))
            .collect();
        let effs: BTreeSet<&str> = manifest["contract"]["effects"]
            .as_array()
            .expect("effects array")
            .iter()
            .map(|v| v.as_str().expect("eff string"))
            .collect();
        for required in ["process.exec", "filesystem.read", "network.connect"] {
            assert!(
                caps.contains(required),
                "{name} missing capability {required}"
            );
        }
        for required in ["filesystem.read", "network.connect"] {
            assert!(effs.contains(required), "{name} missing effect {required}");
        }
        assert!(
            effs.is_subset(&caps),
            "{name} effects {effs:?} must be subset of capabilities {caps:?}"
        );

        let params = manifest["parameters"].as_object().expect("parameters");
        let inputs = manifest["contract"]["ports"]["inputs"]
            .as_object()
            .expect("ports.inputs");
        let param_keys: BTreeSet<&str> = params.keys().map(String::as_str).collect();
        let mut input_keys: BTreeSet<&str> = inputs.keys().map(String::as_str).collect();
        if manifest["accepts_stdin"] == true {
            assert!(
                input_keys.remove("stdin"),
                "{name} accepts_stdin must declare stdin input port"
            );
        }
        assert_eq!(
            param_keys, input_keys,
            "{name} parameters and contract.ports.inputs must match 1:1"
        );

        let surface_params = surface[name].as_object().expect("surface entry");
        for (param, expected_type) in surface_params {
            let actual = params
                .get(param)
                .unwrap_or_else(|| panic!("{name} removed surface parameter {param}"));
            assert_eq!(
                &actual["type"], expected_type,
                "{name} changed type of surface parameter {param}"
            );
        }
    }
}
