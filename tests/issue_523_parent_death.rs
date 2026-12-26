//! End-to-end parent-death containment tests for issue #523.
//!
//! Verifies on Linux that `SIGKILL` of the `execute` interpreter prompts:
//! - a running native stage,
//! - a running listener producer, and
//! - a running (idle pooled) persistent JSON-lines worker
//! to exit promptly instead of living indefinitely as orphans.
//!
//! Also verifies across Unix that `parallel for each` threads complete their
//! stages normally without falsely triggering parent-death signals.
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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

/// Cleans up spawned child processes if an assertion fails mid-test.
struct PidCleanup(Vec<libc::pid_t>);

impl PidCleanup {
    #[cfg(target_os = "linux")]
    fn push(&mut self, pid: libc::pid_t) {
        self.0.push(pid);
    }

    #[cfg(target_os = "linux")]
    fn clear(&mut self) {
        self.0.clear();
    }
}

impl Drop for PidCleanup {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if pid > 1 {
                // SAFETY: kill takes no pointers; stale targets fail harmlessly with ESRCH.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn read_pid_file(path: &Path) -> Option<libc::pid_t> {
    let content = fs::read_to_string(path).ok()?;
    let pid = content.trim().parse::<libc::pid_t>().ok()?;
    (pid > 1).then_some(pid)
}

#[cfg(target_os = "linux")]
fn wait_for_pid(path: &Path, timeout: Duration) -> libc::pid_t {
    let deadline = Instant::now() + timeout;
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

/// Whether `pid` is still running. Zombies waiting for init/subreaper count as gone.
#[cfg(target_os = "linux")]
fn alive(pid: libc::pid_t) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .and_then(|rest| rest.trim_start().chars().next())
            .is_some_and(|state| state != 'Z' && state != 'X')
    })
}

#[cfg(target_os = "linux")]
fn wait_until_gone(pid: libc::pid_t, label: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while alive(pid) {
        assert!(
            Instant::now() < deadline,
            "{label} (pid {pid}) outlived SIGKILLed interpreter past {timeout:?}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(target_os = "linux")]
fn sigkill_and_reap(guard: &mut ProcessGuard) {
    let pid = guard.pid();
    // SAFETY: kill takes no pointers; `guard` owns the unreaped interpreter child.
    let result = unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(result, 0, "kill({pid}, SIGKILL) failed");
    guard.take().wait().expect("reaping interpreter");
}

#[cfg(target_os = "linux")]
fn python3() -> std::path::PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("python3"))
        .find(|candidate| candidate.is_file())
        .expect("python3 is available on PATH for persistent worker test")
}

#[cfg(target_os = "linux")]
#[test]
fn sigkill_interpreter_stops_running_native_stage() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("stage.pid");
    let program = dir.path().join("native.program");
    let script = "echo $$ > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; exec sleep 300";
    let source = format!(
        "run \"sh\" with arguments [\"-c\", {}, \"stage\", {}]\n",
        serde_json::to_string(script).unwrap(),
        serde_json::to_string(&pid_file.to_string_lossy()).unwrap(),
    );
    fs::write(&program, source).unwrap();

    let mut interpreter = ProcessGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(dir.path())
            .arg("run")
            .arg(&program)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn execute for native stage"),
    ));
    let mut cleanup = PidCleanup(Vec::new());
    let stage_pid = wait_for_pid(&pid_file, Duration::from_secs(10));
    cleanup.push(stage_pid);

    sigkill_and_reap(&mut interpreter);
    wait_until_gone(stage_pid, "native stage", Duration::from_secs(5));
    cleanup.clear();
}

#[cfg(target_os = "linux")]
#[test]
fn sigkill_interpreter_stops_running_listener_producer() {
    let dir = tempfile::tempdir().unwrap();
    let manifests = dir.path().join("manifests");
    fs::create_dir_all(&manifests).unwrap();
    let pid_file = dir.path().join("producer.pid");
    let script = format!(
        "echo $$ > '{0}.tmp' && mv '{0}.tmp' '{0}'; exec sleep 300",
        pid_file.display()
    );
    let manifest = serde_json::json!({
        "name": "test.producer",
        "binary": "/bin/sh",
        "arguments": [
            {"literal": "-c"},
            {"literal": script}
        ],
        "contract": {
            "version": 1,
            "output": {"type": "bytes", "encoding": "raw"}
        }
    });
    fs::write(manifests.join("producer.json"), manifest.to_string()).unwrap();

    let program = dir.path().join("listener.program");
    fs::write(
        &program,
        "listen to test.producer\nwhenever a line arrives as event\n  then encode event as json\n",
    )
    .unwrap();

    let mut interpreter = ProcessGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(dir.path())
            .arg(&program)
            .arg("--manifest-dir")
            .arg(&manifests)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn execute for listener producer"),
    ));
    let mut cleanup = PidCleanup(Vec::new());
    let producer_pid = wait_for_pid(&pid_file, Duration::from_secs(10));
    cleanup.push(producer_pid);

    sigkill_and_reap(&mut interpreter);
    wait_until_gone(producer_pid, "listener producer", Duration::from_secs(5));
    cleanup.clear();
}

#[cfg(target_os = "linux")]
#[test]
fn sigkill_interpreter_stops_running_persistent_worker() {
    let dir = tempfile::tempdir().unwrap();
    let manifests = dir.path().join("manifests");
    fs::create_dir_all(&manifests).unwrap();
    let worker_pid_file = dir.path().join("worker.pid");
    let stage_pid_file = dir.path().join("stage.pid");

    let worker_code = format!(
        "import json,os,sys\n\
         p={pid:?}\n\
         tmp=p+'.tmp'\n\
         with open(tmp,'w') as f: f.write(str(os.getpid()))\n\
         os.replace(tmp,p)\n\
         for line in sys.stdin:\n\
         \tr=json.loads(line)\n\
         \tprint(json.dumps({{'id':r['id'],'status':0,'output':list(b'ok')}}),flush=True)\n",
        pid = worker_pid_file.to_string_lossy(),
    );
    let manifest = serde_json::json!({
        "name": "fixture.worker",
        "binary": python3(),
        "arguments": [],
        "contract": {
            "version": 1,
            "backend": "json_lines_worker",
            "lifecycle": {
                "kind": "json_lines",
                "startup_arguments": ["-c", worker_code]
            }
        }
    });
    fs::write(manifests.join("worker.json"), manifest.to_string()).unwrap();

    let stage_script = "echo $$ > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; exec sleep 300";
    let program = dir.path().join("worker.program");
    let source = format!(
        "run fixture.worker\nrun \"sh\" with arguments [\"-c\", {}, \"stage\", {}]\n",
        serde_json::to_string(stage_script).unwrap(),
        serde_json::to_string(&stage_pid_file.to_string_lossy()).unwrap(),
    );
    fs::write(&program, source).unwrap();

    let mut interpreter = ProcessGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_execute"))
            .current_dir(dir.path())
            .arg("run")
            .arg(&program)
            .arg("--manifest-dir")
            .arg(&manifests)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn execute for persistent worker"),
    ));
    let mut cleanup = PidCleanup(Vec::new());
    let worker_pid = wait_for_pid(&worker_pid_file, Duration::from_secs(10));
    cleanup.push(worker_pid);
    let stage_pid = wait_for_pid(&stage_pid_file, Duration::from_secs(10));
    cleanup.push(stage_pid);

    // The worker must remain alive while idle in the pool during the next stage.
    assert!(
        alive(worker_pid),
        "persistent worker {worker_pid} exited before interpreter was killed"
    );

    sigkill_and_reap(&mut interpreter);
    wait_until_gone(worker_pid, "persistent worker", Duration::from_secs(5));
    wait_until_gone(stage_pid, "native stage", Duration::from_secs(5));
    cleanup.clear();
}

#[test]
fn parallel_for_each_stages_complete_without_spurious_parent_death() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("parallel.program");
    fs::write(
        &program,
        "parallel for each item in [\"a\", \"b\", \"c\", \"d\"] at most 2 as results\n  run \"sh\" with arguments [\"-c\", \"sleep 0.05; printf '%s\\n' \\\"$1\\\"\", \"item\", item]\nthen encode results as json\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(dir.path())
        .arg("run")
        .arg(&program)
        .output()
        .expect("run parallel for each program");
    assert!(
        output.status.success(),
        "parallel for each failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for item in ["a", "b", "c", "d"] {
        assert!(
            stdout.contains(item),
            "missing output item {item:?} in: {stdout}"
        );
    }
}
