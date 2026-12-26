#![cfg(all(unix, feature = "live"))]
//! Regression test for issue #519: repeated live-control client sessions and
//! handler cycles must not leak file descriptors in either the client or server.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct ServerGuard {
    child: Child,
    socket: PathBuf,
}

impl ServerGuard {
    fn stop(mut self) -> std::process::ExitStatus {
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = writeln!(stream, "{}", json!({"op": "control", "action": "stop"}));
            let mut reply = String::new();
            let _ = BufReader::new(stream).read_line(&mut reply);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                return self.child.wait().unwrap();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("create private temp dir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
        .expect("chmod temp dir to 0700");
    dir
}

fn send_request(socket: &Path, payload: Value) -> Value {
    let mut stream = UnixStream::connect(socket).expect("connect to live control socket");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("set write timeout");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    writeln!(stream, "{payload}").expect("write live request");
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("read live response");
    serde_json::from_str(&line).expect("parse live response JSON")
}

fn send_and_close_partial(socket: &Path) {
    let mut stream = UnixStream::connect(socket).expect("connect partial client");
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .expect("set partial write timeout");
    let _ = stream.write_all(br#"{"op":"read""#);
    drop(stream);
}

#[cfg(target_os = "linux")]
fn count_fds(fd_dir: &str) -> (usize, Vec<String>) {
    let mut targets = Vec::new();
    let entries = fs::read_dir(fd_dir).expect("read fd directory");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let target = fs::read_link(entry.path())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "<closed>".to_owned());
        targets.push(format!("{name}->{target}"));
    }
    targets.sort();
    (targets.len(), targets)
}

#[cfg(target_os = "linux")]
fn wait_for_settled_fds(fd_dir: &str, baseline: usize, timeout: Duration) -> (usize, Vec<String>) {
    let deadline = Instant::now() + timeout;
    loop {
        let (count, targets) = count_fds(fd_dir);
        if count <= baseline || Instant::now() >= deadline {
            return (count, targets);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn repeated_live_control_sessions_do_not_leak_fds() {
    let dir = private_dir();
    let program = dir.path().join("soak.program");
    let socket = dir.path().join("live.sock");
    fs::write(
        &program,
        "every 1 seconds\n  run printf with message \"tick\"\n",
    )
    .expect("write soak program");

    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args([
            "live",
            "serve",
            "--allow-unauthenticated",
            "--paused",
            "--headless",
        ])
        .arg(&program)
        .arg("--socket")
        .arg(&socket)
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn live server");

    let stdout = child.stdout.take().expect("take server stdout");
    let mut reader = BufReader::new(stdout);
    let mut ready = String::new();
    reader.read_line(&mut ready).expect("read ready line");
    let ready_json: Value = serde_json::from_str(&ready).expect("parse ready JSON");
    assert_eq!(ready_json["event"], "ready", "{ready}");

    let server_pid = child.id();
    let guard = ServerGuard {
        child,
        socket: socket.clone(),
    };

    // Warm up client/server handler paths (read, pause, resume, invalid, partial).
    for _ in 0..5 {
        let reply = send_request(&socket, json!({"op": "read"}));
        assert_eq!(reply["ok"], true, "warmup read failed: {reply}");
        let paused = send_request(&socket, json!({"op": "control", "action": "pause"}));
        assert_eq!(paused["ok"], true, "warmup pause failed: {paused}");
        let _ = send_request(&socket, json!({"op": "bogus"}));
        send_and_close_partial(&socket);
    }

    #[cfg(target_os = "linux")]
    let (self_baseline, server_baseline, server_fd_dir) = {
        let server_fd_dir = format!("/proc/{server_pid}/fd");
        // Allow the accept loop to join warmup handler threads before capturing baseline.
        std::thread::sleep(Duration::from_millis(100));
        let (self_count, _) = count_fds("/proc/self/fd");
        let (server_count, _) = count_fds(&server_fd_dir);
        (self_count, server_count, server_fd_dir)
    };
    #[cfg(not(target_os = "linux"))]
    let _ = server_pid;

    // Exercise 50 full client/handler cycles including reads, state controls,
    // malformed requests, and aborted partial connections.
    for iteration in 0..50 {
        let reply = send_request(&socket, json!({"op": "read"}));
        assert_eq!(reply["ok"], true, "read {iteration} failed: {reply}");
        if iteration % 10 == 0 {
            let paused = send_request(&socket, json!({"op": "control", "action": "pause"}));
            assert_eq!(paused["ok"], true, "pause {iteration} failed: {paused}");
        }
        if iteration % 10 == 5 {
            let invalid = send_request(&socket, json!({"op": "unknown"}));
            assert_eq!(invalid["ok"], false, "expected invalid_request: {invalid}");
        }
        if iteration % 5 == 0 {
            send_and_close_partial(&socket);
        }
    }

    #[cfg(target_os = "linux")]
    {
        let (self_after, self_targets) = count_fds("/proc/self/fd");
        assert_eq!(
            self_after, self_baseline,
            "client FD count drifted from {self_baseline} to {self_after}: {self_targets:?}"
        );
        let (server_after, server_targets) =
            wait_for_settled_fds(&server_fd_dir, server_baseline, Duration::from_secs(2));
        assert_eq!(
            server_after, server_baseline,
            "server FD count drifted from {server_baseline} to {server_after}: {server_targets:?}"
        );
    }

    let status = guard.stop();
    assert!(
        status.success(),
        "live server did not exit cleanly: {status}"
    );
}
