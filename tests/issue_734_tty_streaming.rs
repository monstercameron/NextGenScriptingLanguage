//! Incremental TTY output streaming and escaping (issue #734).
#![cfg(unix)]

use flow::terminal_text::{encode_pipeline_for_stdout, TerminalEscaper};
use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn write_program(directory: &Path, text: &str) -> std::path::PathBuf {
    let program = directory.join("program.execute");
    fs::write(&program, text).unwrap();
    program
}

/// Open a PTY pair and place the slave in raw mode so exact emitted bytes
/// reach the master without line-discipline translation (such as `\n` -> `\r\n`
/// or `ECHOCTL`).
fn open_raw_pty() -> (OwnedFd, OwnedFd) {
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: `openpty` writes two fresh descriptors into the live locals above.
    let status = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(
        status,
        0,
        "openpty failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `openpty` succeeded and returned two descriptors owned exclusively here.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: `fd` is an open PTY descriptor; setting FD_CLOEXEC prevents parallel
        // test subprocesses from inheriting the PTY slave and stalling EOF reads.
        let status = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(
            status,
            0,
            "fcntl(FD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    // SAFETY: `termios` is plain old data; zeroing it provides a valid buffer for `tcgetattr`.
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `slave` is an open PTY slave descriptor and `termios` is a live mutable local.
    let status = unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut termios) };
    assert_eq!(
        status,
        0,
        "tcgetattr failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `termios` was just initialized by `tcgetattr`.
    unsafe { libc::cfmakeraw(&mut termios) };
    // SAFETY: `slave` is an open PTY slave descriptor and `termios` holds valid raw settings.
    let status = unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios) };
    assert_eq!(
        status,
        0,
        "tcsetattr failed: {}",
        std::io::Error::last_os_error()
    );

    (master, slave)
}

fn spawn_pty_reader(master: OwnedFd) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>) {
    let output = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&output);
    let handle = std::thread::spawn(move || {
        let mut reader = fs::File::from(master);
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => sink.lock().unwrap().extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("reading PTY master failed: {error}"),
            }
        }
    });
    (output, handle)
}

fn wait_until(output: &Mutex<Vec<u8>>, needle: &[u8], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if output
            .lock()
            .unwrap()
            .windows(needle.len())
            .any(|window| window == needle)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn wait_for_exit(child: &mut std::process::Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "execute did not exit in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn tty_streams_first_bytes_before_command_exits() {
    let directory = tempdir().unwrap();
    let release = directory.path().join("release");
    let script = directory.path().join("emit_then_wait.sh");
    fs::write(
        &script,
        format!(
            "printf ready\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 100 ]; do\n  sleep 0.1\n  i=$((i + 1))\ndone\nprintf done\n",
            release.display()
        ),
    )
    .unwrap();
    let program = write_program(
        directory.path(),
        &format!("run \"sh\" with arguments [\"{}\"]\n", script.display()),
    );

    let (master, slave) = open_raw_pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);

    let (output, reader) = spawn_pty_reader(master);
    assert!(
        wait_until(&output, b"ready", Duration::from_secs(10)),
        "expected 'ready' to arrive on the PTY before child exit; saw {:?}",
        String::from_utf8_lossy(&output.lock().unwrap())
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "execute already exited before 'ready' was observed"
    );

    fs::write(&release, b"go").unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    reader.join().unwrap();

    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    assert!(
        status.success(),
        "execute failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert_eq!(*output.lock().unwrap(), b"readydone");
}

#[test]
fn tty_streams_output_larger_than_max_output_bytes() {
    let directory = tempdir().unwrap();
    let payload_path = directory.path().join("payload.bin");
    // Larger than both `--max-output-bytes 64` and the runtime's 32 KiB read chunk.
    let mut expected_raw = Vec::with_capacity(70_000);
    for i in 0..2048usize {
        expected_raw.extend_from_slice(format!("line-{i:04}-0123456789abcdef\n").as_bytes());
    }
    expected_raw.extend_from_slice(b"\x1b[31mred\x1b[0m\n");
    fs::write(&payload_path, &expected_raw).unwrap();

    let program = write_program(
        directory.path(),
        &format!(
            "run \"cat\" with arguments [\"{}\"]\n",
            payload_path.display()
        ),
    );

    let (master, slave) = open_raw_pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program)
        .args(["--max-output-bytes", "64"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);

    let (output, reader) = spawn_pty_reader(master);
    let status = wait_for_exit(&mut child, Duration::from_secs(20));
    reader.join().unwrap();

    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    assert!(
        status.success(),
        "streamed TTY output hit an error: {}",
        String::from_utf8_lossy(&stderr)
    );

    let expected_escaped = encode_pipeline_for_stdout(&expected_raw, true);
    let got = output.lock().unwrap().clone();
    assert_eq!(got.len(), expected_escaped.len(), "byte count mismatch");
    assert_eq!(got, expected_escaped);
    assert!(
        !got.contains(&0x1b),
        "raw ESC byte leaked through streamed TTY output"
    );
}

#[test]
fn tty_escapes_split_control_ansi_bidi_and_utf8_across_chunks() {
    let directory = tempdir().unwrap();
    let script = directory.path().join("split_sequences.sh");
    // Pause between pieces so the runtime reads them as separate chunks.
    fs::write(
        &script,
        concat!(
            // Split ANSI CSI: ESC | [31mred | ESC | [0m
            "printf '\\033'; sleep 0.05\n",
            "printf '[31mred'; sleep 0.05\n",
            "printf '\\033'; sleep 0.05\n",
            "printf '[0m '; sleep 0.05\n",
            // Split OSC title sequence: ESC ] | 0;pwned | BEL
            "printf '\\033]'; sleep 0.05\n",
            "printf '0;pwned'; sleep 0.05\n",
            "printf '\\007 '; sleep 0.05\n",
            // Split C1 CSI U+009B (C2 9B)
            "printf '\\302'; sleep 0.05\n",
            "printf '\\23331m '; sleep 0.05\n",
            // Split bidi override U+202E (E2 80 AE)
            "printf '\\342'; sleep 0.05\n",
            "printf '\\200'; sleep 0.05\n",
            "printf '\\256evil '; sleep 0.05\n",
            // Split bidi isolate U+2066 (E2 81 A6)
            "printf '\\342\\201'; sleep 0.05\n",
            "printf '\\246iso '; sleep 0.05\n",
            // Split 4-byte emoji U+1F600 (F0 9F 98 80)
            "printf '\\360'; sleep 0.05\n",
            "printf '\\237'; sleep 0.05\n",
            "printf '\\230'; sleep 0.05\n",
            "printf '\\200 '; sleep 0.05\n",
            // Invalid byte surrounded by ASCII
            "printf 'a'; sleep 0.05\n",
            "printf '\\377'; sleep 0.05\n",
            "printf 'b\\n'; sleep 0.05\n",
            // Incomplete UTF-8 prefix at EOF
            "printf 'tail\\360\\237'\n",
        ),
    )
    .unwrap();
    let mut raw_input = Vec::new();
    raw_input.extend_from_slice(b"\x1b[31mred\x1b[0m ");
    raw_input.extend_from_slice(b"\x1b]0;pwned\x07 ");
    raw_input.extend_from_slice("\u{9b}31m ".as_bytes());
    raw_input.extend_from_slice("\u{202e}evil ".as_bytes());
    raw_input.extend_from_slice("\u{2066}iso ".as_bytes());
    raw_input.extend_from_slice("\u{1f600} ".as_bytes());
    raw_input.extend_from_slice(b"a\xffb\n");
    raw_input.extend_from_slice(b"tail\xf0\x9f");

    let program = write_program(
        directory.path(),
        &format!("run \"sh\" with arguments [\"{}\"]\n", script.display()),
    );

    let (master, slave) = open_raw_pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);

    let (output, reader) = spawn_pty_reader(master);
    let status = wait_for_exit(&mut child, Duration::from_secs(20));
    reader.join().unwrap();

    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    assert!(
        status.success(),
        "execute failed: {}",
        String::from_utf8_lossy(&stderr)
    );

    let got = output.lock().unwrap().clone();
    let expected = encode_pipeline_for_stdout(&raw_input, true);
    assert_eq!(got, expected);

    let text = String::from_utf8(got).expect("escaped TTY output must be valid UTF-8");
    for forbidden in ['\x1b', '\x07', '\u{9b}', '\u{202e}', '\u{2066}'] {
        assert!(
            !text.contains(forbidden),
            "forbidden raw control/bidi char {forbidden:?} in {text:?}"
        );
    }
    assert!(text.contains(r"\u{1b}[31mred\u{1b}[0m"), "{text:?}");
    assert!(text.contains(r"\u{1b}]0;pwned\u{7}"), "{text:?}");
    assert!(text.contains(r"\u{9b}31m"), "{text:?}");
    assert!(text.contains(r"\u{202e}evil"), "{text:?}");
    assert!(text.contains(r"\u{2066}iso"), "{text:?}");
    assert!(text.contains('\u{1f600}'), "{text:?}");
    assert!(text.ends_with("tail\u{fffd}"), "{text:?}");
}

#[test]
fn terminal_escaper_matches_one_shot_across_all_splits() {
    let samples: &[&[u8]] = &[
        b"\x1b[31;1mbold\x1b[0m\r\n\t\x00\x07",
        b"\x1b]0;title\x1b\\body",
        "c1:\u{80}\u{9b}\u{9d}\u{9c}!".as_bytes(),
        "bidi:\u{061c}\u{200e}\u{200f}\u{202a}\u{202e}\u{2066}\u{2069}".as_bytes(),
        "sep:\u{2028}\u{2029} emoji:\u{1f600}\u{1f468}\u{200d}\u{1f4bb}".as_bytes(),
        b"bad:\xff\xfe\xf0\x9f!ok\xe2\x80",
    ];
    for sample in samples {
        let expected = encode_pipeline_for_stdout(sample, true);
        for split in 0..=sample.len() {
            let mut escaper = TerminalEscaper::default();
            let mut got = Vec::new();
            escaper.push(&sample[..split], &mut got);
            escaper.push(&sample[split..], &mut got);
            escaper.finish(&mut got);
            assert_eq!(got, expected, "mismatch splitting {sample:?} at {split}");
        }
        let mut escaper = TerminalEscaper::default();
        let mut got = Vec::new();
        for byte in *sample {
            escaper.push(std::slice::from_ref(byte), &mut got);
        }
        escaper.finish(&mut got);
        assert_eq!(got, expected, "mismatch byte-by-byte for {sample:?}");
    }
}

#[test]
fn non_tty_pipe_preserves_exact_raw_bytes() {
    let directory = tempdir().unwrap();
    let payload_path = directory.path().join("raw.bin");
    let raw_input =
        b"\x1b[31mred\x1b[0m\x1b]0;pwn\x07\xc2\x9b31m\xe2\x80\xae\xff\xf0\x9f\n".to_vec();
    fs::write(&payload_path, &raw_input).unwrap();
    let program = write_program(
        directory.path(),
        &format!(
            "run \"cat\" with arguments [\"{}\"]\n",
            payload_path.display()
        ),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "execute failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, encode_pipeline_for_stdout(&raw_input, false));
    assert_eq!(output.stdout, raw_input);
}

#[test]
fn interactively_keeps_direct_terminal_for_test_t_1() {
    let directory = tempdir().unwrap();
    let program = write_program(
        directory.path(),
        "run \"sh\" with arguments [\"-c\", \"test -t 1 && echo TTY_OK || echo TTY_NO\"] interactively\n",
    );

    let (master, slave) = open_raw_pty();
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .arg("run")
        .arg(&program)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped());

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `pre_exec` runs after fork and invokes only async-signal-safe calls
        // (`setsid` and `ioctl(0, TIOCSCTTY)`) to make stdin (the PTY slave) the controlling terminal.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let mut child = command.spawn().unwrap();
    drop(command);
    drop(slave);

    let (output, reader) = spawn_pty_reader(master);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    reader.join().unwrap();

    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    assert!(
        status.success(),
        "execute failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    let text = String::from_utf8_lossy(&output.lock().unwrap()).into_owned();
    assert!(text.contains("TTY_OK"), "expected TTY_OK, got {text:?}");
    assert!(!text.contains("TTY_NO"), "unexpected TTY_NO in {text:?}");
}

#[test]
fn tty_stream_cancellation_terminates_while_streaming() {
    let directory = tempdir().unwrap();
    let script = directory.path().join("stream_forever.sh");
    fs::write(&script, "printf started\nwhile :; do sleep 1; done\n").unwrap();
    let program = write_program(
        directory.path(),
        &format!("run \"sh\" with arguments [\"{}\"]\n", script.display()),
    );

    let (master, slave) = open_raw_pty();
    let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program)
        .stdin(Stdio::null())
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(slave);

    let (output, reader) = spawn_pty_reader(master);
    assert!(
        wait_until(&output, b"started", Duration::from_secs(10)),
        "expected 'started' before cancellation"
    );

    // SAFETY: `child.id()` is the live PID of the child we spawned and have not reaped yet.
    let kill_status = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(
        kill_status,
        0,
        "SIGTERM failed: {}",
        std::io::Error::last_os_error()
    );

    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    reader.join().unwrap();
    assert!(!status.success(), "expected non-zero exit after SIGTERM");
    assert_eq!(*output.lock().unwrap(), b"started");
}
