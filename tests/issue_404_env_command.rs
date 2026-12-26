//! Issue #404 (env subcommand), #544 (--record with --checkpoint), #253 (help for
//! test and repair) and the help text for --schedule-state, --hardening and --filter.
//!
//! Tests that load the default manifests fail on the Windows development machine
//! with the trust-gate ACL message; they are kept and run in the clean export.

#[cfg(unix)]
use std::fs;
use std::process::Command;

fn execute() -> Command {
    Command::new(env!("CARGO_BIN_EXE_execute"))
}

#[test]
fn env_refuses_formats_other_than_bash() {
    for format in ["zsh", "fish", "systemd", "dotenv", "json"] {
        let output = execute()
            .args(["env", "missing.program", "--format", format])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{format} should be refused");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("env supports --format bash only"),
            "{format}: {stderr}"
        );
    }
}

#[test]
fn test_and_repair_print_usage_and_exit_zero() {
    for name in ["test", "repair"] {
        let output = execute().args([name, "--help"]).output().unwrap();
        assert!(output.status.success(), "{name} --help failed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.starts_with(&format!("Usage: execute {name}")),
            "{stdout}"
        );
    }
}

#[test]
fn top_level_help_lists_env_schedule_state_hardening_and_filter() {
    let output = execute().arg("--help").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for expected in [
        "execute env PROGRAM --format bash",
        "--schedule-state FILE",
        "--hardening MODE",
        "--filter NAME",
    ] {
        assert!(stdout.contains(expected), "missing {expected:?} in help");
    }
}

#[cfg(unix)]
#[test]
fn env_output_evaluates_in_sh_to_the_same_values() {
    let dir = tempfile::tempdir().unwrap();
    let json_path = dir.path().join("values.json");
    let note = "it's \"q\" $(id)\nnext";
    let json = serde_json::json!({"LANG": "C.UTF-8", "NOTE": note});
    fs::write(&json_path, json.to_string()).unwrap();
    let program_path = dir.path().join("locale.program");
    fs::write(
        &program_path,
        format!(
            "produce json\nrun \"cat\" with arguments [{}]\n",
            serde_json::to_string(&json_path.display().to_string()).unwrap()
        ),
    )
    .unwrap();

    let output = execute()
        .arg("env")
        .arg(&program_path)
        .args(["--format", "bash"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let lines = String::from_utf8(output.stdout).unwrap();

    let evaluated = Command::new("sh")
        .arg("-c")
        .arg("eval \"$1\"; printf '%s' \"$NOTE\"; printf '|%s' \"$LANG\"")
        .arg("sh")
        .arg(&lines)
        .output()
        .unwrap();
    assert!(evaluated.status.success());
    assert_eq!(
        String::from_utf8(evaluated.stdout).unwrap(),
        format!("{note}|C.UTF-8")
    );
}

#[cfg(unix)]
#[test]
fn env_locale_fallback_reproduces_omarchy_envs_in_c_locale_shell() {
    let dir = tempfile::tempdir().unwrap();
    let json_path = dir.path().join("locale.json");
    let vars = [
        ("LANG", "C.UTF-8"),
        ("LANGUAGE", "en_US:en"),
        ("LC_CTYPE", "C.UTF-8"),
        ("LC_NUMERIC", "C.UTF-8"),
        ("LC_TIME", "C.UTF-8"),
        ("LC_COLLATE", "C.UTF-8"),
        ("LC_MONETARY", "C.UTF-8"),
        ("LC_MESSAGES", "C.UTF-8"),
        ("LC_PAPER", "C.UTF-8"),
        ("LC_NAME", "C.UTF-8"),
        ("LC_ADDRESS", "C.UTF-8"),
        ("LC_TELEPHONE", "C.UTF-8"),
        ("LC_MEASUREMENT", "C.UTF-8"),
        ("LC_IDENTIFICATION", "C.UTF-8"),
    ];
    let mut map = serde_json::Map::new();
    for (k, v) in vars {
        map.insert(k.to_string(), serde_json::Value::String(v.to_string()));
    }
    fs::write(&json_path, serde_json::Value::Object(map).to_string()).unwrap();

    let program_path = dir.path().join("locale-fallback.program");
    fs::write(
        &program_path,
        format!(
            "produce json\nrun \"cat\" with arguments [{}]\n",
            serde_json::to_string(&json_path.display().to_string()).unwrap()
        ),
    )
    .unwrap();

    let output = execute()
        .arg("env")
        .arg(&program_path)
        .args(["--format", "bash"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let lines = String::from_utf8(output.stdout).unwrap();

    let mut sh = Command::new("sh");
    sh.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        sh.env("PATH", path);
    }
    let evaluated = sh
        .arg("-c")
        .arg(
            "eval \"$1\"; \
             printf '%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s|%s' \
             \"$LANG\" \"$LANGUAGE\" \"$LC_CTYPE\" \"$LC_NUMERIC\" \"$LC_TIME\" \
             \"$LC_COLLATE\" \"$LC_MONETARY\" \"$LC_MESSAGES\" \"$LC_PAPER\" \
             \"$LC_NAME\" \"$LC_ADDRESS\" \"$LC_TELEPHONE\" \"$LC_MEASUREMENT\" \
             \"$LC_IDENTIFICATION\"",
        )
        .arg("sh")
        .arg(&lines)
        .output()
        .unwrap();
    assert!(evaluated.status.success(), "{evaluated:?}");
    let expected = vars.iter().map(|(_, v)| *v).collect::<Vec<_>>().join("|");
    assert_eq!(String::from_utf8(evaluated.stdout).unwrap(), expected);
}

#[cfg(unix)]
#[test]
fn env_output_blocks_command_injection_in_bash() {
    let dir = tempfile::tempdir().unwrap();
    let pwn_path = dir.path().join("pwn");
    let json_path = dir.path().join("payload.json");
    let payload = format!(
        "'; touch {}; echo '$(touch {}) `touch {}` %h %u\nline2",
        pwn_path.display(),
        pwn_path.display(),
        pwn_path.display()
    );
    let json = serde_json::json!({"PAYLOAD": payload});
    fs::write(&json_path, json.to_string()).unwrap();
    let program_path = dir.path().join("inject.program");
    fs::write(
        &program_path,
        format!(
            "produce json\nrun \"cat\" with arguments [{}]\n",
            serde_json::to_string(&json_path.display().to_string()).unwrap()
        ),
    )
    .unwrap();

    let output = execute()
        .arg("env")
        .arg(&program_path)
        .args(["--format", "bash"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let lines = String::from_utf8(output.stdout).unwrap();

    let evaluated = Command::new("bash")
        .arg("-c")
        .arg("eval \"$1\"; printf '%s' \"$PAYLOAD\"")
        .arg("bash")
        .arg(&lines)
        .output()
        .unwrap();
    assert!(evaluated.status.success(), "{evaluated:?}");
    assert_eq!(String::from_utf8(evaluated.stdout).unwrap(), payload);
    assert!(
        !pwn_path.exists(),
        "shell metacharacters in value must never execute"
    );
}

#[cfg(unix)]
#[test]
fn env_rejects_invalid_names_and_nul_values() {
    let dir = tempfile::tempdir().unwrap();
    for (case, content) in [
        (
            "bad_name",
            serde_json::json!({"BAD NAME": "ok"}).to_string(),
        ),
        ("digit_name", serde_json::json!({"1X": "ok"}).to_string()),
        ("semi_name", serde_json::json!({"X;id": "ok"}).to_string()),
        ("eq_name", serde_json::json!({"A=B": "ok"}).to_string()),
        ("nul_value", "{\"OK\":\"a\\u0000b\"}".to_string()),
    ] {
        let json_path = dir.path().join(format!("{case}.json"));
        fs::write(&json_path, content).unwrap();
        let program_path = dir.path().join(format!("{case}.program"));
        fs::write(
            &program_path,
            format!(
            "produce json\nrun \"cat\" with arguments [{}]\n",
            serde_json::to_string(&json_path.display().to_string()).unwrap()
        ),
        )
        .unwrap();
        let output = execute()
            .arg("env")
            .arg(&program_path)
            .args(["--format", "bash"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{case} should fail");
        assert!(
            output.stdout.is_empty(),
            "{case} should not emit partial stdout"
        );
    }
}

#[cfg(unix)]
#[test]
fn record_with_checkpoint_runs_and_writes_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let program_path = dir.path().join("finite.program");
    fs::write(&program_path, "run \"true\"\n").unwrap();
    let record_dir = dir.path().join("record");
    let checkpoint_dir = dir.path().join("checkpoint");

    let output = execute()
        .arg("run")
        .arg(&program_path)
        .arg("--record")
        .arg(&record_dir)
        .arg("--checkpoint")
        .arg(&checkpoint_dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(record_dir.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("cannot be combined with checkpoints"),
        "{stderr}"
    );
}

/// env runs the program, so a policy header that denies its effects refuses it before the
/// first step, exactly as `run` does.
#[cfg(feature = "agent-advisory")]
#[test]
fn env_refuses_a_program_whose_policy_header_denies_its_effects() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("p.program"),
        "# execute-policy: allow none\nproduce json\nuse value \"x\"\nthen save to \"written.txt\"\n",
    )
    .unwrap();
    let output = execute()
        .current_dir(dir.path())
        .args(["env", "p.program", "--format", "bash"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!dir.path().join("written.txt").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("execute-policy header denies effects"),
        "{stderr}"
    );
}
