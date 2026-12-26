//! Issue #538: durable `pending_emission` tracking before service output
//! delivery, crash recovery across the commit-to-emit window, atomic transition
//! to `emitted_sha256`, and duplicate-emission prevention on resume.

use anyhow::bail;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use flow::manifest::Registry;
use flow::parser::parse;
use flow::runtime::{run_service_checkpointed, CheckpointOptions, RunOptions, ServiceLimits};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn read_journal_value(checkpoint_dir: &Path) -> serde_json::Value {
    let raw = fs::read_to_string(checkpoint_dir.join("journal.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// Replace the raw `data` JSON object string using `transform` and rewrite
/// `journal.json` with its matching SHA-256 envelope checksum.
fn rewrite_journal_data(checkpoint_dir: &Path, transform: impl FnOnce(&str) -> String) {
    #[derive(serde::Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        data: &'a serde_json::value::RawValue,
    }

    let path = checkpoint_dir.join("journal.json");
    let raw = fs::read_to_string(&path).unwrap();
    let envelope: Envelope<'_> = serde_json::from_str(&raw).unwrap();
    let next_data = transform(envelope.data.get());
    let checksum = sha256_hex(next_data.as_bytes());
    let encoded = format!(r#"{{"checksum":"{checksum}","data":{next_data}}}"#);
    fs::write(&path, encoded).unwrap();
}

/// Strip the trailing `,"pending_emission":{...}` field from a canonical
/// `JournalDiskRef` JSON object and optionally insert `,"emitted_sha256":"..."`
/// while preserving exact struct field order for the canonical journal checksum.
fn strip_pending_emission(data: &str, emitted_sha256: Option<&str>) -> String {
    let marker = r#","pending_emission":"#;
    let start = data
        .find(marker)
        .expect("captured journal must contain pending_emission");
    let prefix = &data[..start];
    match emitted_sha256 {
        Some(digest) => format!(r#"{prefix},"emitted_sha256":"{digest}"}}"#),
        None => format!("{prefix}}}"),
    }
}

fn setup_interval_service(
    dir: &Path,
) -> (
    flow::ast::Program,
    Registry,
    RunOptions,
    ServiceLimits,
    CheckpointOptions,
) {
    let program_source = "every 10 milliseconds\n  run \"/usr/bin/printf\" with arguments [\"hello\"]\n";
    let program_path = dir.join("service.program");
    fs::write(&program_path, program_source).unwrap();
    let program = parse(program_source).unwrap();
    let registry = Registry::default();
    let options = RunOptions {
        max_output_bytes: 64 * 1024,
        ..RunOptions::new(dir.to_owned())
    };
    let limits = ServiceLimits {
        max_runs: Some(1),
        max_record_bytes: 1024,
    };
    let checkpoint = CheckpointOptions {
        directory: dir.join("checkpoint"),
        program_path,
        resume: false,
        retry_uncertain: false,
    };
    (program, registry, options, limits, checkpoint)
}

#[test]
fn pending_emission_is_durable_before_emit_and_recovers_after_sink_failure() {
    let temp = tempfile::tempdir().unwrap();
    let (program, registry, options, limits, mut checkpoint) = setup_interval_service(temp.path());

    let observed_during_emit: Arc<Mutex<Option<(Vec<u8>, serde_json::Value)>>> =
        Arc::new(Mutex::new(None));
    let observed_clone = Arc::clone(&observed_during_emit);
    let checkpoint_dir = checkpoint.directory.clone();

    let err = run_service_checkpointed(
        &program,
        &registry,
        &options,
        &limits,
        &checkpoint,
        |bytes, _cancelled| {
            let journal = read_journal_value(&checkpoint_dir);
            *observed_clone.lock().unwrap() = Some((bytes.to_vec(), journal));
            bail!("simulated sink crash before delivery completed");
        },
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("simulated sink crash"),
        "unexpected error: {err:#}"
    );

    // Confirm `pending_emission` was already durably persisted BEFORE `emit` ran.
    let (first_bytes, during_emit_journal) = observed_during_emit.lock().unwrap().take().unwrap();
    assert!(!first_bytes.is_empty());
    let expected_digest = sha256_hex(&first_bytes);
    let pending = &during_emit_journal["data"]["pending_emission"];
    assert_eq!(pending["state"], "pending_delivery");
    assert_eq!(pending["sha256"], expected_digest);
    assert_eq!(pending["length"], first_bytes.len());
    assert_eq!(
        BASE64.decode(pending["bytes"].as_str().unwrap()).unwrap(),
        first_bytes
    );
    assert!(during_emit_journal["data"]["emitted_sha256"].is_null());

    // After the sink error, the journal is failed but `pending_emission` remains durable.
    let failed_journal = read_journal_value(&checkpoint.directory);
    assert_eq!(failed_journal["data"]["status"], "failed");
    assert_eq!(
        failed_journal["data"]["pending_emission"]["state"],
        "pending_delivery"
    );
    assert_eq!(
        failed_journal["data"]["pending_emission"]["sha256"],
        expected_digest
    );
    assert!(failed_journal["data"]["emitted_sha256"].is_null());

    // Resume delivers the exact staged bytes once, clears `pending_emission`, and returns to idle.
    checkpoint.resume = true;
    let mut recovered = Vec::new();
    let result = run_service_checkpointed(
        &program,
        &registry,
        &options,
        &limits,
        &checkpoint,
        |bytes, _cancelled| {
            recovered.push(bytes.to_vec());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(result.runs, 1);
    assert_eq!(recovered, vec![first_bytes]);

    let final_journal = read_journal_value(&checkpoint.directory);
    assert_eq!(final_journal["data"]["status"], "idle");
    assert!(final_journal["data"]["pending_emission"].is_null());
    assert!(final_journal["data"]["emitted_sha256"].is_null());
}

#[test]
fn legacy_journal_without_pending_emission_resumes_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let (program, registry, options, limits, mut checkpoint) = setup_interval_service(temp.path());

    // Capture an authentic commit-time journal and emitted output, then strip
    // `pending_emission` to reproduce a pre-#538 journal without the field.
    let mut expected_bytes = Vec::new();
    let _ = run_service_checkpointed(
        &program,
        &registry,
        &options,
        &limits,
        &checkpoint,
        |bytes, _cancelled| {
            expected_bytes = bytes.to_vec();
            bail!("stop after staged commit");
        },
    )
    .unwrap_err();

    rewrite_journal_data(&checkpoint.directory, |data| {
        strip_pending_emission(data, None)
    });
    let legacy_raw = fs::read_to_string(checkpoint.directory.join("journal.json")).unwrap();
    assert!(!legacy_raw.contains("pending_emission"));

    checkpoint.resume = true;
    let mut delivered = Vec::new();
    let result = run_service_checkpointed(
        &program,
        &registry,
        &options,
        &limits,
        &checkpoint,
        |bytes, _cancelled| {
            delivered.push(bytes.to_vec());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(result.runs, 1);
    assert_eq!(delivered.len(), 1);
    assert_eq!(expected_bytes, b"hello");

    let final_raw = fs::read_to_string(checkpoint.directory.join("journal.json")).unwrap();
    assert!(!final_raw.contains("pending_emission"));
    let final_json: serde_json::Value = serde_json::from_str(&final_raw).unwrap();
    assert_eq!(final_json["data"]["status"], "idle");
}

#[test]
fn duplicate_emission_after_delivery_is_prevented_on_resume() {
    let temp = tempfile::tempdir().unwrap();
    let (program, registry, options, limits, mut checkpoint) = setup_interval_service(temp.path());

    let mut expected_bytes = Vec::new();
    let _ = run_service_checkpointed(
        &program,
        &registry,
        &options,
        &limits,
        &checkpoint,
        |bytes, _cancelled| {
            expected_bytes = bytes.to_vec();
            bail!("stop after staged commit");
        },
    )
    .unwrap_err();

    // Simulate a crash after `mark_emission_delivered` atomically cleared
    // `pending_emission` and recorded `emitted_sha256`, before `finish` ran.
    let digest = sha256_hex(&expected_bytes);
    rewrite_journal_data(&checkpoint.directory, |data| {
        strip_pending_emission(data, Some(&digest))
    });
    let crash_journal = read_journal_value(&checkpoint.directory);
    assert!(crash_journal["data"]["pending_emission"].is_null());
    assert_eq!(crash_journal["data"]["emitted_sha256"], digest);

    checkpoint.resume = true;
    let mut emit_calls = 0usize;
    let result = run_service_checkpointed(
        &program,
        &registry,
        &options,
        &limits,
        &checkpoint,
        |_bytes, _cancelled| {
            emit_calls += 1;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(result.runs, 1);
    assert_eq!(
        emit_calls, 0,
        "output already marked with emitted_sha256 must not be emitted twice"
    );

    let final_journal = read_journal_value(&checkpoint.directory);
    assert_eq!(final_journal["data"]["status"], "idle");
    assert!(final_journal["data"]["pending_emission"].is_null());
    assert!(final_journal["data"]["emitted_sha256"].is_null());
}
