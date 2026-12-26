//! Regression tests for GitHub issue #309: `wait.until` `file_changed` and
//! `process_exited` probes plus `examples/wait-for-file.program`.
use flow::applets::{self, AppletErrorKind, ExecutionBudgetExceeded, ExecutionContext};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn call_wait(args: Value, cwd: &Path) -> Result<Value, applets::AppletError> {
    applets::execute_in_cwd("wait.until", args.as_object().unwrap(), b"", cwd)
}

fn manifest_dir() -> String {
    format!("{}/manifests", env!("CARGO_MANIFEST_DIR"))
}

fn example_path() -> String {
    format!(
        "{}/examples/wait-for-file.program",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn mtime_ms(path: &Path) -> i64 {
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    let duration = modified.duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(duration.as_millis()).unwrap()
}

#[test]
fn file_changed_detects_content_update_and_times_out_when_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("artifact.txt");
    fs::write(&target, b"initial").unwrap();

    // Unchanged file times out cleanly.
    let timeout_res = call_wait(
        json!({
            "probe": "file_changed",
            "path": "artifact.txt",
            "interval_ms": 10,
            "timeout_ms": 60,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(timeout_res["ready"], false);

    // Content update during the wait is detected before the deadline.
    let writer_path = target.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::write(&writer_path, b"updated-content").unwrap();
    });
    let changed_res = call_wait(
        json!({
            "probe": "file_changed",
            "path": "artifact.txt",
            "interval_ms": 10,
            "timeout_ms": 2000,
        }),
        dir.path(),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(changed_res["ready"], true);
}

#[test]
fn file_changed_detects_creation_deletion_and_atomic_rename() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("watched.txt");

    // Creation of a previously absent file.
    let creator_path = target.clone();
    let creator = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::write(&creator_path, b"abc").unwrap();
    });
    let created = call_wait(
        json!({
            "probe": "file_changed",
            "path": "watched.txt",
            "interval_ms": 10,
            "timeout_ms": 2000,
        }),
        dir.path(),
    )
    .unwrap();
    creator.join().unwrap();
    assert_eq!(created["ready"], true);

    // Atomic replacement via temp file + rename (same length) detects inode change on Unix.
    #[cfg(unix)]
    {
        let staging = dir.path().join("watched.tmp");
        fs::write(&staging, b"xyz").unwrap();
        let mover_src = staging.clone();
        let mover_dst = target.clone();
        let mover = thread::spawn(move || {
            thread::sleep(Duration::from_millis(40));
            fs::rename(&mover_src, &mover_dst).unwrap();
        });
        let replaced = call_wait(
            json!({
                "probe": "file_changed",
                "path": "watched.txt",
                "interval_ms": 10,
                "timeout_ms": 2000,
            }),
            dir.path(),
        )
        .unwrap();
        mover.join().unwrap();
        assert_eq!(replaced["ready"], true);
    }

    // Deletion of an existing file.
    let remover_path = target.clone();
    let remover = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::remove_file(&remover_path).unwrap();
    });
    let deleted = call_wait(
        json!({
            "probe": "file_changed",
            "path": "watched.txt",
            "interval_ms": 10,
            "timeout_ms": 2000,
        }),
        dir.path(),
    )
    .unwrap();
    remover.join().unwrap();
    assert_eq!(deleted["ready"], true);
}

#[test]
fn file_changed_respects_since_mtime_ms_and_validates_its_type() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("stamped.txt");
    fs::write(&target, b"v1").unwrap();
    let baseline_ms = mtime_ms(&target);

    // Already newer than epoch 0 -> immediate match even with timeout_ms 0.
    let immediate = call_wait(
        json!({
            "probe": "file_changed",
            "path": "stamped.txt",
            "since_mtime_ms": 0,
            "timeout_ms": 0,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(immediate["ready"], true);

    // Future since_mtime_ms -> timeout when unchanged.
    let future = call_wait(
        json!({
            "probe": "file_changed",
            "path": "stamped.txt",
            "since_mtime_ms": baseline_ms + 60_000,
            "interval_ms": 10,
            "timeout_ms": 50,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(future["ready"], false);

    // Wait until mtime advances strictly beyond baseline_ms.
    let writer_path = target.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        fs::write(&writer_path, b"v2").unwrap();
    });
    let updated = call_wait(
        json!({
            "probe": "file_changed",
            "path": "stamped.txt",
            "since_mtime_ms": baseline_ms,
            "interval_ms": 10,
            "timeout_ms": 2000,
        }),
        dir.path(),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(updated["ready"], true);

    // Wrong types for since_mtime_ms fail with invalid_request.
    for bad in [
        json!("123"),
        json!(1.5),
        json!(true),
        json!(null),
        json!([]),
    ] {
        let err = call_wait(
            json!({
                "probe": "file_changed",
                "path": "stamped.txt",
                "since_mtime_ms": bad,
                "timeout_ms": 0,
            }),
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_request");
        assert_eq!(err.kind, AppletErrorKind::Permanent);
    }
}

#[test]
fn file_changed_honors_past_deadline_ms() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("deadline.txt");
    fs::write(&target, b"hello").unwrap();

    let past_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 1000;
    let res = call_wait(
        json!({
            "probe": "file_changed",
            "path": "deadline.txt",
            "deadline_ms": past_ms,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(res["ready"], false);
}

#[test]
fn process_exited_rejects_invalid_and_non_positive_pids() {
    let dir = tempfile::tempdir().unwrap();
    let mut bad_pids = vec![
        json!(0),
        json!(-1),
        json!(-42),
        json!("1234"),
        json!(1.5),
        json!(true),
        json!(null),
        json!({}),
    ];
    #[cfg(unix)]
    bad_pids.push(json!(i64::from(i32::MAX) + 1));

    for bad in bad_pids {
        let err = call_wait(
            json!({
                "probe": "process_exited",
                "pid": bad,
                "timeout_ms": 0,
            }),
            dir.path(),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_request", "pid={bad}");
        assert_eq!(err.kind, AppletErrorKind::Permanent, "pid={bad}");
    }

    let missing = call_wait(
        json!({
            "probe": "process_exited",
            "timeout_ms": 0,
        }),
        dir.path(),
    )
    .unwrap_err();
    assert_eq!(missing.code, "invalid_request");
    assert_eq!(missing.kind, AppletErrorKind::Permanent);
}

#[cfg(unix)]
struct ChildGuard(Option<std::process::Child>);

#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
#[test]
fn process_exited_waits_for_child_exit_handles_reaped_pid_and_times_out() {
    let dir = tempfile::tempdir().unwrap();

    // Short-lived child not reaped yet: tests exit detection including Linux zombie state.
    let mut short_child = ChildGuard(Some(
        Command::new("/bin/sh")
            .args(["-c", "sleep 0.08"])
            .spawn()
            .unwrap(),
    ));
    let short_pid = short_child.0.as_ref().unwrap().id();
    let exited = call_wait(
        json!({
            "probe": "process_exited",
            "pid": short_pid,
            "interval_ms": 10,
            "timeout_ms": 2000,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(exited["ready"], true);

    // Reap the child so its pid yields ESRCH, then verify immediate ready: true.
    let _ = short_child.0.take().unwrap().wait();
    let already_gone = call_wait(
        json!({
            "probe": "process_exited",
            "pid": short_pid,
            "timeout_ms": 0,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(already_gone["ready"], true);

    // Longer-lived child times out cleanly while still running.
    let long_child = ChildGuard(Some(
        Command::new("/bin/sh")
            .args(["-c", "sleep 5"])
            .spawn()
            .unwrap(),
    ));
    let long_pid = long_child.0.as_ref().unwrap().id();
    let timed_out = call_wait(
        json!({
            "probe": "process_exited",
            "pid": long_pid,
            "interval_ms": 15,
            "timeout_ms": 70,
        }),
        dir.path(),
    )
    .unwrap();
    assert_eq!(timed_out["ready"], false);

    // Cooperative cancellation stops polling promptly.
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        flag.store(true, Ordering::SeqCst);
    });
    let checkpoint = || {
        if cancelled.load(Ordering::SeqCst) {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let args = json!({
        "probe": "process_exited",
        "pid": long_pid,
        "interval_ms": 10,
        "timeout_ms": 5000,
    });
    let err = applets::execute_with_context(
        "wait.until",
        args.as_object().unwrap(),
        b"",
        dir.path(),
        &ExecutionContext::new(&checkpoint),
    )
    .unwrap_err();
    cancel_thread.join().unwrap();
    assert_eq!(err.kind, AppletErrorKind::Cancelled);
}

#[test]
fn manifest_checks_new_probes_and_conditional_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "run wait.until with probe \"file_changed\" and timeout_ms 0\n",
            false,
            "path is required when probe is file_changed",
        ),
        (
            "run wait.until with probe \"process_exited\" and timeout_ms 0\n",
            false,
            "pid is required when probe is process_exited",
        ),
        (
            "run wait.until with probe \"process_exited\" and pid 0 and timeout_ms 0\n",
            false,
            "pid must be an integer from 1 through 2147483647 when probe is process_exited",
        ),
        (
            "run wait.until with probe \"process_exited\" and pid -5 and timeout_ms 0\n",
            false,
            "pid must be an integer from 1 through 2147483647 when probe is process_exited",
        ),
        (
            "run wait.until with probe \"file_changed\" and path \"x\" and since_mtime_ms 0 and timeout_ms 0\n",
            true,
            "",
        ),
        (
            "run wait.until with probe \"process_exited\" and pid 1 and timeout_ms 0\n",
            true,
            "",
        ),
    ];
    for (source, should_pass, expected) in cases {
        let program = dir.path().join("check.program");
        fs::write(&program, source).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_execute"))
            .args([
                "check",
                program.to_str().unwrap(),
                "--manifest-dir",
                &manifest_dir(),
            ])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if should_pass {
            assert!(output.status.success(), "{source:?}: {stderr}");
        } else {
            assert!(
                !output.status.success() && stderr.contains(expected),
                "{source:?}: expected {expected:?}, got {stderr}"
            );
        }
    }
}

#[test]
fn wait_for_file_example_uses_wait_until_checks_and_runs() {
    let example = example_path();
    let source = fs::read_to_string(&example).unwrap();
    assert!(source.contains("run wait.until"));
    assert!(!source.contains("while "));
    assert!(!source.contains("run \"sleep\""));
    assert!(!source.contains("run \"test\""));

    let check = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["check", &example, "--manifest-dir", &manifest_dir()])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    let dir = tempfile::tempdir().unwrap();
    let artifact = dir.path().join("ready.txt");
    let writer_path = artifact.clone();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        fs::write(&writer_path, b"artifact-payload\n").unwrap();
    });
    let ok_run = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "run",
            &example,
            "--manifest-dir",
            &manifest_dir(),
            "--input",
            &format!("path={}", artifact.display()),
            "--input",
            "timeout_ms=2000",
            "--input",
            "interval_ms=10",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    writer.join().unwrap();
    assert!(
        ok_run.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&ok_run.stderr)
    );
    assert_eq!(ok_run.stdout, b"artifact-payload\n");

    let missing = dir.path().join("never-created.txt");
    let timeout_run = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "run",
            &example,
            "--manifest-dir",
            &manifest_dir(),
            "--input",
            &format!("path={}", missing.display()),
            "--input",
            "timeout_ms=60",
            "--input",
            "interval_ms=10",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        timeout_run.status.code(),
        Some(124),
        "expected timeout status 124, stderr: {}",
        String::from_utf8_lossy(&timeout_run.stderr)
    );
}
