//! Integration tests for issue #544: combining run records (`--record`),
//! checkpoints (`--checkpoint` / `resume`), and live-control session metadata
//! (`--control`). Covers initial checkpointed records, resumed record linkage,
//! `checkpoint_reused` and `control_session` trace events, `record_mac`
//! verification, secret redaction, and schema-preserving omission when unset.

#![cfg(feature = "records")]

use flow::manifest::Registry;
use flow::record::{
    self, checkpoint_reused_event, control_session_event, show_run_with_key, RecordStart, Recorder,
    RunSummary, SealKey, StoredRecord, CHECKPOINT_REUSED_EVENT, CONTROL_SESSION_EVENT, RUN_FILE,
    TRACE_FILE,
};
use flow::runtime::{self, CheckpointOptions, RunOptions, RunResult};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const TEST_KEY: [u8; 32] = [0x54; 32];
const FAIL_PROGRAM: &str = "fail with message \"stop here\"\n";

fn test_seal() -> SealKey<'static> {
    SealKey::Explicit(&TEST_KEY)
}

fn start_recorder(
    directory: &Path,
    source: &str,
    registry: &Registry,
    working_directory: &Path,
) -> Arc<Recorder> {
    Arc::new(
        Recorder::start(RecordStart {
            directory,
            program_source: source.as_bytes(),
            plan: "plan",
            inputs: json!({}),
            registry,
            working_directory,
            audit_key: Some(TEST_KEY),
            capability_policy_path: None,
            data_flow_policy_path: None,
            program_arguments: &[],
            allow: &[],
            what_if_fingerprint: None,
        })
        .expect("start recorder"),
    )
}

fn finish_recorder(recorder: &Recorder, result: &anyhow::Result<RunResult>) {
    let summary = match result {
        Ok(result) => {
            let exit_status = result.exit.as_ref().map(|exit| i32::from(exit.status));
            RunSummary {
                ok: exit_status.unwrap_or(0) == 0,
                exit_status,
                error: result.exit.as_ref().and_then(|exit| exit.message.clone()),
                output: result.output.clone(),
            }
        }
        Err(error) => RunSummary {
            ok: false,
            exit_status: None,
            error: Some(format!("{error:#}")),
            output: Vec::new(),
        },
    };
    recorder.finish(&summary).expect("finish recorder");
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

fn run_document(directory: &Path) -> Value {
    serde_json::from_slice(&fs::read(directory.join(RUN_FILE)).expect("read run.json"))
        .expect("parse run.json")
}

fn record_checkpointed(
    directory: &Path,
    source: &str,
    program: &flow::ast::Program,
    registry: &Registry,
    options: &RunOptions,
    checkpoint: &CheckpointOptions,
) -> anyhow::Result<RunResult> {
    let recorder = start_recorder(directory, source, registry, &options.working_directory);
    let checkpoint_dir = options.working_directory.join(&checkpoint.directory);
    recorder
        .set_checkpoint_directory(&checkpoint_dir)
        .expect("set checkpoint directory");
    if checkpoint.resume {
        recorder
            .set_resumed_from_checkpoint(true)
            .expect("mark resumed from checkpoint");
    }
    let sink_recorder = recorder.clone();
    let sink: record::CheckpointSink =
        Arc::new(move |digest: &str| sink_recorder.set_checkpoint(digest));
    let guard = runtime::observe::install(recorder.clone()).expect("install observer");
    let result = record::with_checkpoint_sink(sink, || {
        if checkpoint.resume {
            recorder.record_checkpoint_resolutions(&checkpoint_dir, options.max_output_bytes)?;
            recorder.record_checkpoint_reused_nodes(&checkpoint_dir)?;
        }
        runtime::run_checkpointed(program, registry, options, checkpoint)
    });
    drop(guard);
    finish_recorder(&recorder, &result);
    result
}

#[test]
fn plain_record_omits_optional_checkpoint_and_control_fields() {
    let temp = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(temp.path(), FAIL_PROGRAM, &registry, temp.path());
    finish_ok(&recorder);

    let run = run_document(temp.path());
    for field in [
        "checkpoint",
        "checkpoint_directory",
        "resumed_from_checkpoint",
    ] {
        assert!(
            run.get(field).is_none(),
            "plain run.json must omit {field}: {run}"
        );
    }

    let report: Value = serde_json::from_str(
        &show_run_with_key(temp.path(), true, test_seal()).expect("show json"),
    )
    .expect("parse show-run json");
    for field in [
        "checkpoint",
        "checkpoint_directory",
        "resumed_from_checkpoint",
        "checkpoint_reused",
        "control_sessions",
    ] {
        assert!(
            report.get(field).is_none(),
            "plain show-run json must omit {field}: {report}"
        );
    }
    assert_eq!(report["record_verified"], true);

    let text = show_run_with_key(temp.path(), false, test_seal()).expect("show text");
    for heading in [
        "checkpoint lineage:",
        "checkpoint directory:",
        "resumed from checkpoint:",
        "checkpoint reused:",
        "control sessions:",
    ] {
        assert!(
            !text.contains(heading),
            "plain show-run text must omit {heading:?}: {text}"
        );
    }
}

#[test]
fn initial_and_resumed_checkpointed_records_link_lineage_and_directory() {
    let temp = tempfile::tempdir().expect("tempdir");
    let program_path = temp.path().join("job.program");
    fs::write(&program_path, FAIL_PROGRAM).expect("write program");
    let program = flow::parser::parse(FAIL_PROGRAM).expect("parse program");
    let registry = Registry::default();
    let options = RunOptions::new(temp.path().to_owned());
    let ckpt_dir = temp.path().join("checkpoint");
    let initial = CheckpointOptions {
        directory: ckpt_dir.clone(),
        program_path,
        resume: false,
        retry_uncertain: false,
    };

    let first_dir = temp.path().join("record-1");
    let _ = record_checkpointed(
        &first_dir,
        FAIL_PROGRAM,
        &program,
        &registry,
        &options,
        &initial,
    );

    let resume = CheckpointOptions {
        resume: true,
        retry_uncertain: true,
        ..initial.clone()
    };
    let second_dir = temp.path().join("record-2");
    let _ = record_checkpointed(
        &second_dir,
        FAIL_PROGRAM,
        &program,
        &registry,
        &options,
        &resume,
    );

    let first_run = run_document(&first_dir);
    let second_run = run_document(&second_dir);
    let digest = first_run["checkpoint"]
        .as_str()
        .expect("initial record carries checkpoint lineage digest");
    assert_eq!(digest.len(), 64);
    assert_eq!(second_run["checkpoint"], json!(digest));

    let expected_ckpt_dir = fs::canonicalize(&ckpt_dir)
        .unwrap_or_else(|_| ckpt_dir.clone())
        .to_string_lossy()
        .into_owned();
    assert_eq!(first_run["checkpoint_directory"], json!(expected_ckpt_dir));
    assert_eq!(second_run["checkpoint_directory"], json!(expected_ckpt_dir));
    assert!(first_run.get("resumed_from_checkpoint").is_none());
    assert_eq!(second_run["resumed_from_checkpoint"], json!(true));

    let first_report: Value =
        serde_json::from_str(&show_run_with_key(&first_dir, true, test_seal()).expect("show 1"))
            .expect("parse show 1");
    let second_report: Value =
        serde_json::from_str(&show_run_with_key(&second_dir, true, test_seal()).expect("show 2"))
            .expect("parse show 2");
    assert_eq!(first_report["record_verified"], true);
    assert_eq!(second_report["record_verified"], true);
    assert!(first_report.get("resumed_from_checkpoint").is_none());
    assert_eq!(second_report["resumed_from_checkpoint"], json!(true));
    assert_eq!(second_report["checkpoint"], json!(digest));

    let second_text = show_run_with_key(&second_dir, false, test_seal()).expect("show 2 text");
    assert!(second_text.contains(&format!("checkpoint lineage: {digest}")));
    assert!(second_text.contains(&format!("checkpoint directory: {expected_ckpt_dir}")));
    assert!(second_text.contains("resumed from checkpoint: true"));
}

#[cfg(unix)]
#[test]
fn resumed_checkpointed_run_records_reused_node_trace_events_and_skips_completed_prefix() {
    let temp = tempfile::tempdir().expect("tempdir");
    let source = concat!(
        "fetch: run \"sh\" with arguments [\"-c\", \"printf x >> step1.log\"]\n",
        "run \"sh\" with arguments [\"-c\", \"if [ -f allow ]; then printf resumed; else exit 2; fi\"]\n",
    );
    let program_path = temp.path().join("pipeline.program");
    fs::write(&program_path, source).expect("write program");
    let program = flow::parser::parse(source).expect("parse program");
    let registry = Registry::default();
    let options = RunOptions::new(temp.path().to_owned());
    let checkpoint = CheckpointOptions {
        directory: temp.path().join("ck"),
        program_path,
        resume: false,
        retry_uncertain: false,
    };

    let first_dir = temp.path().join("rec-initial");
    let first_result = record_checkpointed(
        &first_dir,
        source,
        &program,
        &registry,
        &options,
        &checkpoint,
    );
    assert!(
        first_result.is_err(),
        "initial run should stop at failing second step"
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("step1.log")).expect("read step1.log"),
        "x"
    );

    fs::write(temp.path().join("allow"), b"ok").expect("create allow marker");
    let resume = CheckpointOptions {
        resume: true,
        retry_uncertain: true,
        ..checkpoint.clone()
    };
    let second_dir = temp.path().join("rec-resume");
    let second_result =
        record_checkpointed(&second_dir, source, &program, &registry, &options, &resume)
            .expect("resumed run succeeds");
    assert_eq!(second_result.output, b"resumed");
    assert_eq!(
        fs::read_to_string(temp.path().join("step1.log")).expect("read step1.log"),
        "x",
        "completed first node must not re-run on resume"
    );

    let first_stored = StoredRecord::open(&first_dir).expect("open first record");
    assert!(
        first_stored
            .checkpoint_reused_events()
            .expect("first reused")
            .is_empty(),
        "initial run must not emit checkpoint_reused events"
    );

    let second_stored = StoredRecord::open(&second_dir).expect("open second record");
    assert!(
        !second_stored.trace_count_mismatch,
        "checkpoint_reused events must not cause trace_count_mismatch"
    );
    let reused = second_stored
        .checkpoint_reused_events()
        .expect("read reused events");
    assert_eq!(reused.len(), 1, "expected 1 reused node event: {reused:?}");
    assert_eq!(reused[0]["event"], CHECKPOINT_REUSED_EVENT);
    assert_eq!(reused[0]["start"], 0);
    assert_eq!(reused[0]["end"], 1);
    assert!(reused[0]["fingerprint"]
        .as_str()
        .is_some_and(|fp| !fp.is_empty()));

    let digest = run_document(&first_dir)["checkpoint"]
        .as_str()
        .expect("first checkpoint digest")
        .to_owned();
    assert_eq!(run_document(&second_dir)["checkpoint"], json!(digest));

    let report: Value = serde_json::from_str(
        &show_run_with_key(&second_dir, true, test_seal()).expect("show json"),
    )
    .expect("parse show json");
    assert_eq!(report["record_verified"], true);
    assert_eq!(report["resumed_from_checkpoint"], json!(true));
    assert_eq!(report["checkpoint_reused"].as_array().unwrap().len(), 1);
    assert_eq!(report["steps"], second_stored.steps.len());

    let text = show_run_with_key(&second_dir, false, test_seal()).expect("show text");
    assert!(text.contains("checkpoint reused: 1"), "{text}");
    assert!(text.contains("steps=0..1"), "{text}");
}

#[test]
fn inline_legacy_checkpoint_journal_emits_reused_events() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ckpt_dir = temp.path().join("legacy-ck");
    fs::create_dir_all(&ckpt_dir).expect("create legacy checkpoint dir");
    let journal = json!({
        "checksum": "0".repeat(64),
        "data": {
            "status": "failed",
            "completed": [
                {
                    "fingerprint": "fp-alpha",
                    "start": 0,
                    "end": 1,
                    "step_id": "step:fetch#1",
                    "line": 1
                },
                {
                    "fingerprint": "fp-beta",
                    "start": 1,
                    "end": 3,
                    "step_id": "step:transform#2",
                    "line": 2
                }
            ]
        }
    });
    fs::write(
        ckpt_dir.join("journal.json"),
        serde_json::to_vec(&journal).expect("encode journal"),
    )
    .expect("write journal.json");

    let rec_dir = temp.path().join("rec");
    let registry = Registry::default();
    let recorder = start_recorder(&rec_dir, FAIL_PROGRAM, &registry, temp.path());
    let count = recorder
        .record_checkpoint_reused_nodes(&ckpt_dir)
        .expect("record reused nodes");
    assert_eq!(count, 2);
    finish_ok(&recorder);

    let stored = StoredRecord::open(&rec_dir).expect("open record");
    assert!(stored.steps.is_empty());
    assert!(!stored.trace_count_mismatch);
    let reused = stored.checkpoint_reused_events().expect("reused events");
    assert_eq!(reused.len(), 2);
    assert_eq!(reused[0]["fingerprint"], "fp-alpha");
    assert_eq!(reused[0]["step_id"], "step:fetch#1");
    assert_eq!(reused[0]["line"], 1);
    assert_eq!(reused[1]["fingerprint"], "fp-beta");
    assert_eq!(reused[1]["start"], 1);
    assert_eq!(reused[1]["end"], 3);
}

#[test]
fn combined_control_session_and_checkpoint_events_round_trip() {
    let temp = tempfile::tempdir().expect("tempdir");
    let ckpt_dir = temp.path().join("ck");
    fs::create_dir_all(&ckpt_dir).expect("create ckpt dir");
    let registry = Registry::default();
    let recorder = start_recorder(
        &temp.path().join("rec"),
        FAIL_PROGRAM,
        &registry,
        temp.path(),
    );
    let rec_dir = temp.path().join("rec");

    recorder
        .set_checkpoint(&"c".repeat(64))
        .expect("set digest");
    recorder
        .set_checkpoint_directory(&ckpt_dir)
        .expect("set ckpt dir");
    recorder
        .set_resumed_from_checkpoint(true)
        .expect("set resumed");
    recorder
        .record_control_session(
            &control_session_event("attached", Some("/run/exec.sock"), &[3, 7], Some("live"))
                .expect("attached event"),
        )
        .expect("record attached");
    recorder
        .record_checkpoint_reused(
            &checkpoint_reused_event("fp-node-0", 0, 1, Some("step:init"), Some(1))
                .expect("reused event"),
        )
        .expect("record reused");
    recorder
        .record_control_session(
            &control_session_event("paused", Some("/run/exec.sock"), &[3, 7], Some("at line 3"))
                .expect("paused event"),
        )
        .expect("record paused");
    recorder
        .record_control_session(
            &control_session_event("detached", Some("/run/exec.sock"), &[3, 7], Some("ok"))
                .expect("detached event"),
        )
        .expect("record detached");
    finish_ok(&recorder);

    let stored = StoredRecord::open(&rec_dir).expect("open record");
    assert!(stored.steps.is_empty());
    assert!(!stored.trace_count_mismatch);
    let control = stored.control_session_events().expect("control events");
    assert_eq!(control.len(), 3);
    assert_eq!(control[0]["event"], CONTROL_SESSION_EVENT);
    assert_eq!(control[0]["phase"], "attached");
    assert_eq!(control[0]["breakpoints"], json!([3, 7]));
    assert_eq!(control[1]["phase"], "paused");
    assert_eq!(control[2]["phase"], "detached");

    let report: Value =
        serde_json::from_str(&show_run_with_key(&rec_dir, true, test_seal()).expect("show json"))
            .expect("parse show json");
    assert_eq!(report["record_verified"], true);
    assert_eq!(report["steps"], 0);
    assert_eq!(report["control_sessions"].as_array().unwrap().len(), 3);
    assert_eq!(report["checkpoint_reused"].as_array().unwrap().len(), 1);

    let text = show_run_with_key(&rec_dir, false, test_seal()).expect("show text");
    assert!(text.contains("control sessions: 3"), "{text}");
    assert!(text.contains("attached socket=/run/exec.sock breakpoints=[3,7] detail=live"));
    assert!(text.contains("checkpoint reused: 1"), "{text}");
}

#[test]
fn record_mac_detects_tampering_with_checkpoint_and_control_metadata() {
    for target in [
        "checkpoint_directory",
        "resumed_from_checkpoint",
        "checkpoint_reused",
        "control_session",
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let rec_dir = temp.path().join("rec");
        let ckpt_dir = temp.path().join("ck");
        fs::create_dir_all(&ckpt_dir).expect("create ckpt dir");
        let registry = Registry::default();
        let recorder = start_recorder(&rec_dir, FAIL_PROGRAM, &registry, temp.path());
        recorder
            .set_checkpoint(&"d".repeat(64))
            .expect("set digest");
        recorder
            .set_checkpoint_directory(&ckpt_dir)
            .expect("set ckpt dir");
        recorder
            .set_resumed_from_checkpoint(true)
            .expect("set resumed");
        recorder
            .record_checkpoint_reused(
                &checkpoint_reused_event("fp-original", 0, 1, Some("step:a"), Some(1))
                    .expect("reused"),
            )
            .expect("record reused");
        recorder
            .record_control_session(
                &control_session_event("attached", Some("/tmp/orig.sock"), &[2], Some("ok"))
                    .expect("control"),
            )
            .expect("record control");
        finish_ok(&recorder);

        match target {
            "checkpoint_directory" => {
                let mut doc = run_document(&rec_dir);
                doc["checkpoint_directory"] = json!("/tampered/path");
                fs::write(
                    rec_dir.join(RUN_FILE),
                    serde_json::to_string_pretty(&doc).expect("encode"),
                )
                .expect("write tampered run.json");
            }
            "resumed_from_checkpoint" => {
                let mut doc = run_document(&rec_dir);
                doc["resumed_from_checkpoint"] = json!(false);
                fs::write(
                    rec_dir.join(RUN_FILE),
                    serde_json::to_string_pretty(&doc).expect("encode"),
                )
                .expect("write tampered run.json");
            }
            "checkpoint_reused" => {
                let trace_path = rec_dir.join(TRACE_FILE);
                let trace = fs::read_to_string(&trace_path).expect("read trace");
                fs::write(&trace_path, trace.replace("fp-original", "fp-tampered"))
                    .expect("write tampered trace");
            }
            "control_session" => {
                let trace_path = rec_dir.join(TRACE_FILE);
                let trace = fs::read_to_string(&trace_path).expect("read trace");
                fs::write(&trace_path, trace.replace("orig.sock", "evil.sock"))
                    .expect("write tampered trace");
            }
            _ => unreachable!(),
        }

        let report: Value = serde_json::from_str(
            &show_run_with_key(&rec_dir, true, test_seal()).expect("show json"),
        )
        .expect("parse show json");
        assert_eq!(
            report["record_verified"], false,
            "tampering with {target} must invalidate record_mac"
        );
    }
}

#[test]
fn checkpoint_and_control_events_redact_registered_secrets() {
    let temp = tempfile::tempdir().expect("tempdir");
    let rec_dir = temp.path().join("rec");
    let registry = Registry::default();
    let secret = "ultra-secret-issue-544-token";
    flow::security::secret_redactor(&registry)
        .register(secret.as_bytes(), &AtomicBool::new(false), None)
        .expect("register secret");

    let secret_ckpt_dir = temp.path().join(format!("ck-{secret}"));
    let recorder = start_recorder(&rec_dir, FAIL_PROGRAM, &registry, temp.path());
    recorder
        .set_checkpoint_directory(&secret_ckpt_dir)
        .expect("set secret ckpt dir");
    recorder
        .record_checkpoint_reused(
            &checkpoint_reused_event(
                &format!("fp-{secret}"),
                0,
                1,
                Some(&format!("step:{secret}")),
                Some(1),
            )
            .expect("reused event"),
        )
        .expect("record reused");
    recorder
        .record_control_session(
            &control_session_event(
                "attached",
                Some(&format!("/run/{secret}.sock")),
                &[4],
                Some(&format!("bearer {secret}")),
            )
            .expect("control event"),
        )
        .expect("record control");
    finish_ok(&recorder);

    let raw_run = fs::read_to_string(rec_dir.join(RUN_FILE)).expect("read run.json");
    let raw_trace = fs::read_to_string(rec_dir.join(TRACE_FILE)).expect("read trace.jsonl");
    let show_json = show_run_with_key(&rec_dir, true, test_seal()).expect("show json");
    let show_text = show_run_with_key(&rec_dir, false, test_seal()).expect("show text");

    for (label, content) in [
        ("run.json", &raw_run),
        ("trace.jsonl", &raw_trace),
        ("show-run json", &show_json),
        ("show-run text", &show_text),
    ] {
        assert!(!content.contains(secret), "secret leaked into {label}");
        assert!(
            content.contains("[REDACTED"),
            "expected redaction marker in {label}: {content}"
        );
    }
}

#[test]
fn event_builders_and_recorders_reject_invalid_inputs() {
    assert!(checkpoint_reused_event("", 0, 1, None, None).is_err());
    assert!(checkpoint_reused_event("fp", 2, 2, None, None).is_err());
    assert!(checkpoint_reused_event("fp", 3, 1, None, None).is_err());
    assert!(control_session_event("unknown", None, &[], None).is_err());

    let temp = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let recorder = start_recorder(temp.path(), FAIL_PROGRAM, &registry, temp.path());
    assert!(recorder
        .record_checkpoint_reused(
            &json!({ "event": "log", "fingerprint": "fp", "start": 0, "end": 1 })
        )
        .is_err());
    assert!(recorder
        .record_control_session(&json!({ "event": "log", "phase": "attached", "breakpoints": [] }))
        .is_err());
    finish_ok(&recorder);
}
