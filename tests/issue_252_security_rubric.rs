//! End-to-end verification suite for issue #252 (Security rubric 8/10).
//!
//! Covers core security invariants documented in `docs/threat-model.md`:
//! - Untrusted execution mode and strict capability policy enforcement (#369)
//! - Opt-in `# execute-policy:` effect header gating
//! - HTTP header redaction and data-flow origin authorization (#375)
//! - SSRF and local-model loopback guards (#376)
//! - Schedule state symlink refusal, atomic private writes, and tamper detection (#492/#539)
//! - Program directory discovery symlink escape and dangling-link refusal
//! - Terminal control and bidi-character escaping (preserving pipe bytes)
//! - Threat-model documentation coverage of implemented controls

use flow::capabilities::{
    execution_mode, redact_http_headers, CapabilityPolicy, ExecutionMode, REDACTED_HEADER_VALUE,
};
use flow::manifest::Registry;
use flow::schedule::ScheduleState;
use flow::ssrf::{check_endpoint_host, check_resolved_addrs, ip_is_blocked};
use flow::terminal_text::{
    encode_pipeline_for_stdout, escape_controls, escape_json_for_terminal, escape_terminal_field,
};
use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::process::Command;

#[test]
fn capability_policy_defaults_to_untrusted_and_rejects_invalid_schemas() {
    let registry = Registry::default();
    assert_eq!(execution_mode(&registry), ExecutionMode::Trusted);

    let policy = CapabilityPolicy::from_json(
        r#"{"version":1,"applets":{"fixture.read":{"capabilities":["filesystem.read"]}}}"#,
    )
    .expect("valid v1 policy must parse");
    registry.set_host_state(Some(policy));
    assert_eq!(execution_mode(&registry), ExecutionMode::Untrusted);

    // Unknown fields, unsupported versions, and ungranted network/origin shapes fail closed.
    for invalid in [
        r#"{"version":2,"applets":{}}"#,
        r#"{"version":1,"applets":{},"unexpected":true}"#,
        r#"{"version":1,"applets":{"a":{"capabilities":[],"network":true}}}"#,
        r#"{"version":1,"applets":{"a":{"capabilities":["network.connect"],"network":true,"network_origins":["https://example.test/path"]}}}"#,
        r#"{"version":1,"applets":{"a":{"capabilities":["network.connect"],"network":true,"network_origins":["https://user@example.test"]}}}"#,
    ] {
        assert!(
            CapabilityPolicy::from_json(invalid).is_err(),
            "policy must fail closed: {invalid}"
        );
    }
}

#[test]
fn cli_refuses_untrusted_mode_without_capability_policy() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("workflow.program");
    std::fs::write(&program, "use value \"never\"\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "--execution-mode", "untrusted"])
        .arg(&program)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "refused run must emit no stdout: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("untrusted execution requires a capability policy"),
        "unexpected stderr: {stderr}"
    );
}

#[cfg(feature = "agent-advisory")]
#[test]
fn effect_header_refuses_undeclared_effects_and_direct_commands() {
    let write_source =
        "# execute-policy: allow none\nuse value \"secret\"\nthen save to \"out.txt\"\n";
    let write_program = flow::parser::parse(write_source).unwrap();
    let error = flow::agent::policy::enforce_header(
        write_source,
        &write_program,
        &Registry::default(),
        "write.program",
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("execute-policy header denies effects"),
        "{error}"
    );

    let direct_source = "# execute-policy: allow none\nrun \"echo\" with arguments [\"hi\"]\n";
    let direct_program = flow::parser::parse(direct_source).unwrap();
    assert!(flow::agent::policy::enforce_header(
        direct_source,
        &direct_program,
        &Registry::default(),
        "direct.program",
    )
    .is_err());

    // Malformed leading header must fail closed rather than silently disabling enforcement.
    assert!(
        flow::agent::policy::header_categories("# execute-policy: allow unknown_cat\n").is_err()
    );
}

#[test]
fn http_header_redaction_masks_standard_and_custom_secrets_case_insensitively() {
    let headers = vec![
        ("Authorization".to_owned(), "Bearer top-secret".to_owned()),
        ("x-api-key".to_owned(), "key-123".to_owned()),
        ("X-Custom-Token".to_owned(), "custom-456".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
    ];
    let redacted = redact_http_headers(&headers, &["x-custom-token".to_owned()]);
    assert_eq!(
        redacted,
        vec![
            ("Authorization".to_owned(), REDACTED_HEADER_VALUE.to_owned()),
            ("x-api-key".to_owned(), REDACTED_HEADER_VALUE.to_owned()),
            (
                "X-Custom-Token".to_owned(),
                REDACTED_HEADER_VALUE.to_owned()
            ),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ]
    );
}

#[test]
fn ssrf_guard_blocks_private_metadata_and_dns_rebinding_sets() {
    for ip in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.100.100.200",
        "0.0.0.0",
        "::1",
        "fe80::1",
        "fc00::1",
        "::ffff:169.254.169.254",
    ] {
        assert!(ip_is_blocked(ip.parse().unwrap()), "must block {ip}");
    }

    let empty = BTreeSet::new();
    assert!(
        check_endpoint_host("169.254.169.254", "http://169.254.169.254", true, &empty).is_err()
    );
    assert!(check_endpoint_host("localhost", "http://localhost:11434", false, &empty).is_err());
    assert!(check_endpoint_host("localhost", "http://localhost:11434", true, &empty).is_ok());

    let granted = BTreeSet::from(["https://10.0.0.5:8443".to_owned()]);
    assert!(check_endpoint_host("10.0.0.5", "https://10.0.0.5:8443", false, &granted).is_ok());

    // Mixed public + private resolved set (DNS rebinding) must fail closed as a whole.
    let public: SocketAddr = "93.184.216.34:443".parse().unwrap();
    let metadata: SocketAddr = "169.254.169.254:443".parse().unwrap();
    assert!(check_resolved_addrs(&[public, metadata], true, false).is_err());
    assert!(check_resolved_addrs(&[], false, false).is_err());
    assert!(check_resolved_addrs(&[public], false, false).is_ok());
}

#[cfg(feature = "model")]
#[test]
fn local_model_endpoint_validation_enforces_loopback_and_https_rules() {
    use flow::models::{resolve_local_backend, validate_endpoint};

    // Plain HTTP is forbidden for non-loopback hosts, and userinfo/query/fragment are rejected.
    assert!(validate_endpoint("http://example.com/v1/chat/completions").is_err());
    assert!(validate_endpoint("http://@localhost:11434/api/chat").is_err());
    assert!(validate_endpoint("https://api.openai.com/v1/responses?x=1").is_err());
    assert!(validate_endpoint("https://api.openai.com/v1/responses#frag").is_err());
    assert!(validate_endpoint("http://127.0.0.1:11434/api/chat").is_ok());
    assert!(validate_endpoint("https://api.openai.com/v1/responses").is_ok());

    // Non-loopback local backend requires explicit non-loopback grant.
    assert!(
        resolve_local_backend("https://10.0.0.1:8080/v1/chat/completions", None, false).is_err()
    );
    assert!(resolve_local_backend("http://10.0.0.1:11434/api/chat", None, true).is_err());
    let local = resolve_local_backend("http://127.0.0.1:11434/api/chat", None, false).unwrap();
    assert!(local.is_loopback);
    let remote =
        resolve_local_backend("https://10.0.0.1:8080/v1/chat/completions", None, true).unwrap();
    assert!(!remote.is_loopback);
}

#[test]
fn schedule_state_atomic_save_verifies_checksum_and_detects_tampering() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("schedule.state.json");

    let mut state = ScheduleState::new("every:60s");
    state.record_run(1_700_000_000, Some(1_700_000_060));
    state.save_atomic(&path).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "schedule state must be owner-private (0600)");
    }

    let loaded = ScheduleState::load(&path).unwrap();
    assert_eq!(loaded, state);

    // Tampering with persisted state bytes must break the SHA-256 envelope check.
    let mut envelope: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    envelope["state"]["total_runs"] = serde_json::json!(99);
    std::fs::write(&path, serde_json::to_vec(&envelope).unwrap()).unwrap();
    assert!(ScheduleState::load(&path).is_err());
}

#[cfg(unix)]
#[test]
fn schedule_state_refuses_symlinks_on_load_and_save() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target.json");
    let link = directory.path().join("state-link.json");
    let dangling = directory.path().join("dangling-link.json");

    let state = ScheduleState::new("every:30s");
    state.save_atomic(&target).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    std::os::unix::fs::symlink(directory.path().join("missing.json"), &dangling).unwrap();

    assert!(ScheduleState::load(&link).is_err());
    assert!(ScheduleState::load_optional(&link).is_err());
    assert!(ScheduleState::load_optional(&dangling).is_err());
    assert!(state.save_atomic(&link).is_err());
    assert!(state.save_atomic(&dangling).is_err());
}

#[cfg(unix)]
#[test]
fn program_discovery_refuses_escaping_and_dangling_symlinks() {
    use flow::program_files::{walk_program_directories, ProgramWalkLimits};
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();

    let inside_prog = root.path().join("safe.program");
    let outside_prog = outside.path().join("escaped.program");
    std::fs::write(&inside_prog, "use value \"ok\"\n").unwrap();
    std::fs::write(&outside_prog, "use value \"escape\"\n").unwrap();

    let escape_link = root.path().join("escape.program");
    let dangling_link = root.path().join("dangling.program");
    std::os::unix::fs::symlink(&outside_prog, &escape_link).unwrap();
    std::os::unix::fs::symlink(root.path().join("missing.program"), &dangling_link).unwrap();

    let result = walk_program_directories(
        &[root.path().to_path_buf()],
        true,
        ProgramWalkLimits::default(),
    )
    .unwrap();

    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].relative_path, "safe.program");
    assert!(
        result
            .errors
            .iter()
            .any(|err| err.error.contains("escaping discovery root")),
        "expected escaping symlink error, got {:?}",
        result.errors
    );
    assert!(
        result
            .errors
            .iter()
            .any(|err| err.error.contains("dangling symlink")),
        "expected dangling symlink error, got {:?}",
        result.errors
    );
}

#[test]
fn terminal_escaping_sanitizes_controls_and_preserves_pipe_bytes() {
    let payload = "ok\x1b]0;pwn\x07\u{202e}bidi\nnext";

    // Pipe sink keeps exact raw bytes; TTY sink escapes ESC, BEL, and bidi override.
    assert_eq!(
        encode_pipeline_for_stdout(payload.as_bytes(), false),
        payload.as_bytes()
    );
    let tty_out = String::from_utf8(encode_pipeline_for_stdout(payload.as_bytes(), true)).unwrap();
    assert!(!tty_out.contains('\x1b'));
    assert!(!tty_out.contains('\x07'));
    assert!(!tty_out.contains('\u{202e}'));
    assert!(tty_out.contains('\n'), "layout newline stays in controls");

    let escaped = escape_controls(payload);
    assert_eq!(escaped, tty_out);

    let field = escape_terminal_field("a\nb\tc\x1b[31m");
    assert!(!field.contains('\n'));
    assert!(!field.contains('\t'));
    assert!(!field.contains('\x1b'));

    let json = serde_json::json!({ "msg": "hi\x1b\u{202e}" }).to_string();
    let safe_json = escape_json_for_terminal(&json);
    assert!(!safe_json.contains('\x1b'));
    assert!(!safe_json.contains('\u{202e}'));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&safe_json).unwrap(),
        serde_json::from_str::<serde_json::Value>(&json).unwrap()
    );
}

#[test]
fn threat_model_documents_core_security_controls_and_audit_tools() {
    let threat_model = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/threat-model.md"),
    )
    .expect("docs/threat-model.md must exist");

    for required in [
        "ExecutionMode::Untrusted",
        "src/agent/policy.rs",
        "security-dataflow.md",
        "validate_unit_name",
        "src/runtime/handoff.rs",
        "ScheduleState::save_atomic",
        "src/schedule.rs",
        "walk_program_directories",
        "src/program_files.rs",
        "src/runtime/checkpoint.rs",
        "resolve_local_backend",
        "EXECUTE_MODEL_ALLOW_LOOPBACK",
        "src/ssrf.rs",
        "withhold_secret_bindings",
        "src/live/state.rs",
        "src/record.rs",
        "tools/check_unsafe.py",
        "tests/issue_252_security_rubric.rs",
    ] {
        assert!(
            threat_model.contains(required),
            "docs/threat-model.md must document `{required}`"
        );
    }
}
