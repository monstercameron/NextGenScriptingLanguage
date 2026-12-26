#![cfg(feature = "live")]
//! Integration tests for issue #565: live control scale, wire format
//! preservation, bounded event history, and low-copy mutations on large
//! documents.

use serde_json::{json, Value};
use std::process::{Command, Stdio};

#[test]
fn live_schema_preserves_protocol_and_limits() {
    let output = Command::new(env!("CARGO_BIN_EXE_execute"))
        .args(["live", "schema"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run execute live schema");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let schema: Value = serde_json::from_slice(&output.stdout).expect("valid JSON schema");
    assert_eq!(schema["ok"], true);
    assert_eq!(schema["protocol"], "execute.live/1");
    assert_eq!(schema["limits"]["event_history"], 64);
    assert_eq!(schema["limits"]["state_bytes"], 8 * 1024 * 1024);
    assert_eq!(schema["limits"]["request_bytes"], 1024 * 1024);
    assert_eq!(schema["limits"]["inbox_records"], 128);
}

#[cfg(unix)]
mod unix_live_scale {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn wait_for_socket(child: &mut std::process::Child, path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !path.exists() {
            if let Some(status) = child.try_wait().expect("poll live server") {
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stdout);
                }
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                }
                panic!(
                    "live server exited early ({status}) before creating {}: stdout={stdout:?} stderr={stderr:?}",
                    path.display()
                );
            }
            assert!(
                Instant::now() < deadline,
                "live server did not create its socket at {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn send_request(socket: &Path, request: &Value) -> Value {
        let mut stream = UnixStream::connect(socket).expect("connect to live socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(15)))
            .expect("set write timeout");
        let mut line = serde_json::to_vec(request).expect("serialize request");
        line.push(b'\n');
        stream.write_all(&line).expect("write request");
        stream.flush().expect("flush request");

        let mut reader = BufReader::new(stream);
        let mut reply = String::new();
        reader.read_line(&mut reply).expect("read reply");
        serde_json::from_str(&reply).unwrap_or_else(|error| {
            panic!("invalid JSON reply ({error}): {reply:?}");
        })
    }

    struct ServerGuard {
        child: std::process::Child,
        socket: std::path::PathBuf,
    }

    impl Drop for ServerGuard {
        fn drop(&mut self) {
            if let Ok(mut stream) = UnixStream::connect(&self.socket) {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = stream.write_all(b"{\"op\":\"control\",\"action\":\"stop\"}\n");
                let _ = stream.flush();
            }
            let _ = self.child.wait();
        }
    }

    fn spawn_server(dir: &Path, program: &str, state_json: &Value) -> ServerGuard {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod 0700 temp dir");
        let program_path = dir.join("scale.program");
        let state_path = dir.join("state.json");
        let socket = dir.join("scale.sock");
        std::fs::write(&program_path, program).expect("write program");
        std::fs::write(
            &state_path,
            serde_json::to_vec(state_json).expect("serialize state"),
        )
        .expect("write state");

        let mut child = Command::new(env!("CARGO_BIN_EXE_execute"))
            .args([
                "live",
                "serve",
                program_path.to_str().unwrap(),
                "--state-file",
                state_path.to_str().unwrap(),
                "--socket",
                socket.to_str().unwrap(),
                "--paused",
                "--headless",
                "--allow-unauthenticated",
            ])
            .current_dir(dir)
            .env_remove("EXECUTE_MODELS_OFFLINE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn live server");
        wait_for_socket(&mut child, &socket);
        ServerGuard { child, socket }
    }

    #[test]
    fn large_document_patches_preserve_untouched_fields_and_bound_event_ring() {
        let dir = tempfile::tempdir().unwrap();
        let server = spawn_server(
            dir.path(),
            "accept name as text with default \"alpha\"\nrun \"printf\" with arguments [\"%s\", name]\n",
            &json!({
                "user": {
                    "counter": 0
                }
            }),
        );

        // Populate 2 MiB across four 512 KiB entries (each request stays under MAX_MESSAGE = 1 MiB).
        let chunk = "x".repeat(512 * 1024);
        let mut last_rev = send_request(&server.socket, &json!({"op": "read"}))["revision"]
            .as_u64()
            .unwrap();
        for idx in 0..4usize {
            let created = send_request(
                &server.socket,
                &json!({
                    "op": "create",
                    "path": format!("/user/chunk_{idx}"),
                    "value": chunk,
                    "if_revision": last_rev,
                }),
            );
            assert_eq!(created["ok"], true, "create chunk_{idx} failed: {created}");
            last_rev = created["revision"].as_u64().unwrap();
        }

        let initial = send_request(&server.socket, &json!({"op": "read"}));
        assert_eq!(initial["ok"], true);
        assert!(initial["result"].get("state").is_some());
        assert!(initial["result"].get("runtime").is_some());
        assert!(initial["result"].get("events").is_some());
        assert_eq!(
            initial["result"]["state"]["user"]["chunk_0"]
                .as_str()
                .unwrap()
                .len(),
            512 * 1024
        );

        for i in 1..=80u64 {
            let reply = send_request(
                &server.socket,
                &json!({
                    "op": "patch",
                    "if_revision": last_rev,
                    "operations": [
                        {"op": "replace", "path": "/user/counter", "value": i}
                    ]
                }),
            );
            assert_eq!(reply["ok"], true, "patch {i} failed: {reply}");
            let rev = reply["revision"].as_u64().unwrap();
            assert_eq!(rev, last_rev + 1);
            last_rev = rev;
        }

        // Rejected patch with stale if_revision fails cleanly without advancing revision.
        let conflict = send_request(
            &server.socket,
            &json!({
                "op": "update",
                "path": "/user/counter",
                "value": 9999,
                "if_revision": last_rev - 1
            }),
        );
        assert_eq!(conflict["ok"], false);
        assert_eq!(conflict["error"]["code"], "conflict");

        // Rejected patch with invalid field type leaves untouched fields and counter intact.
        let invalid = send_request(
            &server.socket,
            &json!({
                "op": "patch",
                "operations": [
                    {"op": "replace", "path": "/user/counter", "value": 9999},
                    {"op": "replace", "path": "/cursor", "value": "bad"}
                ]
            }),
        );
        assert_eq!(invalid["ok"], false);

        // Read back individual fields and bounded event history.
        let counter = send_request(
            &server.socket,
            &json!({"op": "read", "path": "/user/counter"}),
        );
        assert_eq!(counter["ok"], true);
        assert_eq!(counter["result"], json!(80));
        assert_eq!(counter["revision"], json!(last_rev));

        let events = send_request(&server.socket, &json!({"op": "read", "path": "/events"}));
        assert_eq!(events["ok"], true);
        let list = events["result"].as_array().expect("events array");
        assert_eq!(list.len(), 64, "event history ring must stay bounded at 64");
        assert_eq!(list[0]["revision"], json!(last_rev - 63));
        assert_eq!(list[63]["revision"], json!(last_rev));

        // Reset preserves untouched user chunks and counter.
        let reset = send_request(
            &server.socket,
            &json!({"op": "control", "action": "reset", "if_revision": last_rev}),
        );
        assert_eq!(reset["ok"], true);
        for idx in 0..4usize {
            let after_reset = send_request(
                &server.socket,
                &json!({"op": "read", "path": format!("/user/chunk_{idx}")}),
            );
            assert_eq!(after_reset["ok"], true);
            assert_eq!(after_reset["result"].as_str().unwrap().len(), 512 * 1024);
        }
        let counter_after_reset = send_request(
            &server.socket,
            &json!({"op": "read", "path": "/user/counter"}),
        );
        assert_eq!(counter_after_reset["result"], json!(80));
    }

    #[test]
    fn repeated_full_snapshot_reads_return_identical_wire_view() {
        let dir = tempfile::tempdir().unwrap();
        let server = spawn_server(
            dir.path(),
            "accept name as text with default \"beta\"\nrun \"printf\" with arguments [\"%s\", name]\n",
            &json!({"user": {"note": "stable", "blob": "z".repeat(256 * 1024)}}),
        );
        let first = send_request(&server.socket, &json!({"op": "read"}));
        let second = send_request(&server.socket, &json!({"op": "read"}));
        assert_eq!(first["ok"], true);
        assert_eq!(second["ok"], true);
        assert_eq!(first["revision"], second["revision"]);
        assert_eq!(first["result"], second["result"]);
    }
}
