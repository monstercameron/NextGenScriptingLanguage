//! End-to-end parent-death and client-disconnect containment tests for `execute daemon` (#820).
//!
//! Verifies across Unix platforms that:
//! - abrupt daemon `SIGTERM` tears down the daemon, active forwarded runner, and its child
//!   process group cleanly while removing the socket inode;
//! - abrupt daemon `SIGKILL` tears down active forwarded runners (including concurrent runs
//!   so sibling runs never hold each other's parent-death pipe open) and their child process
//!   groups;
//! - abrupt client disappearance (`SIGKILL`) makes the daemon terminate and reap the runner
//!   and its child process group while freeing its concurrency slot (`runs == 0`);
//! - unrelated bystander processes are never signaled.
#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn manifests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

fn default_socket_under(runtime_dir: &Path) -> PathBuf {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    runtime_dir
        .join(format!("execute-{uid}"))
        .join("daemon.sock")
}

fn daemon_command(runtime_dir: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command.env("XDG_RUNTIME_DIR", runtime_dir);
    command.env_remove("EXECUTE_DAEMON");
    command.env_remove("EXECUTE_DAEMON_ACCEPT_CONTEXT");
    command.env_remove("EXECUTE_DAEMON_MAX_RUNS");
    command.arg("daemon").args(arguments);
    command
}

fn daemon_output(runtime_dir: &Path, arguments: &[&str]) -> Output {
    daemon_command(runtime_dir, arguments).output().unwrap()
}

fn raw_request(socket: &Path, operation: &str) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = format!("{{\"protocol\":\"execute.daemon/1\",\"op\":\"{operation}\"}}\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let count = stream.read(&mut byte).unwrap();
        if count == 0 || byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    serde_json::from_slice(&line).unwrap()
}

struct ProcessGuard(Option<Child>);

impl ProcessGuard {
    fn pid(&self) -> libc::pid_t {
        self.0.as_ref().expect("process already taken").id() as libc::pid_t
    }

    fn take(&mut self) -> Child {
        self.0.take().expect("process already taken")
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Cleans up spawned workflow processes if an assertion fails mid-test.
struct PidCleanup(Vec<libc::pid_t>);

impl PidCleanup {
    fn push(&mut self, pid: libc::pid_t) {
        self.0.push(pid);
    }

    fn push_group(&mut self, pgid: libc::pid_t) {
        self.0.push(-pgid);
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

impl Drop for PidCleanup {
    fn drop(&mut self) {
        for &target in &self.0 {
            if target != 0 && target != -1 {
                // SAFETY: kill is safe for any non-zero target pid/pgid; stale targets fail
                // harmlessly with ESRCH.
                unsafe {
                    libc::kill(target, libc::SIGKILL);
                }
            }
        }
    }
}

fn serve_accepting(runtime_dir: &Path) -> ProcessGuard {
    let mut command = daemon_command(runtime_dir, &["serve"]);
    command
        .env("EXECUTE_DAEMON_ACCEPT_CONTEXT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let daemon = ProcessGuard(Some(command.spawn().expect("spawn daemon serve")));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = daemon_output(runtime_dir, &["status"]);
        if let Ok(reply) = serde_json::from_slice::<Value>(&status.stdout) {
            if reply["running"] == true {
                return daemon;
            }
        }
        assert!(Instant::now() < deadline, "daemon did not start within 10s");
        thread::sleep(Duration::from_millis(20));
    }
}

fn spawn_bystander() -> ProcessGuard {
    ProcessGuard(Some(
        Command::new("sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn bystander sleep"),
    ))
}

struct ActiveRun {
    client: ProcessGuard,
    runner_pid: libc::pid_t,
    shell_pid: libc::pid_t,
    grandchild_pid: libc::pid_t,
    marker: PathBuf,
}

fn read_pid_file(path: &Path) -> Option<libc::pid_t> {
    let content = fs::read_to_string(path).ok()?;
    let pid = content.trim().parse::<libc::pid_t>().ok()?;
    (pid > 1).then_some(pid)
}

fn wait_for_pid(path: &Path, deadline: Instant) -> libc::pid_t {
    loop {
        if let Some(pid) = read_pid_file(path) {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pid file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

fn start_forwarded_run(
    runtime_dir: &Path,
    work_dir: &Path,
    name: &str,
    cleanup: &mut PidCleanup,
) -> ActiveRun {
    let runner_file = work_dir.join(format!("{name}.runner.pid"));
    let shell_file = work_dir.join(format!("{name}.shell.pid"));
    let grandchild_file = work_dir.join(format!("{name}.grandchild.pid"));
    let marker = work_dir.join(format!("{name}.marker"));
    let program = work_dir.join(format!("{name}.program"));

    let script = "sleep 60 & spid=$!; echo \"$PPID\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; echo \"$$\" > \"$2.tmp\" && mv \"$2.tmp\" \"$2\"; echo \"$spid\" > \"$3.tmp\" && mv \"$3.tmp\" \"$3\"; sleep 30; touch \"$4\"";
    let quote = |value: &str| serde_json::to_string(value).unwrap();
    let source = format!(
        "run \"sh\" with arguments [\"-c\", {}, {}, {}, {}, {}, {}]\n",
        quote(script),
        quote(name),
        quote(&runner_file.to_string_lossy()),
        quote(&shell_file.to_string_lossy()),
        quote(&grandchild_file.to_string_lossy()),
        quote(&marker.to_string_lossy()),
    );
    fs::write(&program, source).unwrap();

    let client = ProcessGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("EXECUTE_DAEMON_ACCEPT_CONTEXT", "1")
            .env_remove("EXECUTE_DAEMON")
            .current_dir(work_dir)
            .arg("run")
            .arg(&program)
            .arg("--manifest-dir")
            .arg(manifests())
            .arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn forwarded client"),
    ));

    let deadline = Instant::now() + Duration::from_secs(10);
    let runner_pid = wait_for_pid(&runner_file, deadline);
    let shell_pid = wait_for_pid(&shell_file, deadline);
    let grandchild_pid = wait_for_pid(&grandchild_file, deadline);
    cleanup.push(runner_pid);
    cleanup.push_group(shell_pid);
    cleanup.push(grandchild_pid);

    ActiveRun {
        client,
        runner_pid,
        shell_pid,
        grandchild_pid,
        marker,
    }
}

fn send_signal(pid: libc::pid_t, signal: libc::c_int) {
    // SAFETY: kill takes no pointers; caller passes a valid live child pid.
    let result = unsafe { libc::kill(pid, signal) };
    assert_eq!(result, 0, "kill({pid}, {signal}) failed");
}

/// Whether `pid` is still running. Zombies waiting to be reaped by init/subreaper count as gone.
fn alive(pid: libc::pid_t) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit(')')
                .next()
                .is_some_and(|rest| !rest.trim_start().starts_with('Z'))
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // SAFETY: kill with signal 0 checks process existence without sending a signal.
        let exists = unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !exists {
            return false;
        }
        Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .ok()
            .is_some_and(|out| {
                let stat = String::from_utf8_lossy(&out.stdout);
                let trimmed = stat.trim();
                !trimmed.is_empty() && !trimmed.starts_with('Z')
            })
    }
}

fn wait_until_gone(pid: libc::pid_t, label: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while alive(pid) {
        assert!(
            Instant::now() < deadline,
            "{label} (pid {pid}) stayed alive past {timeout:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_exit(child: &mut Child, label: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().unwrap().is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label} did not exit within {timeout:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_run_torn_down(run: &ActiveRun, label: &str) {
    let timeout = Duration::from_secs(10);
    wait_until_gone(run.runner_pid, &format!("{label} runner"), timeout);
    wait_until_gone(run.shell_pid, &format!("{label} shell"), timeout);
    wait_until_gone(run.grandchild_pid, &format!("{label} grandchild"), timeout);
    assert!(
        !run.marker.exists(),
        "{label} continued after termination and created {}",
        run.marker.display()
    );
}

fn assert_bystander_alive(bystander: &mut ProcessGuard) {
    assert!(
        bystander.0.as_mut().unwrap().try_wait().unwrap().is_none(),
        "an unrelated bystander process was signaled"
    );
}

#[test]
fn daemon_sigterm_terminates_and_reaps_forwarded_runner_and_child_group() {
    let runtime = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let socket = default_socket_under(runtime.path());
    let mut bystander = spawn_bystander();
    let mut cleanup = PidCleanup(Vec::new());
    let mut daemon = serve_accepting(runtime.path());

    let mut run = start_forwarded_run(runtime.path(), work.path(), "sigterm", &mut cleanup);
    let status = raw_request(&socket, "status");
    assert_eq!(
        status["runs"].as_u64(),
        Some(1),
        "unexpected status: {status}"
    );

    send_signal(daemon.pid(), libc::SIGTERM);
    let mut daemon_child = daemon.take();
    wait_for_exit(&mut daemon_child, "daemon", Duration::from_secs(10));
    let mut client_child = run.client.take();
    wait_for_exit(&mut client_child, "client", Duration::from_secs(10));

    assert_run_torn_down(&run, "daemon SIGTERM");
    cleanup.clear();
    assert!(
        !socket.exists(),
        "daemon left socket behind at {}",
        socket.display()
    );
    assert_bystander_alive(&mut bystander);
}

#[test]
fn daemon_sigkill_terminates_concurrent_forwarded_runners_and_child_groups() {
    let runtime = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let socket = default_socket_under(runtime.path());
    let mut bystander = spawn_bystander();
    let mut cleanup = PidCleanup(Vec::new());
    let mut daemon = serve_accepting(runtime.path());

    // Run two concurrent forwards so we also verify neither sibling retains the other's
    // parent-death pipe write end.
    let mut first = start_forwarded_run(runtime.path(), work.path(), "sigkill_a", &mut cleanup);
    let mut second = start_forwarded_run(runtime.path(), work.path(), "sigkill_b", &mut cleanup);
    let status = raw_request(&socket, "status");
    assert_eq!(
        status["runs"].as_u64(),
        Some(2),
        "unexpected status: {status}"
    );

    send_signal(daemon.pid(), libc::SIGKILL);
    let mut daemon_child = daemon.take();
    wait_for_exit(&mut daemon_child, "daemon", Duration::from_secs(5));
    let mut first_client = first.client.take();
    let mut second_client = second.client.take();
    wait_for_exit(&mut first_client, "first client", Duration::from_secs(10));
    wait_for_exit(&mut second_client, "second client", Duration::from_secs(10));

    assert_run_torn_down(&first, "daemon SIGKILL run A");
    assert_run_torn_down(&second, "daemon SIGKILL run B");
    cleanup.clear();
    assert_bystander_alive(&mut bystander);
}

#[test]
fn client_sigkill_terminates_and_reaps_forwarded_runner_and_child_group() {
    let runtime = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let socket = default_socket_under(runtime.path());
    let mut bystander = spawn_bystander();
    let mut cleanup = PidCleanup(Vec::new());
    let _daemon = serve_accepting(runtime.path());

    let mut run = start_forwarded_run(runtime.path(), work.path(), "client_kill", &mut cleanup);
    let status = raw_request(&socket, "status");
    assert_eq!(
        status["runs"].as_u64(),
        Some(1),
        "unexpected status: {status}"
    );

    send_signal(run.client.pid(), libc::SIGKILL);
    let mut client_child = run.client.take();
    wait_for_exit(&mut client_child, "client", Duration::from_secs(5));

    assert_run_torn_down(&run, "client SIGKILL");
    cleanup.clear();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = raw_request(&socket, "status");
        if status["runs"].as_u64() == Some(0) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "daemon did not release concurrency slot after client SIGKILL: {status}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_bystander_alive(&mut bystander);
}
