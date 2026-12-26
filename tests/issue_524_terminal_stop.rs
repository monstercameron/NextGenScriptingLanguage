//! A background native command that reads or writes the controlling terminal is
//! stopped by SIGTTIN or SIGTTOU. The run must fail fast with a typed outcome,
//! kill and reap the stopped process group, and suggest `interactively` or
//! non-interactive flags instead of hanging forever (issue #524). The PTY tests
//! run on Unix only and are not exercised on Windows machines.

#[cfg(unix)]
mod pty {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    fn open_terminal() -> (OwnedFd, OwnedFd) {
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: openpty writes two descriptors into the locals above.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                // Apple's libc takes mutable pointers here and Linux takes const ones; a
                // null mutable pointer coerces to both.
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(result, 0, "openpty failed");
        let (master, slave) = {
            // SAFETY: openpty returned two fresh descriptors that nothing else owns.
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
        };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            // SAFETY: `fd` is an open PTY descriptor; setting FD_CLOEXEC prevents parallel
            // test subprocesses from inheriting the PTY slave and stalling EOF reads.
            let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            assert_eq!(rc, 0, "fcntl(FD_CLOEXEC) failed");
        }
        (master, slave)
    }

    fn enable_tostop(fd: libc::c_int) {
        // SAFETY: termios is plain data; zero is a valid bit pattern before tcgetattr.
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is an open PTY slave descriptor and `termios` is live writable storage.
        let rc = unsafe { libc::tcgetattr(fd, &mut termios) };
        assert_eq!(rc, 0, "tcgetattr failed");
        termios.c_lflag |= libc::TOSTOP;
        // SAFETY: `fd` is open and `termios` was initialized by tcgetattr above.
        let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) };
        assert_eq!(rc, 0, "tcsetattr TOSTOP failed");
    }

    fn spawn_on_pty(
        program: &Path,
        tostop: bool,
        input: Option<&[u8]>,
    ) -> (ExitStatus, String, Duration) {
        let (master, slave) = open_terminal();
        if tostop {
            enable_tostop(slave.as_raw_fd());
        }
        let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
        command
            .arg("run")
            .arg(program)
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        let slave_fd = slave.as_raw_fd();
        // SAFETY: the hook runs after fork and calls only async-signal-safe functions. It
        // gives the interpreter its own session and makes the pty its controlling terminal.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 || libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let started = Instant::now();
        let mut child = command.spawn().unwrap();
        drop(command);
        drop(slave);

        if let Some(bytes) = input {
            let mut writer = fs::File::from(master.try_clone().unwrap());
            writer.write_all(bytes).unwrap();
            writer.flush().unwrap();
        }

        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let mut reader = fs::File::from(master.try_clone().unwrap());
        let reader_thread = std::thread::spawn(move || {
            let mut buffer = [0u8; 256];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&buffer[..count]);
            }
        });

        // Without the fix the interpreter never exits here, so the bound is the hang detector.
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "the run hung on a terminal stop instead of failing"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        let elapsed = started.elapsed();
        // The pty reader ends once every slave descriptor has closed, so all output is in.
        reader_thread.join().unwrap();
        let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
        (status, text, elapsed)
    }

    fn process_is_reaped(pid: libc::pid_t) -> bool {
        #[cfg(target_os = "linux")]
        {
            match fs::read_to_string(format!("/proc/{pid}/stat")) {
                Err(_) => true,
                Ok(stat) => stat
                    .rsplit(')')
                    .next()
                    .and_then(|rest| rest.trim_start().chars().next())
                    .is_none_or(|state| state == 'X'),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: kill with signal 0 only probes whether the pid exists.
            unsafe { libc::kill(pid, 0) == -1 }
        }
    }

    fn read_recorded_pid(path: &Path) -> libc::pid_t {
        fs::read_to_string(path)
            .expect("stopped child must have written its pid before touching /dev/tty")
            .trim()
            .parse()
            .expect("pid file must hold an integer pid")
    }

    #[test]
    fn background_command_that_reads_the_terminal_fails_instead_of_hanging() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("terminal_read.program");
        fs::write(
            &program,
            "run \"sh\" with arguments [\"-c\", \"read x </dev/tty; echo got $x\"]\n",
        )
        .unwrap();

        let (status, text, elapsed) = spawn_on_pty(&program, false, None);
        assert!(
            elapsed < Duration::from_secs(10),
            "the failure took too long: {elapsed:?}"
        );
        assert!(!status.success(), "a terminal read must fail the run");
        assert!(
            text.contains("SIGTTIN"),
            "the failure must name the terminal stop, got: {text}"
        );
        assert!(
            text.contains("interactively"),
            "the failure must suggest `interactively`, got: {text}"
        );
        assert!(
            text.contains("sudo -n") && text.contains("ssh -o BatchMode=yes"),
            "the failure must mention non-interactive flag examples, got: {text}"
        );
    }

    #[test]
    fn background_terminal_read_records_typed_outcome_and_reaps_child_group() {
        let directory = tempdir().unwrap();
        let pid_file = directory.path().join("stopped.pid");
        let pid_file_str = pid_file.display().to_string();
        let program = directory.path().join("caught_terminal_read.program");
        fs::write(
        &program,
        format!(
            "try\n  run \"sh\" with arguments [\"-c\", \"echo $$ > \\\"$1\\\"; read x </dev/tty; echo got $x\", \"sh\", {pid_file_str:?}]\ncatch problem\n  then encode problem as json\n"
        ),
    )
    .unwrap();

        let (status, text, elapsed) = spawn_on_pty(&program, false, None);
        assert!(
            elapsed < Duration::from_secs(10),
            "the failure took too long: {elapsed:?}"
        );
        assert!(
            status.success(),
            "catch must handle the error cleanly, got: {text}"
        );
        let json_line = text
            .lines()
            .find(|line| line.trim_start().starts_with('{'))
            .unwrap_or_else(|| panic!("expected caught JSON object in PTY output, got: {text}"));
        let record: serde_json::Value = serde_json::from_str(json_line.trim()).unwrap();
        assert_eq!(record["kind"], "terminal_input_required", "{record}");
        assert_eq!(record["signal_name"], "SIGTTIN", "{record}");
        assert_eq!(record["signal"], libc::SIGTTIN as i64, "{record}");
        let message = record["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("SIGTTIN") && message.contains("interactively"),
            "expected actionable SIGTTIN message, got: {message}"
        );
        assert_eq!(
            record["stages"][0]["kind"], "terminal_input_required",
            "{record}"
        );
        assert_eq!(record["stages"][0]["state"], "signaled", "{record}");
        assert_eq!(
            record["stages"][0]["signal"],
            libc::SIGTTIN as i64,
            "{record}"
        );

        let pid = read_recorded_pid(&pid_file);
        assert!(
            process_is_reaped(pid),
            "stopped child pid {pid} must be killed and reaped before exit"
        );
    }

    #[test]
    fn parallel_element_that_reads_the_terminal_fails_fast_and_reaps() {
        let directory = tempdir().unwrap();
        let pid_file = directory.path().join("parallel_stopped.pid");
        let pid_file_str = pid_file.display().to_string();
        let program = directory.path().join("parallel_terminal_read.program");
        fs::write(
        &program,
        format!(
            "parallel for each item in [\"a\"] at most 1 as results\n  run \"sh\" with arguments [\"-c\", \"echo $$ > \\\"$1\\\"; read x </dev/tty\", \"sh\", {pid_file_str:?}]\nthen encode results as json\n"
        ),
    )
    .unwrap();

        let (status, text, elapsed) = spawn_on_pty(&program, false, None);
        assert!(
            elapsed < Duration::from_secs(10),
            "parallel terminal read took too long: {elapsed:?}"
        );
        assert!(
            status.success(),
            "parallel for each records per-item failure into results, got: {text}"
        );
        let record: serde_json::Value = serde_json::from_str(text.trim())
            .unwrap_or_else(|err| panic!("expected JSON results ({err}): {text:?}"));
        assert_eq!(record["failed"], 1, "{record}");
        assert_eq!(record["items"][0]["state"], "failed", "{record}");
        assert_eq!(record["items"][0]["uncertain"], true, "{record}");
        let err_text = record["items"][0]["error"].as_str().unwrap_or("");
        assert!(
            err_text.contains("SIGTTIN"),
            "parallel failure must name SIGTTIN, got: {err_text}"
        );
        assert!(
            err_text.contains("interactively"),
            "parallel failure must suggest `interactively`, got: {err_text}"
        );
        let pid = read_recorded_pid(&pid_file);
        assert!(
            process_is_reaped(pid),
            "stopped parallel child pid {pid} must be killed and reaped"
        );
    }

    #[test]
    fn command_run_with_interactively_reads_pty_and_succeeds() {
        let directory = tempdir().unwrap();
        let program = directory.path().join("interactive_terminal_read.program");
        fs::write(
            &program,
            "run \"sh\" with arguments [\"-c\", \"read x </dev/tty; echo got $x\"] interactively\n",
        )
        .unwrap();

        let (status, text, elapsed) = spawn_on_pty(&program, false, Some(b"hello-pty\n"));
        assert!(
            elapsed < Duration::from_secs(10),
            "interactive run took too long: {elapsed:?}"
        );
        assert!(
            status.success(),
            "interactive terminal read must succeed, got: {text}"
        );
        assert!(
            text.contains("got hello-pty"),
            "expected interactive command to read PTY line, got: {text}"
        );
    }

    #[test]
    fn sigttou_stop_fails_fast_records_typed_outcome_and_reaps() {
        let directory = tempdir().unwrap();
        let pid_file = directory.path().join("sigttou.pid");
        let pid_file_str = pid_file.display().to_string();
        let program = directory.path().join("sigttou.program");
        fs::write(
        &program,
        format!(
            "try\n  run \"sh\" with arguments [\"-c\", \"echo $$ > \\\"$1\\\"; printf hi >/dev/tty\", \"sh\", {pid_file_str:?}]\ncatch problem\n  then encode problem as json\n"
        ),
    )
    .unwrap();

        let (status, text, elapsed) = spawn_on_pty(&program, true, None);
        assert!(
            elapsed < Duration::from_secs(10),
            "SIGTTOU stop took too long: {elapsed:?}"
        );
        assert!(
            status.success(),
            "catch must handle SIGTTOU cleanly, got: {text}"
        );
        let json_line = text
            .lines()
            .find(|line| line.trim_start().starts_with('{'))
            .unwrap_or_else(|| panic!("expected caught JSON object in PTY output, got: {text}"));
        let record: serde_json::Value = serde_json::from_str(json_line.trim()).unwrap();
        assert_eq!(record["kind"], "terminal_input_required", "{record}");
        assert_eq!(record["signal_name"], "SIGTTOU", "{record}");
        assert_eq!(record["signal"], libc::SIGTTOU as i64, "{record}");
        let message = record["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("SIGTTOU")
                && message.contains("writes to or configures")
                && message.contains("interactively"),
            "expected actionable SIGTTOU message, got: {message}"
        );
        let pid = read_recorded_pid(&pid_file);
        assert!(
            process_is_reaped(pid),
            "stopped SIGTTOU child pid {pid} must be killed and reaped"
        );
    }
}

#[test]
fn detect_interactive_prompt_command_covers_common_tools() {
    use flow::runtime::execution_result::detect_interactive_prompt_command;

    assert!(
        detect_interactive_prompt_command("sudo", &["apt", "update"])
            .is_some_and(|hint| hint.contains("-n"))
    );
    assert_eq!(
        detect_interactive_prompt_command("sudo", &["-n", "true"]),
        None
    );
    assert!(detect_interactive_prompt_command("ssh", &["host"])
        .is_some_and(|hint| hint.contains("BatchMode=yes")));
    assert_eq!(
        detect_interactive_prompt_command("ssh", &["-o", "BatchMode=yes", "host"]),
        None
    );
    assert!(detect_interactive_prompt_command("scp", &["a", "host:b"])
        .is_some_and(|hint| hint.contains("BatchMode=yes")));
    assert!(detect_interactive_prompt_command("sftp", &["host"])
        .is_some_and(|hint| hint.contains("BatchMode=yes")));
    assert!(detect_interactive_prompt_command("su", &["-", "root"])
        .is_some_and(|hint| hint.contains("interactively")));
    assert_eq!(detect_interactive_prompt_command("echo", &["ok"]), None);
}
