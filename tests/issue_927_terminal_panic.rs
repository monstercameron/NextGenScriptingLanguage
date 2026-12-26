//! Regression tests for issue #927: panics in terminal hosts must restore the
//! terminal via the lock-free panic hook before emitting the JSON diagnostic,
//! without relying on unwinding `Drop`.
#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const HOOK_CHILD_ENV: &str = "ISSUE_927_HOOK_CHILD";
const SECRET_PAYLOAD: &str = "secret-payload-must-not-leak";
const RESTORE_EXIT_STILL_RAW: i32 = 97;

struct PtySession {
    _master: OwnedFd,
    slave: OwnedFd,
    captured: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl PtySession {
    fn open() -> Self {
        let mut master = -1;
        let mut slave = -1;
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty writes two fresh descriptors into valid locals and reads `size`.
        let result = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        assert_eq!(result, 0, "openpty failed");
        let (master, slave) = {
            // SAFETY: openpty returned two fresh owned descriptors.
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
        };
        let captured = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reader_fd = master.try_clone().unwrap();
        let reader_sink = Arc::clone(&captured);
        let reader_stop = Arc::clone(&stop);
        let reader = std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            loop {
                let mut pfd = libc::pollfd {
                    fd: reader_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to a valid single pollfd struct for the duration of the call.
                let ready = unsafe { libc::poll(&mut pfd, 1, 20) };
                if ready < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::EINTR) {
                        continue;
                    }
                    break;
                }
                if ready == 0 {
                    if reader_stop.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                }
                if pfd.revents & libc::POLLIN != 0 {
                    // SAFETY: `buffer` is valid for writes of `buffer.len()` bytes.
                    let count = unsafe {
                        libc::read(
                            reader_fd.as_raw_fd(),
                            buffer.as_mut_ptr().cast(),
                            buffer.len(),
                        )
                    };
                    if count > 0 {
                        let chunk = &buffer[..count as usize];
                        reader_sink.lock().unwrap().extend_from_slice(chunk);
                        if find_subsequence(chunk, b"\x1b[6n").is_some() {
                            let reply = b"\x1b[1;1R";
                            // SAFETY: `reply` is valid for `reply.len()` reads; best-effort DSR answer.
                            let _ = unsafe {
                                libc::write(
                                    reader_fd.as_raw_fd(),
                                    reply.as_ptr().cast(),
                                    reply.len(),
                                )
                            };
                        }
                        continue;
                    }
                    if count == 0 {
                        break;
                    }
                    let error = std::io::Error::last_os_error();
                    if matches!(error.raw_os_error(), Some(libc::EIO | libc::EBADF)) {
                        break;
                    }
                } else if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    break;
                }
            }
        });
        Self {
            _master: master,
            slave,
            captured,
            stop,
            reader: Some(reader),
        }
    }

    fn termios(&self) -> libc::termios {
        get_termios(self.slave.as_raw_fd())
    }

    fn attach(&self, command: &mut Command) {
        command
            .stdin(Stdio::from(self.slave.try_clone().unwrap()))
            .stdout(Stdio::from(self.slave.try_clone().unwrap()))
            .stderr(Stdio::from(self.slave.try_clone().unwrap()));
    }

    #[cfg(all(feature = "tui", feature = "desktop", feature = "failpoints"))]
    fn wait_for_bytes(&self, needle: &[u8], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if find_subsequence(&self.captured.lock().unwrap(), needle).is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "timed out waiting for {:?} in PTY output: {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(&self.captured.lock().unwrap())
        );
    }

    fn finish(mut self) -> Vec<u8> {
        self.stop.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn get_termios(fd: libc::c_int) -> libc::termios {
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is a live PTY descriptor and `termios` is a valid out pointer.
    let result = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    assert_eq!(result, 0, "tcgetattr failed");
    // SAFETY: tcgetattr returned 0, so it initialized `termios`.
    unsafe { termios.assume_init() }
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("PTY child exceeded {timeout:?} deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn assert_cooked_termios_eq(actual: &libc::termios, expected: &libc::termios, context: &str) {
    assert_eq!(
        actual.c_iflag, expected.c_iflag,
        "{context}: c_iflag mismatch"
    );
    assert_eq!(
        actual.c_oflag, expected.c_oflag,
        "{context}: c_oflag mismatch"
    );
    assert_eq!(
        actual.c_cflag, expected.c_cflag,
        "{context}: c_cflag mismatch"
    );
    assert_eq!(
        actual.c_lflag, expected.c_lflag,
        "{context}: c_lflag mismatch"
    );
    assert_eq!(actual.c_cc, expected.c_cc, "{context}: c_cc mismatch");
    assert_ne!(
        actual.c_lflag & libc::ICANON,
        0,
        "{context}: ICANON not restored"
    );
    assert_ne!(
        actual.c_lflag & libc::ECHO,
        0,
        "{context}: ECHO not restored"
    );
}

fn assert_restored_before_diagnostic(output: &[u8], expected_host: &str) -> serde_json::Value {
    let enter_pos = find_subsequence(output, b"\x1b[?1049h").unwrap_or_else(|| {
        panic!(
            "alternate screen was never entered: {:?}",
            String::from_utf8_lossy(output)
        )
    });
    let leave_pos = find_subsequence(&output[enter_pos..], b"\x1b[?1049l")
        .map(|offset| enter_pos + offset)
        .unwrap_or_else(|| {
            panic!(
                "alternate screen was not left: {:?}",
                String::from_utf8_lossy(output)
            )
        });
    let show_cursor_pos = find_subsequence(&output[enter_pos..], b"\x1b[?25h")
        .map(|offset| enter_pos + offset)
        .unwrap_or_else(|| {
            panic!(
                "cursor was not shown: {:?}",
                String::from_utf8_lossy(output)
            )
        });
    let protocol_pos =
        find_subsequence(output, br#""protocol":"execute.panic/1""#).unwrap_or_else(|| {
            panic!(
                "missing execute.panic/1 diagnostic: {:?}",
                String::from_utf8_lossy(output)
            )
        });
    let json_start = output[..protocol_pos]
        .iter()
        .rposition(|byte| *byte == b'{')
        .unwrap_or_else(|| {
            panic!(
                "missing opening brace for execute.panic/1 diagnostic: {:?}",
                String::from_utf8_lossy(output)
            )
        });
    let json_end = output[json_start..]
        .iter()
        .position(|byte| matches!(byte, b'\r' | b'\n'))
        .map(|offset| json_start + offset)
        .unwrap_or(output.len());
    assert!(
        leave_pos < json_start,
        "alternate screen leave sequence must precede the diagnostic"
    );
    assert!(
        show_cursor_pos < json_start,
        "show cursor sequence must precede the diagnostic"
    );
    let value: serde_json::Value = serde_json::from_slice(&output[json_start..json_end])
        .unwrap_or_else(|error| {
            panic!(
                "invalid panic JSON ({error}): {:?}",
                String::from_utf8_lossy(&output[json_start..json_end])
            )
        });
    assert_eq!(value["protocol"], "execute.panic/1");
    assert_eq!(value["host"], expected_host);
    assert_eq!(
        value["message"],
        "internal interpreter panic; payload withheld"
    );
    value
}

fn run_hook_child() {
    use std::sync::OnceLock;

    static SAVED_MODE: OnceLock<libc::termios> = OnceLock::new();

    fn restore_step() {
        const SEQUENCE: &[u8] = b"\x1b[?1049l\x1b[?25h";
        // SAFETY: `SEQUENCE` is valid for reads of its length; writes straight to fd 1 with no locks.
        let _ = unsafe {
            libc::write(
                libc::STDOUT_FILENO,
                SEQUENCE.as_ptr().cast(),
                SEQUENCE.len(),
            )
        };
        if let Some(termios) = SAVED_MODE.get() {
            // SAFETY: `termios` was initialized by tcgetattr and tcsetattr only reads it.
            let _ = unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, termios) };
        }
    }

    struct VerifyAlreadyRestored;
    impl Drop for VerifyAlreadyRestored {
        fn drop(&mut self) {
            // Does not restore terminal state; fails immediately if unwind ran before restore.
            let current = get_termios(libc::STDIN_FILENO);
            if current.c_lflag & (libc::ICANON | libc::ECHO) != (libc::ICANON | libc::ECHO) {
                std::process::exit(RESTORE_EXIT_STILL_RAW);
            }
        }
    }

    let original = get_termios(libc::STDIN_FILENO);
    let _ = SAVED_MODE.set(original);

    let mut raw = original;
    // SAFETY: `raw` is a valid termios value copied from tcgetattr.
    unsafe { libc::cfmakeraw(&mut raw) };
    // SAFETY: `raw` is a valid termios value and STDIN_FILENO is the PTY slave.
    let rc = unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) };
    assert_eq!(rc, 0, "entering raw mode failed");

    let enter = b"\x1b[?1049h\x1b[?25l";
    // SAFETY: `enter` is valid for reads of its length; writes straight to fd 1.
    let written = unsafe { libc::write(libc::STDOUT_FILENO, enter.as_ptr().cast(), enter.len()) };
    assert_eq!(
        written,
        enter.len() as isize,
        "entering alternate screen failed"
    );

    flow::security::install_panic_hook("screen", None);
    flow::security::register_terminal_restore(restore_step);

    let _verify = VerifyAlreadyRestored;
    // Hold stdout's lock across the panic: a restore step that locks stdout would deadlock.
    let _stdout_lock = std::io::stdout().lock();
    panic!("{SECRET_PAYLOAD}");
}

#[test]
fn panic_hook_restores_terminal_without_drop_or_stdout_lock() {
    if std::env::var_os(HOOK_CHILD_ENV).is_some() {
        run_hook_child();
        return;
    }

    let pty = PtySession::open();
    let before = pty.termios();
    assert_ne!(before.c_lflag & libc::ICANON, 0);
    assert_ne!(before.c_lflag & libc::ECHO, 0);

    let mut command = Command::new(std::env::current_exe().unwrap());
    command.env(HOOK_CHILD_ENV, "1").args([
        "--exact",
        "panic_hook_restores_terminal_without_drop_or_stdout_lock",
        "--nocapture",
    ]);
    if cfg!(all(feature = "failpoints", debug_assertions)) {
        command.env("EXECUTE_TEST_PANIC_ABORT", "1");
    }
    pty.attach(&mut command);

    let mut child = command.spawn().unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    let after = pty.termios();
    let output = pty.finish();

    assert!(!status.success(), "panicking child unexpectedly succeeded");
    assert_ne!(
        status.code(),
        Some(RESTORE_EXIT_STILL_RAW),
        "terminal was still raw when Drop ran"
    );
    let expect_abort = cfg!(panic = "abort")
        || (cfg!(feature = "failpoints")
            && (cfg!(debug_assertions) || std::env::var_os("EXECUTE_TEST_PANIC_ABORT").is_some()));
    if expect_abort {
        assert_eq!(
            status.signal(),
            Some(libc::SIGABRT),
            "expected SIGABRT, got {status:?}"
        );
    }

    let diagnostic = assert_restored_before_diagnostic(&output, "screen");
    if expect_abort {
        assert_eq!(diagnostic["action"], "abort");
        assert!(
            find_subsequence(&output, SECRET_PAYLOAD.as_bytes()).is_none(),
            "panic payload leaked into PTY output"
        );
    }
    assert!(
        find_subsequence(diagnostic.to_string().as_bytes(), SECRET_PAYLOAD.as_bytes()).is_none(),
        "panic payload leaked into execute.panic/1 diagnostic"
    );
    assert_cooked_termios_eq(&after, &before, "panic hook child");
}

#[cfg(all(feature = "tui", feature = "failpoints"))]
#[test]
fn screen_host_panic_abort_restores_pty_and_shows_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("workflow.program"),
        concat!(
            "open a screen titled \"Panic restore test\"\n",
            "place main on the left\n",
            "define a program named main\n",
            "  show a heading named title with text \"Testing panic restore\"\n",
            "  whenever the program opens\n",
            "    run fixture.panic\n",
        ),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("fixture.panic.json"),
        serde_json::json!({
            "name": "fixture.panic",
            "binary": "/bin/sh",
            "arguments": [{"literal": "-c"}, {"literal": "true"}],
            "contract": {
                "version": 1,
                "effects": [],
                "capabilities": [],
                "output": {"type": "text", "encoding": "raw", "trim_final_lf": true}
            }
        })
        .to_string(),
    )
    .unwrap();

    let pty = PtySession::open();
    let before = pty.termios();
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .current_dir(directory.path())
        .env("XDG_RUNTIME_DIR", directory.path())
        .env("TERM", "xterm-256color")
        .env_remove("EXECUTE_DAEMON")
        .env("EXECUTE_TEST_PANIC_APPLET", "fixture.panic")
        .args(["run", "workflow.program", "--manifest-dir"])
        .arg(directory.path());
    if cfg!(debug_assertions) {
        command.env("EXECUTE_TEST_PANIC_ABORT", "1");
    }
    pty.attach(&mut command);

    let mut child = command.spawn().unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    let after = pty.termios();
    let output = pty.finish();

    assert_eq!(
        status.signal(),
        Some(libc::SIGABRT),
        "screen panic did not abort: status={status:?}, output={:?}",
        String::from_utf8_lossy(&output)
    );
    let diagnostic = assert_restored_before_diagnostic(&output, "screen");
    assert_eq!(diagnostic["action"], "abort");
    assert_cooked_termios_eq(&after, &before, "screen host");
}

#[cfg(all(feature = "tui", feature = "desktop", feature = "failpoints"))]
#[test]
fn desktop_tui_renderer_panic_abort_restores_pty_and_shows_diagnostic() {
    let directory = tempfile::tempdir().unwrap();
    let trigger = directory.path().join("go");
    std::fs::write(
        directory.path().join("workflow.program"),
        concat!(
            "graph desktop_panic\n",
            "  render tui:text with properties {\"text\": \"Hello\"} as label\n",
            "  run fixture.gate as gate\n",
            "  run fixture.panic as boom\n",
            "  bind gate.stdout to boom.stdin with capacity 1 lossless\n",
            "end graph\n",
        ),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("fixture.gate.json"),
        serde_json::json!({
            "name": "fixture.gate",
            "binary": "/bin/sh",
            "arguments": [
                {"literal": "-c"},
                {"literal": "while [ ! -f \"$1\" ]; do sleep 0.02; done; printf go"},
                {"literal": "sh"},
                {"literal": trigger.to_str().unwrap()}
            ],
            "contract": {
                "version": 1,
                "effects": [],
                "capabilities": [],
                "output": {"type": "bytes", "encoding": "raw"}
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("fixture.panic.json"),
        serde_json::json!({
            "name": "fixture.panic",
            "binary": "/bin/sh",
            "accepts_stdin": true,
            "arguments": [{"literal": "-c"}, {"literal": "true"}],
            "contract": {
                "version": 1,
                "effects": [],
                "capabilities": [],
                "output": {"type": "bytes", "encoding": "raw"}
            }
        })
        .to_string(),
    )
    .unwrap();

    let pty = PtySession::open();
    let before = pty.termios();
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .current_dir(directory.path())
        .env("XDG_RUNTIME_DIR", directory.path())
        .env("TERM", "xterm-256color")
        .env_remove("EXECUTE_DAEMON")
        .env("EXECUTE_TEST_PANIC_APPLET", "fixture.panic")
        .args(["run", "workflow.program", "--manifest-dir"])
        .arg(directory.path());
    if cfg!(debug_assertions) {
        command.env("EXECUTE_TEST_PANIC_ABORT", "1");
    }
    pty.attach(&mut command);

    let mut child = command.spawn().unwrap();
    // Wait until the desktop TUI renderer has actually entered alternate screen and raw mode.
    pty.wait_for_bytes(b"\x1b[?1049h", Duration::from_secs(10));
    let raw = pty.termios();
    assert_eq!(
        raw.c_lflag & (libc::ICANON | libc::ECHO),
        0,
        "desktop TUI renderer did not enter raw mode"
    );

    // Release the gate so `fixture.panic` aborts while the renderer owns the terminal.
    std::fs::write(&trigger, b"go").unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    let after = pty.termios();
    let output = pty.finish();

    assert_eq!(
        status.signal(),
        Some(libc::SIGABRT),
        "desktop TUI panic did not abort: status={status:?}, output={:?}",
        String::from_utf8_lossy(&output)
    );
    let diagnostic = assert_restored_before_diagnostic(&output, "graph");
    assert_eq!(diagnostic["action"], "abort");
    assert_cooked_termios_eq(&after, &before, "desktop TUI renderer");
}
