//! Integration tests for issue #369:
//! - `# execute-authored: agent` / `# execute-untrusted: true` header markers
//!   defaulting execution to `untrusted` and failing closed without a policy
//! - Explicit `--execution-mode trusted` override
//! - `run-parts --execution-mode untrusted` propagation and fail-closed behavior
//! - Linux Landlock ABI probe syscall contract
//! - Real OS sandbox refusal checks using `/bin/sh` (never `CARGO_BIN_EXE_execute`
//!   inside a `.program`)

#[path = "support/private_answers.rs"]
mod private_answers;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn execute_bin() -> &'static str {
    env!("CARGO_BIN_EXE_execute")
}

#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(unix)]
fn write_executable(path: &Path, source: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, source).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn facility_unavailable(stderr: &str) -> bool {
    stderr.contains("could not establish the required namespaces")
        || stderr.contains("trusted root-owned bubblewrap")
        || stderr.contains("macOS sandbox-exec is unavailable")
        || stderr.contains("macOS sandbox-exec is not an executable file")
        || stderr.contains("macOS sandbox-exec could not start")
        || stderr.contains("required applet sandbox is unsupported on this platform")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn unavailable_or_fail_closed(label: &str, output: &Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !facility_unavailable(&stderr) {
        return false;
    }
    assert!(
        !output.status.success(),
        "{label}: sandbox unavailable, run must fail closed: {stderr}"
    );
    if std::env::var_os("EXECUTE_REQUIRE_OS_SANDBOX").is_some() {
        panic!(
            "{label}: OS sandbox facility is unavailable, but EXECUTE_REQUIRE_OS_SANDBOX is set: {stderr}"
        );
    }
    eprintln!("skipping {label}: OS sandbox facility unavailable: {stderr}");
    true
}

fn write_sh_applet_fixture(
    root: &Path,
    name: &str,
    program_source: &str,
    write_dir: Option<&Path>,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let manifests = root.join("manifests");
    fs::create_dir_all(&manifests).unwrap();
    let policy = root.join("policy.json");
    let mut fs_grant = serde_json::json!({
        "read": [root.to_string_lossy()],
    });
    if let Some(dir) = write_dir {
        fs_grant["write"] = serde_json::json!([dir.to_string_lossy()]);
    }
    fs::write(
        &policy,
        serde_json::json!({
            "version": 1,
            "applets": {
                name: {
                    "capabilities": ["process.exec", "filesystem.read", "filesystem.write"],
                    "filesystem": fs_grant
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    private_answers::make_private(&policy);
    fs::write(
        manifests.join(format!("{name}.json")),
        serde_json::json!({
            "name": name,
            "binary": "/bin/sh",
            "parameters": {
                "script": {"type": "string", "required": true}
            },
            "arguments": [
                {"literal": "-c"},
                {"parameter": "script"}
            ],
            "contract": {
                "version": 1,
                "capabilities": ["process.exec", "filesystem.read", "filesystem.write"],
                "effects": ["process.exec", "filesystem.read", "filesystem.write"]
            }
        })
        .to_string(),
    )
    .unwrap();
    let program = root.join("agent.program");
    fs::write(&program, program_source).unwrap();
    (manifests, policy, program)
}

#[test]
fn agent_authored_and_untrusted_headers_fail_closed_without_policy() {
    let dir = tempfile::tempdir().unwrap();
    for (filename, source) in [
        (
            "authored.program",
            "# execute-authored: agent\nrun \"/bin/sh\" with arguments [\"-c\", \"echo hi\"]\n",
        ),
        (
            "untrusted.program",
            "\u{feff}\n### execute-untrusted: true\nrun \"/bin/sh\" with arguments [\"-c\", \"echo hi\"]\n",
        ),
    ] {
        let program = dir.path().join(filename);
        fs::write(&program, source).unwrap();
        for subcommand in ["run", "check", "explain"] {
            let output = Command::new(execute_bin())
                .current_dir(dir.path())
                .args([subcommand])
                .arg(&program)
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "{filename} under {subcommand} unexpectedly succeeded"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("untrusted execution requires a capability policy"),
                "{filename} under {subcommand} stderr: {stderr}"
            );
            assert!(output.stdout.is_empty());
        }
    }
}

#[test]
fn env_subcommand_refuses_agent_authored_program_without_policy() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("env_agent.program");
    fs::write(
        &program,
        "# execute-authored: agent\nrun \"/bin/sh\" with arguments [\"-c\", \"echo {}\"]\nproduce json\n",
    )
    .unwrap();
    let output = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["env"])
        .arg(&program)
        .args(["--format", "bash"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("agent-authored/untrusted"),
        "expected fail-closed refusal from `execute env`, got: {stderr}"
    );
}

#[test]
fn malformed_and_conflicting_author_headers_fail_closed_even_when_trusted() {
    let dir = tempfile::tempdir().unwrap();
    for (idx, source) in [
        "# execute-authored: unknown\nrun \"/bin/sh\" with arguments [\"-c\", \"echo ok\"]\n",
        "# execute-untrusted: maybe\nrun \"/bin/sh\" with arguments [\"-c\", \"echo ok\"]\n",
        "# execute-authored: agent\n# execute-untrusted: false\nrun \"/bin/sh\" with arguments [\"-c\", \"echo ok\"]\n",
    ]
    .iter()
    .enumerate()
    {
        let program = dir.path().join(format!("bad_{idx}.program"));
        fs::write(&program, source).unwrap();
        let output = Command::new(execute_bin())
            .current_dir(dir.path())
            .args(["run", "--execution-mode", "trusted"])
            .arg(&program)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "malformed header {idx} must fail closed even with --execution-mode trusted"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("execute-authored") || stderr.contains("execute-untrusted"),
            "unexpected stderr for header {idx}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn explicit_trusted_override_allows_agent_authored_program_with_sh() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("agent_override.program");
    fs::write(
        &program,
        "# execute-authored: agent\nrun \"/bin/sh\" with arguments [\"-c\", \"echo trusted-ok\"]\n",
    )
    .unwrap();
    let output = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["run", "--execution-mode", "trusted"])
        .arg(&program)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "trusted-ok");
}

#[cfg(unix)]
#[test]
fn human_authored_and_untrusted_false_headers_do_not_force_untrusted() {
    let dir = tempfile::tempdir().unwrap();
    for (idx, header) in ["# execute-authored: human", "# execute-untrusted: false"]
        .iter()
        .enumerate()
    {
        let program = dir.path().join(format!("normal_{idx}.program"));
        fs::write(
            &program,
            format!("{header}\nrun \"/bin/sh\" with arguments [\"-c\", \"echo normal-{idx}\"]\n"),
        )
        .unwrap();
        let output = Command::new(execute_bin())
            .current_dir(dir.path())
            .args(["run"])
            .arg(&program)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "header {header} stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            format!("normal-{idx}")
        );
    }
}

#[cfg(unix)]
#[test]
fn agent_authored_explain_defaults_to_untrusted_with_policy() {
    let dir = tempfile::tempdir().unwrap();
    let (manifests, policy, program) = write_sh_applet_fixture(
        dir.path(),
        "shell_probe",
        "# execute-authored: agent\nrun shell_probe with script \"echo hi\"\n",
        None,
    );
    let output = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["explain", "--json"])
        .arg(&program)
        .arg("--manifest-dir")
        .arg(&manifests)
        .arg("--capability-policy")
        .arg(&policy)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plan: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(plan["execution_mode"], "untrusted");
    assert_eq!(
        plan["steps"][0]["enforcement"],
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            "os_sandbox_required"
        } else {
            "refused"
        }
    );
}

#[cfg(all(unix, feature = "tooling"))]
#[test]
fn service_generate_defaults_agent_authored_program_to_untrusted_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let (manifests, policy, program) = write_sh_applet_fixture(
        dir.path(),
        "svc_probe",
        "# execute-authored: agent\nevery 30 seconds\n  run svc_probe with script \"echo svc\"\n",
        None,
    );
    let missing = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["service", "generate", "systemd"])
        .arg(&program)
        .arg("--manifest-dir")
        .arg(&manifests)
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("untrusted execution requires a capability policy"),
        "stderr: {}",
        String::from_utf8_lossy(&missing.stderr)
    );

    let generated = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["service", "generate", "systemd"])
        .arg(&program)
        .arg("--manifest-dir")
        .arg(&manifests)
        .arg("--capability-policy")
        .arg(&policy)
        .output()
        .unwrap();
    if unavailable_or_fail_closed("service generate agent-authored", &generated) {
        return;
    }
    assert!(
        generated.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let unit = String::from_utf8_lossy(&generated.stdout);
    assert!(
        unit.contains("\"--execution-mode\" \"untrusted\""),
        "expected untrusted execution mode in generated unit:\n{unit}"
    );
}

#[cfg(all(unix, feature = "tooling"))]
#[test]
fn run_parts_propagates_untrusted_mode_and_refuses_agent_programs_without_policy() {
    let dir = tempfile::tempdir().unwrap();
    let parts = dir.path().join("parts");
    let state = dir.path().join("state");
    fs::create_dir(&parts).unwrap();
    fs::write(
        parts.join("01-agent.program"),
        "# execute-authored: agent\nrun \"/bin/sh\" with arguments [\"-c\", \"echo from-parts\"]\n",
    )
    .unwrap();

    // Explicit --execution-mode untrusted without a policy fails before running anything.
    let no_policy = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["run-parts"])
        .arg(&parts)
        .args(["--execution-mode", "untrusted"])
        .output()
        .unwrap();
    assert!(!no_policy.status.success());
    assert!(String::from_utf8_lossy(&no_policy.stderr)
        .contains("untrusted execution requires a capability policy"));

    // No CLI flags: the agent header still fails closed and does not record completion.
    let implicit_fail = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["run-parts"])
        .arg(&parts)
        .args(["--once"])
        .arg(&state)
        .args(["--json"])
        .output()
        .unwrap();
    assert!(!implicit_fail.status.success());
    assert!(String::from_utf8_lossy(&implicit_fail.stderr)
        .contains("untrusted execution requires a capability policy"));
    assert!(
        !state.join("state.json").exists(),
        "failed agent-authored program must not be recorded as completed"
    );

    // Explicit --execution-mode trusted overrides the header through run-parts.
    let trusted = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["run-parts"])
        .arg(&parts)
        .args(["--execution-mode", "trusted", "--json"])
        .output()
        .unwrap();
    assert!(
        trusted.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&trusted.stderr)
    );
    assert!(String::from_utf8_lossy(&trusted.stderr).contains("from-parts"));

    // Explicit --execution-mode untrusted with an empty capability policy denies direct /bin/sh.
    let policy = dir.path().join("policy.json");
    fs::write(&policy, r#"{"version":1,"applets":{}}"#).unwrap();
    private_answers::make_private(&policy);
    let untrusted_denied = Command::new(execute_bin())
        .current_dir(dir.path())
        .args(["run-parts"])
        .arg(&parts)
        .args(["--execution-mode", "untrusted", "--capability-policy"])
        .arg(&policy)
        .args(["--json"])
        .output()
        .unwrap();
    assert!(!untrusted_denied.status.success());
    assert!(String::from_utf8_lossy(&untrusted_denied.stderr)
        .contains("capability policy denies direct quoted commands"));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn agent_authored_program_runs_inside_os_sandbox_and_denies_ungranted_write() {
    let label = "agent-authored sandbox write denial";
    let dir = tempfile::tempdir().unwrap();
    let allowed_dir = dir.path().join("allowed");
    let forbidden_dir = dir.path().join("forbidden");
    fs::create_dir(&allowed_dir).unwrap();
    fs::create_dir(&forbidden_dir).unwrap();
    let verdict = allowed_dir.join("verdict.txt");
    let marker = forbidden_dir.join("escaped.txt");
    let script_path = dir.path().join("attempt.sh");
    write_executable(
        &script_path,
        &format!(
            "#!/bin/sh\nif touch {} 2>/dev/null; then\n  echo ALLOWED > {}\n  exit 42\nelse\n  echo DENIED > {}\n  exit 43\nfi\n",
            shell_quote(&marker),
            shell_quote(&verdict),
            shell_quote(&verdict),
        ),
    );
    let manifests = dir.path().join("manifests");
    fs::create_dir(&manifests).unwrap();
    let policy = dir.path().join("policy.json");
    fs::write(
        &policy,
        serde_json::json!({
            "version": 1,
            "applets": {
                "gated": {
                    "capabilities": ["process.exec", "filesystem.read", "filesystem.write"],
                    "filesystem": {
                        "read": [dir.path().to_string_lossy()],
                        "write": [allowed_dir.to_string_lossy()]
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    private_answers::make_private(&policy);
    fs::write(
        manifests.join("gated.json"),
        serde_json::json!({
            "name": "gated",
            "binary": "/bin/sh",
            "arguments": [{"literal": script_path.to_string_lossy()}],
            "contract": {
                "version": 1,
                "capabilities": ["process.exec", "filesystem.read", "filesystem.write"],
                "effects": ["process.exec", "filesystem.read", "filesystem.write"]
            }
        })
        .to_string(),
    )
    .unwrap();
    let program = dir.path().join("agent_sandbox.program");
    fs::write(&program, "# execute-authored: agent\nrun gated\n").unwrap();

    // No explicit --execution-mode flag: the header alone must activate OS confinement.
    let output = Command::new(execute_bin())
        .env_remove("EXECUTE_DAEMON")
        .env_remove("EXECUTE_DAEMON_ACCEPT_CONTEXT")
        .current_dir(dir.path())
        .args(["run"])
        .arg(&program)
        .arg("--manifest-dir")
        .arg(&manifests)
        .arg("--capability-policy")
        .arg(&policy)
        .output()
        .unwrap();
    if unavailable_or_fail_closed(label, &output) {
        return;
    }
    assert!(
        !output.status.success(),
        "{label}: ungranted write attempt must fail: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!marker.exists(), "{label}: sandbox allowed ungranted write");
    assert_eq!(
        fs::read_to_string(&verdict).unwrap().trim(),
        "DENIED",
        "{label}: expected DENIED verdict"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_landlock_abi_syscall_returns_version_or_supported_unavailable_errno() {
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    // Passing null attr and zero size queries only the kernel Landlock ABI version integer.
    // SAFETY: `SYS_landlock_create_ruleset` ignores `attr` when `LANDLOCK_CREATE_RULESET_VERSION` is set and `size == 0`.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if version >= 1 {
        assert!(
            u32::try_from(version).is_ok(),
            "Landlock ABI version must fit in u32: {version}"
        );
    } else {
        assert_eq!(version, -1);
        let errno = std::io::Error::last_os_error().raw_os_error();
        assert!(
            matches!(errno, Some(libc::ENOSYS | libc::EOPNOTSUPP)),
            "expected ENOSYS or EOPNOTSUPP when Landlock is unavailable, got {errno:?}"
        );
    }
}
