#![cfg(feature = "records")]
//! Issue #740: completed record durability ordering and inconsistency detection.
//!
//! Covers:
//! - Missing blob entries, torn final trace lines, and trace step-count mismatches
//!   on finished records (preserving explicitly truncated-record classification).
//! - With `--features failpoints`: subprocess fault injection at
//!   `record.finish.trace_sync` and (on Unix) `record.finish.blobs_dir_sync`,
//!   proving a failed or aborted sync leaves `run.json` unfinished.

use flow::manifest::Registry;
use flow::record::{
    check_from_record_usable_with_key, sha256_hex, show_run_with_key, RecordStart, Recorder,
    RunSummary, SealKey, StoredRecord, BLOB_DIR, RUN_FILE, TRACE_FILE,
};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

static TEST_AUDIT_KEY: [u8; 32] = [0x74; 32];

fn test_seal() -> SealKey<'static> {
    SealKey::Explicit(&TEST_AUDIT_KEY)
}

fn start_recorder(directory: &Path, registry: &Registry) -> Recorder {
    Recorder::start(RecordStart {
        directory,
        program_source: b"run text.concat with parts []",
        plan: "plan",
        inputs: json!({}),
        registry,
        working_directory: directory,
        audit_key: Some(TEST_AUDIT_KEY),
        capability_policy_path: None,
        data_flow_policy_path: None,
        program_arguments: &[],
        allow: &[],
        what_if_fingerprint: None,
    })
    .unwrap()
}

fn finished_recorder(directory: &Path, registry: &Registry, output: Vec<u8>) {
    let recorder = start_recorder(directory, registry);
    recorder
        .finish(&RunSummary {
            ok: true,
            exit_status: Some(0),
            error: None,
            output,
        })
        .unwrap();
}

fn read_run_json(directory: &Path) -> Value {
    let bytes = fs::read(directory.join(RUN_FILE)).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn write_run_json(directory: &Path, document: &Value) {
    fs::write(
        directory.join(RUN_FILE),
        serde_json::to_vec_pretty(document).unwrap(),
    )
    .unwrap();
}

#[test]
fn finished_record_with_missing_blob_entry_is_untrusted_and_refused() {
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::default();
    let payload = b"completed output blob bytes";
    finished_recorder(directory.path(), &registry, payload.to_vec());

    let healthy = StoredRecord::open(directory.path()).unwrap();
    assert_eq!(
        healthy.blob(&healthy.run["result"]["output"]).unwrap(),
        payload
    );
    let healthy_summary: Value =
        serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
            .unwrap();
    assert_eq!(healthy_summary["record_verified"], json!(true));
    check_from_record_usable_with_key(&healthy, &registry, directory.path(), &test_seal()).unwrap();

    let blob_path = directory.path().join(BLOB_DIR).join(sha256_hex(payload));
    assert!(blob_path.exists());
    fs::remove_file(&blob_path).unwrap();

    let damaged = StoredRecord::open(directory.path()).unwrap();
    let blob_error = damaged.blob(&damaged.run["result"]["output"]).unwrap_err();
    assert!(
        format!("{blob_error:#}").contains("reading recorded blob"),
        "{blob_error:#}"
    );
    let damaged_summary: Value =
        serde_json::from_str(&show_run_with_key(directory.path(), true, test_seal()).unwrap())
            .unwrap();
    assert_eq!(damaged_summary["record_verified"], json!(false));
    assert!(damaged_summary["record_error"].is_string());
    let reuse_error =
        check_from_record_usable_with_key(&damaged, &registry, directory.path(), &test_seal())
            .unwrap_err();
    assert!(
        format!("{reuse_error:#}").contains("record-integrity check"),
        "{reuse_error:#}"
    );
}

#[test]
fn finished_record_with_torn_final_trace_line_is_rejected() {
    let finished_dir = tempfile::tempdir().unwrap();
    let registry = Registry::default();
    finished_recorder(finished_dir.path(), &registry, Vec::new());
    let mut finished_trace = OpenOptions::new()
        .append(true)
        .open(finished_dir.path().join(TRACE_FILE))
        .unwrap();
    finished_trace
        .write_all(br#"{"event":"step","index":0"#)
        .unwrap();
    drop(finished_trace);

    let finished_error = match StoredRecord::open(finished_dir.path()) {
        Ok(_) => panic!("finished record with torn final trace line must fail to open"),
        Err(error) => error,
    };
    assert!(
        format!("{finished_error:#}").contains("trace.jsonl line 1"),
        "{finished_error:#}"
    );

    // An unfinished record keeps tolerating a torn final line for inspection,
    // while flagging it and refusing reuse.
    let unfinished_dir = tempfile::tempdir().unwrap();
    let _recorder = start_recorder(unfinished_dir.path(), &registry);
    let mut unfinished_trace = OpenOptions::new()
        .append(true)
        .open(unfinished_dir.path().join(TRACE_FILE))
        .unwrap();
    unfinished_trace
        .write_all(br#"{"event":"step","index":0"#)
        .unwrap();
    drop(unfinished_trace);

    let unfinished = StoredRecord::open(unfinished_dir.path()).unwrap();
    assert!(unfinished.torn_trace);
    assert_eq!(unfinished.run["finished"], json!(false));
    let reuse_error = check_from_record_usable_with_key(
        &unfinished,
        &registry,
        unfinished_dir.path(),
        &test_seal(),
    )
    .unwrap_err();
    assert!(
        format!("{reuse_error:#}").contains("mid-line"),
        "{reuse_error:#}"
    );
}

#[test]
fn finished_record_with_short_trace_is_flagged_unless_truncated() {
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::default();
    finished_recorder(directory.path(), &registry, Vec::new());

    let mut document = read_run_json(directory.path());
    document["steps"] = json!(1);
    write_run_json(directory.path(), &document);

    let mismatched = StoredRecord::open(directory.path()).unwrap();
    assert!(mismatched.trace_count_mismatch);
    let mismatch_error =
        check_from_record_usable_with_key(&mismatched, &registry, directory.path(), &test_seal())
            .unwrap_err();
    assert!(
        format!("{mismatch_error:#}").contains("trace holds 0 steps"),
        "{mismatch_error:#}"
    );

    // Explicitly truncated records keep their own classification and refusal.
    document["truncated"] = json!(true);
    write_run_json(directory.path(), &document);
    let truncated = StoredRecord::open(directory.path()).unwrap();
    assert!(!truncated.trace_count_mismatch);
    let truncated_error =
        check_from_record_usable_with_key(&truncated, &registry, directory.path(), &test_seal())
            .unwrap_err();
    assert!(
        format!("{truncated_error:#}").contains("truncated"),
        "{truncated_error:#}"
    );
}

#[test]
fn finished_record_with_extra_trace_step_is_flagged_and_refused() {
    let directory = tempfile::tempdir().unwrap();
    let registry = Registry::default();
    finished_recorder(directory.path(), &registry, Vec::new());

    let mut trace = OpenOptions::new()
        .append(true)
        .open(directory.path().join(TRACE_FILE))
        .unwrap();
    writeln!(
        trace,
        "{}",
        json!({
            "event": "step",
            "index": 0,
            "line": 1,
            "applets": ["text.concat"],
            "binaries": [],
            "argv": [],
            "status": 0,
            "outcome": null,
            "failed": false,
            "wall_us": 10,
            "stdout": { "bytes": 0, "blob": null, "truncated": false },
            "stderr": { "bytes": 0, "blob": null, "truncated": false, "tail": "" },
        })
    )
    .unwrap();
    drop(trace);

    let record = StoredRecord::open(directory.path()).unwrap();
    assert!(record.trace_count_mismatch);
    assert_eq!(record.steps.len(), 1);
    let error =
        check_from_record_usable_with_key(&record, &registry, directory.path(), &test_seal())
            .unwrap_err();
    assert!(
        format!("{error:#}").contains("trace holds 1 steps"),
        "{error:#}"
    );
}

#[cfg(feature = "failpoints")]
mod failpoint_tests {
    use super::read_run_json;
    #[cfg(unix)]
    use super::BLOB_DIR;
    use flow::manifest::Registry;
    use flow::record::{check_from_record_usable_with_key, SealKey, StoredRecord};
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    fn manifests() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
    }

    #[cfg(not(unix))]
    fn executable_text() -> String {
        env!("CARGO_BIN_EXE_execute").replace('\\', "/")
    }

    fn run_with_failpoint(work: &Path, record_dir: &Path, failpoint: &str) -> Output {
        let program_path = work.join("emit.program");
        #[cfg(unix)]
        let program_source =
            "run \"/bin/sh\" with arguments [\"-c\", \"printf recorded-step-output\"]\n".to_owned();
        #[cfg(not(unix))]
        let program_source = format!(
            "run \"{}\" with arguments [\"--version\"]\n",
            executable_text()
        );
        fs::write(&program_path, program_source).unwrap();
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(work)
            .env("EXECUTE_FAILPOINT", failpoint)
            .args(["run"])
            .arg(&program_path)
            .args(["--manifest-dir"])
            .arg(manifests())
            .args(["--record"])
            .arg(record_dir)
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    fn has_content_addressed_blob(record_dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(record_dir.join(BLOB_DIR)) else {
            return false;
        };
        entries.flatten().any(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.len() == 64
                    && name
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
        })
    }

    fn assert_record_left_unfinished(work: &Path, record_dir: &Path, expected_steps: usize) {
        let document = read_run_json(record_dir);
        assert_eq!(document["finished"], json!(false), "{document}");
        assert_eq!(document["steps"], json!(0), "{document}");

        let record = StoredRecord::open(record_dir).unwrap();
        assert_eq!(record.run["finished"], json!(false));
        assert_eq!(record.steps.len(), expected_steps);
        let error = check_from_record_usable_with_key(
            &record,
            &Registry::default(),
            work,
            &SealKey::Unavailable,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("unfinished"), "{error:#}");
    }

    #[test]
    fn trace_sync_error_failpoint_leaves_record_unfinished() {
        let work = tempfile::tempdir().unwrap();
        let record_dir = work.path().join("record");
        let output =
            run_with_failpoint(work.path(), &record_dir, "record.finish.trace_sync:1:error");
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("syncing record trace"), "{stderr}");
        assert!(
            stderr.contains("injected failure at record.finish.trace_sync"),
            "{stderr}"
        );
        assert_record_left_unfinished(work.path(), &record_dir, 1);
    }

    #[test]
    fn trace_sync_abort_failpoint_leaves_record_unfinished() {
        let work = tempfile::tempdir().unwrap();
        let record_dir = work.path().join("record");
        let output =
            run_with_failpoint(work.path(), &record_dir, "record.finish.trace_sync:1:abort");
        assert!(!output.status.success());
        assert_record_left_unfinished(work.path(), &record_dir, 1);
    }

    #[cfg(unix)]
    #[test]
    fn blobs_dir_sync_error_failpoint_leaves_record_unfinished() {
        let work = tempfile::tempdir().unwrap();
        let record_dir = work.path().join("record");
        let output = run_with_failpoint(
            work.path(),
            &record_dir,
            "record.finish.blobs_dir_sync:1:error",
        );
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("syncing record blob directory"), "{stderr}");
        assert!(
            stderr.contains("injected failure at record.finish.blobs_dir_sync"),
            "{stderr}"
        );
        assert!(
            has_content_addressed_blob(&record_dir),
            "expected blobs/ to hold synced blob files before blobs_dir_sync"
        );
        assert_record_left_unfinished(work.path(), &record_dir, 1);
    }

    #[cfg(unix)]
    #[test]
    fn blobs_dir_sync_abort_failpoint_leaves_record_unfinished() {
        let work = tempfile::tempdir().unwrap();
        let record_dir = work.path().join("record");
        let output = run_with_failpoint(
            work.path(),
            &record_dir,
            "record.finish.blobs_dir_sync:1:abort",
        );
        assert!(!output.status.success());
        assert!(
            has_content_addressed_blob(&record_dir),
            "expected blobs/ to hold synced blob files before blobs_dir_sync"
        );
        assert_record_left_unfinished(work.path(), &record_dir, 1);
    }
}
