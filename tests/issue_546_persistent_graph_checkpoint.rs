//! Bounded-memory persistent graph node checkpointing and resume (#546):
//! timer tick/deadline restoration, native stream sequence skipping,
//! O(1) rolling window memory over 1,000+ events, durable on-disk journal
//! persistence, and remote event cursor preservation.
#![cfg(feature = "graph")]

use flow::ast::ListenSource;
use flow::contracts::{OutputType, ValueSchema};
use flow::graph::{
    self, GraphCheckpointStore, GraphNode, GraphNodeKind, GraphPlan, MemoryGraphStore,
    PersistentNodeCheckpoint, PersistentNodeKind, PortSchema, RecordedOutput, RemoteEventMetadata,
    MAX_PERSISTENT_CURSOR_BYTES, MAX_PERSISTENT_WINDOW,
};
use flow::manifest::Registry;
use flow::modules::ProgramModuleSession;
use flow::runtime::RunOptions;
use flow::security::SensitivitySet;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn run_options(cwd: &Path) -> RunOptions {
    RunOptions {
        max_output_bytes: 1024 * 1024,
        command_timeout: Some(Duration::from_secs(30)),
        ..RunOptions::new(cwd.to_path_buf())
    }
}

fn integer_schema() -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Integer,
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

fn timer_plan(name: &str, interval_ms: u64) -> GraphPlan {
    let mut plan = GraphPlan::new(name);
    plan.add_node(GraphNode {
        id: "ticker".into(),
        kind: GraphNodeKind::Timer { interval_ms },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events: BTreeMap::from([("tick".into(), PortSchema::events(integer_schema()))]),
        line: None,
    })
    .unwrap();
    plan
}

fn wait_for_sequence(store: &MemoryGraphStore, node: &str, target: u64, limit: Duration) {
    let deadline = Instant::now() + limit;
    loop {
        if store
            .load()
            .unwrap()
            .persistent
            .get(node)
            .is_some_and(|cp| cp.last_sequence >= target)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "persistent node {node:?} never reached sequence {target}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn persistent_node_checkpoint_window_is_bounded_over_1500_events() {
    let store = MemoryGraphStore::default();
    let mut checkpoint = PersistentNodeCheckpoint::new("stream", PersistentNodeKind::NativeStream);

    for seq in 1..=1_500u64 {
        checkpoint.record_event(seq, Some(format!("cursor-{seq}")));
        store.record_persistent(checkpoint.clone()).unwrap();
    }

    let state = store.load().unwrap();
    assert_eq!(
        state.persistent.len(),
        1,
        "persistent updates must overwrite in place, not grow per event"
    );
    let saved = state.persistent.get("stream").unwrap();
    assert_eq!(saved.last_sequence, 1_500);
    assert_eq!(saved.events_processed, 1_500);
    assert_eq!(saved.last_cursor.as_deref(), Some("cursor-1500"));
    assert_eq!(saved.recent_sequences.len(), MAX_PERSISTENT_WINDOW);
    assert_eq!(
        saved.recent_sequences.front().copied(),
        Some(1_500 - MAX_PERSISTENT_WINDOW as u64 + 1)
    );
    assert_eq!(saved.recent_sequences.back().copied(), Some(1_500));
    assert!(saved.has_committed_sequence(1));
    assert!(saved.has_committed_sequence(1_500));
    assert!(!saved.has_committed_sequence(1_501));
    assert!(saved.has_committed_cursor("cursor-1500"));
    assert!(!saved.has_committed_cursor("cursor-1499"));

    let encoded = serde_json::to_vec(saved).unwrap();
    assert!(
        encoded.len() < 2048,
        "bounded checkpoint unexpectedly grew to {} bytes",
        encoded.len()
    );

    let debug_text = format!("{saved:?}");
    assert!(
        debug_text.contains("<redacted>") && !debug_text.contains("cursor-1500"),
        "cursor must be redacted from Debug output: {debug_text}"
    );
}

#[test]
fn checkpointed_timer_persists_state_and_resumes_sequence_and_overdue_deadline() {
    let cwd = tempfile::tempdir().unwrap();
    let registry = Registry::default();
    let store = Arc::new(MemoryGraphStore::default());

    // First run emits at least two ticks and persists sequence + wall-clock deadline.
    let first_cancel = Arc::new(AtomicBool::new(false));
    let first_worker = {
        let plan = timer_plan("timer_checkpoint", 50);
        let registry = registry.clone();
        let options = run_options(cwd.path());
        let cancelled = Arc::clone(&first_cancel);
        let store = Arc::clone(&store);
        thread::spawn(move || {
            graph::run_checkpointed(plan, &registry, &options, cancelled, store, false)
        })
    };
    wait_for_sequence(store.as_ref(), "ticker", 2, Duration::from_secs(10));
    first_cancel.store(true, Ordering::SeqCst);
    let _ = first_worker.join().unwrap();

    let after_first = store.load().unwrap();
    let saved = after_first.persistent.get("ticker").unwrap().clone();
    assert_eq!(saved.kind, PersistentNodeKind::Timer);
    assert!(saved.last_sequence >= 2, "{saved:?}");
    assert_eq!(saved.events_processed, saved.last_sequence);
    assert!(saved.last_tick_ms.is_some(), "{saved:?}");
    assert!(saved.next_due_ms.is_some(), "{saved:?}");
    assert!(after_first.completed.is_empty());

    // Seed an overdue deadline on a long 60-second timer: on resume it must
    // fire immediately (not sleep 60s) and continue the tick sequence from 5 -> 6.
    let resume_store = Arc::new(MemoryGraphStore::default());
    let mut overdue = PersistentNodeCheckpoint::new("ticker", PersistentNodeKind::Timer);
    overdue.record_tick(5, 1, 2);
    resume_store.record_persistent(overdue).unwrap();

    let resume_cancel = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let resume_worker = {
        let plan = timer_plan("timer_overdue_resume", 60_000);
        let registry = registry.clone();
        let options = run_options(cwd.path());
        let cancelled = Arc::clone(&resume_cancel);
        let store = Arc::clone(&resume_store);
        thread::spawn(move || {
            graph::run_checkpointed(plan, &registry, &options, cancelled, store, false)
        })
    };
    wait_for_sequence(resume_store.as_ref(), "ticker", 6, Duration::from_secs(3));
    let elapsed = started.elapsed();
    resume_cancel.store(true, Ordering::SeqCst);
    let _ = resume_worker.join().unwrap();

    assert!(
        elapsed < Duration::from_secs(3),
        "overdue timer did not fire promptly on resume: {elapsed:?}"
    );
    let resumed = resume_store.load().unwrap().persistent["ticker"].clone();
    assert_eq!(resumed.last_sequence, 6);
    assert_eq!(resumed.events_processed, 2);
    assert!(resumed.next_due_ms.unwrap() > 2);
}

#[cfg(unix)]
#[test]
fn checkpointed_native_stream_skips_already_committed_sequences_on_resume() {
    let cwd = tempfile::tempdir().unwrap();
    let manifest = r#"{"name":"seq.records","binary":"/usr/bin/printf","arguments":[{"literal":"{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n{\"n\":5}\n"}],"contract":{"version":1,"output":{"type":"record","encoding":"json","fields":{"n":{"type":"integer"}},"required":["n"]}}}"#;
    let registry = Registry::from_sources(&[manifest]).unwrap();
    let source =
        "graph stream_resume\nstream from seq.records as records\nshow each line\nend graph\n";
    let plan = graph::parse(source, &registry).unwrap();

    let store = Arc::new(MemoryGraphStore::default());
    let mut prior = PersistentNodeCheckpoint::new("records", PersistentNodeKind::NativeStream);
    for seq in 1..=3 {
        prior.record_event(seq, None);
    }
    store.record_persistent(prior).unwrap();

    let result = graph::run_checkpointed(
        plan,
        &registry,
        &run_options(cwd.path()),
        Arc::new(AtomicBool::new(false)),
        store.clone(),
        false,
    )
    .unwrap();

    let emitted: Vec<i64> = result
        .outputs
        .iter()
        .filter(|event| event.port.node == "records" && event.port.port == "stdout")
        .filter_map(|event| match &event.payload {
            graph::PortValue::Value(flow::ast::Value::Record(fields)) => match fields.get("n") {
                Some(flow::ast::Value::Integer(n)) => Some(*n),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(emitted, vec![4, 5], "sequences 1..=3 must be skipped");

    let saved = store.load().unwrap().persistent["records"].clone();
    assert_eq!(saved.last_sequence, 5);
    assert_eq!(saved.events_processed, 5);
    assert_eq!(saved.recent_sequences.len(), 5);
}

#[test]
fn on_disk_graph_journal_persists_bounded_persistent_checkpoints_and_rejects_huge_cursor() {
    let cwd = tempfile::tempdir().unwrap();
    let checkpoint_dir = cwd.path().join("cp");
    let registry = Registry::default();
    let plan = timer_plan("disk_persistent", 1_000);
    let identity = graph::checkpoint_identity(&plan, cwd.path()).unwrap();

    {
        let store =
            graph::open_checkpoint_directory(&checkpoint_dir, false, &identity, &registry).unwrap();
        let mut cp = PersistentNodeCheckpoint::new("ticker", PersistentNodeKind::RemoteEvent);
        for seq in 1..=1_200u64 {
            cp.record_event(seq, Some(format!("c-{seq}")));
            store.record_persistent(cp.clone()).unwrap();
        }
        let mut oversized = cp.clone();
        oversized.last_cursor = Some("x".repeat(MAX_PERSISTENT_CURSOR_BYTES + 1));
        assert!(store.record_persistent(oversized).is_err());
    }

    let journal_bytes = fs::metadata(checkpoint_dir.join("journal.json"))
        .unwrap()
        .len();
    assert!(
        journal_bytes < 8 * 1024,
        "journal.json grew unexpectedly to {journal_bytes} bytes after 1,200 commits"
    );
    assert!(
        !checkpoint_dir.join("graph.jsonl").exists(),
        "persistent updates must not append unboundedly to graph.jsonl"
    );

    let reopened =
        graph::open_checkpoint_directory(&checkpoint_dir, true, &identity, &registry).unwrap();
    let loaded = reopened.load().unwrap();
    let saved = loaded.persistent.get("ticker").unwrap();
    assert_eq!(saved.kind, PersistentNodeKind::RemoteEvent);
    assert_eq!(saved.last_sequence, 1_200);
    assert_eq!(saved.events_processed, 1_200);
    assert_eq!(saved.last_cursor.as_deref(), Some("c-1200"));
    assert_eq!(saved.recent_sequences.len(), MAX_PERSISTENT_WINDOW);
}

#[test]
fn recorded_output_preserves_remote_metadata_and_checkpoint_refusal_allows_persistent_nodes() {
    let recorded = RecordedOutput {
        port: "events".into(),
        payload: graph::PortValue::Value(flow::ast::Value::Integer(42)),
        sensitivity: SensitivitySet::empty(),
        remote: Some(RemoteEventMetadata {
            event: "item.created".into(),
            cursor: Some("cur-42".into()),
            duplicate_cursor: false,
        }),
    };
    let json = serde_json::to_string(&recorded).unwrap();
    let round_trip: RecordedOutput = serde_json::from_str(&json).unwrap();
    assert_eq!(round_trip, recorded);

    let plain = RecordedOutput {
        remote: None,
        ..recorded
    };
    assert!(
        !serde_json::to_string(&plain).unwrap().contains("remote"),
        "absent remote metadata must be omitted for backwards compatibility"
    );

    let registry = Registry::default();
    let modules = ProgramModuleSession::preload_invocations(&registry, std::iter::empty()).unwrap();
    let mut plan = GraphPlan::new("persistent_kinds");
    plan.add_node(GraphNode {
        id: "t".into(),
        kind: GraphNodeKind::Timer { interval_ms: 100 },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events: BTreeMap::from([("tick".into(), PortSchema::events(integer_schema()))]),
        line: None,
    })
    .unwrap();
    plan.add_node(GraphNode {
        id: "l".into(),
        kind: GraphNodeKind::Listener {
            source: ListenSource::Stdin,
            binding: "line".into(),
        },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events: BTreeMap::new(),
        line: None,
    })
    .unwrap();
    plan.add_node(GraphNode {
        id: "r".into(),
        kind: GraphNodeKind::Renderer {
            backend: "test".into(),
        },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events: BTreeMap::new(),
        line: None,
    })
    .unwrap();
    assert!(plan.checkpoint_refusal(&registry, &modules).is_ok());

    plan.add_node(GraphNode {
        id: "z".into(),
        kind: GraphNodeKind::Zip,
        inputs: BTreeMap::new(),
        outputs: BTreeMap::new(),
        events: BTreeMap::new(),
        line: None,
    })
    .unwrap();
    let err = plan.checkpoint_refusal(&registry, &modules).unwrap_err();
    assert!(format!("{err:#}").contains("zip"), "{err:#}");
}
