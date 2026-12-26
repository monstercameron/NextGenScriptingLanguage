use std::fs;
use std::process::Command;

#[test]
#[cfg(unix)]
fn checkpoint_refuses_an_explicitly_marked_runtime_output_before_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-CHECKPOINT-SECRET-315";
    fs::write(
        directory.path().join("secret.program"),
        format!(
            "run \"printf\" with arguments [\"%s\", \"{canary}\"] as token and keep secret\nuse value token\n"
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--checkpoint", "ck"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("cannot be persisted"), "{error}");
    assert!(!error.contains(canary));
    assert!(!directory.path().join("ck").exists());
}

#[test]
#[cfg(unix)]
fn checkpoint_refuses_a_runtime_secret_forwarded_to_workflow_environment() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "run \"printf\" with arguments [\"%s\", \"CANARY-CHECKPOINT-ENV-315\"] as token and keep secret\nuse environment {\"TOKEN\": token}\nrun \"sh\" with arguments [\"-c\", \"touch checkpoint-effect\"]\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--checkpoint", "checkpoint"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("cannot be persisted"), "{error}");
    assert!(!error.contains("CANARY-CHECKPOINT-ENV-315"));
    assert!(!directory.path().join("checkpoint").exists());
    assert!(!directory.path().join("checkpoint-effect").exists());
}

#[test]
#[cfg(unix)]
fn checkpoint_refuses_a_secret_reusable_program_before_inner_effects() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-NESTED-CHECKPOINT-315";
    fs::write(directory.path().join("credential.txt"), canary).unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "define a program named reveal\n  run \"sh\" with arguments [\"-c\", \"touch nested-effect\"]\n  run \"cat\" with arguments [\"credential.txt\"]\nrun program reveal as token and keep secret\nuse value token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--checkpoint", "checkpoint"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("cannot be persisted"), "{error}");
    assert!(!error.contains(canary));
    assert!(!directory.path().join("checkpoint").exists());
    assert!(!directory.path().join("nested-effect").exists());
}

#[test]
fn check_rejects_secret_prompt_inputs_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-PROMPT-ARG-315";
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\nrun printf with message token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "check",
            "secret.program",
            "--input",
            &format!("token={canary}"),
        ])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("cannot be passed as a command argument"),
        "{error}"
    );
    assert!(!error.contains(canary));
}

#[test]
fn check_rejects_secret_pipeline_derived_bindings_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\nuse value token\nthen \"cat\" as echoed\nrun printf with message echoed\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "check",
            "secret.program",
            "--input",
            "token=PIPELINE-CANARY-315",
        ])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret binding \"echoed\""));
}

#[test]
fn check_rejects_bindings_derived_from_secret_environment_overlays() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token} as echoed\nrun printf with message echoed\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret binding \"echoed\""));
}

#[test]
fn explain_withholds_literal_arguments_to_marked_secret_calls() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-EXPLAIN-SECRET-315";
    fs::write(
        directory.path().join("secret.program"),
        format!("run printf with message \"{canary}\" as token and keep secret\nuse value token\n"),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["explain", "secret.program"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains(canary));
}

#[test]
fn cli_failure_diagnostic_redacts_a_secret_input() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-FAIL-DIAGNOSTIC-315";
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\nfail with message token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "run",
            "secret.program",
            "--input",
            &format!("token={canary}"),
        ])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(canary));
}

#[test]
#[cfg(unix)]
fn cli_failure_diagnostic_redacts_transformed_secret_stderr() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "FAIL-CANARY-TRANSFORMED-315";
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\" | head -c 12 >&2; exit 1\"] and environment {\"TOKEN\": token}\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "run",
            "secret.program",
            "--json-errors",
            "--input",
            &format!("token={canary}"),
        ])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(!diagnostic.contains(&canary[..12]), "{diagnostic}");
    assert!(!diagnostic.contains(canary), "{diagnostic}");
    let object: serde_json::Value =
        serde_json::from_str(diagnostic.lines().last().unwrap()).unwrap();
    assert_eq!(object["code"], "command_failed", "{object}");
}

#[test]
#[cfg(unix)]
fn cli_redacted_runtime_error_preserves_signal_exit_status() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\nrun \"sh\" with arguments [\"-c\", \"kill -TERM $$\"] and environment {\"TOKEN\": token}\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "run",
            "secret.program",
            "--input",
            "token=SIGNAL-STATUS-315",
        ])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(143));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SIGNAL-STATUS-315"));
}

#[test]
fn check_rejects_secret_environment_inputs_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-ENV-ARG-315";
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from environment \"RUNTIME_TOKEN_315\"\nrun printf with message token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program"])
        .current_dir(directory.path())
        .env("RUNTIME_TOKEN_315", canary)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("cannot be passed as a command argument"),
        "{error}"
    );
    assert!(!error.contains(canary));
}

#[test]
fn check_allows_an_explicitly_public_environment_input_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("public.program"),
        "accept home_dir as text from public environment \"HOME\"\nrun printf with message home_dir\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "public.program"])
        .current_dir(directory.path())
        .env("HOME", "/home/compat")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn check_rejects_catch_records_from_secret_failure_flows_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from secret prompt \"Token?\"\ntry\n  use value token\n  then \"sh\" with arguments [\"-c\", \"head -c 12 >&2; exit 1\"]\ncatch caught\n  run printf with message caught\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret binding \"caught\""));
}

#[test]
fn check_rejects_secret_task_group_aggregate_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "parallel at most 1 as results\n  run printf with message \"GROUP-SECRET\" as token and keep secret\nrun printf with message results\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret binding \"results\""));
}

#[test]
fn secret_task_group_values_remain_available_to_explicit_stdin_flow() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "TASK-INTERNAL-SECRET-315";
    fs::write(
        directory.path().join("secret.program"),
        format!(
            "parallel at most 1 as results\n  run printf with message \"{canary}\" as token and keep secret\nthen encode results as json\nthen \"cat\"\n"
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Task-group JSON records always redact registered secrets (issue #411),
    // while remaining available to explicit downstream stdin stages.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains(canary), "{stdout}");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let bytes = value["tasks"][0]["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|byte| byte.as_u64().unwrap() as u8)
        .collect::<Vec<_>>();
    assert_eq!(bytes, b"[REDACTED]");
}

#[test]
fn check_rejects_secret_foreach_items_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "accept tokens as json from environment \"RUNTIME_TOKENS\"\nfor each item in tokens\n  run printf with message item\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program", "--input", "tokens=[\"PRIVATE\"]"])
        .current_dir(directory.path())
        .env("RUNTIME_TOKENS", "[\"PRIVATE\"]")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("secret binding \"item\""),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn check_rejects_secret_json_projections_in_command_arguments() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "run printf with message \"{\\\"token\\\":\\\"JSON-SECRET\\\"}\" as raw and keep secret\nuse value raw\nthen parse json as parsed\ntake text at \"/token\" from parsed as token\nrun printf with message token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("secret binding \"token\""),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn check_rejects_secret_input_forwarded_into_reusable_program_stdin() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "define a program named worker\n  read from stdin as message\n  run printf with message message\naccept token as text from secret prompt \"Token?\"\nuse value token\nthen program worker\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program", "--input", "token=PRIVATE"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("secret binding \"message\""));
}

#[test]
fn check_rejects_secret_inputs_forwarded_to_reusable_program_calls() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "define a program named worker\n  accept value as text\n  run printf with message value\naccept token as text from secret prompt \"Token?\"\nrun program worker with value token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "secret.program", "--input", "token=private"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("cannot be passed as a command argument"),
        "{error}"
    );
    assert!(!error.contains("private"));
}

#[test]
#[cfg(unix)]
fn checkpoint_refuses_env_load_secret_before_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-ENV-LOAD-CHECKPOINT-315";
    fs::write(
        directory.path().join("secret.env"),
        format!("API_TOKEN={canary}\n"),
    )
    .unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "run \"cat\" with arguments [\"secret.env\"]\nthen env.load with secret true as loaded\ntake text at \"/API_TOKEN\" from loaded as token\nuse value token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--checkpoint", "ck"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("cannot be persisted"), "{error}");
    assert!(!error.contains(canary));
    assert!(!directory.path().join("ck").exists());
}

#[test]
#[cfg(unix)]
fn checkpoint_refuses_private_environment_input_before_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-ENV-INPUT-CHECKPOINT-315";
    fs::write(
        directory.path().join("secret.program"),
        "accept token as text from environment \"PRIVATE_TOKEN_315\"\nuse value token\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--checkpoint", "ck"])
        .env("PRIVATE_TOKEN_315", canary)
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("sensitive input"), "{error}");
    assert!(!error.contains(canary));
    assert!(!directory.path().join("ck").exists());
}

#[test]
fn check_json_reports_secret_in_argument_for_keep_secret_and_env_load() {
    let directory = tempfile::tempdir().unwrap();
    for (name, source, binding) in [
        (
            "keep_secret.program",
            "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nrun \"printf\" with arguments [\"%s\", token]\n",
            "token",
        ),
        (
            "env_load_secret.program",
            "use value \"TOKEN=secret\"\nthen env.load with secret true as loaded\nrun \"printf\" with arguments [\"%s\", loaded]\n",
            "loaded",
        ),
    ] {
        fs::write(directory.path().join(name), source).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_execute"))
            .args(["check", name, "--json"])
            .current_dir(directory.path())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{name}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let diagnostic = report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["code"] == "check.secret_in_argument")
            .unwrap_or_else(|| panic!("{name}: missing check.secret_in_argument in {report:#}"));
        assert_eq!(diagnostic["severity"], "error", "{name}");
        let message = diagnostic["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("secret binding \"{binding}\""))
                && message.contains("use value")
                && message.contains("and environment"),
            "{name}: {message}"
        );
    }
}

#[test]
#[cfg(unix)]
fn check_allows_keep_secret_via_stdin_and_environment_and_public_env_load() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("safe.program"),
        "run \"sh\" with arguments [\"-c\", \"cat secret.txt\"] as token and keep secret\nuse value token\nthen \"cat\"\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token}\nuse value \"MODE=dev\"\nthen env.load with secret false as config\ntake text at \"/MODE\" from config as mode\nrun \"printf\" with arguments [\"%s\", mode]\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", "safe.program", "--json"])
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[cfg(unix)]
fn record_and_explain_withhold_runtime_secret_read_from_file() {
    let directory = tempfile::tempdir().unwrap();
    let canary = "CANARY-FILE-RUNTIME-RECORD-315";
    fs::write(directory.path().join("credential.txt"), canary).unwrap();
    fs::write(
        directory.path().join("secret.program"),
        "run \"sh\" with arguments [\"-c\", \"cat credential.txt\"] as token and keep secret\nrun \"sh\" with arguments [\"-c\", \"printf '%s' \\\"$TOKEN\\\"\"] and environment {\"TOKEN\": token}\n",
    )
    .unwrap();
    let run = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["run", "secret.program", "--record", "rec"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let mut stack = vec![directory.path().join("rec")];
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let entry_path = entry.path();
            if entry_path.is_dir() {
                stack.push(entry_path);
            } else {
                let text = String::from_utf8_lossy(&fs::read(&entry_path).unwrap()).into_owned();
                assert!(
                    !text.contains(canary),
                    "secret leaked into {}: {text}",
                    entry_path.display()
                );
            }
        }
    }
    let explain = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["explain", "secret.program", "--json"])
        .env_remove("GITHUB_ACTIONS")
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    assert!(!String::from_utf8_lossy(&explain.stdout).contains(canary));
}
