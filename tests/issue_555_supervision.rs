#![cfg(feature = "graph")]

use anyhow::{bail, Result};
use flow::ast::Value;
use flow::contracts::{OutputType, ValueSchema};
use flow::graph::{
    GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan, GraphRunOptions,
    GraphSession, NodeIo, PortSchema, PortValue,
};
use flow::manifest::Registry;
use flow::runtime::{run_service_with_cancellation, RunOptions, ServiceLimits};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn int_schema() -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Integer,
        nullable: false,
        enum_values: None,
        single_line: false,
        minimum: None,
        fields: BTreeMap::new(),
        required: Vec::new(),
        items: None,
        pattern: None,
    }
}

fn source_node(id: &str) -> GraphNode {
    GraphNode {
        id: id.into(),
        kind: GraphNodeKind::Renderer {
            backend: "mock".into(),
        },
        inputs: BTreeMap::new(),
        outputs: BTreeMap::from([("out".into(), PortSchema::records(int_schema()))]),
        events: BTreeMap::new(),
        line: None,
    }
}

struct FlakyAndHealthyExecutor {
    flaky_attempts: Arc<AtomicUsize>,
    fail_first: usize,
    healthy_count: i64,
}

impl GraphExecutor for FlakyAndHealthyExecutor {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, _: &GraphContext) -> Result<()> {
        match node.id.as_str() {
            "flaky" => {
                let attempt = self.flaky_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                if attempt <= self.fail_first {
                    bail!("transient flaky failure #{attempt}");
                }
                io.emit("out", PortValue::Value(Value::Integer(attempt as i64)))?;
                Ok(())
            }
            "healthy" => {
                for index in 1..=self.healthy_count {
                    thread::sleep(Duration::from_millis(5));
                    io.emit("out", PortValue::Value(Value::Integer(100 + index)))?;
                }
                Ok(())
            }
            other => bail!("unexpected node {other:?}"),
        }
    }
}

#[test]
fn supervised_graph_node_recovers_after_transient_failures_while_sibling_runs() {
    let mut plan = GraphPlan::new("supervised_recovery");
    plan.add_node(source_node("flaky")).unwrap();
    plan.add_node(source_node("healthy")).unwrap();

    let transitions = Arc::new(Mutex::new(
        Vec::<(String, String, u32, Option<String>)>::new(),
    ));
    let observer_transitions = Arc::clone(&transitions);
    let options = GraphRunOptions::default()
        .with_node_restart_policy(
            "flaky",
            3,
            Duration::from_secs(30),
            Duration::from_millis(5),
            Duration::from_millis(20),
            false,
            false,
        )
        .with_node_health_callback(move |node_id, state, restarts, last_error| {
            observer_transitions.lock().unwrap().push((
                node_id.to_owned(),
                state.to_owned(),
                restarts,
                last_error.map(str::to_owned),
            ));
        });

    let attempts = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(FlakyAndHealthyExecutor {
        flaky_attempts: Arc::clone(&attempts),
        fail_first: 2,
        healthy_count: 3,
    });
    let mut session = GraphSession::start(plan, executor, options).unwrap();
    let mut values = Vec::new();
    while let Some(event) = session.recv_output().unwrap() {
        let PortValue::Value(Value::Integer(value)) = event.payload else {
            panic!("expected integer payload");
        };
        values.push(value);
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(session.node_restart_count("flaky"), Some(2));
    assert_eq!(session.node_health_state_name("flaky"), Some("stopped"));
    assert_eq!(session.node_restart_count("healthy"), Some(0));
    assert_eq!(session.node_health_state_name("healthy"), Some("stopped"));
    assert!(session
        .node_last_error("flaky")
        .unwrap_or_default()
        .contains("transient flaky failure #2"));
    assert!(values.contains(&3), "expected recovered event: {values:?}");
    assert!(values.contains(&101) && values.contains(&102) && values.contains(&103));
    session.cancel_and_join().unwrap();

    let history = transitions.lock().unwrap();
    assert!(
        history.iter().any(|(id, state, restarts, _)| id == "flaky"
            && state == "restarting"
            && *restarts == 1),
        "expected first restarting transition: {history:?}"
    );
    assert!(
        history.iter().any(|(id, state, restarts, _)| id == "flaky"
            && state == "restarting"
            && *restarts == 2),
        "expected second restarting transition: {history:?}"
    );
    assert!(
        history
            .iter()
            .any(|(id, state, _, _)| id == "flaky" && state == "degraded"),
        "expected degraded transition after restart: {history:?}"
    );
}

#[test]
fn supervised_graph_node_exhausting_budget_stops_while_siblings_keep_delivering() {
    let mut plan = GraphPlan::new("supervised_isolation");
    plan.add_node(source_node("flaky")).unwrap();
    plan.add_node(source_node("healthy")).unwrap();

    let options = GraphRunOptions::default().with_node_restart_policy(
        "flaky",
        2,
        Duration::from_secs(30),
        Duration::from_millis(5),
        Duration::from_millis(15),
        false,
        false,
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(FlakyAndHealthyExecutor {
        flaky_attempts: Arc::clone(&attempts),
        fail_first: usize::MAX,
        healthy_count: 5,
    });
    let mut session = GraphSession::start(plan, executor, options).unwrap();
    let mut values = Vec::new();
    while let Some(event) = session.recv_output().unwrap() {
        let PortValue::Value(Value::Integer(value)) = event.payload else {
            panic!("expected integer payload");
        };
        values.push(value);
    }
    session.cancel_and_join().unwrap();

    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(session.node_restart_count("flaky"), Some(2));
    assert_eq!(session.node_health_state_name("flaky"), Some("escalated"));
    let error = session.node_last_error("flaky").unwrap();
    assert!(error.contains("2 restart(s)"), "{error}");
    assert_eq!(values, vec![101, 102, 103, 104, 105]);
}

#[test]
fn supervised_graph_node_can_escalate_exhaustion_to_stop_graph() {
    let mut plan = GraphPlan::new("supervised_escalation");
    plan.add_node(source_node("flaky")).unwrap();
    plan.add_node(source_node("healthy")).unwrap();

    let options = GraphRunOptions::default().with_node_restart_policy(
        "flaky",
        2,
        Duration::from_secs(30),
        Duration::from_millis(5),
        Duration::from_millis(10),
        false,
        true,
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(FlakyAndHealthyExecutor {
        flaky_attempts: Arc::clone(&attempts),
        fail_first: usize::MAX,
        healthy_count: 10,
    });
    let session = GraphSession::start(plan, executor, options).unwrap();
    let error = session.run_to_completion().unwrap_err().to_string();
    assert!(error.contains("2 restart(s)"), "{error}");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[test]
fn supervised_graph_node_cancels_promptly_during_restart_backoff() {
    let mut plan = GraphPlan::new("supervised_cancel_backoff");
    plan.add_node(source_node("flaky")).unwrap();

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancelled);
    let options = GraphRunOptions {
        cancelled,
        ..GraphRunOptions::default()
    }
    .with_node_restart_policy(
        "flaky",
        5,
        Duration::from_secs(60),
        Duration::from_secs(5),
        Duration::from_secs(5),
        false,
        false,
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(FlakyAndHealthyExecutor {
        flaky_attempts: Arc::clone(&attempts),
        fail_first: usize::MAX,
        healthy_count: 0,
    });
    let mut session = GraphSession::start(plan, executor, options).unwrap();
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        cancel_worker.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let result = session.recv_output();
    cancel_thread.join().unwrap();
    assert!(result.is_err(), "expected cancellation error");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation blocked on node restart backoff"
    );
    let _ = session.cancel_and_join();
    assert_eq!(session.node_health_state_name("flaky"), Some("stopped"));
    assert_eq!(session.node_restart_count("flaky"), Some(1));
}

#[test]
fn graph_admission_rejects_invalid_or_unknown_node_restart_policies() {
    let mut plan = GraphPlan::new("invalid_policy");
    plan.add_node(source_node("known")).unwrap();

    let executor = Arc::new(FlakyAndHealthyExecutor {
        flaky_attempts: Arc::new(AtomicUsize::new(0)),
        fail_first: 0,
        healthy_count: 0,
    });

    let zero_window = GraphRunOptions::default().with_node_restart_policy(
        "known",
        1,
        Duration::ZERO,
        Duration::from_millis(1),
        Duration::from_millis(10),
        false,
        false,
    );
    assert!(GraphSession::start(plan.clone(), executor.clone(), zero_window).is_err());

    let inverted_backoff = GraphRunOptions::default().with_node_restart_policy(
        "known",
        1,
        Duration::from_secs(10),
        Duration::from_millis(50),
        Duration::from_millis(10),
        false,
        false,
    );
    assert!(GraphSession::start(plan.clone(), executor.clone(), inverted_backoff).is_err());

    let unknown_node = GraphRunOptions::default().with_node_restart_policy(
        "missing",
        1,
        Duration::from_secs(10),
        Duration::from_millis(1),
        Duration::from_millis(10),
        false,
        false,
    );
    assert!(GraphSession::start(plan, executor, unknown_node).is_err());
}

#[test]
fn unsupervised_graph_node_preserves_fail_fast_teardown() {
    let mut plan = GraphPlan::new("unsupervised_fail");
    plan.add_node(source_node("flaky")).unwrap();
    plan.add_node(source_node("healthy")).unwrap();

    let attempts = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(FlakyAndHealthyExecutor {
        flaky_attempts: Arc::clone(&attempts),
        fail_first: 1,
        healthy_count: 100,
    });
    let session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
    let error = session.run_to_completion().unwrap_err().to_string();
    assert!(error.contains("transient flaky failure #1"), "{error}");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[cfg(unix)]
#[test]
fn default_service_still_stops_on_first_handler_failure_and_producer_exit() {
    let directory = tempfile::tempdir().unwrap();
    let failing_handler = flow::parser::parse(
        "every 1 millisecond\n  run \"sh\" with arguments [\"-c\", \"exit 9\"]\n",
    )
    .unwrap();
    let options = RunOptions {
        max_output_bytes: 1024,
        total_timeout: Some(Duration::from_secs(5)),
        ..RunOptions::new(directory.path().to_owned())
    };
    let handler_err = run_service_with_cancellation(
        &failing_handler,
        &Registry::default(),
        &options,
        &ServiceLimits {
            max_runs: Some(3),
            max_record_bytes: 1024,
        },
        |_, _| Ok(()),
    );
    assert!(handler_err.is_err());

    let manifest = serde_json::json!({
        "name": "test.unsupervised_producer",
        "binary": "/bin/sh",
        "parameters": {},
        "arguments": [{"literal": "-c"}, {"literal": "exit 7"}],
        "contract": {
            "version": 1,
            "output": {"type": "bytes", "encoding": "raw"}
        }
    });
    let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
    let failing_listener = flow::parser::parse(
        "listen to test.unsupervised_producer\nwhenever a line arrives as event\n  then encode event as json\n",
    )
    .unwrap();
    let listener_err = run_service_with_cancellation(
        &failing_listener,
        &registry,
        &options,
        &ServiceLimits {
            max_runs: None,
            max_record_bytes: 1024,
        },
        |_, _| Ok(()),
    );
    let message = format!("{:#}", listener_err.err().expect("expected listener error"));
    assert!(message.contains("listener failed"), "{message}");
}
