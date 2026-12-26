//! End-to-end tests for issue #447:
//! - The daemon's preloaded plain-run registry reloads automatically when default
//!   manifests are added, modified, or removed instead of serving a stale startup snapshot.
//! - Forwarded runs with `--manifest-dir` immediately observe added, modified (even
//!   same-size with restored mtime), and removed manifests.
//! - Binary identity (version, SHA-256, and executable metadata) is enforced so a stale
//!   daemon declines forwarding after an upgrade and the client falls back locally with
//!   a restart diagnostic.
#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PRINT_OUT: &str = r#"run printf with message "out""#;

struct DaemonGuard {
    runtime_dir: PathBuf,
    binary: PathBuf,
    child: Option<Child>,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = Command::new(&self.binary)
                .env("XDG_RUNTIME_DIR", &self.runtime_dir)
                .env_remove("EXECUTE_DAEMON")
                .args(["daemon", "stop"])
                .output();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn source_manifests() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests")
}

fn default_socket_under(runtime_dir: &Path) -> PathBuf {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    runtime_dir
        .join(format!("execute-{uid}"))
        .join("daemon.sock")
}

fn sha256_file(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    fs::set_permissions(dst, fs::Permissions::from_mode(0o700)).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        let target = dst.join(entry.file_name());
        if kind.is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Stage an isolated install layout `<root>/bin/execute` and `<root>/manifests/`
/// so `execute`'s default manifest discovery resolves to the test-owned directory.
fn stage_install_root(root: &Path) -> (PathBuf, PathBuf) {
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let bin_dir = root.join("bin");
    fs::create_dir(&bin_dir).unwrap();
    fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let binary = bin_dir.join("execute");
    fs::copy(env!("CARGO_BIN_EXE_execute"), &binary).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let manifests_dir = root.join("manifests");
    copy_dir_recursive(&source_manifests(), &manifests_dir);
    (binary, manifests_dir)
}

fn daemon_status(binary: &Path, runtime_dir: &Path) -> Value {
    let output = Command::new(binary)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env_remove("EXECUTE_DAEMON")
        .env_remove("EXECUTE_DAEMON_ACCEPT_CONTEXT")
        .args(["daemon", "status"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "daemon status failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn serve_accepting(binary: &Path, runtime_dir: &Path) -> DaemonGuard {
    let child = Command::new(binary)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("EXECUTE_DAEMON_ACCEPT_CONTEXT", "1")
        .env_remove("EXECUTE_DAEMON")
        .env_remove("EXECUTE_DAEMON_MAX_RUNS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .args(["daemon", "serve"])
        .spawn()
        .expect("spawn daemon serve");
    let guard = DaemonGuard {
        runtime_dir: runtime_dir.to_owned(),
        binary: binary.to_owned(),
        child: Some(child),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = daemon_status(binary, runtime_dir);
        if reply["running"] == true {
            return guard;
        }
        assert!(Instant::now() < deadline, "daemon did not start within 10s");
        thread::sleep(Duration::from_millis(20));
    }
}

fn run_forwarded(
    binary: &Path,
    runtime_dir: &Path,
    work_dir: &Path,
    program: &Path,
    extra: &[&str],
) -> Output {
    Command::new(binary)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("EXECUTE_DAEMON_ACCEPT_CONTEXT", "1")
        .env_remove("EXECUTE_DAEMON")
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .arg("run")
        .arg(program)
        .args(extra)
        .arg("--daemon")
        .output()
        .unwrap()
}

fn raw_run_request(socket: &Path, identity: Value) -> Value {
    let mut request = json!({
        "protocol": "execute.daemon/1",
        "op": "run",
        "accept_daemon_context": true,
        "argv": ["run", "workflow.program"],
        "cwd": "/tmp",
        "env": [],
        "umask": 0o022,
        "limits": {
            "nofile": [1, 2], "nproc": [1, 2], "as": [1, 2],
            "cpu": [1, 2], "fsize": [1, 2], "core": [1, 2],
        },
    });
    request
        .as_object_mut()
        .unwrap()
        .extend(identity.as_object().unwrap().clone());
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(format!("{request}\n").as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn plain_forwarded_run_reloads_when_default_manifests_change() {
    let install_root = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (binary, manifests_dir) = stage_install_root(install_root.path());
    let _daemon = serve_accepting(&binary, runtime.path());

    let program = work.path().join("workflow.program");
    fs::write(&program, PRINT_OUT).unwrap();

    // Baseline plain forwarded run (no --manifest-dir selector).
    let initial = run_forwarded(&binary, runtime.path(), work.path(), &program, &[]);
    assert!(
        initial.status.success(),
        "{}",
        String::from_utf8_lossy(&initial.stderr)
    );
    assert_eq!(initial.stdout, b"out\n");

    // Same-size modification with restored mtime must not keep serving the stale snapshot.
    let printf_path = manifests_dir.join("printf.json");
    let original_bytes = fs::read(&printf_path).unwrap();
    let original_mtime = fs::metadata(&printf_path).unwrap().modified().unwrap();
    let original_text = String::from_utf8(original_bytes.clone()).unwrap();
    let edited_text = original_text.replace(r#"%s\\n"#, r#"%s\\t"#);
    assert_ne!(edited_text, original_text);
    assert_eq!(edited_text.len(), original_text.len());
    fs::write(&printf_path, edited_text).unwrap();
    fs::File::open(&printf_path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(original_mtime))
        .unwrap();
    assert_eq!(
        fs::metadata(&printf_path).unwrap().modified().unwrap(),
        original_mtime
    );

    let after_edit = run_forwarded(&binary, runtime.path(), work.path(), &program, &[]);
    assert!(
        !after_edit.status.success(),
        "stale daemon must not succeed after default manifest edit; stdout={:?}",
        String::from_utf8_lossy(&after_edit.stdout)
    );
    let edit_stderr = String::from_utf8_lossy(&after_edit.stderr);
    assert!(
        edit_stderr.contains("differs from the bundled copy"),
        "{edit_stderr}"
    );

    // Restoring the manifest allows the next plain forwarded run to recover.
    fs::write(&printf_path, &original_bytes).unwrap();
    let recovered = run_forwarded(&binary, runtime.path(), work.path(), &program, &[]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert_eq!(recovered.stdout, b"out\n");

    // Adding a manifest file must immediately invalidate the preloaded registry.
    let extra_path = manifests_dir.join("extra_447.json");
    fs::write(&extra_path, &original_bytes).unwrap();
    let after_add = run_forwarded(&binary, runtime.path(), work.path(), &program, &[]);
    assert!(
        !after_add.status.success(),
        "stale daemon must not succeed after default manifest addition"
    );
    let add_stderr = String::from_utf8_lossy(&after_add.stderr);
    assert!(
        add_stderr.contains("differs from the bundled file set"),
        "{add_stderr}"
    );
    fs::remove_file(&extra_path).unwrap();

    // Removing a bundled manifest must immediately invalidate the preloaded registry.
    let cat_path = manifests_dir.join("cat.json");
    let cat_bytes = fs::read(&cat_path).unwrap();
    fs::remove_file(&cat_path).unwrap();
    let after_remove = run_forwarded(&binary, runtime.path(), work.path(), &program, &[]);
    assert!(
        !after_remove.status.success(),
        "stale daemon must not succeed after default manifest removal"
    );
    let remove_stderr = String::from_utf8_lossy(&after_remove.stderr);
    assert!(
        remove_stderr.contains("differs from the bundled file set"),
        "{remove_stderr}"
    );
    fs::write(&cat_path, cat_bytes).unwrap();
    let final_ok = run_forwarded(&binary, runtime.path(), work.path(), &program, &[]);
    assert!(
        final_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&final_ok.stderr)
    );
    assert_eq!(final_ok.stdout, b"out\n");
}

#[test]
fn forwarded_run_observes_added_modified_and_removed_manifest_in_manifest_dir() {
    let runtime = tempfile::tempdir().unwrap();
    let manifests_dir = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_execute"));
    let _daemon = serve_accepting(&binary, runtime.path());

    let printf_path = manifests_dir.path().join("printf.json");
    fs::copy(source_manifests().join("printf.json"), &printf_path).unwrap();
    let print_program = work.path().join("print.program");
    fs::write(&print_program, PRINT_OUT).unwrap();
    let dir_arg = manifests_dir.path().to_str().unwrap();

    let first = run_forwarded(
        &binary,
        runtime.path(),
        work.path(),
        &print_program,
        &["--manifest-dir", dir_arg],
    );
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(first.stdout, b"out\n");

    // Modify printf.json with the same byte length and restored mtime.
    let mtime = fs::metadata(&printf_path).unwrap().modified().unwrap();
    let text = fs::read_to_string(&printf_path).unwrap();
    let changed = text.replace(r#"%s\\n"#, r#"%s\\t"#);
    assert_eq!(changed.len(), text.len());
    fs::write(&printf_path, changed).unwrap();
    fs::File::open(&printf_path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();

    let modified = run_forwarded(
        &binary,
        runtime.path(),
        work.path(),
        &print_program,
        &["--manifest-dir", dir_arg],
    );
    assert!(
        modified.status.success(),
        "{}",
        String::from_utf8_lossy(&modified.stderr)
    );
    assert_eq!(modified.stdout, b"out\t");

    // Add a new manifest while the daemon is already running.
    let greet_path = manifests_dir.path().join("greet.json");
    let greet_manifest = json!({
        "name": "greet",
        "description": "Prints a greeting.",
        "phrases": ["say greeting"],
        "binary": "printf",
        "parameters": {},
        "arguments": [
            {"literal": "%s\\n"},
            {"literal": "hello-447"}
        ],
        "contract": {
            "version": 1,
            "backend": "command",
            "lifecycle": {"kind": "oneshot"},
            "output": {"type": "text", "encoding": "raw"},
            "capabilities": ["process.exec"],
            "effects": []
        }
    });
    fs::write(&greet_path, greet_manifest.to_string()).unwrap();

    let greet_program = work.path().join("greet.program");
    fs::write(&greet_program, "run greet\n").unwrap();
    let added = run_forwarded(
        &binary,
        runtime.path(),
        work.path(),
        &greet_program,
        &["--manifest-dir", dir_arg],
    );
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert_eq!(added.stdout, b"hello-447\n");

    // Remove greet.json while the daemon is still running.
    fs::remove_file(&greet_path).unwrap();
    let removed = run_forwarded(
        &binary,
        runtime.path(),
        work.path(),
        &greet_program,
        &["--manifest-dir", dir_arg],
    );
    assert!(
        !removed.status.success(),
        "removed manifest must not remain executable from cache"
    );
    assert!(
        String::from_utf8_lossy(&removed.stderr).contains("unknown applet"),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn binary_swap_on_linux_declines_stale_daemon_and_falls_back_locally() {
    let install_root = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let (binary, manifests_dir) = stage_install_root(install_root.path());
    let v1_hash = sha256_file(&binary);
    let _daemon = serve_accepting(&binary, runtime.path());

    let before = daemon_status(&binary, runtime.path());
    assert_eq!(before["running"], true);
    assert_eq!(before["execute_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(before["binary_sha256"], v1_hash);
    assert_eq!(before["binary_replaced"], false);
    assert!(before["binary_metadata"]["size"].as_u64().unwrap() > 0);
    assert!(before["started_unix_ms"].as_u64().unwrap() > 0);

    // Simulate an in-place binary upgrade: copy v1, append trailing bytes ignored by
    // the Linux ELF loader so SHA-256, size, and inode all differ, then atomically rename.
    let replacement = binary.with_extension("new");
    let mut bytes = fs::read(&binary).unwrap();
    bytes.extend_from_slice(b"\n# execute-issue-447-upgraded-binary\n");
    fs::write(&replacement, &bytes).unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
    let v2_hash = sha256_file(&replacement);
    assert_ne!(v1_hash, v2_hash);
    fs::rename(&replacement, &binary).unwrap();

    // The running daemon must still report its original startup hash and flag replacement.
    let after = daemon_status(&binary, runtime.path());
    assert_eq!(after["running"], true);
    assert_eq!(after["binary_sha256"], v1_hash);
    assert_eq!(after["binary_replaced"], true);

    // A forwarded run from the upgraded binary must be declined and executed locally.
    let program = work.path().join("workflow.program");
    fs::write(&program, PRINT_OUT).unwrap();
    let output = run_forwarded(
        &binary,
        runtime.path(),
        work.path(),
        &program,
        &["--manifest-dir", manifests_dir.to_str().unwrap()],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"out\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("different execute build"),
        "expected build mismatch note, got: {stderr}"
    );
    assert!(
        stderr.contains("restart the daemon"),
        "expected restart note, got: {stderr}"
    );
    assert!(
        stderr.contains("running it here"),
        "expected local fallback note, got: {stderr}"
    );
}

#[test]
fn binary_identity_and_metadata_mismatch_declined_before_execution() {
    let runtime = tempfile::tempdir().unwrap();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_execute"));
    let _daemon = serve_accepting(&binary, runtime.path());
    let socket = default_socket_under(runtime.path());
    let status = daemon_status(&binary, runtime.path());
    let own_hash = sha256_file(&binary);
    let own_meta = status["binary_metadata"].clone();
    assert_eq!(status["binary_sha256"], own_hash);
    assert!(own_meta.is_object(), "{status}");

    let mut wrong_size = own_meta.clone();
    wrong_size["size"] = json!(wrong_size["size"].as_u64().unwrap() + 1);
    let mut wrong_ino = own_meta.clone();
    wrong_ino["ino"] = json!(wrong_ino["ino"].as_u64().unwrap() + 1);
    let mut wrong_mtime = own_meta.clone();
    wrong_mtime["modified_unix_ms"] =
        json!(wrong_mtime["modified_unix_ms"].as_u64().unwrap_or(0) + 1);

    for identity in [
        json!({"execute_version": "0.0.0-stale", "binary_sha256": own_hash}),
        json!({"execute_version": env!("CARGO_PKG_VERSION"), "binary_sha256": "00"}),
        json!({
            "execute_version": env!("CARGO_PKG_VERSION"),
            "binary_sha256": own_hash,
            "binary_metadata": wrong_size,
        }),
        json!({
            "execute_version": env!("CARGO_PKG_VERSION"),
            "binary_sha256": own_hash,
            "binary_metadata": wrong_ino,
        }),
        json!({
            "execute_version": env!("CARGO_PKG_VERSION"),
            "binary_sha256": own_hash,
            "binary_metadata": wrong_mtime,
        }),
        json!({
            "execute_version": env!("CARGO_PKG_VERSION"),
            "binary_sha256": own_hash,
            "binary_metadata": {"size": "invalid"},
        }),
    ] {
        let reply = raw_run_request(&socket, identity);
        assert_eq!(reply["event"], "fallback", "{reply}");
        assert!(
            reply["reason"]
                .as_str()
                .unwrap()
                .contains("restart the daemon"),
            "{reply}"
        );
    }

    // Matching version, SHA-256, and executable metadata passes the identity gate.
    let accepted = raw_run_request(
        &socket,
        json!({
            "execute_version": env!("CARGO_PKG_VERSION"),
            "binary_sha256": own_hash,
            "binary_metadata": own_meta,
        }),
    );
    assert_eq!(accepted["ok"], false, "{accepted}");
    assert!(
        accepted["error"].as_str().unwrap().contains("descriptors"),
        "{accepted}"
    );
}
