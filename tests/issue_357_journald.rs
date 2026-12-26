//! Integration tests for issue #357: structured journald logging (`log.emit` and `log.query`).

use flow::applets::execute_in_cwd;
use flow::contracts::effect_category;
use flow::manifest::Registry;
use flow::record::{log_event, RecordStart, Recorder, RunSummary, StoredRecord, LOG_EVENT};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn args_map(value: Value) -> Map<String, Value> {
    value.as_object().expect("args must be an object").clone()
}

#[test]
fn log_emit_and_log_query_manifests_validate() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let emit_source =
        fs::read_to_string(manifest_dir.join("core.log_emit.json")).expect("read core.log_emit");
    let query_source =
        fs::read_to_string(manifest_dir.join("core.log_query.json")).expect("read core.log_query");

    let registry =
        Registry::from_sources(&[emit_source, query_source]).expect("manifests must validate");

    for name in ["log.emit", "log.query"] {
        let manifest = registry.resolve(name).expect("manifest must resolve");
        assert_eq!(manifest.name, name);
        assert!(!manifest.cacheable, "{name} must not be cacheable");
        assert!(!manifest.phrases.is_empty(), "{name} must declare phrases");
        assert_eq!(
            manifest.examples.len(),
            1,
            "{name} must declare exactly one runnable example"
        );
        let contract = manifest
            .execution_contract()
            .expect("manifest must carry a contract");
        for effect in &contract.effects {
            assert_ne!(
                effect_category(effect),
                "undeclared",
                "{name} declares undeclared effect {effect:?}"
            );
        }
    }
}

#[test]
fn emit_dry_run_matches_manifest_example() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/core.log_emit.json");
    let doc: Value = serde_json::from_slice(&fs::read(manifest_path).expect("read manifest"))
        .expect("parse manifest");
    let expected = &doc["examples"][0]["expected_output"];

    let actual = execute_in_cwd(
        "log.emit",
        &args_map(json!({
            "message": "started",
            "priority": "info",
            "dry_run": true,
        })),
        b"",
        dir.path(),
    )
    .expect("log.emit dry_run succeeds");
    assert_eq!(&actual, expected);
}

#[test]
fn emit_falls_back_to_jsonl_file_when_socket_unavailable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_socket = dir.path().join("missing-journal.sock");
    let fallback_file = dir.path().join("fallback.jsonl");
    let secret = concat!("sk_", "live_abcdefgh", "ijklmnop1234");

    let out = execute_in_cwd(
        "log.emit",
        &args_map(json!({
            "message": format!("token {secret}"),
            "priority": "warning",
            "identifier": "execute-test",
            "run_id": "run-42",
            "step_id": "step-7",
            "fields": {"CUSTOM_KEY": "custom-val"},
            "socket_path": missing_socket.to_str().unwrap(),
            "fallback_path": fallback_file.to_str().unwrap(),
        })),
        b"",
        dir.path(),
    )
    .expect("fallback succeeds");

    assert_eq!(out["ok"], true);
    assert_eq!(out["sink"], "file");
    assert_eq!(out["sent"], true);
    assert_eq!(out["redacted"], true);
    assert!(out["fallback_reason"].is_string());

    let content = fs::read_to_string(&fallback_file).expect("read fallback jsonl");
    assert!(!content.contains(secret), "secret leaked to fallback file");
    let line: Value = serde_json::from_str(content.trim()).expect("valid JSONL line");
    assert_eq!(line["priority"], "warning");
    assert_eq!(line["priority_number"], 4);
    assert_eq!(line["identifier"], "execute-test");
    assert_eq!(line["fields"]["EXECUTE_RUN_ID"], "run-42");
    assert_eq!(line["fields"]["EXECUTE_STEP_ID"], "step-7");
    assert_eq!(line["fields"]["CUSTOM_KEY"], "custom-val");
    assert!(line["message"].as_str().unwrap().contains("<token-1>"));
}

#[test]
fn query_parses_journalctl_json_filters_and_handles_binary_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let raw = [
        json!({
            "__REALTIME_TIMESTAMP": "1700000000000001",
            "PRIORITY": "3",
            "SYSLOG_IDENTIFIER": "execute",
            "_SYSTEMD_UNIT": "backup.service",
            "MESSAGE": [108, 105, 110, 101, 49, 10, 108, 105, 110, 101, 50],
            "EXECUTE_RUN_ID": "run-1",
            "EXECUTE_STEP_ID": "step-2",
            "EXECUTE_PROGRAM_FINGERPRINT": "sha256:abc",
        })
        .to_string(),
        "not valid json".to_owned(),
        json!({
            "__REALTIME_TIMESTAMP": "1700000000000002",
            "PRIORITY": "6",
            "SYSLOG_IDENTIFIER": "execute",
            "_SYSTEMD_UNIT": "backup.service",
            "MESSAGE": "info message",
            "EXECUTE_RUN_ID": "run-1",
            "EXECUTE_STEP_ID": "step-3",
        })
        .to_string(),
        json!({
            "__REALTIME_TIMESTAMP": "1700000000000003",
            "PRIORITY": "2",
            "SYSLOG_IDENTIFIER": "other",
            "_SYSTEMD_UNIT": "other.service",
            "MESSAGE": "ignored by identifier",
        })
        .to_string(),
    ]
    .join("\n");

    let filtered = execute_in_cwd(
        "log.query",
        &args_map(json!({
            "raw": raw,
            "identifier": "execute",
            "unit": "backup.service",
            "priority": "warning",
            "fields": {"EXECUTE_RUN_ID": "run-1"},
            "limit": 10,
        })),
        b"",
        dir.path(),
    )
    .expect("log.query succeeds");

    assert_eq!(filtered["count"], 1);
    assert_eq!(filtered["malformed"], 1);
    assert_eq!(filtered["truncated"], false);
    let entry = &filtered["entries"][0];
    assert_eq!(entry["timestamp_us"], 1700000000000001u64);
    assert_eq!(entry["priority"], "err");
    assert_eq!(entry["priority_number"], 3);
    assert_eq!(entry["identifier"], "execute");
    assert_eq!(entry["unit"], "backup.service");
    assert_eq!(entry["message"], "line1\nline2");
    assert_eq!(entry["run_id"], "run-1");
    assert_eq!(entry["step_id"], "step-2");
    assert_eq!(entry["program_fingerprint"], "sha256:abc");

    let limited = execute_in_cwd(
        "log.query",
        &args_map(json!({
            "raw": raw,
            "identifier": "execute",
            "limit": 1,
        })),
        b"",
        dir.path(),
    )
    .expect("log.query limit succeeds");
    assert_eq!(limited["count"], 1);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["malformed"], 1);
}

#[test]
fn query_example_matches_manifest_expected_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/core.log_query.json");
    let doc: Value = serde_json::from_slice(&fs::read(manifest_path).expect("read manifest"))
        .expect("parse manifest");
    let expected = &doc["examples"][0]["expected_output"];

    let raw = json!({
        "__REALTIME_TIMESTAMP": "1700000000000000",
        "PRIORITY": "6",
        "SYSLOG_IDENTIFIER": "execute",
        "MESSAGE": "started",
        "EXECUTE_RUN_ID": "run-1",
        "EXECUTE_STEP_ID": "step-1",
    })
    .to_string();

    let actual = execute_in_cwd("log.query", &args_map(json!({"raw": raw})), b"", dir.path())
        .expect("log.query example succeeds");
    assert_eq!(&actual, expected);
}

#[test]
fn record_log_event_redacts_and_does_not_count_as_step() {
    let dir = tempfile::tempdir().expect("tempdir");
    let registry = Registry::default();
    let secret = "super-secret-value-357";
    flow::security::secret_redactor(&registry)
        .register(
            secret.as_bytes(),
            &std::sync::atomic::AtomicBool::new(false),
            None,
        )
        .expect("register secret");
    let recorder = Recorder::start(RecordStart {
        directory: dir.path(),
        program_source: b"input TOKEN\nrun text.concat with parts []",
        plan: "plan",
        inputs: json!({"TOKEN": secret}),
        registry: &registry,
        working_directory: dir.path(),
        audit_key: None,
        capability_policy_path: None,
        data_flow_policy_path: None,
        program_arguments: &[],
        allow: &[],
        what_if_fingerprint: None,
    })
    .expect("start recorder");

    let mut fields = BTreeMap::new();
    fields.insert("DETAIL".to_owned(), format!("saw {secret}"));
    let event = log_event(
        "info",
        &format!("completed with {secret}"),
        Some("step-9"),
        Some(&fields),
    )
    .expect("build log event");
    recorder.record_log_event(&event).expect("record log event");
    recorder
        .finish(&RunSummary {
            ok: true,
            exit_status: Some(0),
            error: None,
            output: Vec::new(),
        })
        .expect("finish recorder");

    let stored = StoredRecord::open(dir.path()).expect("open record");
    assert!(
        stored.steps.is_empty(),
        "log event must not count as a step"
    );
    let events = stored.log_events().expect("read log events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], LOG_EVENT);
    assert_eq!(events[0]["level"], "info");
    assert_eq!(events[0]["step_id"], "step-9");
    let serialized = serde_json::to_string(&events[0]).expect("serialize");
    assert!(
        !serialized.contains(secret),
        "secret leaked into recorded log event: {serialized}"
    );
}

#[cfg(unix)]
#[test]
fn emit_sends_framed_datagram_over_unix_socket() {
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("journal.sock");
    let server = UnixDatagram::bind(&sock_path).expect("bind datagram socket");
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    let out = execute_in_cwd(
        "log.emit",
        &args_map(json!({
            "message": "backup finished",
            "priority": "notice",
            "identifier": "execute",
            "run_id": "run-123",
            "step_id": "step-4",
            "program_fingerprint": "sha256:deadbeef",
            "fields": {"HOST_ROLE": "primary"},
            "socket_path": sock_path.to_str().unwrap(),
        })),
        b"",
        dir.path(),
    )
    .expect("log.emit sends datagram");

    let mut buf = [0u8; 4096];
    let n = server.recv(&mut buf).expect("receive datagram");
    let expected = b"MESSAGE=backup finished\n\
PRIORITY=5\n\
SYSLOG_IDENTIFIER=execute\n\
EXECUTE_RUN_ID=run-123\n\
EXECUTE_STEP_ID=step-4\n\
EXECUTE_PROGRAM_FINGERPRINT=sha256:deadbeef\n\
HOST_ROLE=primary\n";
    assert_eq!(&buf[..n], expected);
    assert_eq!(out["ok"], true);
    assert_eq!(out["sink"], "journald");
    assert_eq!(out["sent"], true);
    assert_eq!(out["bytes"], expected.len());
    assert_eq!(out["fallback_reason"], Value::Null);
}

#[cfg(unix)]
#[test]
fn emit_frames_multiline_and_nul_values_binary_safely() {
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("journal-bin.sock");
    let server = UnixDatagram::bind(&sock_path).expect("bind datagram socket");
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    execute_in_cwd(
        "log.emit",
        &args_map(json!({
            "message": "line1\nline2",
            "priority": "err",
            "identifier": "execute",
            "fields": {"PAYLOAD": "a\u{0000}b"},
            "socket_path": sock_path.to_str().unwrap(),
        })),
        b"",
        dir.path(),
    )
    .expect("log.emit sends binary-safe datagram");

    let mut buf = [0u8; 4096];
    let n = server.recv(&mut buf).expect("receive datagram");

    let mut expected = Vec::new();
    expected.extend_from_slice(b"MESSAGE\n");
    expected.extend_from_slice(&(b"line1\nline2".len() as u64).to_le_bytes());
    expected.extend_from_slice(b"line1\nline2\n");
    expected.extend_from_slice(b"PRIORITY=3\nSYSLOG_IDENTIFIER=execute\n");
    expected.extend_from_slice(b"PAYLOAD\n");
    expected.extend_from_slice(&(b"a\0b".len() as u64).to_le_bytes());
    expected.extend_from_slice(b"a\0b\n");

    assert_eq!(&buf[..n], expected.as_slice());
}

#[cfg(unix)]
#[test]
fn emit_redacts_secrets_before_socket_send() {
    use std::os::unix::net::UnixDatagram;
    use std::time::Duration;

    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("journal-redact.sock");
    let server = UnixDatagram::bind(&sock_path).expect("bind datagram socket");
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");

    let token = concat!("sk_", "live_abcdefgh", "ijklmnop1234");
    let email = "ops@example.com";
    let literal = "my-literal-secret";

    let out = execute_in_cwd(
        "log.emit",
        &args_map(json!({
            "message": format!("auth {token} by {email}"),
            "priority": "info",
            "identifier": "execute",
            "fields": {"NOTE": format!("pw={literal}")},
            "redact_literals": [literal],
            "socket_path": sock_path.to_str().unwrap(),
        })),
        b"",
        dir.path(),
    )
    .expect("log.emit redacts and sends");

    let mut buf = [0u8; 4096];
    let n = server.recv(&mut buf).expect("receive datagram");
    let wire = String::from_utf8_lossy(&buf[..n]);
    assert!(!wire.contains(token), "token leaked on wire: {wire}");
    assert!(!wire.contains(email), "email leaked on wire: {wire}");
    assert!(!wire.contains(literal), "literal leaked on wire: {wire}");
    assert!(
        wire.contains("<token-1>"),
        "expected token placeholder: {wire}"
    );
    assert!(
        wire.contains("<email-1>"),
        "expected email placeholder: {wire}"
    );
    assert!(
        wire.contains("<literal-1>"),
        "expected literal placeholder: {wire}"
    );
    assert_eq!(out["redacted"], true);
    assert_eq!(out["redacted_count"], 3);
}

#[cfg(unix)]
#[test]
fn emit_rejects_injected_and_reserved_field_names() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sock_path = dir.path().join("unused.sock");

    for bad in [
        "X\nPRIORITY=0",
        "A=B",
        "_TRUSTED",
        "MESSAGE",
        "PRIORITY",
        "SYSLOG_IDENTIFIER",
    ] {
        let mut fields = Map::new();
        fields.insert(bad.to_owned(), json!("v"));
        let err = execute_in_cwd(
            "log.emit",
            &args_map(json!({
                "message": "m",
                "fields": fields,
                "socket_path": sock_path.to_str().unwrap(),
            })),
            b"",
            dir.path(),
        )
        .expect_err("bad field name must be refused");
        assert_eq!(err.code, "invalid_request", "field {bad:?}: {err}");
    }
}
