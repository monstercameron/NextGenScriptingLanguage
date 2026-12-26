//! Issue #299: lean Linux startup primitives and lazy signal-handler initialization.

use std::path::Path;
use std::process::{Command, Stdio};

fn execute_binary() -> &'static str {
    env!("CARGO_BIN_EXE_execute")
}

#[test]
fn version_and_help_fast_paths_succeed_without_workflow_state() {
    for args in [["--version"].as_slice(), &["-V"], &["--help"], &["-h"]] {
        let output = Command::new(execute_binary())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("spawn execute fast-path invocation");
        assert!(
            output.status.success(),
            "args {args:?} failed with {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.stdout.is_empty(),
            "args {args:?} produced empty stdout"
        );
    }
}

#[test]
#[cfg(unix)]
fn closed_stdout_on_help_and_version_exits_cleanly_without_sigpipe_panic() {
    for args in [["--version"].as_slice(), &["--help"]] {
        let mut child = Command::new(execute_binary())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn execute with piped stdout");
        // Drop the read end immediately to trigger EPIPE/SIGPIPE on write.
        drop(child.stdout.take());
        let output = child
            .wait_with_output()
            .expect("wait for execute after closing stdout");
        let code = output.status.code();
        assert!(
            matches!(code, Some(0 | 141)),
            "args {args:?} exited unexpectedly with {:?}, stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "args {args:?} emitted stderr on closed stdout: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
#[cfg(unix)]
fn full_runtime_invocation_still_handles_sigterm_cleanly() {
    use std::os::unix::process::ExitStatusExt;
    use std::time::{Duration, Instant};

    let work = tempfile::tempdir().expect("create temp dir");
    let ready = work.path().join("ready");
    let ready_arg = serde_json::to_string(ready.to_str().expect("utf-8 ready path"))
        .expect("serialize ready path");
    let script = work.path().join("wait.program");
    std::fs::write(
        &script,
        format!(
            "run \"/bin/sh\" with arguments [\"-c\", \"touch \\\"$1\\\" && exec sleep 30\", \"_\", {ready_arg}]\n"
        ),
    )
    .expect("write workflow");
    let manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");

    let mut child = Command::new(execute_binary())
        .args([
            "run",
            script.to_str().expect("utf-8 script path"),
            "--manifest-dir",
            manifests.to_str().expect("utf-8 manifests path"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn execute workflow");

    let deadline = Instant::now() + Duration::from_secs(15);
    while !ready.exists() {
        if let Some(status) = child.try_wait().expect("poll workflow child") {
            let output = child.wait_with_output().expect("reap exited child");
            panic!(
                "workflow exited before signalling readiness ({status:?}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("reap timed out child");
            panic!(
                "workflow did not create readiness marker before timeout ({:?}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let pid = child.id() as libc::pid_t;
    // SAFETY: `pid` belongs to the live, unreaped child spawned above.
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    assert_eq!(
        rc,
        0,
        "sending SIGTERM failed: {}",
        std::io::Error::last_os_error()
    );

    let status = child.wait().expect("wait for terminated child");
    assert!(
        status.code() == Some(143) || status.signal() == Some(libc::SIGTERM),
        "expected SIGTERM exit (143 or signal 15), got {status:?}"
    );
}

#[test]
fn platform_exposes_lean_startup_and_lazy_signal_primitives_preserving_existing_apis() {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/platform.rs"))
            .expect("read src/platform.rs");

    for required in [
        "pub(crate) struct LazySignalState",
        "pub(crate) fn lazy_signal_state()",
        "pub(crate) fn signal_handlers_installed()",
        "pub(crate) fn ensure_signal_handlers_installed",
        "pub(crate) fn ensure_signal_handlers_for_args",
        "pub(crate) enum StartupProfile",
        "pub(crate) fn classify_startup_invocation",
        "pub(crate) fn lean_linux_entry_eligible",
        "pub(crate) fn sigpipe_exit_code()",
        "pub(crate) fn ensure_sigpipe_ignored()",
        "pub(crate) fn current_sigpipe_is_ignored()",
        "pub(crate) fn lean_write_all_fd(",
        "pub(crate) struct LeanStartupDiagnostics",
        "pub(crate) fn startup_diagnostics",
    ] {
        assert!(
            source.contains(required),
            "src/platform.rs missing lean startup item: {required}"
        );
    }

    for preserved in [
        "pub(crate) fn record_cancel_signal(",
        "pub(crate) fn clear_cancel_signal()",
        "pub(crate) fn live_signal_owners()",
        "pub(crate) fn note_signal_owner_installed()",
        "pub(crate) fn note_signal_owner_released()",
        "pub(crate) fn clear_for_new_owner()",
        "pub(crate) fn restore_after_failed_install(",
        "pub(crate) fn exit_code_for_signal(",
        "pub(crate) fn cancel_exit_code()",
        "pub(crate) fn signals(",
    ] {
        assert!(
            source.contains(preserved),
            "src/platform.rs missing preserved signal API: {preserved}"
        );
    }
}
