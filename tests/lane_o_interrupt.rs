//! Interrupted runs clean up their children, then exit with the shell status
//! for the signal: 130 SIGINT, 143 SIGTERM, 129 SIGHUP. Other errors stay 1.

#[cfg(unix)]
use std::fs;
use std::process::Command;
#[cfg(unix)]
use std::process::{Child, ExitStatus, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};
use tempfile::tempdir;

/// Start a native shell that writes a marker immediately before execing a 30-second sleep, and
/// return after a short settle so a signal hits the idle native supervisor.
#[cfg(unix)]
fn spawn_sleeping_run() -> (tempfile::TempDir, Child) {
    let directory = tempdir().unwrap();
    let program = directory.path().join("sleep.program");
    let marker = directory.path().join("started.txt");
    let script = "touch \"$1\"; exec sleep 30";
    fs::write(
        &program,
        format!(
            "run \"sh\" with arguments [\"-c\", {}, \"idle\", {:?}]\n",
            serde_json::to_string(script).unwrap(),
            marker.display().to_string(),
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "the run never reached its sleep");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    (directory, child)
}

#[cfg(unix)]
fn wait_for(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn interrupt_with(signal: libc::c_int) -> Option<i32> {
    let (_directory, mut child) = spawn_sleeping_run();
    // SAFETY: the pid belongs to the child spawned above and is not reaped yet.
    unsafe { libc::kill(child.id() as libc::pid_t, signal) };
    let Some(status) = wait_for(&mut child, Duration::from_secs(5)) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("signal cancellation waited for the idle native child");
    };
    status.code()
}

#[cfg(unix)]
#[test]
fn sigint_wakes_idle_native_supervisor_and_exits_130() {
    assert_eq!(interrupt_with(libc::SIGINT), Some(130));
}

#[cfg(unix)]
#[test]
fn sigterm_exits_143() {
    assert_eq!(interrupt_with(libc::SIGTERM), Some(143));
}

#[cfg(unix)]
#[test]
fn sighup_exits_129() {
    assert_eq!(interrupt_with(libc::SIGHUP), Some(129));
}

#[test]
fn other_errors_still_exit_1() {
    let directory = tempdir().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(directory.path().join("missing.program"))
        .output()
        .unwrap()
        .status;
    assert_eq!(status.code(), Some(1));
}
