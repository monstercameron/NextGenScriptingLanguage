//! Issue #537: durable producer cursors and multi-record pipe read-ahead
//! preservation across listener crash/resume, plus remote graph event resume
//! cursor (`Last-Event-ID`) propagation and deduplication.

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(all(feature = "graph", feature = "remote"))]
use std::sync::atomic::AtomicBool;
#[cfg(all(feature = "graph", feature = "remote"))]
use std::sync::{mpsc, Arc};
#[cfg(all(feature = "graph", feature = "remote"))]
use std::thread;
#[cfg(any(unix, all(feature = "graph", feature = "remote")))]
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    false
}

#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    let raw = path.to_string_lossy();
    format!("'{}'", raw.replace('\'', "'\"'\"'"))
}

#[cfg(unix)]
fn read_journal_json(checkpoint_dir: &Path) -> serde_json::Value {
    let raw = fs::read_to_string(checkpoint_dir.join("journal.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

#[cfg(unix)]
fn stop_helper_pid(pid_file: &Path) {
    let Ok(raw) = fs::read_to_string(pid_file) else {
        return;
    };
    let pid = raw.trim();
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }
    let _ = Command::new("kill").args(["-9", pid]).status();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let alive = Command::new("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(unix)]
#[test]
fn multi_record_pipe_read_ahead_survives_sigkill_mid_first_handler() {
    let directory = tempfile::tempdir().unwrap();
    let manifests = directory.path().join("manifests");
    fs::create_dir_all(&manifests).unwrap();

    let sent_marker = directory.path().join("sent");
    let paused_marker = directory.path().join("paused");
    let checkpoint = directory.path().join("checkpoint");
    let workflow = directory.path().join("listener.program");

    // Live non-replayable producer: emits all three records in one write on the
    // first start only, and emits nothing on restart. The only way rec-2 and
    // rec-3 can be handled after resume is from the durable read-ahead queue.
    let producer_script = format!(
        "if [ ! -f {sent} ]; then : > {sent}; printf 'rec-1\\nrec-2\\nrec-3\\n'; fi",
        sent = shell_quote(&sent_marker),
    );
    let source_manifest = serde_json::json!({
        "name": "pipe_source",
        "binary": "/bin/sh",
        "arguments": [
            {"literal": "-c"},
            {"literal": producer_script}
        ],
        "replayable_stream": false
    });
    fs::write(
        manifests.join("pipe_source.json"),
        serde_json::to_vec(&source_manifest).unwrap(),
    )
    .unwrap();

    // Handler pauses on the very first invocation so the test can confirm
    // rec-2 and rec-3 are durably queued in journal.json and SIGKILL execute.
    let handler_script = format!(
        "line=$(cat)\nif [ ! -f {paused} ]; then printf '%s\\n' \"$$\" > {paused}; i=0; while [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i+1)); done; fi\nprintf '%s\\n' \"$line\"\n",
        paused = shell_quote(&paused_marker),
    );
    let handler_manifest = serde_json::json!({
        "name": "handler",
        "binary": "/bin/sh",
        "accepts_stdin": true,
        "arguments": [
            {"literal": "-c"},
            {"literal": handler_script}
        ],
        "contract": {
            "version": 1,
            "output": {"type": "bytes", "encoding": "raw"}
        }
    });
    fs::write(
        manifests.join("handler.json"),
        serde_json::to_vec(&handler_manifest).unwrap(),
    )
    .unwrap();

    fs::write(
        &workflow,
        "listen to pipe_source\nwhenever a line arrives as record\n  then handler\n",
    )
    .unwrap();

    let mut first = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory.path())
        .args([
            "run",
            &workflow.to_string_lossy(),
            "--manifest-dir",
            &manifests.to_string_lossy(),
            "--checkpoint",
            &checkpoint.to_string_lossy(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    assert!(
        wait_for_file(&paused_marker, Duration::from_secs(10)),
        "handler never entered first record"
    );

    // Before killing, confirm the two unread records from the single pipe read
    // are already durably persisted in journal.json.
    let crash_journal = read_journal_json(&checkpoint);
    let queued = crash_journal["data"]["listener_cursor"]["pending_records"]["records"]
        .as_array()
        .expect("pending_records must be persisted before handling rec-1");
    assert_eq!(
        queued.len(),
        2,
        "expected rec-2 and rec-3 in {crash_journal}"
    );

    let _ = first.kill();
    let _ = first.wait();
    stop_helper_pid(&paused_marker);

    // Resume: must finish rec-1, drain rec-2 and rec-3 from pending_records, and
    // emit all three records in order even though the live producer emits nothing.
    let second = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory.path())
        .args([
            "resume",
            &workflow.to_string_lossy(),
            "--manifest-dir",
            &manifests.to_string_lossy(),
            "--checkpoint",
            &checkpoint.to_string_lossy(),
            "--retry-uncertain",
        ])
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "resume failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let stdout = String::from_utf8_lossy(&second.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec!["rec-1", "rec-2", "rec-3"], "stdout: {stdout}");

    let after_journal = read_journal_json(&checkpoint);
    assert!(
        after_journal["data"]["listener_cursor"]["pending_records"].is_null(),
        "pending_records should be empty after resume: {after_journal}"
    );
}

#[cfg(unix)]
#[test]
fn file_tail_replayable_listener_persists_offset_and_resumes_cleanly() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("events.log");
    fs::write(&file, "alpha\nbeta\n").unwrap();
    let manifests = directory.path().join("manifests");
    fs::create_dir_all(&manifests).unwrap();
    let source_manifest = serde_json::json!({
        "name": "file_source",
        "binary": "/bin/cat",
        "arguments": [{"literal": file.display().to_string()}],
        "replayable_stream": true
    });
    fs::write(
        manifests.join("file_source.json"),
        serde_json::to_vec(&source_manifest).unwrap(),
    )
    .unwrap();
    let workflow = directory.path().join("listener.program");
    fs::write(
        &workflow,
        "listen to file_source\nwhenever a line arrives as record\n  then encode record as json\n",
    )
    .unwrap();
    let checkpoint = directory.path().join("checkpoint");

    let first = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory.path())
        .args([
            "run",
            &workflow.to_string_lossy(),
            "--manifest-dir",
            &manifests.to_string_lossy(),
            "--checkpoint",
            &checkpoint.to_string_lossy(),
            "--max-runs",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let journal = read_journal_json(&checkpoint);
    assert_eq!(
        journal["data"]["listener_cursor"]["stream_offset"].as_u64(),
        Some(b"alpha\n".len() as u64)
    );

    let mut append = fs::OpenOptions::new().append(true).open(&file).unwrap();
    append.write_all(b"gamma\n").unwrap();
    drop(append);

    let second = Command::new(env!("CARGO_BIN_EXE_execute"))
        .current_dir(directory.path())
        .args([
            "resume",
            &workflow.to_string_lossy(),
            "--manifest-dir",
            &manifests.to_string_lossy(),
            "--checkpoint",
            &checkpoint.to_string_lossy(),
            "--max-runs",
            "2",
        ])
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let out = String::from_utf8_lossy(&second.stdout);
    assert_eq!(out.matches("alpha").count(), 0, "{out}");
    assert_eq!(out.matches("beta").count(), 1, "{out}");
    assert_eq!(out.matches("gamma").count(), 1, "{out}");
}

#[cfg(all(feature = "graph", feature = "remote"))]
fn remote_sse_fixture(
    resumable: bool,
    stream_bodies: Vec<&'static [u8]>,
) -> (
    flow::manifest::Registry,
    mpsc::Receiver<Option<String>>,
    thread::JoinHandle<()>,
) {
    use std::io::{BufRead, BufReader, Write as _};
    use std::net::TcpListener;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let contract = serde_json::json!({
        "version": 1,
        "backend": "remote",
        "remote": {
            "endpoint": endpoint,
            "allow_loopback_http_fixture": true,
            "allow_discovery": true
        },
        "ports": {
            "events": {
                "updates": {
                    "schema": {"type": "text"},
                    "delivery": "events"
                }
            }
        }
    });
    let descriptor = serde_json::json!({
        "protocol_version": 1,
        "identity": {"name": "remote.cursor_feed", "version": "1"},
        "contract": contract,
        "events": [{
            "port": "updates",
            "format": "sse",
            "max_event_bytes": 4096,
            "resumable": resumable,
            "backpressure": "pull"
        }]
    });
    let descriptor_bytes = serde_json::to_vec(&descriptor).unwrap();
    let manifest = serde_json::json!({
        "name": "remote.cursor_feed",
        "binary": "@remote-applet",
        "parameters": {},
        "arguments": [],
        "contract": contract
    });
    let registry = flow::manifest::Registry::from_sources(&[manifest.to_string()]).unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut stream_index = 0usize;
        while stream_index < stream_bodies.len() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first_line = String::new();
            reader.read_line(&mut first_line).unwrap();
            let mut last_event_id = None;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    if name.trim().eq_ignore_ascii_case("last-event-id") {
                        last_event_id = Some(value.trim().to_owned());
                    }
                }
            }
            let (content_type, body) = if first_line.contains("/.well-known/") {
                (
                    "application/vnd.execute.applet+json;version=1",
                    descriptor_bytes.as_slice(),
                )
            } else {
                let _ = tx.send(last_event_id);
                let body = stream_bodies[stream_index];
                stream_index += 1;
                ("text/event-stream", body)
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
            stream.flush().unwrap();
        }
    });
    (registry, rx, handle)
}

#[cfg(all(feature = "graph", feature = "remote"))]
fn emitted_texts(outputs: &[flow::graph::EventEnvelope]) -> Vec<String> {
    outputs
        .iter()
        .filter(|event| event.port.node == "source" && event.port.port == "updates")
        .filter_map(|event| match &event.payload {
            flow::graph::PortValue::Value(flow::ast::Value::String(text)) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(all(feature = "graph", feature = "remote"))]
#[test]
fn remote_event_listener_sends_last_event_id_and_skips_duplicate_on_resume() {
    use flow::graph::{self, GraphCheckpointStore, MemoryGraphStore};
    use flow::runtime::RunOptions;

    let (registry, last_event_ids, server) = remote_sse_fixture(
        true,
        vec![
            &b"id: evt-1\nevent: changed\ndata: \"first\"\n\n"[..],
            &b"id: evt-1\nevent: changed\ndata: \"first\"\n\nid: evt-2\nevent: changed\ndata: \"second\"\n\n"[..],
        ],
    );
    let cwd = tempfile::tempdir().unwrap();
    let options = RunOptions {
        max_output_bytes: 1024 * 1024,
        command_timeout: Some(Duration::from_secs(5)),
        ..RunOptions::new(cwd.path().to_path_buf())
    };
    let store = Arc::new(MemoryGraphStore::default());
    let plan = graph::parse(
        "graph remote_resume\nlisten to remote.cursor_feed as source\nend graph\n",
        &registry,
    )
    .unwrap();

    // First run receives evt-1 and persists last_cursor = "evt-1".
    let first = graph::run_checkpointed(
        plan.clone(),
        &registry,
        &options,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&store) as Arc<dyn GraphCheckpointStore>,
        false,
    )
    .unwrap();
    assert_eq!(emitted_texts(&first.outputs), vec!["first"]);
    assert_eq!(
        last_event_ids.recv_timeout(Duration::from_secs(2)).unwrap(),
        None
    );
    assert_eq!(
        store.load().unwrap().persistent["source"]
            .last_cursor
            .as_deref(),
        Some("evt-1")
    );

    // Resume must send Last-Event-ID: evt-1, skip the duplicate evt-1, deliver
    // evt-2, and advance the persisted cursor to evt-2.
    let second = graph::run_checkpointed(
        plan,
        &registry,
        &options,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&store) as Arc<dyn GraphCheckpointStore>,
        false,
    )
    .unwrap();
    server.join().unwrap();
    assert_eq!(
        last_event_ids.recv_timeout(Duration::from_secs(2)).unwrap(),
        Some("evt-1".to_owned())
    );
    assert_eq!(emitted_texts(&second.outputs), vec!["second"]);
    assert_eq!(
        store.load().unwrap().persistent["source"]
            .last_cursor
            .as_deref(),
        Some("evt-2")
    );
}

#[cfg(all(feature = "graph", feature = "remote"))]
#[test]
fn non_resumable_remote_event_listener_omits_last_event_id_and_deduplicates_locally() {
    use flow::graph::{
        self, GraphCheckpointStore, MemoryGraphStore, PersistentNodeCheckpoint, PersistentNodeKind,
    };
    use flow::runtime::RunOptions;

    let (registry, last_event_ids, server) = remote_sse_fixture(
        false,
        vec![
            &b"id: evt-1\nevent: changed\ndata: \"first\"\n\nid: evt-2\nevent: changed\ndata: \"second\"\n\n"[..],
        ],
    );
    let cwd = tempfile::tempdir().unwrap();
    let options = RunOptions {
        max_output_bytes: 1024 * 1024,
        command_timeout: Some(Duration::from_secs(5)),
        ..RunOptions::new(cwd.path().to_path_buf())
    };
    let store = Arc::new(MemoryGraphStore::default());
    let mut prior = PersistentNodeCheckpoint::new("source", PersistentNodeKind::RemoteEvent);
    prior.record_event(1, Some("evt-1".to_owned()));
    store.record_persistent(prior).unwrap();

    let plan = graph::parse(
        "graph remote_non_resumable\nlisten to remote.cursor_feed as source\nend graph\n",
        &registry,
    )
    .unwrap();
    let result = graph::run_checkpointed(
        plan,
        &registry,
        &options,
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&store) as Arc<dyn GraphCheckpointStore>,
        false,
    )
    .unwrap();
    server.join().unwrap();

    assert_eq!(
        last_event_ids.recv_timeout(Duration::from_secs(2)).unwrap(),
        None,
        "Last-Event-ID must not be sent to a non-resumable port"
    );
    assert_eq!(emitted_texts(&result.outputs), vec!["second"]);
    assert_eq!(
        store.load().unwrap().persistent["source"]
            .last_cursor
            .as_deref(),
        Some("evt-2")
    );
}
