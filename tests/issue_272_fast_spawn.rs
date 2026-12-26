//! Fast-launch eligibility, parity, containment, and benchmark tests for issue #272.
//!
//! Uses per-test `#[cfg(unix)]` attributes rather than a file-level `#![cfg(unix)]` so this
//! test target still compiles cleanly on non-Unix platforms.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
fn true_binary() -> &'static str {
    if Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "true"
    }
}

#[cfg(unix)]
fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

#[cfg(all(unix, target_os = "linux"))]
fn process_alive(pid: libc::pid_t) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit(')')
            .next()
            .and_then(|rest| rest.trim_start().chars().next())
            .is_some_and(|state| state != 'Z' && state != 'X')
    })
}

#[cfg(unix)]
#[test]
fn ordinary_command_eligibility_broadens_safe_posix_spawn_features() {
    use flow::runtime::{
        classify_command_launch, command_has_env_changes, command_uses_descriptor_cwd,
        command_uses_fchdir_fallback, LaunchBackend, LaunchFlags,
    };
    use flow::working_dir::WorkingDirectory;
    use std::os::unix::process::CommandExt;

    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();

    // Ordinary command with inherited env.
    let mut ordinary = Command::new(true_binary());
    ordinary
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    WorkingDirectory::plain(&work).apply(&mut ordinary);
    let ordinary_eligibility = classify_command_launch(
        &ordinary,
        LaunchFlags {
            fd_actions: true,
            ..LaunchFlags::ordinary()
        },
    );
    assert_eq!(ordinary_eligibility.backend(), LaunchBackend::PosixSpawn);
    assert!(!ordinary_eligibility.requires_pre_exec());
    assert!(ordinary_eligibility.fallback_reasons().is_empty());
    assert!(!ordinary_eligibility.env_overlay);
    assert!(!command_has_env_changes(&ordinary));
    assert!(!command_uses_fchdir_fallback(&ordinary));

    // Process group, inode-pinned directory handle, argv[0], env overlay, and fd actions.
    let opened = WorkingDirectory::open(&work).unwrap();
    let resolved = opened.resolved_path().unwrap();
    let pinned_dir = opened.authorized(resolved);
    let mut command = Command::new(true_binary());
    command
        .arg0("fast-spawn-probe")
        .process_group(0)
        .env("EXECUTE_IDEMPOTENCY_KEY", "wave11-key-0001")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    pinned_dir.apply(&mut command);

    let fchdir_fallback = command_uses_fchdir_fallback(&command);
    let eligibility = classify_command_launch(
        &command,
        LaunchFlags {
            process_group_zero: true,
            fchdir_fallback,
            fd_actions: true,
            ..LaunchFlags::ordinary()
        },
    );

    assert!(eligibility.process_group_zero);
    assert!(eligibility.env_overlay);
    assert!(eligibility.fd_actions);

    #[cfg(target_os = "linux")]
    if Path::new("/proc/self/fd").is_dir() {
        assert!(command_uses_descriptor_cwd(&command));
        assert!(eligibility.descriptor_cwd);
        assert!(!fchdir_fallback);
        assert_eq!(eligibility.backend(), LaunchBackend::PosixSpawn);
        assert!(eligibility.fallback_reasons().is_empty());
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert!(!command_uses_descriptor_cwd(&command));
        assert!(!eligibility.descriptor_cwd);
        assert!(fchdir_fallback);
        assert_eq!(eligibility.backend(), LaunchBackend::ForkExec);
        assert_eq!(eligibility.fallback_reasons(), vec!["fchdir_fallback"]);
    }
}

#[cfg(unix)]
#[test]
fn pre_exec_blockers_force_fork_exec_with_exact_reasons() {
    use flow::runtime::{classify_command_launch, LaunchBackend, LaunchFlags};

    let command = Command::new(true_binary());
    let blockers = [
        (
            LaunchFlags {
                interactive_tty: true,
                ..LaunchFlags::ordinary()
            },
            "interactive_tty",
        ),
        (
            LaunchFlags {
                fchdir_fallback: true,
                ..LaunchFlags::ordinary()
            },
            "fchdir_fallback",
        ),
        (
            LaunchFlags {
                pinned_executable: true,
                ..LaunchFlags::ordinary()
            },
            "pinned_executable",
        ),
        (
            LaunchFlags {
                resource_limits: true,
                ..LaunchFlags::ordinary()
            },
            "resource_limits",
        ),
        (
            LaunchFlags {
                parent_death_signal: true,
                ..LaunchFlags::ordinary()
            },
            "parent_death_signal",
        ),
    ];

    for (flags, expected_reason) in blockers {
        let eligibility = classify_command_launch(&command, flags);
        assert_eq!(eligibility.backend(), LaunchBackend::ForkExec);
        assert!(eligibility.requires_pre_exec());
        assert_eq!(eligibility.fallback_reasons(), vec![expected_reason]);
    }
}

#[cfg(unix)]
#[test]
fn posix_spawn_parity_matches_pre_exec_for_cwd_env_argv0_stdio_and_pgroup() {
    use flow::working_dir::WorkingDirectory;
    use std::os::unix::process::CommandExt;

    let root = tempfile::tempdir().unwrap();
    let original_dir = root.path().join("original");
    let renamed_dir = root.path().join("renamed");
    fs::create_dir(&original_dir).unwrap();
    let opened = WorkingDirectory::open(&original_dir).unwrap();
    let resolved = opened.resolved_path().unwrap();
    let pinned_dir = opened.authorized(resolved);
    fs::rename(&original_dir, &renamed_dir).unwrap();
    fs::create_dir(&original_dir).unwrap();
    let expected_cwd = fs::canonicalize(&renamed_dir).unwrap();

    // SAFETY: getpgrp has no preconditions and reads no memory.
    let parent_pgid = unsafe { libc::getpgrp() };
    let script = r#"
printf 'argv0=%s\n' "$0"
printf 'cwd=%s\n' "$(pwd)"
printf 'idem=%s\n' "${EXECUTE_IDEMPOTENCY_KEY:-MISSING}"
printf 'inherit=%s\n' "${ISSUE_272_INHERITED:-MISSING}"
printf 'stdin=%s\n' "$(cat)"
printf 'err=stderr-ok\n' >&2
"#;

    let run_variant = |force_pre_exec: bool| {
        let mut command = Command::new("sh");
        command
            .arg0("custom-argv0-probe")
            .args(["-c", script])
            .process_group(0)
            .env("EXECUTE_IDEMPOTENCY_KEY", "parity-key-272")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        pinned_dir.apply(&mut command);
        if force_pre_exec {
            // SAFETY: no-op closure executes no non-async-signal-safe operations before exec.
            unsafe {
                command.pre_exec(|| Ok(()));
            }
        }
        let mut child = command.spawn().expect("spawning parity probe");
        let child_pid = child.id() as libc::pid_t;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(b"payload-272")
            .expect("writing stdin payload");
        let output = child.wait_with_output().expect("waiting for parity probe");
        assert!(output.status.success(), "{output:?}");
        assert_ne!(
            child_pid, parent_pgid,
            "child must lead its own process group"
        );
        (
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };

    let (fast_stdout, fast_stderr) = run_variant(false);
    let (fork_stdout, fork_stderr) = run_variant(true);

    assert_eq!(fast_stdout, fork_stdout);
    assert_eq!(fast_stderr, fork_stderr);
    assert!(
        fast_stdout.contains("argv0=custom-argv0-probe\n"),
        "{fast_stdout}"
    );
    assert!(
        fast_stdout.contains(&format!("cwd={}\n", expected_cwd.display())),
        "{fast_stdout}"
    );
    assert!(
        fast_stdout.contains("idem=parity-key-272\n"),
        "{fast_stdout}"
    );
    assert!(fast_stdout.contains("stdin=payload-272\n"), "{fast_stdout}");
    assert_eq!(fast_stderr, "err=stderr-ok\n");

    // Verify inherited-environment fast path (no env overlay) sees ambient env vars.
    let mut inherited_cmd = Command::new("sh");
    inherited_cmd
        .args(["-c", "printf '%s' \"${HOME:-}\""])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let inherited_out = inherited_cmd.output().expect("inherited env launch");
    assert!(inherited_out.status.success());
    let expected_home = std::env::var("HOME").unwrap_or_default();
    assert_eq!(
        String::from_utf8(inherited_out.stdout).unwrap(),
        expected_home
    );
}

#[cfg(unix)]
#[test]
fn process_group_signal_cleanup_works_under_fast_launch() {
    use std::os::unix::process::CommandExt;

    let root = tempfile::tempdir().unwrap();
    let grandchild_pid_file = root.path().join("grandchild.pid");
    let script = "sleep 60 & echo $! > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait";
    let mut child = Command::new("sh")
        .args(["-c", script, "pgroup-probe"])
        .arg(&grandchild_pid_file)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning process-group probe");
    let pgid = child.id() as libc::pid_t;

    let deadline = Instant::now() + Duration::from_secs(10);
    let grandchild_pid = loop {
        if let Some(pid) = fs::read_to_string(&grandchild_pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            .filter(|&pid| pid > 1)
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild pid file never appeared"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    // SAFETY: `child` was spawned with process_group(0) and is unreaped, so `-pgid` names
    // its process group and cannot have been recycled.
    assert_eq!(unsafe { libc::kill(-pgid, libc::SIGKILL) }, 0);
    let _ = child.wait().expect("reaping process-group leader");

    let cleanup_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < cleanup_deadline {
        // SAFETY: signal 0 probes existence without delivering a signal or touching memory.
        let rc = unsafe { libc::kill(grandchild_pid, 0) };
        if rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return;
        }
        #[cfg(target_os = "linux")]
        if !process_alive(grandchild_pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: best-effort cleanup on test failure for the test's own grandchild pid.
    unsafe { libc::kill(grandchild_pid, libc::SIGKILL) };
    panic!("grandchild {grandchild_pid} survived group SIGKILL for leader {pgid}");
}

#[cfg(unix)]
#[test]
fn execute_trace_reports_launch_backend_and_preserves_idempotency_hygiene() {
    let root = tempfile::tempdir().unwrap();
    let script = root.path().join("ordinary.program");
    fs::write(
        &script,
        "run \"sh\" with arguments [\"-c\", \"printf '%s' \\\"${EXECUTE_IDEMPOTENCY_KEY:-ABSENT}\\\"\"]\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(root.path())
        .args(["run", "--trace"])
        .arg(&script)
        .output()
        .expect("running execute --trace");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ABSENT");

    let spawn_events: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["event"] == "spawn")
        .collect();
    assert_eq!(spawn_events.len(), 1, "spawn events: {spawn_events:?}");
    let expected_backend = if cfg!(target_os = "linux") {
        "fork_exec"
    } else {
        "posix_spawn"
    };
    assert_eq!(spawn_events[0]["launch_backend"], expected_backend);
    assert!(
        spawn_events[0].get("idempotency_key_present").is_none(),
        "ordinary non-checkpointed run must not emit idempotency_key_present"
    );
}

#[cfg(all(unix, target_os = "linux"))]
#[test]
fn parent_death_containment_remains_enforced_for_native_stages() {
    let root = tempfile::tempdir().unwrap();
    let pid_file = root.path().join("stage.pid");
    let program = root.path().join("stage.program");
    let script = "echo $$ > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; exec sleep 60";
    let source = format!(
        "run \"sh\" with arguments [\"-c\", {}, \"stage\", {}]\n",
        serde_json::to_string(script).unwrap(),
        serde_json::to_string(&pid_file.to_string_lossy()).unwrap(),
    );
    fs::write(&program, source).unwrap();

    let mut interpreter = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(root.path())
        .arg("run")
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning execute");

    let deadline = Instant::now() + Duration::from_secs(10);
    let stage_pid = loop {
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            .filter(|&pid| pid > 1)
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "stage pid file never appeared");
        std::thread::sleep(Duration::from_millis(10));
    };

    // SAFETY: `interpreter` is an unreaped child owned by this test.
    let killed = unsafe { libc::kill(interpreter.id() as libc::pid_t, libc::SIGKILL) };
    assert_eq!(killed, 0);
    let _ = interpreter.wait().expect("reaping interpreter");

    let stop_deadline = Instant::now() + Duration::from_secs(3);
    while process_alive(stage_pid) && Instant::now() < stop_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let alive = process_alive(stage_pid);
    if alive {
        // SAFETY: cleanup for a failed test on our own stage child.
        unsafe { libc::kill(stage_pid, libc::SIGKILL) };
    }
    assert!(
        !alive,
        "stage {stage_pid} outlived its SIGKILLed interpreter (PR_SET_PDEATHSIG regression)"
    );
}

#[cfg(unix)]
#[test]
fn fast_launch_benchmark_compares_posix_spawn_and_pre_exec() {
    use flow::working_dir::WorkingDirectory;
    use std::os::unix::process::CommandExt;

    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let opened = WorkingDirectory::open(&work).unwrap();
    let resolved = opened.resolved_path().unwrap();
    let pinned_dir = opened.authorized(resolved);
    let bin = true_binary();

    let modes = [
        "ordinary",
        "process_group",
        "directory_handle",
        "env_and_fd_actions",
        "pre_exec_fork",
    ];
    let run_batch = |mode: &str, count: usize| {
        let start = Instant::now();
        for _ in 0..count {
            let mut command = Command::new(bin);
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if mode != "ordinary" {
                command.process_group(0);
            }
            if mode == "directory_handle" {
                pinned_dir.apply(&mut command);
            }
            if mode == "env_and_fd_actions" {
                command
                    .env("EXECUTE_IDEMPOTENCY_KEY", "bench-key-272")
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
            }
            if mode == "pre_exec_fork" {
                // SAFETY: empty closure performs no work before exec; isolates fork+exec overhead.
                unsafe {
                    command.pre_exec(|| Ok(()));
                }
            }
            assert!(command.spawn().unwrap().wait().unwrap().success());
        }
        start.elapsed()
    };

    for mode in modes {
        let _ = run_batch(mode, 5);
    }

    let mut samples: Vec<Vec<Duration>> = vec![Vec::with_capacity(5); modes.len()];
    for round in 0..5 {
        let order: Box<dyn Iterator<Item = usize>> = if round % 2 == 0 {
            Box::new(0..modes.len())
        } else {
            Box::new((0..modes.len()).rev())
        };
        for idx in order {
            samples[idx].push(run_batch(modes[idx], 100));
        }
    }

    let medians: Vec<Duration> = samples.into_iter().map(median).collect();
    let base = medians[0].as_secs_f64().max(1e-9);
    for (mode, elapsed) in modes.iter().zip(&medians) {
        eprintln!(
            "issue #272 100-spawn median mode={mode}: {elapsed:?} (ratio vs ordinary={:.3})",
            elapsed.as_secs_f64() / base
        );
    }
    // Shared-runner CI guard: posix_spawn-eligible modes must stay close to ordinary.
    for (idx, mode) in modes.iter().enumerate().take(4).skip(1) {
        let ratio = medians[idx].as_secs_f64() / base;
        assert!(
            ratio <= 2.0,
            "fast-launch mode={mode} regressed against ordinary: {:?} vs {:?} (ratio={ratio:.3})",
            medians[idx],
            medians[0]
        );
    }
}
