#![cfg(feature = "graph")]
//! #558: a persistent graph's terminal events reach the reader as they arrive,
//! and the default for an unflagged `run` follows the plan's persistent nodes.
//! The library tests use in-process executors only. The command-line tests run
//! the binary with its default manifests, so they need no `--manifest-dir`.

use anyhow::Result;
use flow::ast::Value;
use flow::contracts::{OutputType, ValueSchema};
use flow::graph::{
    GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan, GraphRunOptions,
    GraphSession, NodeIo, PortRef, PortSchema, PortValue,
};
use serde_json::Value as JsonValue;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn text_schema() -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Text,
        nullable: false,
        items: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn source_node() -> GraphNode {
    GraphNode {
        id: "source".into(),
        kind: GraphNodeKind::Renderer {
            backend: "test".into(),
        },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("out".into(), PortSchema::records(text_schema()))]),
        events: BTreeMap::new(),
        line: None,
    }
}

/// Emits one terminal event, then keeps running until cancelled. Receiving the
/// event before cancellation proves the reader sees it while the node is alive.
struct EmitThenRun;

impl GraphExecutor for EmitThenRun {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, _: &GraphContext) -> Result<()> {
        assert_eq!(node.id, "source");
        io.emit("out", PortValue::Value(Value::String("tick".into())))?;
        while !io.is_cancelled() {
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

#[test]
fn persistent_node_event_is_observable_before_the_session_ends() {
    let mut plan = GraphPlan::new("live");
    plan.add_node(source_node()).unwrap();
    let mut session =
        GraphSession::start(plan, Arc::new(EmitThenRun), GraphRunOptions::default()).unwrap();

    // The node never finishes on its own, so this receive returns only if the
    // terminal event was delivered while the session was still running.
    let event = session
        .recv_output()
        .expect("receive works")
        .expect("the event is observable before the session ends");
    assert_eq!(event.port, PortRef::new("source", "out"));
    assert_eq!(
        event.payload,
        PortValue::Value(Value::String("tick".into()))
    );

    session.cancel();
    session
        .cancel_and_join()
        .expect("cancellation fallout is not a worker failure");
}

const TIMER_GRAPH: &str = "graph ticks\nevery 10 milliseconds as ticker\nend graph\n";
const FINITE_GRAPH: &str =
    "graph legacy\n  run text.concat with parts [\"hello\"] as message\nend graph\n";

/// A program in its own temporary directory. The binary runs there with its
/// default manifests: no `--manifest-dir` and no `--manifest-catalog`.
struct Program {
    directory: tempfile::TempDir,
    file: PathBuf,
}

impl Program {
    fn new(source: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("graph.program");
        fs::write(&file, source).unwrap();
        Self { directory, file }
    }

    fn run(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_execute"));
        command
            .current_dir(self.directory.path())
            .arg("run")
            .arg(&self.file);
        command
    }
}

#[test]
fn unflagged_persistent_graph_streams_while_it_is_still_running() {
    let program = Program::new(TIMER_GRAPH);
    let mut child = program
        .run()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run spawns");
    let stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = sender.send(result);
    });

    // The timer never stops, so a document-style run would never print. A
    // missing line within the window means the default did not stream.
    let line = match receiver.recv_timeout(Duration::from_secs(20)) {
        Ok(Ok(line)) if !line.is_empty() => line,
        outcome => {
            let _ = child.kill();
            let _ = child.wait();
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            panic!("no streamed line within 20 s: {outcome:?}\nstderr: {stderr}");
        }
    };
    let still_running = child
        .try_wait()
        .expect("child status is readable")
        .is_none();
    let _ = child.kill();
    let _ = child.wait();

    let event: JsonValue = serde_json::from_str(&line).expect("one JSON line per event");
    assert_eq!(event["protocol"], "execute.graph-event/1");
    assert_eq!(event["graph"], "ticks");
    assert_eq!(event["port"]["node"], "ticker");
    assert!(
        still_running,
        "the first event must arrive while the graph is still running"
    );
}

#[test]
fn unflagged_finite_graph_keeps_the_closing_document() {
    let program = Program::new(FINITE_GRAPH);
    let output = program.run().output().expect("run executes");
    assert!(
        output.status.success(),
        "finite run must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: JsonValue = serde_json::from_slice(&output.stdout)
        .expect("a finite graph prints exactly one JSON document");
    assert_eq!(document["protocol"], "execute.graph-run/1");
    let outputs = document["outputs"]
        .as_array()
        .expect("the document lists its outputs");
    assert_eq!(
        outputs.len(),
        2,
        "the value and status terminals: {document}"
    );
}

#[test]
fn persistent_timer_jsonl_delivers_ticks_promptly() {
    const TICKS: u64 = 6;
    const INTERVAL: Duration = Duration::from_millis(10);
    // Keep well below 100 ms delivery jitter on CI, proving each line is
    // flushed immediately as the timer fires rather than waiting for exit.
    const MAX_DELIVERY_JITTER: Duration = Duration::from_millis(100);

    let program = Program::new(TIMER_GRAPH);
    let mut child = program
        .run()
        .arg("--events")
        .arg("jsonl")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("streaming run spawns");

    let stdout = child.stdout.take().expect("stdout is piped");
    let (sender, receiver) = mpsc::channel();
    let reader_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        for _ in 0..TICKS {
            let mut line = String::new();
            let result = reader.read_line(&mut line).map(|count| (count, line));
            let received_at = Instant::now();
            if sender.send((received_at, result)).is_err() {
                break;
            }
        }
        // Dropping `reader` here closes the read end of the pipe immediately
        // after the final tick, matching `| head -n 6`.
    });

    let mut previous_arrival: Option<Instant> = None;
    for expected in 1..=TICKS {
        let timeout = if expected == 1 {
            Duration::from_secs(20)
        } else {
            Duration::from_secs(2)
        };
        let (arrival, line) = match receiver.recv_timeout(timeout) {
            Ok((arrival, Ok((count, line)))) if count > 0 => (arrival, line),
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                panic!(
                    "expected tick {expected} within {timeout:?}: {outcome:?}\nstderr: {stderr}"
                );
            }
        };
        let event: JsonValue = serde_json::from_str(&line).expect("one JSON line per tick");
        assert_eq!(event["protocol"], "execute.graph-event/1");
        assert_eq!(event["graph"], "ticks");
        assert_eq!(event["port"]["node"], "ticker");
        assert_eq!(event["port"]["port"], "tick");
        assert_eq!(event["sequence"], expected);
        assert_eq!(event["payload"]["kind"], "value");
        assert_eq!(event["payload"]["value"], expected);

        if let Some(prev) = previous_arrival {
            let gap = arrival.duration_since(prev);
            let jitter = gap.saturating_sub(INTERVAL);
            assert!(
                jitter < MAX_DELIVERY_JITTER,
                "tick {expected} arrived {gap:?} after tick {} (jitter {jitter:?} >= {MAX_DELIVERY_JITTER:?})",
                expected - 1
            );
        }
        previous_arrival = Some(arrival);
    }

    let still_running = child
        .try_wait()
        .expect("child status is readable")
        .is_none();
    assert!(
        still_running,
        "all {TICKS} ticks must flush while the persistent graph is still running"
    );

    reader_handle.join().expect("reader thread exits cleanly");

    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait().expect("child status is readable") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timer graph kept running for 5 s after stdout closed");
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert_eq!(
        status.code(),
        Some(141),
        "closing stdout must stop the timer cleanly with SIGPIPE exit status 141: {status:?}\nstderr: {stderr}"
    );
    assert!(
        stderr.is_empty(),
        "closing stdout must stay quiet on stderr: {stderr}"
    );
}

#[cfg(target_os = "linux")]
fn read_proc_vm_rss_bytes(pid: u32) -> Option<u64> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kibibytes: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kibibytes * 1024);
        }
    }
    None
}

#[cfg(unix)]
#[test]
fn streaming_jsonl_high_volume_keeps_rss_bounded() {
    use std::fmt::Write as _;

    // Exceeds both 10,000 events and the old 100,000-event finite collection cap
    // so the test proves `--events jsonl` streams end-to-end without buffering.
    const EVENT_COUNT: usize = 100_005;
    #[cfg(target_os = "linux")]
    const MID_SAMPLE_AT: usize = 25_000;
    #[cfg(target_os = "linux")]
    const LATE_SAMPLE_AT: usize = 85_000;
    #[cfg(target_os = "linux")]
    const MAX_RSS_GROWTH_BYTES: u64 = 16 * 1024 * 1024;

    let graph_source = "\
graph high_volume
  stream from cat with path \"events.txt\" as rows
  show each line
end graph
";
    let program = Program::new(graph_source);
    let mut input = String::with_capacity(EVENT_COUNT * 8);
    for index in 0..EVENT_COUNT {
        writeln!(&mut input, "{index}").expect("in-memory write succeeds");
    }
    fs::write(program.directory.path().join("events.txt"), input).expect("input file writes");

    let mut child = program
        .run()
        .arg("--events")
        .arg("jsonl")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("high-volume streaming run spawns");

    #[cfg(target_os = "linux")]
    let pid = child.id();
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut expected_payload = String::with_capacity(16);
    let mut seen_stdout = 0usize;
    let mut saw_status = false;
    #[cfg(target_os = "linux")]
    let mut mid_rss: Option<u64> = None;
    #[cfg(target_os = "linux")]
    let mut late_rss: Option<u64> = None;

    loop {
        line.clear();
        let count = reader.read_line(&mut line).expect("stream line reads");
        if count == 0 {
            break;
        }
        let event: JsonValue = serde_json::from_str(&line).expect("one JSON line per event");
        assert_eq!(event["protocol"], "execute.graph-event/1");
        assert_eq!(event["graph"], "high_volume");
        assert_eq!(event["port"]["node"], "rows");
        match event["port"]["port"].as_str() {
            Some("stdout") => {
                let expected_seq = (seen_stdout + 1) as u64;
                assert_eq!(
                    event["sequence"], expected_seq,
                    "stdout events must arrive in strict emission order"
                );
                assert_eq!(event["payload"]["kind"], "value");
                expected_payload.clear();
                writeln!(&mut expected_payload, "{seen_stdout}").expect("in-memory write succeeds");
                assert_eq!(
                    event["payload"]["value"].as_str(),
                    Some(expected_payload.as_str()),
                    "stdout line {seen_stdout} must match input order"
                );
                seen_stdout += 1;
                #[cfg(target_os = "linux")]
                if seen_stdout == MID_SAMPLE_AT {
                    mid_rss = read_proc_vm_rss_bytes(pid);
                } else if seen_stdout == LATE_SAMPLE_AT {
                    late_rss = read_proc_vm_rss_bytes(pid);
                }
            }
            Some("status") => {
                assert!(
                    !saw_status,
                    "native stream must emit exactly one status event"
                );
                assert_eq!(
                    seen_stdout, EVENT_COUNT,
                    "status must follow all stdout lines"
                );
                assert_eq!(event["sequence"], (EVENT_COUNT + 1) as u64);
                assert_eq!(event["payload"]["kind"], "value");
                assert_eq!(event["payload"]["value"], 0);
                saw_status = true;
            }
            other => panic!("unexpected terminal port {other:?}: {event}"),
        }
    }

    let output = child
        .wait_with_output()
        .expect("high-volume stream exits cleanly");
    assert!(
        output.status.success(),
        "high-volume `--events jsonl` run must succeed past 100,000 events: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "clean high-volume stream must stay quiet on stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        seen_stdout, EVENT_COUNT,
        "every streamed line must arrive past the old 100,000-event finite cap"
    );
    assert!(
        saw_status,
        "native stream must emit its closing status event"
    );

    #[cfg(target_os = "linux")]
    {
        let mid = mid_rss.expect("mid-stream VmRSS must be readable from /proc/<pid>/status");
        let late = late_rss.expect("late-stream VmRSS must be readable from /proc/<pid>/status");
        let growth = late.saturating_sub(mid);
        assert!(
            growth < MAX_RSS_GROWTH_BYTES,
            "VmRSS grew by {growth} bytes between event {MID_SAMPLE_AT} ({mid} B) and event {LATE_SAMPLE_AT} ({late} B); expected flat bounded streaming memory"
        );
    }
}
