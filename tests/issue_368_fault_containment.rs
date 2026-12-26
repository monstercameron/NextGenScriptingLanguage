//! Fault-containment regression tests for issue #368:
//! - `TaskScope` converts panics to errors only under `panic = "unwind"` while
//!   keeping its pooled worker usable.
//! - Task workers inherit the enclosing step context so structured abort
//!   diagnostics (`execute.panic/1`) report the step id, source line, and
//!   `flow-task-*` thread while withholding the panic payload.
//! - Checkpointed workflows survive an injected task-worker abort and gate
//!   replay behind `--retry-uncertain` without re-running committed effects.
//! - On Unix, a forwarded child aborting inside a task worker leaves the daemon
//!   parent alive and able to serve the next request.

#[cfg(panic = "unwind")]
use anyhow::Result;
#[cfg(panic = "unwind")]
use flow::tasks::TaskScope;

#[cfg(panic = "unwind")]
#[test]
fn task_scope_contains_panic_when_unwinding_and_keeps_pool_usable() -> Result<()> {
    let mut scope = TaskScope::new(1, None)?;
    let panicked = scope.spawn(|_| -> Result<()> { panic!("expected scoped worker panic") })?;
    let error = scope.join(panicked).unwrap_err();
    assert!(
        format!("{error:#}").contains("expected scoped worker panic"),
        "{error:#}"
    );

    // Under unwinding, the caught panic must leave the single pooled worker alive.
    let followup = scope.spawn(|_| Ok(42))?;
    assert_eq!(scope.join(followup)?, 42);
    Ok(())
}

#[cfg(unix)]
#[test]
fn parallel_group_failure_names_failed_task() {
    let directory = tempfile::tempdir().unwrap();
    let program = "parallel at most 2 as results\n  run fixture.ok as healthy\n  run fixture.fail as failing\n";
    std::fs::write(directory.path().join("workflow.program"), program).unwrap();
    write_sh_manifest(directory.path(), "fixture.ok", "exit 0", &[], &[], false);
    write_sh_manifest(directory.path(), "fixture.fail", "exit 9", &[], &[], true);

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory.path())
        .args(["run", "workflow.program", "--manifest-dir"])
        .arg(directory.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("failing"), "{stderr}");
}

#[cfg(unix)]
fn write_sh_manifest(
    directory: &std::path::Path,
    name: &str,
    script: &str,
    extra_args: &[String],
    effects: &[&str],
    uncertain_on_failure: bool,
) {
    let mut arguments = vec![
        serde_json::json!({"literal": "-c"}),
        serde_json::json!({"literal": script}),
    ];
    if !extra_args.is_empty() {
        arguments.push(serde_json::json!({"literal": "--"}));
        for arg in extra_args {
            arguments.push(serde_json::json!({"literal": arg}));
        }
    }
    let manifest = serde_json::json!({
        "name": name,
        "binary": "/bin/sh",
        "arguments": arguments,
        "uncertain_on_failure": uncertain_on_failure,
        "contract": {
            "version": 1,
            "effects": effects,
            "capabilities": effects,
            "output": {"type": "text", "encoding": "raw", "trim_final_lf": true}
        }
    });
    std::fs::write(directory.join(format!("{name}.json")), manifest.to_string()).unwrap();
}

#[cfg(all(unix, feature = "failpoints"))]
mod abort_containment {
    use super::write_sh_manifest;
    use std::fs;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::{Duration, Instant};

    const INJECTED_PAYLOAD: &str = "injected native launch panic";

    struct DaemonGuard(Child);

    impl Drop for DaemonGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn run_execute(directory: &Path, arguments: &[&str], inject_panic: bool) -> Output {
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
        command
            .current_dir(directory)
            .env("XDG_RUNTIME_DIR", directory)
            .env("EXECUTE_DAEMON_ACCEPT_CONTEXT", "1")
            .env_remove("EXECUTE_DAEMON")
            .args(arguments)
            .arg("--manifest-dir")
            .arg(directory)
            .stdout(Stdio::from(stdout.try_clone().unwrap()))
            .stderr(Stdio::from(stderr.try_clone().unwrap()))
            .stdin(Stdio::null());
        if inject_panic {
            command.env("EXECUTE_TEST_PANIC_APPLET", "fixture.panic");
            // Debug builds unwind by default; ask the panic hook to abort so the
            // process-level boundary matches release `panic = "abort"`.
            if cfg!(debug_assertions) {
                command.env("EXECUTE_TEST_PANIC_ABORT", "1");
            }
        }
        let mut child = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("fault containment fixture exceeded its ten-second deadline");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        stdout.seek(SeekFrom::Start(0)).unwrap();
        stderr.seek(SeekFrom::Start(0)).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        stdout.read_to_end(&mut out).unwrap();
        stderr.read_to_end(&mut err).unwrap();
        Output {
            status,
            stdout: out,
            stderr: err,
        }
    }

    fn panic_diagnostic(output: &Output, host: &str, allow_trace_lines: bool) -> serde_json::Value {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(INJECTED_PAYLOAD),
            "panic payload must be withheld from stderr: {stderr}"
        );
        let mut diagnostics = Vec::new();
        for line in stderr.lines().filter(|line| !line.trim().is_empty()) {
            let value: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("non-JSON stderr line ({error}): {line}"));
            if value.get("protocol").and_then(serde_json::Value::as_str) == Some("execute.panic/1")
            {
                diagnostics.push(value);
            } else if !allow_trace_lines {
                panic!("unexpected stderr line without --trace: {line}");
            }
        }
        assert_eq!(
            diagnostics.len(),
            1,
            "expected exactly one execute.panic/1 diagnostic, got stderr: {stderr}"
        );
        let value = diagnostics.pop().unwrap();
        assert_eq!(value["protocol"], "execute.panic/1");
        assert_eq!(value["host"], host);
        assert_eq!(value["action"], "abort");
        value
    }

    fn write_workflow(directory: &Path, source: &str) {
        fs::write(directory.join("workflow.program"), source).unwrap();
    }

    fn read_ledger(path: &Path) -> Vec<String> {
        match fs::read_to_string(path) {
            Ok(content) => content.lines().map(str::to_owned).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("could not read ledger {}: {error}", path.display()),
        }
    }

    #[test]
    fn task_worker_abort_in_traced_parallel_group_propagates_step_context() {
        let directory = tempfile::tempdir().unwrap();
        write_workflow(
            directory.path(),
            "run fixture.ok\nparallel at most 2 as results\n  run fixture.panic as doomed\n",
        );
        write_sh_manifest(directory.path(), "fixture.ok", "exit 0", &[], &[], false);
        write_sh_manifest(directory.path(), "fixture.panic", "exit 0", &[], &[], true);

        let output = run_execute(
            directory.path(),
            &["run", "workflow.program", "--trace"],
            true,
        );
        assert_eq!(
            output.status.signal(),
            Some(libc::SIGABRT),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let diagnostic = panic_diagnostic(&output, "run", true);
        assert!(
            diagnostic["thread"]
                .as_str()
                .is_some_and(|name| name.starts_with("flow-task-")),
            "{diagnostic}"
        );
        assert!(diagnostic["step"].is_string(), "{diagnostic}");
        assert_eq!(diagnostic["line"], 2, "{diagnostic}");
    }

    #[test]
    fn task_worker_abort_in_traced_parallel_for_each_propagates_step_context() {
        let directory = tempfile::tempdir().unwrap();
        write_workflow(
            directory.path(),
            "run fixture.ok\nparallel for each item in [\"a\"] at most 1 as results\n  run fixture.panic\n",
        );
        write_sh_manifest(directory.path(), "fixture.ok", "exit 0", &[], &[], false);
        write_sh_manifest(directory.path(), "fixture.panic", "exit 0", &[], &[], true);

        let output = run_execute(
            directory.path(),
            &["run", "workflow.program", "--trace"],
            true,
        );
        assert_eq!(
            output.status.signal(),
            Some(libc::SIGABRT),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let diagnostic = panic_diagnostic(&output, "run", true);
        assert!(
            diagnostic["thread"]
                .as_str()
                .is_some_and(|name| name.starts_with("flow-task-")),
            "{diagnostic}"
        );
        assert!(diagnostic["step"].is_string(), "{diagnostic}");
        assert_eq!(diagnostic["line"], 2, "{diagnostic}");
    }

    #[test]
    fn checkpoint_survives_task_worker_abort_and_gates_uncertain_replay() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = directory.path().join("effects.log");
        let ledger_arg = ledger.to_string_lossy().into_owned();
        write_workflow(
            directory.path(),
            "run fixture.ok\nparallel at most 2 as results\n  run fixture.panic as doomed\n",
        );
        write_sh_manifest(
            directory.path(),
            "fixture.ok",
            "printf '%s\\n' ok >> \"$1\"",
            std::slice::from_ref(&ledger_arg),
            &["filesystem.write"],
            true,
        );
        write_sh_manifest(
            directory.path(),
            "fixture.panic",
            "printf '%s\\n' panic >> \"$1\"",
            std::slice::from_ref(&ledger_arg),
            &["filesystem.write"],
            true,
        );

        let aborted = run_execute(
            directory.path(),
            &[
                "run",
                "workflow.program",
                "--checkpoint",
                "checkpoint",
                "--trace",
            ],
            true,
        );
        assert_eq!(
            aborted.status.signal(),
            Some(libc::SIGABRT),
            "{}",
            String::from_utf8_lossy(&aborted.stderr)
        );
        let diagnostic = panic_diagnostic(&aborted, "checkpoint", true);
        assert!(
            diagnostic["thread"]
                .as_str()
                .is_some_and(|name| name.starts_with("flow-task-")),
            "{diagnostic}"
        );
        assert!(diagnostic["step"].is_string(), "{diagnostic}");
        assert_eq!(diagnostic["line"], 2, "{diagnostic}");
        assert_eq!(read_ledger(&ledger), vec!["ok"]);

        // Plain resume without --retry-uncertain must refuse the interrupted effectful step
        // and must not replay the already committed first step.
        let refused = run_execute(
            directory.path(),
            &["resume", "workflow.program", "--checkpoint", "checkpoint"],
            false,
        );
        assert!(
            !refused.status.success(),
            "plain resume must refuse uncertain replay"
        );
        let refused_stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            refused_stderr.contains("--retry-uncertain"),
            "{refused_stderr}"
        );
        assert_eq!(read_ledger(&ledger), vec!["ok"]);

        // Explicit --retry-uncertain completes step 2 without re-running step 1.
        let resumed = run_execute(
            directory.path(),
            &[
                "resume",
                "workflow.program",
                "--checkpoint",
                "checkpoint",
                "--retry-uncertain",
            ],
            false,
        );
        assert!(
            resumed.status.success(),
            "{}",
            String::from_utf8_lossy(&resumed.stderr)
        );
        assert_eq!(read_ledger(&ledger), vec!["ok", "panic"]);
    }

    #[test]
    fn daemon_parent_survives_aborted_forwarded_task_worker_and_serves_next_run() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = directory.path().join("daemon.log");
        let ledger_arg = ledger.to_string_lossy().into_owned();
        write_workflow(
            directory.path(),
            "parallel at most 2 as results\n  run fixture.panic as doomed\n",
        );
        write_sh_manifest(
            directory.path(),
            "fixture.panic",
            "printf '%s\\n' served >> \"$1\"",
            std::slice::from_ref(&ledger_arg),
            &["filesystem.write"],
            true,
        );

        let mut daemon = DaemonGuard(
            Command::new(env!("CARGO_BIN_EXE_execute"))
                .args(["daemon", "serve"])
                .env("XDG_RUNTIME_DIR", directory.path())
                .env("EXECUTE_DAEMON_ACCEPT_CONTEXT", "1")
                .env_remove("EXECUTE_DAEMON")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let status = Command::new(env!("CARGO_BIN_EXE_execute"))
                .args(["daemon", "status"])
                .env("XDG_RUNTIME_DIR", directory.path())
                .output()
                .unwrap();
            let reply: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
            if reply["running"] == true {
                break;
            }
            assert!(
                daemon.0.try_wait().unwrap().is_none(),
                "daemon exited before becoming ready"
            );
            assert!(
                Instant::now() < deadline,
                "daemon did not start within ten seconds"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        let aborted = run_execute(
            directory.path(),
            &["run", "workflow.program", "--daemon"],
            true,
        );
        // The forwarding client encodes its child's signal termination as 128 + SIGABRT.
        assert_eq!(
            aborted.status.code(),
            Some(128 + libc::SIGABRT),
            "{}",
            String::from_utf8_lossy(&aborted.stderr)
        );
        let diagnostic = panic_diagnostic(&aborted, "daemon-run", false);
        assert!(
            diagnostic["thread"]
                .as_str()
                .is_some_and(|name| name.starts_with("flow-task-")),
            "{diagnostic}"
        );
        assert_eq!(read_ledger(&ledger), Vec::<String>::new());

        // The daemon parent must remain alive after its forked worker aborts.
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "daemon parent died after forwarded child aborted"
        );

        let next = run_execute(
            directory.path(),
            &["run", "workflow.program", "--daemon"],
            false,
        );
        assert!(
            next.status.success(),
            "{}",
            String::from_utf8_lossy(&next.stderr)
        );
        assert_eq!(read_ledger(&ledger), vec!["served"]);
    }
}
