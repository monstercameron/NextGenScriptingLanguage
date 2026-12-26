//! Integration tests for GitHub issue #412: typed Omarchy shell IPC applets
//! (`omarchy.shell.summon`, `omarchy.shell.call`, `omarchy.shell.pick_image`)
//! backed by `crate::socket_request::unix_request`.

use flow::manifest::Registry;
use serde_json::Value;

#[test]
fn omarchy_shell_manifests_validate_and_match_port_contracts() {
    let summon_src = include_str!("../manifests/core.omarchy_shell_summon.json");
    let call_src = include_str!("../manifests/core.omarchy_shell_call.json");
    let pick_src = include_str!("../manifests/core.omarchy_shell_pick_image.json");
    let registry =
        Registry::from_sources(&[summon_src, call_src, pick_src]).expect("manifests must validate");
    assert_eq!(registry.manifests().unwrap().len(), 3);

    for (label, name, src) in [
        (
            "core.omarchy_shell_summon.json",
            "omarchy.shell.summon",
            summon_src,
        ),
        (
            "core.omarchy_shell_call.json",
            "omarchy.shell.call",
            call_src,
        ),
        (
            "core.omarchy_shell_pick_image.json",
            "omarchy.shell.pick_image",
            pick_src,
        ),
    ] {
        let manifest = registry
            .resolve(name)
            .unwrap_or_else(|e| panic!("{label} must resolve {name}: {e}"));
        assert_eq!(manifest.name, name);
        assert!(!manifest.cacheable);
        assert_eq!(manifest.examples.len(), 1, "{label} example count");

        let parsed = flow::parser::parse(&manifest.examples[0].program)
            .unwrap_or_else(|err| panic!("{label} example failed to parse: {err:#}"));
        assert!(parsed.definitions.is_empty() && parsed.inputs.is_empty());

        let doc: Value = serde_json::from_str(src).unwrap();
        assert_eq!(doc["binary"], "@execute-applet", "{label}");
        assert_eq!(doc["contract"]["backend"], "in_process", "{label}");
        assert_eq!(
            doc["contract"]["effects"],
            serde_json::json!(["network.loopback"]),
            "{label}"
        );
        assert_eq!(
            doc["contract"]["capabilities"],
            serde_json::json!(["network.loopback"]),
            "{label}"
        );
        assert!(
            doc["phrases"].as_array().is_some_and(|p| !p.is_empty()),
            "{label} missing phrases"
        );

        let params = doc["parameters"].as_object().unwrap();
        let inputs = doc["contract"]["ports"]["inputs"].as_object().unwrap();
        assert_eq!(params.len(), inputs.len(), "{label} param/input count");
        for (param_name, param) in params {
            let ptype = param["type"].as_str().unwrap();
            assert_ne!(
                ptype, "text",
                "{label}.{param_name} must use string, not text"
            );
            assert!(
                param["description"]
                    .as_str()
                    .is_some_and(|d| !d.trim().is_empty()),
                "{label}.{param_name} missing description"
            );
            let port = inputs
                .get(param_name)
                .unwrap_or_else(|| panic!("{label} missing input port {param_name}"));
            let stype = port["schema"]["type"].as_str().unwrap();
            if ptype == "list" {
                assert_eq!(
                    stype, "list",
                    "{label}.{param_name} port must not be generic json"
                );
            }
        }

        let mut output_schema = doc["contract"]["output"].clone();
        if let Some(obj) = output_schema.as_object_mut() {
            obj.remove("encoding");
        }
        assert_eq!(
            output_schema, doc["contract"]["ports"]["outputs"]["value"]["schema"],
            "{label} output schema mismatch"
        );
    }
}

#[cfg(unix)]
fn args_map(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().expect("args must be an object").clone()
}

#[cfg(unix)]
fn private_tempdir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("chmod 0700");
    dir
}

#[cfg(unix)]
fn read_rs_frame(stream: &mut std::os::unix::net::UnixStream) -> Vec<u8> {
    use std::io::Read;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.contains(&0x1e) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    buf
}

#[cfg(unix)]
fn spawn_fake_shell<F>(
    sock_path: &std::path::Path,
    handler: F,
) -> std::thread::JoinHandle<Vec<String>>
where
    F: FnOnce(&[String], &mut std::os::unix::net::UnixStream) + Send + 'static,
{
    use std::os::unix::net::UnixListener;
    use std::time::Duration;
    let listener = UnixListener::bind(sock_path).expect("bind fake omarchy-shell socket");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let raw = read_rs_frame(&mut stream);
        let trimmed = raw.strip_suffix(&[0x1e]).unwrap_or(&raw);
        let text = String::from_utf8_lossy(trimmed);
        let fields: Vec<String> = text.split('\x1f').map(str::to_owned).collect();
        handler(&fields, &mut stream);
        fields
    })
}

#[cfg(unix)]
#[test]
fn summon_sends_framed_json_payload_and_parses_ok_reply() {
    use flow::applets::execute_in_cwd;
    use serde_json::json;
    use std::io::Write;

    let dir = private_tempdir();
    let sock_path = dir.path().join("omarchy-shell.sock");
    let server = spawn_fake_shell(&sock_path, |fields, stream| {
        assert_eq!(fields[0], "shell");
        assert_eq!(fields[1], "summon");
        assert_eq!(fields[2], "omarchy.menu");
        let payload: Value = serde_json::from_str(&fields[3]).expect("valid JSON payload");
        assert_eq!(payload["menu"], "root");
        stream
            .write_all(b"OK\x1fsummoned\n\x1e")
            .expect("write OK reply");
    });

    let out = execute_in_cwd(
        "omarchy.shell.summon",
        &args_map(json!({
            "plugin": "omarchy.menu",
            "payload": { "menu": "root" },
            "socket_path": sock_path.to_str().unwrap(),
            "timeout_ms": 2000,
        })),
        b"",
        dir.path(),
    )
    .expect("summon succeeds");

    assert_eq!(out["ok"], true);
    assert_eq!(out["outcome"], "ok");
    assert_eq!(out["reply"], "summoned");
    assert_eq!(out["may_retry_safely"], false);
    assert_eq!(out["truncated"], false);
    assert_eq!(out["dry_run"], false);
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn call_handles_ok_skip_timeout_and_not_connected() {
    use flow::applets::execute_in_cwd;
    use serde_json::json;
    use std::io::Write;
    use std::time::Duration;

    let dir = private_tempdir();

    // OK reply
    let ok_sock = dir.path().join("ok.sock");
    let ok_server = spawn_fake_shell(&ok_sock, |fields, stream| {
        assert_eq!(fields, &["notifications", "dismiss", "42"]);
        stream
            .write_all(b"OK\x1fdismissed\n\n\x1e")
            .expect("write OK");
    });
    let ok_out = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "notifications",
            "function": "dismiss",
            "args": ["42"],
            "socket_path": ok_sock.to_str().unwrap(),
            "timeout_ms": 2000,
        })),
        b"",
        dir.path(),
    )
    .expect("OK call succeeds");
    assert_eq!(ok_out["ok"], true);
    assert_eq!(ok_out["outcome"], "ok");
    assert_eq!(ok_out["reply"], "dismissed");
    assert_eq!(ok_out["may_retry_safely"], false);
    ok_server.join().expect("ok server");

    // SKIP reply
    let skip_sock = dir.path().join("skip.sock");
    let skip_server = spawn_fake_shell(&skip_sock, |fields, stream| {
        assert_eq!(fields, &["missing", "method"]);
        stream.write_all(b"SKIP\x1e").expect("write SKIP");
    });
    let skip_out = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "missing",
            "function": "method",
            "socket_path": skip_sock.to_str().unwrap(),
            "timeout_ms": 2000,
        })),
        b"",
        dir.path(),
    )
    .expect("SKIP call returns typed outcome");
    assert_eq!(skip_out["ok"], false);
    assert_eq!(skip_out["outcome"], "skip");
    assert_eq!(skip_out["reply"], Value::Null);
    assert_eq!(skip_out["may_retry_safely"], false);
    skip_server.join().expect("skip server");

    // Timeout after send
    let slow_sock = dir.path().join("slow.sock");
    let slow_server = spawn_fake_shell(&slow_sock, |_fields, _stream| {
        std::thread::sleep(Duration::from_millis(300));
    });
    let timeout_out = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "shell",
            "function": "ping",
            "socket_path": slow_sock.to_str().unwrap(),
            "timeout_ms": 60,
        })),
        b"",
        dir.path(),
    )
    .expect("timeout returns typed outcome");
    assert_eq!(timeout_out["ok"], false);
    assert_eq!(timeout_out["outcome"], "timeout_after_send");
    assert_eq!(timeout_out["may_retry_safely"], false);
    slow_server.join().expect("slow server");

    // Missing socket -> not_connected & may_retry_safely
    let missing_sock = dir.path().join("absent.sock");
    let absent_out = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "shell",
            "function": "ping",
            "socket_path": missing_sock.to_str().unwrap(),
            "timeout_ms": 500,
        })),
        b"",
        dir.path(),
    )
    .expect("not_connected returns typed outcome");
    assert_eq!(absent_out["ok"], false);
    assert_eq!(absent_out["outcome"], "not_connected");
    assert_eq!(absent_out["reply"], Value::Null);
    assert_eq!(absent_out["may_retry_safely"], true);
}

#[cfg(unix)]
#[test]
fn call_rejects_world_writable_parent_dir_by_default() {
    use flow::applets::execute_in_cwd;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().expect("tempdir");
    let sock = dir.path().join("shared.sock");
    let _listener = UnixListener::bind(&sock).expect("bind");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777))
        .expect("chmod 0777");

    let err = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "shell",
            "function": "ping",
            "socket_path": sock.to_str().unwrap(),
            "timeout_ms": 500,
        })),
        b"",
        dir.path(),
    )
    .expect_err("default check_owner must reject world-writable directory");
    assert_eq!(err.code, "untrusted_socket");

    let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
}

#[cfg(unix)]
#[test]
fn call_dry_run_and_separator_rejection() {
    use flow::applets::execute_in_cwd;
    use serde_json::json;

    let dir = private_tempdir();
    let dry = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "shell",
            "function": "ping",
            "dry_run": true,
        })),
        b"",
        dir.path(),
    )
    .expect("dry_run succeeds");
    assert_eq!(dry["outcome"], "dry_run");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["encoded"], "shell\u{001f}ping\u{001e}");

    let err = execute_in_cwd(
        "omarchy.shell.call",
        &args_map(json!({
            "target": "shell",
            "function": "ping",
            "args": ["bad\u{001f}arg"],
            "dry_run": true,
        })),
        b"",
        dir.path(),
    )
    .expect_err("separator in argument must be rejected");
    assert_eq!(err.code, "invalid_request");
}

#[cfg(unix)]
#[test]
fn pick_image_select_cancel_timeout_and_cleanup() {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    use flow::applets::execute_in_cwd;
    use serde_json::json;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let dir = private_tempdir();

    // Select flow
    let select_sock = dir.path().join("select.sock");
    let captured_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let captured_clone = Arc::clone(&captured_dir);
    let select_server = spawn_fake_shell(&select_sock, move |fields, stream| {
        assert_eq!(fields[0], "image-selector");
        assert_eq!(fields[1], "open");
        assert_eq!(fields[2], "");
        let decoded = BASE64.decode(&fields[3]).expect("valid base64 rows");
        assert_eq!(decoded, b"/a.png\t/thumb/a.jpg\n/b.png\t/thumb/b.jpg");
        assert_eq!(fields[4], "/a.png");
        let selection_file = PathBuf::from(&fields[5]);
        let done_file = PathBuf::from(&fields[6]);
        assert_eq!(fields[7], "true");
        assert_eq!(fields[8], "false");
        assert!(selection_file.exists());
        *captured_clone.lock().unwrap() = selection_file.parent().map(PathBuf::from);
        stream.write_all(b"OK\x1fok\n\x1e").expect("accept open");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(&selection_file, "/b.png\n").expect("write selection");
            std::fs::write(&done_file, "").expect("touch done");
        });
    });

    let selected = execute_in_cwd(
        "omarchy.shell.pick_image",
        &args_map(json!({
            "rows": ["/a.png\t/thumb/a.jpg", "/b.png\t/thumb/b.jpg"],
            "selected": "/a.png",
            "show_labels": true,
            "filterable": false,
            "socket_path": select_sock.to_str().unwrap(),
            "timeout_ms": 2000,
        })),
        b"",
        dir.path(),
    )
    .expect("pick_image select succeeds");
    assert_eq!(selected["selected"], "/b.png");
    assert_eq!(selected["cancelled"], false);
    assert_eq!(selected["outcome"], "selected");
    select_server.join().expect("select server");
    let select_temp_dir = captured_dir.lock().unwrap().clone().expect("captured dir");
    assert!(
        !select_temp_dir.exists(),
        "scoped temp dir must be removed after selection: {}",
        select_temp_dir.display()
    );

    // Cancel flow
    let cancel_sock = dir.path().join("cancel.sock");
    let cancel_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let cancel_dir_clone = Arc::clone(&cancel_dir);
    let cancel_server = spawn_fake_shell(&cancel_sock, move |fields, stream| {
        let selection_file = PathBuf::from(&fields[5]);
        let done_file = PathBuf::from(&fields[6]);
        *cancel_dir_clone.lock().unwrap() = selection_file.parent().map(PathBuf::from);
        stream.write_all(b"OK\x1fok\x1e").expect("accept open");
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::write(&done_file, "").expect("touch done without selection");
        });
    });

    let cancelled = execute_in_cwd(
        "omarchy.shell.pick_image",
        &args_map(json!({
            "rows": ["/a.png"],
            "socket_path": cancel_sock.to_str().unwrap(),
            "timeout_ms": 2000,
        })),
        b"",
        dir.path(),
    )
    .expect("pick_image cancel succeeds");
    assert_eq!(cancelled["selected"], Value::Null);
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["outcome"], "cancelled");
    cancel_server.join().expect("cancel server");
    let cancel_temp_dir = cancel_dir.lock().unwrap().clone().expect("captured dir");
    assert!(
        !cancel_temp_dir.exists(),
        "scoped temp dir must be removed after cancellation: {}",
        cancel_temp_dir.display()
    );

    // Timeout flow
    let timeout_sock = dir.path().join("timeout.sock");
    let timeout_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let timeout_dir_clone = Arc::clone(&timeout_dir);
    let timeout_server = spawn_fake_shell(&timeout_sock, move |fields, stream| {
        let selection_file = PathBuf::from(&fields[5]);
        *timeout_dir_clone.lock().unwrap() = selection_file.parent().map(PathBuf::from);
        stream.write_all(b"OK\x1fok\x1e").expect("accept open");
    });

    let timed_out = execute_in_cwd(
        "omarchy.shell.pick_image",
        &args_map(json!({
            "rows": ["/a.png"],
            "socket_path": timeout_sock.to_str().unwrap(),
            "timeout_ms": 80,
        })),
        b"",
        dir.path(),
    )
    .expect("pick_image timeout returns typed outcome");
    assert_eq!(timed_out["selected"], Value::Null);
    assert_eq!(timed_out["cancelled"], false);
    assert_eq!(timed_out["outcome"], "timeout");
    timeout_server.join().expect("timeout server");
    let timeout_temp_dir = timeout_dir.lock().unwrap().clone().expect("captured dir");
    assert!(
        !timeout_temp_dir.exists(),
        "scoped temp dir must be removed after timeout: {}",
        timeout_temp_dir.display()
    );
}
