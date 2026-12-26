//! Integration tests for issue #355: `terminal.info` facts, colour capability
//! detection, manifest schema validation, PTY geometry reporting, and
//! non-interactive prompt policies.

use flow::ast::{InputDeclaration, InputSource, InputType, Value as AstValue};
use flow::manifest::Registry;
use flow::prompt::{fill_missing, fill_missing_with_policy, NonInteractivePolicy};
use flow::terminal_text::{detect_color_level, ColorLevel};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use tempfile::tempdir;

fn write_terminal_info_program(directory: &Path) -> std::path::PathBuf {
    let script = directory.join("terminal_info.program");
    fs::write(&script, "run terminal.info\n").unwrap();
    script
}

fn manifest_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

fn run_piped_with_env(vars: &[(&str, &str)], remove: &[&str]) -> Value {
    let dir = tempdir().unwrap();
    let script = write_terminal_info_program(dir.path());
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .current_dir(dir.path())
        .arg(&script)
        .arg("--manifest-dir")
        .arg(manifest_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for key in remove {
        command.env_remove(key);
    }
    for (key, value) in vars {
        command.env(key, value);
    }
    let output = command.output().expect("run execute with piped stdio");
    assert!(
        output.status.success(),
        "execute failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("terminal.info stdout must be valid JSON")
}

fn prompt_decl(name: &str, default: Option<AstValue>) -> InputDeclaration {
    InputDeclaration {
        name: name.to_owned(),
        kind: InputType::Text,
        default,
        source: Some(InputSource::Prompt {
            question: format!("{name}?"),
            secret: false,
        }),
        public: false,
        line: 1,
        description: None,
        choices: None,
        schema_path: None,
    }
}

#[test]
fn terminal_info_manifest_validates_with_registry() {
    let source = include_str!("../manifests/core.terminal_info.json");
    let registry = Registry::from_sources(&[source]).expect("manifest must validate");
    let manifest = registry
        .resolve("terminal.info")
        .expect("terminal.info must resolve");
    let _ = manifest.contract();
    let doc: Value = serde_json::from_str(source).expect("valid manifest JSON");
    let contract = &doc["contract"];
    let output_fields = contract["output"]["fields"]
        .as_object()
        .expect("output.fields must be an object");
    let port_fields = contract["ports"]["outputs"]["value"]["schema"]["fields"]
        .as_object()
        .expect("ports.outputs.value.schema.fields must be an object");
    assert_eq!(output_fields, port_fields);
    assert_eq!(
        contract["output"]["fields"]["color_level"]["enum"],
        json!(["none", "ansi16", "ansi256", "truecolor"])
    );
    for field in [
        "stdin_tty",
        "stdout_tty",
        "stderr_tty",
        "columns",
        "rows",
        "no_color",
        "term",
        "color_level",
        "force_color",
        "colorterm",
        "interactive",
    ] {
        assert!(output_fields.contains_key(field), "missing field {field}");
    }
    assert_eq!(doc["parameters"].as_object().unwrap().len(), 0);
    assert_eq!(contract["ports"]["inputs"].as_object().unwrap().len(), 0);
}

#[test]
fn piped_mode_reports_non_tty_and_color_env_matrix() {
    let env_keys = ["NO_COLOR", "FORCE_COLOR", "COLORTERM", "TERM"];

    // Plain pipe with colour env cleared.
    let plain = run_piped_with_env(&[], &env_keys);
    assert_eq!(plain["stdin_tty"], json!(false));
    assert_eq!(plain["stdout_tty"], json!(false));
    assert_eq!(plain["interactive"], json!(false));
    assert_eq!(plain["no_color"], json!(false));
    assert_eq!(plain["color_level"], json!("none"));
    assert_eq!(plain["force_color"], Value::Null);
    assert_eq!(plain["colorterm"], Value::Null);
    assert_eq!(plain["term"], Value::Null);

    // Pipe with truecolor env vars still reports color_level: none without FORCE_COLOR.
    let truecolor_pipe = run_piped_with_env(
        &[("COLORTERM", "truecolor"), ("TERM", "xterm-256color")],
        &env_keys,
    );
    assert_eq!(truecolor_pipe["color_level"], json!("none"));
    assert_eq!(truecolor_pipe["colorterm"], json!("truecolor"));
    assert_eq!(truecolor_pipe["term"], json!("xterm-256color"));

    // FORCE_COLOR matrix on a pipe.
    for (force, expected) in [
        ("0", "none"),
        ("1", "ansi16"),
        ("2", "ansi256"),
        ("3", "truecolor"),
    ] {
        let record = run_piped_with_env(&[("FORCE_COLOR", force)], &env_keys);
        assert_eq!(
            record["color_level"],
            json!(expected),
            "FORCE_COLOR={force}"
        );
        assert_eq!(record["force_color"], json!(force));
    }

    // Non-empty NO_COLOR overrides FORCE_COLOR=3.
    let no_color = run_piped_with_env(&[("NO_COLOR", "1"), ("FORCE_COLOR", "3")], &env_keys);
    assert_eq!(no_color["no_color"], json!(true));
    assert_eq!(no_color["color_level"], json!("none"));

    // TERM=dumb reports dumb and none.
    let dumb = run_piped_with_env(&[("TERM", "dumb")], &env_keys);
    assert_eq!(dumb["term"], json!("dumb"));
    assert_eq!(dumb["color_level"], json!("none"));
}

#[test]
fn detect_color_level_matrix_covers_precedence() {
    assert_eq!(
        detect_color_level(
            true,
            Some("1"),
            Some("3"),
            Some("truecolor"),
            Some("xterm-256color")
        ),
        ColorLevel::None
    );
    assert_eq!(
        detect_color_level(
            false,
            None,
            Some("0"),
            Some("truecolor"),
            Some("xterm-256color")
        ),
        ColorLevel::None
    );
    assert_eq!(
        detect_color_level(false, None, Some("1"), None, Some("dumb")),
        ColorLevel::Ansi16
    );
    assert_eq!(
        detect_color_level(false, None, Some("2"), None, Some("dumb")),
        ColorLevel::Ansi256
    );
    assert_eq!(
        detect_color_level(false, None, Some("3"), None, Some("dumb")),
        ColorLevel::Truecolor
    );
    assert_eq!(
        detect_color_level(true, None, None, Some("truecolor"), Some("xterm")),
        ColorLevel::Truecolor
    );
    assert_eq!(
        detect_color_level(true, None, None, None, Some("xterm-256color")),
        ColorLevel::Ansi256
    );
    assert_eq!(
        detect_color_level(true, None, None, None, Some("dumb")),
        ColorLevel::None
    );
    assert_eq!(
        detect_color_level(false, None, None, None, Some("xterm-256color")),
        ColorLevel::None
    );
}

#[test]
fn non_interactive_prompt_policies_cover_fail_default_and_skip() {
    let required = [prompt_decl("token", None)];
    let with_default = [prompt_decl(
        "color",
        Some(AstValue::String("auto".to_owned())),
    )];

    // Fail rejects missing non-interactive prompts even if a default is declared.
    let mut values = BTreeMap::new();
    assert!(fill_missing_with_policy(
        &with_default,
        &mut values,
        &mut |_, _| Ok(None),
        NonInteractivePolicy::Fail,
    )
    .is_err());

    // Default uses the declared default, and fails when none is declared.
    let mut values = BTreeMap::new();
    fill_missing_with_policy(
        &with_default,
        &mut values,
        &mut |_, _| Ok(None),
        NonInteractivePolicy::Default,
    )
    .unwrap();
    assert_eq!(values["color"], AstValue::String("auto".to_owned()));

    let mut values = BTreeMap::new();
    assert!(fill_missing_with_policy(
        &required,
        &mut values,
        &mut |_, _| Ok(None),
        NonInteractivePolicy::Default,
    )
    .is_err());

    // Skip leaves prompts unbound cleanly.
    let mut values = BTreeMap::new();
    fill_missing_with_policy(
        &required,
        &mut values,
        &mut |_, _| Ok(None),
        NonInteractivePolicy::Skip,
    )
    .unwrap();
    assert!(values.is_empty());

    // Existing fill_missing remains backwards-compatible.
    let mut values = BTreeMap::new();
    fill_missing(&required, &mut values, &mut |_, _| Ok(None)).unwrap();
    assert!(values.is_empty());
}

#[cfg(unix)]
fn open_raw_pty(columns: u16, rows: u16) -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut master = -1;
    let mut slave = -1;
    let status = {
        // SAFETY: `openpty` writes two fresh descriptors into the live locals above.
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        }
    };
    assert_eq!(
        status,
        0,
        "openpty failed: {}",
        std::io::Error::last_os_error()
    );
    let (master, slave) = {
        // SAFETY: `openpty` succeeded and returned two descriptors owned exclusively here.
        unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
    };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        let status = {
            // SAFETY: `fd` is an open PTY descriptor; setting FD_CLOEXEC prevents leaking it to children.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }
        };
        assert_eq!(
            status,
            0,
            "fcntl(FD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    set_pty_size(&slave, columns, rows);

    let mut termios: libc::termios = {
        // SAFETY: `termios` is plain old data; zeroing provides a valid buffer for `tcgetattr`.
        unsafe { std::mem::zeroed() }
    };
    let status = {
        // SAFETY: `slave` is an open PTY slave descriptor and `termios` is a live mutable local.
        unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut termios) }
    };
    assert_eq!(
        status,
        0,
        "tcgetattr failed: {}",
        std::io::Error::last_os_error()
    );
    {
        // SAFETY: `termios` was just initialized by `tcgetattr`.
        unsafe { libc::cfmakeraw(&mut termios) };
    }
    let status = {
        // SAFETY: `slave` is an open PTY slave descriptor and `termios` holds valid raw settings.
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &termios) }
    };
    assert_eq!(
        status,
        0,
        "tcsetattr failed: {}",
        std::io::Error::last_os_error()
    );
    (master, slave)
}

#[cfg(unix)]
fn set_pty_size(slave: &std::os::fd::OwnedFd, columns: u16, rows: u16) {
    use std::os::fd::AsRawFd;

    let size = libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let status = {
        // SAFETY: `slave` is an open PTY descriptor and `size` is a live `winsize` struct.
        unsafe {
            libc::ioctl(
                slave.as_raw_fd(),
                libc::TIOCSWINSZ,
                &size as *const libc::winsize,
            )
        }
    };
    assert_eq!(
        status,
        0,
        "ioctl(TIOCSWINSZ) failed: {}",
        std::io::Error::last_os_error()
    );
}

#[cfg(unix)]
fn run_on_pty(
    master: std::os::fd::OwnedFd,
    slave: std::os::fd::OwnedFd,
    attach_stdin: bool,
    vars: &[(&str, &str)],
    remove: &[&str],
) -> Value {
    use std::io::Read;
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let script = write_terminal_info_program(dir.path());
    let slave_stdout = slave.try_clone().expect("clone pty slave for stdout");
    let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
    command
        .current_dir(dir.path())
        .arg(&script)
        .arg("--manifest-dir")
        .arg(manifest_dir())
        .stdout(Stdio::from(slave_stdout))
        .stderr(Stdio::piped());
    if attach_stdin {
        let slave_stdin = slave.try_clone().expect("clone pty slave for stdin");
        command.stdin(Stdio::from(slave_stdin));
    } else {
        command.stdin(Stdio::null());
    }
    for key in remove {
        command.env_remove(key);
    }
    for (key, value) in vars {
        command.env(key, value);
    }

    let mut child = command.spawn().expect("spawn execute on pty");
    // Drop the command (which owns the child-side stdio handles) and our copy of
    // the slave fd immediately so the master observes EOF/EIO as soon as the child exits.
    drop(command);
    drop(slave);

    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut file = fs::File::from(master);
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                // Linux reports EIO on the master once the last slave descriptor closes.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("reading pty master failed: {error}"),
            }
        }
        let _ = sender.send(bytes);
    });

    let bytes = receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("timed out waiting for pty output");
    reader.join().expect("pty reader thread panicked");
    let status = child.wait().expect("wait for execute on pty");
    assert!(status.success(), "execute on pty failed: {status}");
    serde_json::from_slice(&bytes).expect("pty terminal.info output must be valid JSON")
}

#[cfg(unix)]
#[test]
fn pty_reports_tty_custom_size_resize_and_color_level() {
    let env_keys = ["NO_COLOR", "FORCE_COLOR", "COLORTERM", "TERM"];
    let (master, slave) = open_raw_pty(132, 43);
    let first = run_on_pty(
        master,
        slave,
        false,
        &[("TERM", "xterm-256color")],
        &env_keys,
    );
    assert_eq!(first["stdout_tty"], json!(true));
    assert_eq!(first["stdin_tty"], json!(false));
    assert_eq!(first["interactive"], json!(false));
    assert_eq!(first["columns"], json!(132));
    assert_eq!(first["rows"], json!(43));
    assert_eq!(first["color_level"], json!("ansi256"));
    assert_eq!(first["term"], json!("xterm-256color"));

    // Verify interactive truecolor and resize via TIOCSWINSZ.
    let (master2, slave2) = open_raw_pty(132, 43);
    set_pty_size(&slave2, 90, 28);
    let second = run_on_pty(
        master2,
        slave2,
        true,
        &[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")],
        &env_keys,
    );
    assert_eq!(second["stdin_tty"], json!(true));
    assert_eq!(second["stdout_tty"], json!(true));
    assert_eq!(second["interactive"], json!(true));
    assert_eq!(second["columns"], json!(90));
    assert_eq!(second["rows"], json!(28));
    assert_eq!(second["color_level"], json!("truecolor"));
}
