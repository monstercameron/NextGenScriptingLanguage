//! Integration tests for issue #346: process applets (`proc.find`,
//! `proc.identity`, `proc.signal`, `proc.wait_exit`) and `flow::process_table`.

use flow::applets::{
    execute_in_cwd, execute_with_context, ExecutionBudgetExceeded, ExecutionContext,
};
use flow::manifest::Registry;
use flow::process_table::{self, ProcessError, SignalKind, WaitExitOutcome};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn run_applet(operation: &str, arguments: Value) -> Result<Value, flow::applets::AppletError> {
    let cwd = std::env::current_dir().expect("current_dir");
    execute_in_cwd(operation, &args(arguments), b"", &cwd)
}

fn write_fake_proc(
    root: &Path,
    pid: u32,
    comm: &str,
    state: char,
    ppid: u32,
    uid: u32,
    start_time: u64,
    cmdline: &[u8],
) {
    let dir = root.join(pid.to_string());
    fs::create_dir_all(&dir).unwrap();
    let stat = format!(
        "{pid} ({comm}) {state} {ppid} 1 1 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 {start_time} 0 0\n"
    );
    let status =
        format!("Name:\t{comm}\nState:\t{state} (test)\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n");
    fs::write(dir.join("stat"), stat).unwrap();
    fs::write(dir.join("status"), status).unwrap();
    fs::write(dir.join("cmdline"), cmdline).unwrap();
}

#[cfg(unix)]
#[test]
fn proc_find_matches_exact_name_uid_and_literal_cmdline() {
    let dir = tempfile::tempdir().unwrap();
    write_fake_proc(
        dir.path(),
        101,
        "worker",
        'S',
        1,
        1000,
        111,
        b"/usr/bin/worker\0--tag=a[b]+c\0",
    );
    write_fake_proc(
        dir.path(),
        102,
        "worker",
        'S',
        1,
        0,
        222,
        b"/usr/bin/worker\0--tag=a[b]+c\0",
    );
    write_fake_proc(
        dir.path(),
        103,
        "worker2",
        'S',
        1,
        1000,
        333,
        b"/usr/bin/worker2\0--tag=a[b]+c\0",
    );
    write_fake_proc(
        dir.path(),
        104,
        "worker",
        'S',
        1,
        1000,
        444,
        b"/usr/bin/worker\0--tag=axxc\0",
    );

    let found = run_applet(
        "proc.find",
        json!({
            "name": "worker",
            "uid": 1000,
            "cmdline_contains": "a[b]+c",
            "root": dir.path(),
        }),
    )
    .unwrap();
    let list = found.as_array().unwrap();
    assert_eq!(list.len(), 1, "{found}");
    assert_eq!(list[0]["pid"], 101);
    assert_eq!(list[0]["uid"], 1000);
    assert_eq!(list[0]["comm"], "worker");
    assert_eq!(list[0]["start_time"], 111);
    assert_eq!(
        list[0]["cmdline"],
        json!(["/usr/bin/worker", "--tag=a[b]+c"])
    );

    // Regex metacharacters are literal, never regex: "a[b]+c" must not match "axxc".
    let all_uid_1000 = run_applet(
        "proc.find",
        json!({ "name": "worker", "uid": 1000, "root": dir.path() }),
    )
    .unwrap();
    assert_eq!(all_uid_1000.as_array().unwrap().len(), 2);

    // Empty name matches nothing.
    let empty = run_applet("proc.find", json!({ "name": "", "root": dir.path() })).unwrap();
    assert_eq!(empty, json!([]));
}

#[cfg(unix)]
#[test]
fn proc_identity_returns_snapshot_or_found_false() {
    let dir = tempfile::tempdir().unwrap();
    write_fake_proc(
        dir.path(),
        555,
        "daemon",
        'S',
        1,
        1000,
        98765,
        b"/opt/daemon\0--mode\0fast\0",
    );

    let present = run_applet("proc.identity", json!({ "pid": 555, "root": dir.path() })).unwrap();
    assert_eq!(present["found"], true);
    assert_eq!(present["pid"], 555);
    assert_eq!(present["ppid"], 1);
    assert_eq!(present["uid"], 1000);
    assert_eq!(present["comm"], "daemon");
    assert_eq!(present["start_time"], 98765);
    assert_eq!(present["cmdline"], json!(["/opt/daemon", "--mode", "fast"]));

    let absent = run_applet("proc.identity", json!({ "pid": 556, "root": dir.path() })).unwrap();
    assert_eq!(absent["found"], false);
    assert_eq!(absent["pid"], 556);
    assert!(absent["start_time"].is_null());
}

#[cfg(unix)]
#[test]
fn proc_signal_refuses_pid_zero_and_one_and_identity_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    write_fake_proc(dir.path(), 4242, "svc", 'S', 1, 1000, 777, b"svc\0");

    // Refuse PID 0 and PID 1 even with dry_run.
    let err0 = run_applet(
        "proc.signal",
        json!({ "pid": 0, "signal": "SIGTERM", "dry_run": true, "root": dir.path() }),
    )
    .unwrap_err();
    assert_eq!(err0.code, "protected_pid");

    let err1 = run_applet(
        "proc.signal",
        json!({ "pid": 1, "signal": "SIGKILL", "dry_run": true, "root": dir.path() }),
    )
    .unwrap_err();
    assert_eq!(err1.code, "protected_pid");

    // Refuse non-/proc root when dry_run is false.
    let fixture_real = run_applet(
        "proc.signal",
        json!({ "pid": 4242, "signal": "SIGTERM", "dry_run": false, "root": dir.path() }),
    )
    .unwrap_err();
    assert_eq!(fixture_real.code, "invalid_request");

    // Refuse reused PID (start_time mismatch).
    let mismatch = run_applet(
        "proc.signal",
        json!({
            "pid": 4242,
            "signal": "TERM",
            "start_time": 888,
            "dry_run": true,
            "root": dir.path(),
        }),
    )
    .unwrap_err();
    assert_eq!(mismatch.code, "identity_mismatch");

    // Matching pin succeeds cleanly in dry_run.
    let ok = run_applet(
        "proc.signal",
        json!({
            "pid": 4242,
            "signal": "TERM",
            "start_time": 777,
            "dry_run": true,
            "root": dir.path(),
        }),
    )
    .unwrap();
    assert_eq!(
        ok,
        json!({
            "status": "dry_run",
            "pid": 4242,
            "signal": "SIGTERM",
            "dry_run": true,
            "would_signal": true,
        })
    );

    // Missing PID reports already_exited in dry_run.
    let gone = run_applet(
        "proc.signal",
        json!({
            "pid": 99999,
            "signal": "HUP",
            "start_time": 777,
            "dry_run": true,
            "root": dir.path(),
        }),
    )
    .unwrap();
    assert_eq!(gone["status"], "already_exited");
    assert_eq!(gone["signal"], "SIGHUP");
    assert_eq!(gone["would_signal"], false);
}

#[cfg(unix)]
#[test]
fn real_child_identity_signal_wait_exit_and_reap() {
    use std::process::Command;

    let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 30"])
        .spawn()
        .expect("spawn sleep child");
    let pid = child.id();

    let ident = run_applet("proc.identity", json!({ "pid": pid })).unwrap();
    assert_eq!(ident["found"], true, "{ident}");
    let start_time = ident["start_time"].as_u64().expect("start_time");

    // Wrong start_time must refuse to signal the live child.
    let mismatch = run_applet(
        "proc.signal",
        json!({
            "pid": pid,
            "signal": "TERM",
            "start_time": start_time.wrapping_add(1),
        }),
    )
    .unwrap_err();
    assert_eq!(mismatch.code, "identity_mismatch");

    // Real TERM signal with the verified start_time succeeds.
    let signalled = run_applet(
        "proc.signal",
        json!({
            "pid": pid,
            "signal": "TERM",
            "start_time": start_time,
        }),
    )
    .unwrap();
    assert_eq!(signalled["status"], "signalled", "{signalled}");
    assert_eq!(signalled["signal"], "SIGTERM");

    // Wait for exit via pidfd (or fallback) and confirm clean exit.
    let waited = run_applet(
        "proc.wait_exit",
        json!({
            "pid": pid,
            "start_time": start_time,
            "timeout_ms": 5000,
        }),
    )
    .unwrap();
    assert_eq!(waited["status"], "exited", "{waited}");
    assert_eq!(waited["exited"], true);

    // Always reap the child so no zombie or orphan remains.
    let status = child.wait().expect("reap child");
    assert!(!status.success(), "child should have exited from SIGTERM");

    // Subsequent identity check after reap reports not found.
    let after = run_applet("proc.identity", json!({ "pid": pid })).unwrap();
    assert_eq!(after["found"], false, "{after}");
}

#[cfg(unix)]
#[test]
fn proc_wait_exit_times_out_and_respects_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    write_fake_proc(dir.path(), 7777, "linger", 'S', 1, 1000, 42, b"linger\0");

    // Timeout on a live fixture process.
    let timed_out = run_applet(
        "proc.wait_exit",
        json!({
            "pid": 7777,
            "start_time": 42,
            "timeout_ms": 60,
            "root": dir.path(),
        }),
    )
    .unwrap();
    assert_eq!(timed_out["status"], "timed_out", "{timed_out}");
    assert_eq!(timed_out["exited"], false);

    // Identity mismatch on reused PID in fixture.
    let mismatch = run_applet(
        "proc.wait_exit",
        json!({
            "pid": 7777,
            "start_time": 99,
            "timeout_ms": 60,
            "root": dir.path(),
        }),
    )
    .unwrap();
    assert_eq!(mismatch["status"], "identity_mismatch", "{mismatch}");
    assert_eq!(mismatch["exited"], false);
    assert_eq!(mismatch["expected_start_time"], 99);
    assert_eq!(mismatch["actual_start_time"], 42);

    // Cooperative cancellation stops wait_exit quickly.
    let calls = AtomicUsize::new(0);
    let checkpoint = || {
        if calls.fetch_add(1, Ordering::Relaxed) >= 2 {
            Err(ExecutionBudgetExceeded::Cancelled)
        } else {
            Ok(())
        }
    };
    let cwd = std::env::current_dir().unwrap();
    let ctx = ExecutionContext::new(&checkpoint);
    let err = execute_with_context(
        "proc.wait_exit",
        &args(json!({
            "pid": 7777,
            "start_time": 42,
            "timeout_ms": 30_000,
            "root": dir.path(),
        })),
        b"",
        &cwd,
        &ctx,
    )
    .unwrap_err();
    assert_eq!(err.code, "cancelled");
}

#[cfg(unix)]
#[test]
fn process_table_wait_exit_timeout_with_live_child() {
    use std::process::Command;

    let mut child = Command::new("/bin/sh")
        .args(["-c", "sleep 30"])
        .spawn()
        .expect("spawn child");
    let pid = child.id();
    let snap = process_table::identity(Path::new("/proc"), pid)
        .unwrap()
        .expect("child snapshot");

    let outcome = process_table::wait_exit(
        pid,
        Some(snap.start_time),
        Duration::from_millis(60),
        || Ok(()),
    )
    .unwrap();
    assert!(matches!(outcome, WaitExitOutcome::TimedOut { .. }));

    // Clean up and reap immediately.
    let _ = process_table::send_signal(pid, Some(snap.start_time), SignalKind::Term);
    let _ = process_table::wait_exit(
        pid,
        Some(snap.start_time),
        Duration::from_secs(5),
        || Ok(()),
    );
    let _ = child.wait();

    assert!(matches!(
        process_table::send_signal(1, None, SignalKind::Term),
        Err(ProcessError::ProtectedPid { pid: 1 })
    ));
}

#[test]
fn process_applet_manifests_validate_with_registry() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests");
    let names = [
        "core.proc_find.json",
        "core.proc_identity.json",
        "core.proc_signal.json",
        "core.proc_wait_exit.json",
    ];
    let sources: Vec<String> = names
        .iter()
        .map(|name| fs::read_to_string(manifest_dir.join(name)).expect(name))
        .collect();
    let registry = Registry::from_sources(&sources).expect("process manifests must validate");
    for expected in [
        "proc.find",
        "proc.identity",
        "proc.signal",
        "proc.wait_exit",
    ] {
        assert!(registry.resolve(expected).is_ok(), "missing {expected}");
    }
}
