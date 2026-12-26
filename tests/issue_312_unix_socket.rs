//! Integration tests for issue #312: in-process Unix-socket request/reply applet.

use flow::manifest::Registry;
use std::fs;
use std::path::Path;

#[test]
fn unix_request_manifest_validates_with_registry_from_sources() {
    let manifest_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("manifests/core.unix_request.json");
    let source = fs::read_to_string(&manifest_path).expect("read core.unix_request.json");
    let registry = Registry::from_sources(&[source]).expect("manifest must validate");
    let manifest = registry
        .resolve("unix.request")
        .expect("unix.request must be registered");
    assert_eq!(manifest.name, "unix.request");
    assert!(!manifest.cacheable);
}

#[cfg(unix)]
mod unix_tests {
    use flow::applets::execute_in_cwd;
    use flow::socket_request::{self, Framing, Outcome};
    use serde_json::{json, Map, Value};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    fn args_map(value: Value) -> Map<String, Value> {
        value.as_object().expect("args must be an object").clone()
    }

    fn spawn_once<F>(handler: F) -> (tempfile::TempDir, PathBuf, thread::JoinHandle<Vec<u8>>)
    where
        F: FnOnce(Vec<u8>, &mut std::os::unix::net::UnixStream) + Send + 'static,
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("test.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept client");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        req.extend_from_slice(&buf[..n]);
                        if req.contains(&b'\n') || req.contains(&0x1e) || req.ends_with(b"END") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            handler(req.clone(), &mut stream);
            req
        });
        (dir, sock_path, handle)
    }

    #[test]
    fn until_close_request_and_reply() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("echo.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut received = Vec::new();
            stream.read_to_end(&mut received).expect("read_to_end");
            stream.write_all(b"OK:done").expect("write reply");
            received
        });

        let out = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path.to_str().unwrap(),
                "request": "hello",
                "framing": "until_close",
                "timeout_ms": 2000,
            })),
            b"",
            dir.path(),
        )
        .expect("unix.request succeeds");

        assert_eq!(out["outcome"], "reply_complete");
        assert_eq!(out["reply"], "OK:done");
        assert_eq!(out["reply_hex"], "4f4b3a646f6e65");
        assert_eq!(out["may_retry_safely"], false);
        assert_eq!(out["truncated"], false);
        assert_eq!(server.join().expect("server thread"), b"hello");
    }

    #[test]
    fn line_framed_request_and_reply() {
        let (dir, sock_path, server) = spawn_once(|_req, stream| {
            stream.write_all(b"pong\n").expect("write line reply");
        });

        let out = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path.to_str().unwrap(),
                "request": "ping\n",
                "framing": "line",
                "timeout_ms": 2000,
            })),
            b"",
            dir.path(),
        )
        .expect("line framing succeeds");

        assert_eq!(out["outcome"], "reply_complete");
        assert_eq!(out["reply"], "pong");
        assert_eq!(out["may_retry_safely"], false);
        assert_eq!(out["truncated"], false);
        assert_eq!(server.join().expect("server"), b"ping\n");
    }

    #[test]
    fn delimiter_framed_omarchy_shell_record_separator() {
        let (dir, sock_path, server) = spawn_once(|_req, stream| {
            stream.write_all(b"OK\x1e").expect("write delimited reply");
        });

        let out = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path.to_str().unwrap(),
                "request": "omarchy.indicators\x1frefresh\x1e",
                "framing": "delimiter",
                "delimiter": "\u{001e}",
                "timeout_ms": 2000,
            })),
            b"",
            dir.path(),
        )
        .expect("delimiter framing succeeds");

        assert_eq!(out["outcome"], "reply_complete");
        assert_eq!(out["reply"], "OK");
        assert_eq!(out["may_retry_safely"], false);
        assert_eq!(out["truncated"], false);
        assert_eq!(
            server.join().expect("server"),
            b"omarchy.indicators\x1frefresh\x1e"
        );
    }

    #[test]
    fn nul_framed_chromium_style_request_via_hex_and_bytes() {
        let payload = b"START\0/tmp\0chromium\0https://example.test";
        let payload_hex = payload
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();

        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("SingletonSocket");
        let listener = UnixListener::bind(&sock_path).expect("bind");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut got = Vec::new();
            stream.read_to_end(&mut got).expect("read_to_end");
            stream.write_all(b"ACK").expect("write ACK");
            got
        });

        let out_hex = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path.to_str().unwrap(),
                "request_hex": payload_hex,
                "framing": "until_close",
                "timeout_ms": 2000,
            })),
            b"",
            dir.path(),
        )
        .expect("request_hex succeeds");
        assert_eq!(out_hex["outcome"], "reply_complete");
        assert_eq!(out_hex["reply"], "ACK");
        assert_eq!(server.join().expect("server"), payload);

        let sock_path_2 = dir.path().join("SingletonSocket2");
        let listener_2 = UnixListener::bind(&sock_path_2).expect("bind");
        let server_2 = thread::spawn(move || {
            let (mut stream, _) = listener_2.accept().expect("accept");
            let mut got = Vec::new();
            stream.read_to_end(&mut got).expect("read_to_end");
            stream.write_all(b"ACK").expect("write ACK");
            got
        });

        let byte_list: Vec<Value> = payload.iter().map(|&b| json!(b)).collect();
        let out_bytes = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path_2.to_str().unwrap(),
                "request_bytes": byte_list,
                "framing": "until_close",
                "timeout_ms": 2000,
            })),
            b"",
            dir.path(),
        )
        .expect("request_bytes succeeds");
        assert_eq!(out_bytes["outcome"], "reply_complete");
        assert_eq!(out_bytes["reply"], "ACK");
        assert_eq!(server_2.join().expect("server_2"), payload);
    }

    #[test]
    fn absent_socket_reports_not_connected_and_may_retry_safely() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.sock");

        let out = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": missing.to_str().unwrap(),
                "request": "hello",
                "framing": "until_close",
                "timeout_ms": 500,
            })),
            b"",
            dir.path(),
        )
        .expect("missing socket returns outcome");

        assert_eq!(out["outcome"], "not_connected");
        assert_eq!(out["reply"], Value::Null);
        assert_eq!(out["reply_hex"], Value::Null);
        assert_eq!(out["may_retry_safely"], true);
        assert_eq!(out["truncated"], false);
    }

    #[test]
    fn stalling_peer_reports_timeout_after_send_and_not_retry_safe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("stall.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
            thread::sleep(Duration::from_millis(400));
        });

        let out = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path.to_str().unwrap(),
                "request": "hello",
                "framing": "line",
                "timeout_ms": 80,
            })),
            b"",
            dir.path(),
        )
        .expect("timeout returns typed outcome");

        assert_eq!(out["outcome"], "timeout_after_send");
        assert_eq!(out["may_retry_safely"], false);
        assert_eq!(out["truncated"], false);
        server.join().expect("server");
    }

    #[test]
    fn reply_exceeding_max_reply_bytes_reports_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("large.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            let _ = stream.write_all(b"0123456789abcdef");
        });

        let out = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": sock_path.to_str().unwrap(),
                "request": "go",
                "framing": "until_close",
                "max_reply_bytes": 5,
                "timeout_ms": 2000,
            })),
            b"",
            dir.path(),
        )
        .expect("oversized reply returns outcome");

        assert_eq!(out["outcome"], "reply_too_large");
        assert_eq!(out["truncated"], true);
        assert_eq!(out["may_retry_safely"], false);
        server.join().expect("server");
    }

    #[test]
    fn check_owner_allows_private_owned_dir_and_rejects_world_writable_dir() {
        let private_dir = tempfile::tempdir().expect("tempdir");
        fs::set_permissions(private_dir.path(), fs::Permissions::from_mode(0o700))
            .expect("chmod 0700");
        let private_sock = private_dir.path().join("priv.sock");
        let listener = UnixListener::bind(&private_sock).expect("bind private socket");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf);
            let _ = stream.write_all(b"ok");
        });

        let ok = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": private_sock.to_str().unwrap(),
                "request": "hi",
                "framing": "until_close",
                "check_owner": true,
                "timeout_ms": 2000,
            })),
            b"",
            private_dir.path(),
        )
        .expect("private owned socket succeeds");
        assert_eq!(ok["outcome"], "reply_complete");
        assert_eq!(ok["reply"], "ok");
        server.join().expect("server");

        let shared_dir = tempfile::tempdir().expect("tempdir");
        let shared_sock = shared_dir.path().join("shared.sock");
        let _shared_listener = UnixListener::bind(&shared_sock).expect("bind shared socket");
        fs::set_permissions(shared_dir.path(), fs::Permissions::from_mode(0o777))
            .expect("chmod 0777");

        let err = execute_in_cwd(
            "unix.request",
            &args_map(json!({
                "path": shared_sock.to_str().unwrap(),
                "request": "hi",
                "framing": "until_close",
                "check_owner": true,
                "timeout_ms": 2000,
            })),
            b"",
            shared_dir.path(),
        )
        .expect_err("world-writable parent directory must be refused");
        assert_eq!(err.code, "untrusted_socket");
        assert!(err.message.contains("world-writable"), "{err}");

        // Restore mode so tempdir cleanup succeeds cleanly everywhere.
        let _ = fs::set_permissions(shared_dir.path(), fs::Permissions::from_mode(0o700));
    }

    #[test]
    fn direct_unix_request_none_framing_sends_without_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("fire.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut got = [0u8; 4];
            stream.read_exact(&mut got).expect("read 4 bytes");
            got
        });

        let outcome =
            socket_request::unix_request(&sock_path, b"ping", &Framing::none(), 2000, true, false)
                .expect("unix_request succeeds");
        assert_eq!(outcome, Outcome::ReplyComplete { reply: Vec::new() });
        assert_eq!(&server.join().expect("server"), b"ping");
    }
}
