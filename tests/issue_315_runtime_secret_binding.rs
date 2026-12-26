//! Issue #315: a step result bound with `and keep secret` is registered with the
//! shared secret redactor when it is bound, so every later redaction point (records,
//! traces, live views, diagnostics) shows the placeholder instead of the value.
//! Measured through the public runtime API, so it runs on Windows and Unix.
use std::sync::{atomic::AtomicBool, Arc};

const CANARY: &str = "CANARY-315-RUNTIME-SECRET";

fn secret_output_source() -> String {
    // The step result is the command's output; the trailing newline is not part of the value.
    let command = if cfg!(windows) {
        format!("run \"cmd\" with arguments [\"/C\", \"echo {CANARY}\"] as token and keep secret\n")
    } else {
        format!("run \"sh\" with arguments [\"-c\", \"printf '%s' {CANARY}\"] as token and keep secret\n")
    };
    format!("{command}use value token\n")
}

#[test]
fn runtime_bound_secret_output_is_registered_before_later_steps() {
    let folder = tempfile::tempdir().unwrap();
    let program = flow::parser::parse(&secret_output_source()).unwrap();
    let registry = flow::manifest::Registry::default();
    let options = flow::runtime::RunOptions::new(folder.path().to_path_buf());
    flow::runtime::run_with_context(
        &program,
        &registry,
        &options,
        Default::default(),
        Vec::new(),
        Arc::new(AtomicBool::new(false)),
    )
    .expect("secret-marked command runs");

    let redactor = flow::security::secret_redactor(&registry);
    assert_eq!(
        redactor.redact_text(&format!("token={CANARY}")),
        "token=[REDACTED]"
    );
}

fn secret_test_registry() -> flow::manifest::Registry {
    flow::manifest::Registry::from_sources(&[
        serde_json::json!({
            "name": "fixture.flags",
            "binary": "fixture-flags",
            "accepts_stdin": true,
            "parameters": {
                "flags": { "type": "list", "items": "string" }
            },
            "arguments": [{ "when_present": "flags", "append": [{ "spread": "flags" }] }],
            "contract": {
                "version": 1,
                "backend": "command",
                "lifecycle": { "kind": "oneshot" },
                "output": { "type": "text", "encoding": "raw" },
                "capabilities": ["process.exec"],
                "effects": []
            }
        })
        .to_string(),
        include_str!("../manifests/core.env_load.json").to_owned(),
    ])
    .unwrap()
}

#[test]
fn static_analysis_rejects_secret_bindings_in_native_command_argv() {
    let registry = secret_test_registry();
    for (label, source, binding) in [
        (
            "secret prompt in direct arguments",
            "accept token as text from secret prompt \"Token?\"\nrun \"printf\" with arguments [\"%s\", token]\n",
            "token",
        ),
        (
            "private environment in direct arguments",
            "accept token as text from environment \"API_TOKEN\"\nrun \"printf\" with arguments [\"%s\", token]\n",
            "token",
        ),
        (
            "keep secret in direct arguments",
            "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun \"printf\" with arguments [\"%s\", token]\n",
            "token",
        ),
        (
            "keep secret in command flags",
            "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun fixture.flags with flags [token]\n",
            "token",
        ),
        (
            "env.load secret true in direct arguments",
            "use value \"TOKEN=secret\"\nthen env.load with secret true as loaded\nrun \"printf\" with arguments [\"%s\", loaded]\n",
            "loaded",
        ),
        (
            "env.load secret list in direct arguments",
            "use value \"TOKEN=secret\"\nthen env.load with secret [\"TOKEN\"] as loaded\nrun \"printf\" with arguments [\"%s\", loaded]\n",
            "loaded",
        ),
    ] {
        let diagnostics = flow::diagnostics::analyze_source(source, &registry);
        let diagnostic = diagnostics
            .iter()
            .find(|item| item.code == "check.secret_in_argument")
            .unwrap_or_else(|| panic!("{label}: missing check.secret_in_argument in {diagnostics:#?}"));
        assert_eq!(
            diagnostic.severity,
            flow::diagnostics::DiagnosticSeverity::Error,
            "{label}"
        );
        assert!(
            diagnostic.message.contains(&format!("secret binding \"{binding}\"")),
            "{label}: {}",
            diagnostic.message
        );
        assert!(
            diagnostic.message.contains("use value")
                && diagnostic.message.contains("and environment"),
            "{label}: {}",
            diagnostic.message
        );
        assert_eq!(
            &source[diagnostic.span.start_byte..diagnostic.span.end_byte],
            binding,
            "{label}"
        );
    }
}

#[test]
fn static_analysis_allows_secrets_via_stdin_environment_or_public_env() {
    let registry = secret_test_registry();
    for (label, source) in [
        (
            "secret prompt via stdin",
            "accept token as text from secret prompt \"Token?\"\nuse value token\nthen \"cat\"\n",
        ),
        (
            "keep secret via stdin",
            "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nuse value token\nthen \"cat\"\n",
        ),
        (
            "keep secret via and environment",
            "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token}\n",
        ),
        (
            "public environment in direct arguments",
            "accept home as text from public environment \"HOME\"\nrun \"printf\" with arguments [\"%s\", home]\n",
        ),
        (
            "env.load secret false in direct arguments",
            "use value \"MODE=dev\"\nthen env.load with secret false as loaded\nrun \"printf\" with arguments [\"%s\", loaded]\n",
        ),
    ] {
        let diagnostics = flow::diagnostics::analyze_source(source, &registry);
        assert!(
            diagnostics
                .iter()
                .all(|item| item.code != "check.secret_in_argument"),
            "{label}: unexpected diagnostic in {diagnostics:#?}"
        );
    }
}

#[cfg(unix)]
fn assert_no_file_contains(root: &std::path::Path, needle: &str) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let entry_path = entry.path();
            if entry_path.is_dir() {
                stack.push(entry_path);
            } else {
                let bytes = std::fs::read(&entry_path).unwrap();
                let text = String::from_utf8_lossy(&bytes);
                assert!(
                    !text.contains(needle),
                    "secret leaked into {}: {text}",
                    entry_path.display()
                );
            }
        }
    }
}

#[test]
#[cfg(unix)]
fn record_trace_blobs_and_explain_redact_runtime_secret_binding() {
    let folder = tempfile::tempdir().unwrap();
    let canary = "CANARY-315-RECORD-REDACT-VALUE";
    std::fs::write(folder.path().join("secret.txt"), canary).unwrap();
    std::fs::write(
        folder.path().join("secret.program"),
        "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nuse value token\nthen \"cat\"\n",
    )
    .unwrap();

    let run = std::process::Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--record", "rec"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(folder.path())
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_no_file_contains(&folder.path().join("rec"), canary);

    let explain = std::process::Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["explain", "secret.program", "--json"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(folder.path())
        .output()
        .unwrap();
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    assert!(!String::from_utf8_lossy(&explain.stdout).contains(canary));
    assert!(!String::from_utf8_lossy(&explain.stderr).contains(canary));
}

#[test]
#[cfg(unix)]
fn check_json_emits_secret_in_argument_and_passes_stdin_and_environment() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("bad.program"),
        "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun \"printf\" with arguments [\"%s\", token]\n",
    )
    .unwrap();
    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "bad.program", "--json"])
        .current_dir(folder.path())
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let report: serde_json::Value = serde_json::from_slice(&bad.stdout).unwrap();
    let diagnostics = report["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics.iter().any(|item| {
            item["code"] == "check.secret_in_argument" && item["severity"] == "error"
        }),
        "{report:#}"
    );

    std::fs::write(
        folder.path().join("good.program"),
        "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nuse value token\nthen \"cat\"\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token}\n",
    )
    .unwrap();
    let good = std::process::Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "good.program", "--json"])
        .current_dir(folder.path())
        .output()
        .unwrap();
    assert!(
        good.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&good.stdout),
        String::from_utf8_lossy(&good.stderr)
    );
}
