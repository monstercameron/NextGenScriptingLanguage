#![cfg(feature = "graph")]

use anyhow::Result;
use flow::ast::Value;
use flow::contracts::{OutputType, PortDelivery};
use flow::graph::{
    BufferPolicy, EdgeSpec, GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan,
    GraphRunOptions, GraphSession, NodeIo, PortRef, PortSchema, PortValue, RuntimeGraphExecutor,
    ValueSchema,
};
use flow::manifest::Registry;
use flow::modules::ProgramModuleSession;
use flow::runtime::RunOptions;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn schema(kind: &str) -> ValueSchema {
    serde_json::from_value(serde_json::json!({ "type": kind })).unwrap()
}

fn zip_node(input_names: [&str; 2]) -> GraphNode {
    GraphNode {
        id: "zip".into(),
        kind: GraphNodeKind::Zip,
        inputs: input_names
            .iter()
            .map(|name| (name.to_string(), PortSchema::records(schema("json"))))
            .collect::<BTreeMap<_, _>>(),
        outputs: BTreeMap::from([(
            "pairs".into(),
            PortSchema::records(
                serde_json::from_value(serde_json::json!({
                    "type": "list",
                    "items": { "type": "json" }
                }))
                .unwrap(),
            ),
        )]),
        events: BTreeMap::new(),
        line: None,
    }
}

fn plan_with(node: GraphNode) -> GraphPlan {
    let mut plan = GraphPlan::new("zip_check");
    plan.add_node(node).unwrap();
    plan
}

#[test]
fn zip_with_unbound_inputs_is_refused_at_check() {
    let plan = plan_with(zip_node(["left", "right"]));
    let error = plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("zip node \"zip\" input \"left\" must be fed by exactly one edge"),
        "unexpected error: {error}"
    );
}

#[test]
fn zip_with_wrong_port_names_is_refused_at_check() {
    let plan = plan_with(zip_node(["a", "b"]));
    let error = plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("must declare inputs left and right, output pairs, and no events"),
        "unexpected error: {error}"
    );
}

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn open(&self) {
        let mut open = self.open.lock().unwrap();
        *open = true;
        self.changed.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let mut open = self.open.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !*open {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, result) = self.changed.wait_timeout(open, remaining).unwrap();
            open = guard;
            if result.timed_out() && !*open {
                return false;
            }
        }
        true
    }
}

type Behaviour = dyn Fn(&GraphNode, &mut NodeIo) -> Result<()> + Send + Sync;

struct CombinatorExecutor {
    runtime: RuntimeGraphExecutor,
    scripted: BTreeMap<String, Box<Behaviour>>,
}

impl CombinatorExecutor {
    fn new(scripted: BTreeMap<String, Box<Behaviour>>) -> Self {
        Self {
            runtime: RuntimeGraphExecutor::new(
                Registry::default(),
                RunOptions::new(std::env::temp_dir()),
            ),
            scripted,
        }
    }
}

impl GraphExecutor for CombinatorExecutor {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, context: &GraphContext) -> Result<()> {
        if let Some(behaviour) = self.scripted.get(&node.id) {
            behaviour(node, io)
        } else {
            self.runtime.execute(node, io, context)
        }
    }
}

fn record_schema(fields: BTreeMap<String, ValueSchema>, required: Vec<&str>) -> ValueSchema {
    ValueSchema {
        min_items: None,
        scalar_only: false,
        additional_properties: None,
        min_properties: None,
        max_properties: None,
        nonempty: false,
        kind: OutputType::Record,
        nullable: false,
        items: None,
        fields,
        required: required.into_iter().map(str::to_owned).collect(),
        enum_values: None,
        single_line: false,
        minimum: None,
        pattern: None,
    }
}

fn source_node(id: &str, port: &str, port_schema: PortSchema) -> GraphNode {
    let (outputs, events) = match port_schema.delivery {
        PortDelivery::Events => (
            BTreeMap::new(),
            BTreeMap::from([(port.to_owned(), port_schema)]),
        ),
        _ => (
            BTreeMap::from([(port.to_owned(), port_schema)]),
            BTreeMap::new(),
        ),
    };
    GraphNode {
        id: id.into(),
        kind: GraphNodeKind::Renderer {
            backend: "test.source".into(),
        },
        inputs: BTreeMap::new(),
        outputs,
        events,
        line: None,
    }
}

fn latest_of_node(inputs: BTreeMap<String, PortSchema>, output: PortSchema) -> GraphNode {
    GraphNode {
        id: "latest".into(),
        kind: GraphNodeKind::LatestOf,
        inputs,
        outputs: BTreeMap::from([("latest".into(), output)]),
        events: BTreeMap::new(),
        line: None,
    }
}

fn keyed_join_node(
    key_pointer: &str,
    max_pending_per_side: usize,
    left: PortSchema,
    right: PortSchema,
    output: PortSchema,
) -> GraphNode {
    GraphNode {
        id: "join".into(),
        kind: GraphNodeKind::KeyedJoin {
            key_pointer: key_pointer.into(),
            max_pending_per_side,
        },
        inputs: BTreeMap::from([("left".into(), left), ("right".into(), right)]),
        outputs: BTreeMap::from([("joined".into(), output)]),
        events: BTreeMap::new(),
        line: None,
    }
}

fn edge(from_node: &str, from_port: &str, to_node: &str, to_port: &str) -> EdgeSpec {
    EdgeSpec {
        from: PortRef::new(from_node, from_port),
        to: PortRef::new(to_node, to_port),
        capacity: 16,
        policy: BufferPolicy::Lossless,
        line: None,
    }
}

fn rec(entries: Vec<(&str, Value)>) -> Value {
    Value::Record(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}

#[test]
fn latest_of_with_unbound_input_is_refused_at_check() {
    let plan = plan_with(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(schema("json")),
    ));
    let error = plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("latest_of node \"latest\" input \"a\" must be fed by at least one edge"),
        "unexpected error: {error}"
    );
}

#[test]
fn latest_of_with_wrong_output_or_events_is_refused_at_check() {
    let mut node = latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(schema("json")),
    );
    node.outputs = BTreeMap::from([("wrong".into(), PortSchema::records(schema("json")))]);
    let error = plan_with(node)
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("must declare output latest and no events"),
        "unexpected error: {error}"
    );
}

#[test]
fn latest_of_with_single_delivery_or_bytes_input_is_refused_at_check() {
    let mut plan = GraphPlan::new("latest_single_delivery");
    plan.add_node(source_node(
        "sa",
        "out",
        PortSchema::single(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sb",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::single(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sa", "out", "latest", "a"));
    plan.add_edge(edge("sb", "out", "latest", "b"));
    let error = plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("must use records or events delivery"),
        "unexpected error: {error}"
    );

    let mut bytes_plan = GraphPlan::new("latest_bytes_input");
    bytes_plan
        .add_node(source_node(
            "sa",
            "out",
            PortSchema::events(schema("bytes")),
        ))
        .unwrap();
    bytes_plan
        .add_node(source_node(
            "sb",
            "out",
            PortSchema::records(schema("text")),
        ))
        .unwrap();
    bytes_plan
        .add_node(latest_of_node(
            BTreeMap::from([
                ("a".into(), PortSchema::events(schema("bytes"))),
                ("b".into(), PortSchema::records(schema("text"))),
            ]),
            PortSchema::records(schema("json")),
        ))
        .unwrap();
    bytes_plan.add_edge(edge("sa", "out", "latest", "a"));
    bytes_plan.add_edge(edge("sb", "out", "latest", "b"));
    let error = bytes_plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("cannot carry bytes"),
        "unexpected error: {error}"
    );
}

#[test]
fn latest_of_with_incompatible_record_schema_or_optional_required_is_refused_at_check() {
    let mut plan = GraphPlan::new("latest_bad_schema");
    plan.add_node(source_node(
        "sa",
        "out",
        PortSchema::records(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sb",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(record_schema(
            BTreeMap::from([("a".into(), schema("text")), ("b".into(), schema("text"))]),
            vec!["a", "b"],
        )),
    ))
    .unwrap();
    plan.add_edge(edge("sa", "out", "latest", "a"));
    plan.add_edge(edge("sb", "out", "latest", "b"));
    let error = plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(error.contains("incompatible"), "unexpected error: {error}");

    let mut req_a = PortSchema::records(schema("integer"));
    req_a.required = true;
    let mut opt_plan = GraphPlan::new("latest_opt_required");
    opt_plan
        .add_node(source_node(
            "sa",
            "out",
            PortSchema::records(schema("integer")),
        ))
        .unwrap();
    opt_plan
        .add_node(source_node(
            "sb",
            "out",
            PortSchema::records(schema("text")),
        ))
        .unwrap();
    opt_plan
        .add_node(latest_of_node(
            BTreeMap::from([
                ("a".into(), req_a),
                ("b".into(), PortSchema::records(schema("text"))),
            ]),
            PortSchema::records(record_schema(
                BTreeMap::from([
                    ("a".into(), schema("integer")),
                    ("b".into(), schema("text")),
                ]),
                vec!["a", "b"],
            )),
        ))
        .unwrap();
    opt_plan.add_edge(edge("sa", "out", "latest", "a"));
    opt_plan.add_edge(edge("sb", "out", "latest", "b"));
    let error = opt_plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("requires optional input \"b\""),
        "unexpected error: {error}"
    );
}

#[test]
fn latest_of_accepts_mixed_events_and_records_and_refuses_checkpointing() {
    let mut plan = GraphPlan::new("latest_mixed");
    plan.add_node(source_node(
        "ticks",
        "tick",
        PortSchema::events(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "lines",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("tick".into(), PortSchema::events(schema("integer"))),
            ("line".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(record_schema(
            BTreeMap::from([
                ("tick".into(), schema("integer")),
                ("line".into(), schema("text")),
            ]),
            vec!["tick", "line"],
        )),
    ))
    .unwrap();
    plan.add_edge(edge("ticks", "tick", "latest", "tick"));
    plan.add_edge(edge("lines", "out", "latest", "line"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let registry = Registry::default();
    let modules = ProgramModuleSession::preload_invocations(&registry, std::iter::empty()).unwrap();
    let err = plan.checkpoint_refusal(&registry, &modules).unwrap_err();
    assert!(format!("{err:#}").contains("latest_of"), "{err:#}");
}

#[test]
fn latest_of_cycle_is_refused_at_check() {
    let mut plan = GraphPlan::new("latest_cycle");
    plan.add_node(source_node(
        "src",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("json"))),
            ("b".into(), PortSchema::records(schema("json"))),
        ]),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("src", "out", "latest", "a"));
    plan.add_edge(edge("latest", "latest", "latest", "b"));
    let error = plan
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("graph_cycle_requires_seed"),
        "unexpected error: {error}"
    );
}

#[test]
fn latest_of_holds_back_emissions_until_initial_barrier_is_met() {
    let mut plan = GraphPlan::new("latest_barrier_eof");
    plan.add_node(source_node(
        "sa",
        "out",
        PortSchema::records(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sb",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sa", "out", "latest", "a"));
    plan.add_edge(edge("sb", "out", "latest", "b"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sa".into(),
            Box::new(|_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(Value::Integer(1)))?;
                io.emit("out", PortValue::Value(Value::Integer(2)))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sb".into(),
            Box::new(|_node: &GraphNode, _io: &mut NodeIo| Ok(())) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
    assert!(
        session.recv_output().unwrap().is_none(),
        "no record may emit before every required input has produced at least one value"
    );
    session.cancel_and_join().unwrap();
}

#[test]
fn latest_of_emits_interleaved_updates_and_exits_cleanly_at_eof() {
    let mut plan = GraphPlan::new("latest_interleaved");
    plan.add_node(source_node(
        "sa",
        "out",
        PortSchema::records(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sb",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sa", "out", "latest", "a"));
    plan.add_edge(edge("sb", "out", "latest", "b"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let gate_a2 = Arc::new(Gate::default());
    let gate_b2 = Arc::new(Gate::default());
    let gate_a_close = Arc::new(Gate::default());
    let a2 = Arc::clone(&gate_a2);
    let a_close = Arc::clone(&gate_a_close);
    let b2 = Arc::clone(&gate_b2);

    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sa".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(Value::Integer(1)))?;
                assert!(a2.wait(Duration::from_secs(5)));
                io.emit("out", PortValue::Value(Value::Integer(2)))?;
                assert!(a_close.wait(Duration::from_secs(5)));
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sb".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(Value::String("x".into())))?;
                assert!(b2.wait(Duration::from_secs(5)));
                io.emit("out", PortValue::Value(Value::String("y".into())))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();

    let first = session
        .recv_output()
        .unwrap()
        .expect("first combined record");
    assert_eq!(
        first.payload,
        PortValue::Value(rec(vec![
            ("a", Value::Integer(1)),
            ("b", Value::String("x".into())),
        ]))
    );

    gate_a2.open();
    let second = session
        .recv_output()
        .unwrap()
        .expect("second combined record");
    assert_eq!(
        second.payload,
        PortValue::Value(rec(vec![
            ("a", Value::Integer(2)),
            ("b", Value::String("x".into())),
        ]))
    );

    gate_b2.open();
    let third = session
        .recv_output()
        .unwrap()
        .expect("third combined record");
    assert_eq!(
        third.payload,
        PortValue::Value(rec(vec![
            ("a", Value::Integer(2)),
            ("b", Value::String("y".into())),
        ]))
    );

    gate_a_close.open();
    assert!(session.recv_output().unwrap().is_none());
    session.cancel_and_join().unwrap();
}

#[test]
fn latest_of_with_required_and_optional_inputs_emits_once_required_arrives() {
    let mut req_a = PortSchema::records(schema("integer"));
    req_a.required = true;
    let opt_b = PortSchema::records(schema("text"));

    let mut plan = GraphPlan::new("latest_required_optional");
    plan.add_node(source_node(
        "sa",
        "out",
        PortSchema::records(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sb",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([("a".into(), req_a), ("b".into(), opt_b)]),
        PortSchema::records(record_schema(
            BTreeMap::from([
                ("a".into(), schema("integer")),
                ("b".into(), schema("text")),
            ]),
            vec!["a"],
        )),
    ))
    .unwrap();
    plan.add_edge(edge("sa", "out", "latest", "a"));
    plan.add_edge(edge("sb", "out", "latest", "b"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let gate_b = Arc::new(Gate::default());
    let gate_a2 = Arc::new(Gate::default());
    let gb = Arc::clone(&gate_b);
    let ga2 = Arc::clone(&gate_a2);

    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sa".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(Value::Integer(10)))?;
                assert!(ga2.wait(Duration::from_secs(5)));
                io.emit("out", PortValue::Value(Value::Integer(20)))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sb".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                assert!(gb.wait(Duration::from_secs(5)));
                io.emit("out", PortValue::Value(Value::String("ok".into())))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();

    let first = session.recv_output().unwrap().expect("required-only emit");
    assert_eq!(
        first.payload,
        PortValue::Value(rec(vec![("a", Value::Integer(10))]))
    );

    gate_b.open();
    let second = session.recv_output().unwrap().expect("with optional emit");
    assert_eq!(
        second.payload,
        PortValue::Value(rec(vec![
            ("a", Value::Integer(10)),
            ("b", Value::String("ok".into())),
        ]))
    );

    gate_a2.open();
    let third = session
        .recv_output()
        .unwrap()
        .expect("updated required emit");
    assert_eq!(
        third.payload,
        PortValue::Value(rec(vec![
            ("a", Value::Integer(20)),
            ("b", Value::String("ok".into())),
        ]))
    );

    assert!(session.recv_output().unwrap().is_none());
    session.cancel_and_join().unwrap();
}

#[test]
fn latest_of_stops_promptly_on_cancellation() {
    let mut plan = GraphPlan::new("latest_cancel");
    plan.add_node(source_node(
        "sa",
        "out",
        PortSchema::records(schema("integer")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sb",
        "out",
        PortSchema::records(schema("text")),
    ))
    .unwrap();
    plan.add_node(latest_of_node(
        BTreeMap::from([
            ("a".into(), PortSchema::records(schema("integer"))),
            ("b".into(), PortSchema::records(schema("text"))),
        ]),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sa", "out", "latest", "a"));
    plan.add_edge(edge("sb", "out", "latest", "b"));

    let release = Arc::new(Gate::default());
    let ra = Arc::clone(&release);
    let rb = Arc::clone(&release);
    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sa".into(),
            Box::new(move |_node: &GraphNode, _io: &mut NodeIo| {
                ra.wait(Duration::from_secs(10));
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sb".into(),
            Box::new(move |_node: &GraphNode, _io: &mut NodeIo| {
                rb.wait(Duration::from_secs(10));
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
    session.cancel();
    release.open();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(session.cancel_and_join());
    });
    let outcome = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("latest_of did not stop promptly on cancellation");
    if let Err(err) = outcome {
        assert!(
            format!("{err:#}").to_ascii_lowercase().contains("cancel"),
            "unexpected error on latest_of cancel: {err:#}"
        );
    }
}

#[test]
fn keyed_join_with_invalid_pointer_or_limit_is_refused_at_check() {
    let rec_with_id = |kind: &str| {
        PortSchema::records(record_schema(
            BTreeMap::from([("id".into(), schema(kind))]),
            vec!["id"],
        ))
    };

    for (pointer, limit, expected) in [
        ("id", 4, "must be empty or begin with '/'"),
        ("/a~2b", 4, "invalid escape"),
        ("/id", 0, "must be in 1..="),
        ("/id", 65_537, "must be in 1..="),
    ] {
        let mut plan = GraphPlan::new("join_bad_config");
        plan.add_node(source_node("sl", "out", rec_with_id("text")))
            .unwrap();
        plan.add_node(source_node("sr", "out", rec_with_id("text")))
            .unwrap();
        plan.add_node(keyed_join_node(
            pointer,
            limit,
            rec_with_id("text"),
            rec_with_id("text"),
            PortSchema::records(schema("json")),
        ))
        .unwrap();
        plan.add_edge(edge("sl", "out", "join", "left"));
        plan.add_edge(edge("sr", "out", "join", "right"));
        let error = plan
            .validate_with_registry(&Registry::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(expected),
            "pointer={pointer:?} limit={limit}: unexpected error: {error}"
        );
    }
}

#[test]
fn keyed_join_with_unbound_or_mismatched_key_schema_is_refused_at_check() {
    let rec_with_id = |kind: &str| {
        PortSchema::records(record_schema(
            BTreeMap::from([("id".into(), schema(kind))]),
            vec!["id"],
        ))
    };

    let unbound = plan_with(keyed_join_node(
        "/id",
        8,
        rec_with_id("text"),
        rec_with_id("text"),
        PortSchema::records(schema("json")),
    ));
    let error = unbound
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("keyed_join node \"join\" input \"left\" must be fed by exactly one edge"),
        "unexpected error: {error}"
    );

    let mut mismatch = GraphPlan::new("join_key_mismatch");
    mismatch
        .add_node(source_node("sl", "out", rec_with_id("integer")))
        .unwrap();
    mismatch
        .add_node(source_node("sr", "out", rec_with_id("text")))
        .unwrap();
    mismatch
        .add_node(keyed_join_node(
            "/id",
            8,
            rec_with_id("integer"),
            rec_with_id("text"),
            PortSchema::records(schema("json")),
        ))
        .unwrap();
    mismatch.add_edge(edge("sl", "out", "join", "left"));
    mismatch.add_edge(edge("sr", "out", "join", "right"));
    let error = mismatch
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("key schemas at \"/id\" are incompatible"),
        "unexpected error: {error}"
    );

    let mut missing = GraphPlan::new("join_missing_field");
    missing
        .add_node(source_node("sl", "out", rec_with_id("text")))
        .unwrap();
    missing
        .add_node(source_node("sr", "out", rec_with_id("text")))
        .unwrap();
    missing
        .add_node(keyed_join_node(
            "/missing",
            8,
            rec_with_id("text"),
            rec_with_id("text"),
            PortSchema::records(schema("json")),
        ))
        .unwrap();
    missing.add_edge(edge("sl", "out", "join", "left"));
    missing.add_edge(edge("sr", "out", "join", "right"));
    let error = missing
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("undeclared record field \"missing\""),
        "unexpected error: {error}"
    );
}

#[test]
fn keyed_join_refuses_checkpointing_and_cycles() {
    let mut plan = GraphPlan::new("join_valid_and_cycle");
    plan.add_node(source_node(
        "sl",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sr",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(keyed_join_node(
        "/id",
        8,
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
        PortSchema::records(record_schema(
            BTreeMap::from([
                ("key".into(), schema("json")),
                ("left".into(), schema("json")),
                ("right".into(), schema("json")),
            ]),
            vec!["key", "left", "right"],
        )),
    ))
    .unwrap();
    plan.add_edge(edge("sl", "out", "join", "left"));
    plan.add_edge(edge("sr", "out", "join", "right"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let registry = Registry::default();
    let modules = ProgramModuleSession::preload_invocations(&registry, std::iter::empty()).unwrap();
    let err = plan.checkpoint_refusal(&registry, &modules).unwrap_err();
    assert!(format!("{err:#}").contains("keyed_join"), "{err:#}");

    let mut cycle = GraphPlan::new("join_cycle");
    cycle
        .add_node(source_node(
            "sl",
            "out",
            PortSchema::records(schema("json")),
        ))
        .unwrap();
    cycle
        .add_node(keyed_join_node(
            "/id",
            8,
            PortSchema::records(schema("json")),
            PortSchema::records(schema("json")),
            PortSchema::records(schema("json")),
        ))
        .unwrap();
    cycle.add_edge(edge("sl", "out", "join", "left"));
    cycle.add_edge(edge("join", "joined", "join", "right"));
    let error = cycle
        .validate_with_registry(&Registry::default())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("graph_cycle_requires_seed"),
        "unexpected error: {error}"
    );
}

#[test]
fn keyed_join_matches_out_of_order_and_duplicate_keys_fifo_then_eof() {
    let mut plan = GraphPlan::new("join_fifo");
    plan.add_node(source_node(
        "sl",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sr",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(keyed_join_node(
        "/id",
        4,
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sl", "out", "join", "left"));
    plan.add_edge(edge("sr", "out", "join", "right"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let gate_l_rest = Arc::new(Gate::default());
    let gate_r_dup2 = Arc::new(Gate::default());
    let gl = Arc::clone(&gate_l_rest);
    let gr = Arc::clone(&gate_r_dup2);

    let l_a1 = rec(vec![
        ("id", Value::String("a".into())),
        ("v", Value::Integer(1)),
    ]);
    let l_a2 = rec(vec![
        ("id", Value::String("a".into())),
        ("v", Value::Integer(2)),
    ]);
    let l_b3 = rec(vec![
        ("id", Value::String("b".into())),
        ("v", Value::Integer(3)),
    ]);
    let l_c9 = rec(vec![
        ("id", Value::String("c".into())),
        ("v", Value::Integer(9)),
    ]);
    let r_b10 = rec(vec![
        ("id", Value::String("b".into())),
        ("w", Value::Integer(10)),
    ]);
    let r_a20 = rec(vec![
        ("id", Value::String("a".into())),
        ("w", Value::Integer(20)),
    ]);
    let r_a21 = rec(vec![
        ("id", Value::String("a".into())),
        ("w", Value::Integer(21)),
    ]);

    let (l_a1_s, l_a2_s, l_b3_s, l_c9_s) = (l_a1.clone(), l_a2.clone(), l_b3.clone(), l_c9.clone());
    let (r_b10_s, r_a20_s, r_a21_s) = (r_b10.clone(), r_a20.clone(), r_a21.clone());

    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sl".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(l_a1_s.clone()))?;
                io.emit("out", PortValue::Value(l_a2_s.clone()))?;
                assert!(gl.wait(Duration::from_secs(5)));
                io.emit("out", PortValue::Value(l_b3_s.clone()))?;
                io.emit("out", PortValue::Value(l_c9_s.clone()))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sr".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(r_b10_s.clone()))?;
                io.emit("out", PortValue::Value(r_a20_s.clone()))?;
                assert!(gr.wait(Duration::from_secs(5)));
                io.emit("out", PortValue::Value(r_a21_s.clone()))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();

    let first = session.recv_output().unwrap().expect("first match");
    assert_eq!(
        first.payload,
        PortValue::Value(rec(vec![
            ("key", Value::String("a".into())),
            ("left", l_a1),
            ("right", r_a20),
        ]))
    );

    gate_r_dup2.open();
    let second = session.recv_output().unwrap().expect("second match");
    assert_eq!(
        second.payload,
        PortValue::Value(rec(vec![
            ("key", Value::String("a".into())),
            ("left", l_a2),
            ("right", r_a21),
        ]))
    );

    gate_l_rest.open();
    let third = session.recv_output().unwrap().expect("third match");
    assert_eq!(
        third.payload,
        PortValue::Value(rec(vec![
            ("key", Value::String("b".into())),
            ("left", l_b3),
            ("right", r_b10),
        ]))
    );

    assert!(
        session.recv_output().unwrap().is_none(),
        "unmatched surplus record must be discarded on EOF"
    );
    session.cancel_and_join().unwrap();
}

#[test]
fn keyed_join_supports_nested_escaped_json_pointer() {
    let mut plan = GraphPlan::new("join_escaped_pointer");
    plan.add_node(source_node(
        "sl",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sr",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(keyed_join_node(
        "/meta/a~1b",
        2,
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sl", "out", "join", "left"));
    plan.add_edge(edge("sr", "out", "join", "right"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let left_val = rec(vec![("meta", rec(vec![("a/b", Value::Integer(42))]))]);
    let right_val = rec(vec![
        ("meta", rec(vec![("a/b", Value::Integer(42))])),
        ("ok", Value::Bool(true)),
    ]);
    let ls = left_val.clone();
    let rs = right_val.clone();
    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sl".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(ls.clone()))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sr".into(),
            Box::new(move |_node: &GraphNode, io: &mut NodeIo| {
                io.emit("out", PortValue::Value(rs.clone()))?;
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
    let matched = session.recv_output().unwrap().expect("matched record");
    assert_eq!(
        matched.payload,
        PortValue::Value(rec(vec![
            ("key", Value::Integer(42)),
            ("left", left_val),
            ("right", right_val),
        ]))
    );
    assert!(session.recv_output().unwrap().is_none());
    session.cancel_and_join().unwrap();
}

#[test]
fn keyed_join_fails_closed_on_pending_overflow() {
    let mut plan = GraphPlan::new("join_overflow");
    plan.add_node(source_node(
        "sl",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sr",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(keyed_join_node(
        "/id",
        2,
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sl", "out", "join", "left"));
    plan.add_edge(edge("sr", "out", "join", "right"));
    plan.validate_with_registry(&Registry::default()).unwrap();

    let release = Arc::new(Gate::default());
    let rr = Arc::clone(&release);
    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sl".into(),
            Box::new(|_node: &GraphNode, io: &mut NodeIo| {
                for key in ["k1", "k2", "k3"] {
                    io.emit(
                        "out",
                        PortValue::Value(rec(vec![("id", Value::String(key.into()))])),
                    )?;
                }
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sr".into(),
            Box::new(move |_node: &GraphNode, _io: &mut NodeIo| {
                rr.wait(Duration::from_secs(10));
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
    let error = session.recv_output().unwrap_err().to_string();
    release.open();
    let _ = session.cancel_and_join();
    assert!(
        error.contains("left pending buffer overflow"),
        "unexpected error: {error}"
    );
}

#[test]
fn keyed_join_stops_promptly_on_cancellation() {
    let mut plan = GraphPlan::new("join_cancel");
    plan.add_node(source_node(
        "sl",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(source_node(
        "sr",
        "out",
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_node(keyed_join_node(
        "/id",
        4,
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
        PortSchema::records(schema("json")),
    ))
    .unwrap();
    plan.add_edge(edge("sl", "out", "join", "left"));
    plan.add_edge(edge("sr", "out", "join", "right"));

    let release = Arc::new(Gate::default());
    let rl = Arc::clone(&release);
    let rr = Arc::clone(&release);
    let executor = Arc::new(CombinatorExecutor::new(BTreeMap::from([
        (
            "sl".into(),
            Box::new(move |_node: &GraphNode, _io: &mut NodeIo| {
                rl.wait(Duration::from_secs(10));
                Ok(())
            }) as Box<Behaviour>,
        ),
        (
            "sr".into(),
            Box::new(move |_node: &GraphNode, _io: &mut NodeIo| {
                rr.wait(Duration::from_secs(10));
                Ok(())
            }) as Box<Behaviour>,
        ),
    ])));

    let mut session = GraphSession::start(plan, executor, GraphRunOptions::default()).unwrap();
    session.cancel();
    release.open();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(session.cancel_and_join());
    });
    let outcome = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("keyed_join did not stop promptly on cancellation");
    if let Err(err) = outcome {
        assert!(
            format!("{err:#}").to_ascii_lowercase().contains("cancel"),
            "unexpected error on keyed_join cancel: {err:#}"
        );
    }
}
