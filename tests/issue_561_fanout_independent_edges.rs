#![cfg(feature = "graph")]
//! #561: a lossless subscriber that stops reading must not hold back its
//! siblings on the same output port. Each edge has its own queue, so the
//! producer waits only once the slow edge is full. These tests use in-process
//! executors only, so they need no external binary and no manifests folder.

use anyhow::Result;
use flow::ast::Value;
use flow::contracts::{OutputType, ValueSchema};
use flow::graph::{
    BufferPolicy, EdgeSpec, GraphContext, GraphExecutor, GraphNode, GraphNodeKind, GraphPlan,
    GraphRunOptions, GraphSession, NodeIo, PortRef, PortSchema, PortValue,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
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

fn node(id: &str, inputs: &[&str], outputs: &[&str]) -> GraphNode {
    GraphNode {
        id: id.into(),
        kind: GraphNodeKind::Renderer {
            backend: "test".into(),
        },
        inputs: inputs
            .iter()
            .map(|name| (name.to_string(), PortSchema::records(text_schema())))
            .collect(),
        outputs: outputs
            .iter()
            .map(|name| (name.to_string(), PortSchema::records(text_schema())))
            .collect(),
        events: BTreeMap::new(),
        line: None,
    }
}

/// What a scripted node does with its input and output.
type Behaviour = dyn Fn(&GraphNode, &mut NodeIo) -> Result<()> + Send + Sync;

/// An in-process executor whose behaviour is supplied by the test.
struct Scripted(Box<Behaviour>);

impl Scripted {
    fn new(
        behaviour: impl Fn(&GraphNode, &mut NodeIo) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Box::new(behaviour))
    }
}

impl GraphExecutor for Scripted {
    fn execute(&self, node: &GraphNode, io: &mut NodeIo, _context: &GraphContext) -> Result<()> {
        (self.0)(node, io)
    }
}

fn text(value: &str) -> PortValue {
    PortValue::Value(Value::String(value.into()))
}

fn edge(from: PortRef, to: PortRef, capacity: usize, policy: BufferPolicy) -> EdgeSpec {
    EdgeSpec {
        from,
        to,
        capacity,
        policy,
        line: None,
    }
}

fn payload_text(value: &PortValue) -> String {
    match value {
        PortValue::Value(Value::String(text)) => text.clone(),
        other => panic!("expected text payload, got {other:?}"),
    }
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
            let (guard, _) = self.changed.wait_timeout(open, remaining).unwrap();
            open = guard;
        }
        true
    }
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn fast_subscriber_keeps_receiving_until_slow_lossless_edge_is_full() {
    const SLOW_CAPACITY: usize = 2;
    const EVENTS: usize = 5;

    let mut plan = GraphPlan::new("fanout_fast_and_slow");
    plan.add_node(node("producer", &[], &["feed"])).unwrap();
    plan.add_node(node("slow", &["value"], &[])).unwrap();
    plan.add_node(node("fast", &["value"], &[])).unwrap();
    // The slow edge is declared first, so it is the first sink of the port.
    plan.add_edge(EdgeSpec::lossless(
        PortRef::new("producer", "feed"),
        PortRef::new("slow", "value"),
        SLOW_CAPACITY,
    ));
    plan.add_edge(EdgeSpec::lossless(
        PortRef::new("producer", "feed"),
        PortRef::new("fast", "value"),
        8,
    ));

    let emitted = Arc::new(AtomicUsize::new(0));
    let fast_seen = Arc::new(AtomicUsize::new(0));
    let producer_emitted = Arc::clone(&emitted);
    let fast_counter = Arc::clone(&fast_seen);
    let executor = Scripted::new(move |node, io| match node.id.as_str() {
        "producer" => {
            for index in 0..EVENTS {
                io.emit("feed", text(&format!("event-{index}")))?;
                producer_emitted.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
        "fast" => {
            while io.recv("value")?.is_some() {
                fast_counter.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
        _ => {
            // The slow subscriber never reads. It stays alive until cancelled,
            // so its edge is full rather than closed.
            while !io.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
    });
    let mut session =
        GraphSession::start(plan, Arc::new(executor), GraphRunOptions::default()).unwrap();

    // Let the producer run until it blocks on the full slow edge.
    thread::sleep(Duration::from_millis(300));

    assert_eq!(
        fast_seen.load(Ordering::SeqCst),
        SLOW_CAPACITY + 1,
        "the fast subscriber stopped at the slow edge's capacity instead of receiving the \
         event the slow edge blocks on"
    );
    assert_eq!(
        emitted.load(Ordering::SeqCst),
        SLOW_CAPACITY,
        "the producer should block on the full lossless slow edge and not emit past it"
    );
    if let Err(error) = session.cancel_and_join() {
        assert!(
            format!("{error:#}").contains("cancelled"),
            "unexpected error after external cancel: {error:#}"
        );
    }
}

#[test]
fn mixed_fanout_delivers_ready_and_lossy_edges_before_stalling_on_lossless() {
    const SLOW_CAPACITY: usize = 2;
    const EVENTS: usize = 5;

    let from = PortRef::new("producer", "feed");
    let slow_to = PortRef::new("slow", "value");
    let drop_oldest_to = PortRef::new("drop_oldest", "value");
    let drop_newest_to = PortRef::new("drop_newest", "value");
    let fast_to = PortRef::new("fast", "value");

    let mut plan = GraphPlan::new("fanout_mixed_policies");
    plan.add_node(node("producer", &[], &["feed"])).unwrap();
    plan.add_node(node("slow", &["value"], &[])).unwrap();
    plan.add_node(node("drop_oldest", &["value"], &[])).unwrap();
    plan.add_node(node("drop_newest", &["value"], &[])).unwrap();
    plan.add_node(node("fast", &["value"], &[])).unwrap();
    // Place the stalling lossless edge first so every sibling is behind it in plan order.
    plan.add_edge(edge(
        from.clone(),
        slow_to.clone(),
        SLOW_CAPACITY,
        BufferPolicy::Lossless,
    ));
    plan.add_edge(edge(
        from.clone(),
        drop_oldest_to.clone(),
        SLOW_CAPACITY,
        BufferPolicy::DropOldest,
    ));
    plan.add_edge(edge(
        from.clone(),
        drop_newest_to.clone(),
        SLOW_CAPACITY,
        BufferPolicy::DropNewest,
    ));
    plan.add_edge(edge(
        from.clone(),
        fast_to.clone(),
        8,
        BufferPolicy::Lossless,
    ));

    let emitted = Arc::new(AtomicUsize::new(0));
    let fast_seen = Arc::new(AtomicUsize::new(0));
    let lossy_done = Arc::new(AtomicUsize::new(0));
    let exited = Arc::new(AtomicUsize::new(0));
    let slow_read_one = Arc::new(Gate::default());
    let drain_lossy = Arc::new(Gate::default());
    let drop_oldest_items = Arc::new(Mutex::new(Vec::new()));
    let drop_newest_items = Arc::new(Mutex::new(Vec::new()));
    let slow_items = Arc::new(Mutex::new(Vec::new()));

    let producer_emitted = Arc::clone(&emitted);
    let fast_counter = Arc::clone(&fast_seen);
    let lossy_done_counter = Arc::clone(&lossy_done);
    let exited_counter = Arc::clone(&exited);
    let slow_gate = Arc::clone(&slow_read_one);
    let lossy_gate = Arc::clone(&drain_lossy);
    let oldest_buf = Arc::clone(&drop_oldest_items);
    let newest_buf = Arc::clone(&drop_newest_items);
    let slow_buf = Arc::clone(&slow_items);

    struct ExitGuard(Arc<AtomicUsize>);
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let executor = Scripted::new(move |node, io| {
        let _exit_guard = ExitGuard(Arc::clone(&exited_counter));
        match node.id.as_str() {
            "producer" => {
                for index in 0..EVENTS {
                    io.emit("feed", text(&format!("event-{index}")))?;
                    producer_emitted.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            "fast" => {
                while io.recv("value")?.is_some() {
                    fast_counter.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            "drop_oldest" => {
                while !io.is_cancelled() && !lossy_gate.wait(Duration::from_millis(5)) {}
                if !io.is_cancelled() {
                    while let Some(event) = io.recv_timeout("value", Duration::from_millis(25))? {
                        oldest_buf
                            .lock()
                            .unwrap()
                            .push(payload_text(&event.payload));
                    }
                    lossy_done_counter.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            "drop_newest" => {
                while !io.is_cancelled() && !lossy_gate.wait(Duration::from_millis(5)) {}
                if !io.is_cancelled() {
                    while let Some(event) = io.recv_timeout("value", Duration::from_millis(25))? {
                        newest_buf
                            .lock()
                            .unwrap()
                            .push(payload_text(&event.payload));
                    }
                    lossy_done_counter.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
            _ => {
                while !io.is_cancelled() && !slow_gate.wait(Duration::from_millis(5)) {}
                if !io.is_cancelled() {
                    if let Some(event) = io.recv("value")? {
                        slow_buf.lock().unwrap().push(payload_text(&event.payload));
                    }
                }
                while !io.is_cancelled() {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            }
        }
    });

    let mut session =
        GraphSession::start(plan, Arc::new(executor), GraphRunOptions::default()).unwrap();

    assert!(
        wait_until(Duration::from_secs(2), || {
            fast_seen.load(Ordering::SeqCst) == SLOW_CAPACITY + 1 && session.stalled_sends() == 1
        }),
        "expected fast sibling to receive event 2 while slow lossless edge stalled"
    );
    assert_eq!(emitted.load(Ordering::SeqCst), SLOW_CAPACITY);
    assert_eq!(session.edge_stalled_sends(&from, &slow_to), Some(1));
    assert_eq!(session.edge_stalled_sends(&from, &fast_to), Some(0));
    assert_eq!(
        session.edge_dropped_messages(&from, &drop_oldest_to),
        Some(1)
    );
    assert_eq!(
        session.edge_dropped_messages(&from, &drop_newest_to),
        Some(1)
    );
    assert_eq!(session.edge_dropped_messages(&from, &slow_to), Some(0));
    assert_eq!(session.dropped_messages(), 2);
    assert_eq!(session.stale_messages(), 0);
    assert_eq!(session.context().metrics.dropped_messages(), 2);
    assert_eq!(session.context().metrics.stalled_sends(), 1);
    assert_eq!(session.context().metrics.stale_messages(), 0);

    // Let the slow subscriber consume exactly one item; every ready/lossy sibling
    // should advance by one more event before the producer stalls a second time.
    slow_read_one.open();
    assert!(
        wait_until(Duration::from_secs(2), || {
            fast_seen.load(Ordering::SeqCst) == SLOW_CAPACITY + 2 && session.stalled_sends() == 2
        }),
        "expected second event to reach fast and lossy siblings before second stall"
    );
    assert_eq!(emitted.load(Ordering::SeqCst), SLOW_CAPACITY + 1);
    assert_eq!(
        session.edge_dropped_messages(&from, &drop_oldest_to),
        Some(2)
    );
    assert_eq!(
        session.edge_dropped_messages(&from, &drop_newest_to),
        Some(2)
    );
    assert_eq!(session.dropped_messages(), 4);
    assert_eq!(session.context().metrics.dropped_messages(), 4);
    assert_eq!(session.context().metrics.stalled_sends(), 2);

    drain_lossy.open();
    assert!(
        wait_until(Duration::from_secs(2), || {
            lossy_done.load(Ordering::SeqCst) == 2
        }),
        "lossy subscribers did not drain their queued events"
    );
    assert_eq!(
        *drop_oldest_items.lock().unwrap(),
        vec!["event-2".to_owned(), "event-3".to_owned()]
    );
    assert_eq!(
        *drop_newest_items.lock().unwrap(),
        vec!["event-0".to_owned(), "event-1".to_owned()]
    );
    assert_eq!(*slow_items.lock().unwrap(), vec!["event-0".to_owned()]);

    let cancel_started = Instant::now();
    if let Err(error) = session.cancel_and_join() {
        assert!(
            format!("{error:#}").contains("cancelled"),
            "unexpected error after external cancel: {error:#}"
        );
    }
    assert!(
        cancel_started.elapsed() < Duration::from_millis(500),
        "cancel_and_join took too long: {:?}",
        cancel_started.elapsed()
    );
    assert_eq!(
        exited.load(Ordering::SeqCst),
        5,
        "every worker must exit before cancel_and_join returns"
    );
}

#[test]
fn rapid_cancel_unblocks_stalled_lossless_producer_and_joins_all_threads() {
    for iteration in 0..5 {
        let mut plan = GraphPlan::new("rapid_cancel_stalled");
        plan.add_node(node("producer", &[], &["feed"])).unwrap();
        plan.add_node(node("slow", &["value", "control"], &[]))
            .unwrap();
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("producer", "feed"),
            PortRef::new("slow", "value"),
            1,
        ));
        // Second edge lets `slow` block on its `control` input signal after the producer
        // stalls on `value`, rather than polling with sleep.
        plan.add_edge(EdgeSpec::lossless(
            PortRef::new("producer", "feed"),
            PortRef::new("slow", "control"),
            16,
        ));

        let exited = Arc::new(AtomicUsize::new(0));
        let exited_counter = Arc::clone(&exited);
        struct ExitGuard(Arc<AtomicUsize>);
        impl Drop for ExitGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let executor = Scripted::new(move |node, io| {
            let _exit_guard = ExitGuard(Arc::clone(&exited_counter));
            match node.id.as_str() {
                "producer" => {
                    for index in 0..10 {
                        io.emit("feed", text(&format!("event-{index}")))?;
                    }
                    Ok(())
                }
                _ => {
                    // Drain `control` without ever draining `value`; once the producer stalls
                    // on `value`, both threads are blocked and rely on cancellation wakeups.
                    while io.recv("control")?.is_some() {}
                    Ok(())
                }
            }
        });

        let mut session =
            GraphSession::start(plan, Arc::new(executor), GraphRunOptions::default()).unwrap();
        assert!(
            wait_until(Duration::from_secs(2), || session.stalled_sends() >= 1),
            "iteration {iteration}: producer never stalled on full lossless edge"
        );

        let cancel_started = Instant::now();
        if let Err(error) = session.cancel_and_join() {
        assert!(
            format!("{error:#}").contains("cancelled"),
            "unexpected error after external cancel: {error:#}"
        );
    }
        let elapsed = cancel_started.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "iteration {iteration}: cancel_and_join took {elapsed:?} while producer was stalled"
        );
        assert_eq!(
            exited.load(Ordering::SeqCst),
            2,
            "iteration {iteration}: leaked worker thread after cancel_and_join"
        );
    }
}

#[test]
fn external_cancel_unblocks_stalled_lossless_producer_promptly() {
    let mut plan = GraphPlan::new("external_cancel_stalled");
    plan.add_node(node("producer", &[], &["feed"])).unwrap();
    plan.add_node(node("slow", &["value", "control"], &[]))
        .unwrap();
    plan.add_edge(EdgeSpec::lossless(
        PortRef::new("producer", "feed"),
        PortRef::new("slow", "value"),
        1,
    ));
    plan.add_edge(EdgeSpec::lossless(
        PortRef::new("producer", "feed"),
        PortRef::new("slow", "control"),
        16,
    ));

    let options = GraphRunOptions::default();
    let external_cancel = Arc::clone(&options.cancelled);
    let exited = Arc::new(AtomicUsize::new(0));
    let exited_counter = Arc::clone(&exited);
    struct ExitGuard(Arc<AtomicUsize>);
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let executor = Scripted::new(move |node, io| {
        let _exit_guard = ExitGuard(Arc::clone(&exited_counter));
        match node.id.as_str() {
            "producer" => {
                for index in 0..10 {
                    io.emit("feed", text(&format!("event-{index}")))?;
                }
                Ok(())
            }
            _ => {
                while io.recv("control")?.is_some() {}
                Ok(())
            }
        }
    });

    let mut session = GraphSession::start(plan, Arc::new(executor), options).unwrap();
    assert!(
        wait_until(Duration::from_secs(2), || session.stalled_sends() >= 1),
        "producer never stalled on full lossless edge"
    );

    let cancel_started = Instant::now();
    external_cancel.store(true, Ordering::Release);
    assert!(
        wait_until(Duration::from_millis(500), || {
            exited.load(Ordering::SeqCst) == 2
        }),
        "external cancel did not wake stalled producer and subscriber within 500 ms"
    );
    assert!(
        cancel_started.elapsed() < Duration::from_millis(500),
        "external cancel wakeup took {:?}",
        cancel_started.elapsed()
    );
    if let Err(error) = session.cancel_and_join() {
        assert!(
            format!("{error:#}").contains("cancelled"),
            "unexpected error after external cancel: {error:#}"
        );
    }
}

#[test]
fn finite_run_records_per_edge_stalls_and_drops() {
    let from = PortRef::new("producer", "feed");
    let slow_to = PortRef::new("slow", "value");
    let drop_oldest_to = PortRef::new("drop_oldest", "value");

    let mut plan = GraphPlan::new("finite_run_metrics");
    plan.add_node(node("producer", &[], &["feed"])).unwrap();
    plan.add_node(node("slow", &["value"], &[])).unwrap();
    plan.add_node(node("drop_oldest", &["value"], &[])).unwrap();
    plan.add_edge(edge(
        from.clone(),
        slow_to.clone(),
        1,
        BufferPolicy::Lossless,
    ));
    plan.add_edge(edge(from, drop_oldest_to, 1, BufferPolicy::DropOldest));

    let producer_done = Arc::new(Gate::default());
    let done_signal = Arc::clone(&producer_done);
    let done_wait = Arc::clone(&producer_done);
    let drop_oldest_items = Arc::new(Mutex::new(Vec::new()));
    let oldest_buf = Arc::clone(&drop_oldest_items);
    let slow_items = Arc::new(Mutex::new(Vec::new()));
    let slow_buf = Arc::clone(&slow_items);
    let slow_delayed = Arc::new(AtomicBool::new(false));
    let delayed_flag = Arc::clone(&slow_delayed);

    let executor = Scripted::new(move |node, io| match node.id.as_str() {
        "producer" => {
            for index in 0..4 {
                io.emit("feed", text(&format!("event-{index}")))?;
            }
            done_signal.open();
            Ok(())
        }
        "drop_oldest" => {
            while !io.is_cancelled() && !done_wait.wait(Duration::from_millis(5)) {}
            while let Some(event) = io.recv("value")? {
                oldest_buf
                    .lock()
                    .unwrap()
                    .push(payload_text(&event.payload));
            }
            Ok(())
        }
        _ => {
            if !delayed_flag.swap(true, Ordering::SeqCst) {
                // Hold the capacity-1 queue long enough for event-1 to stall the producer.
                thread::sleep(Duration::from_millis(30));
            }
            while let Some(event) = io.recv("value")? {
                slow_buf.lock().unwrap().push(payload_text(&event.payload));
            }
            Ok(())
        }
    });

    let session =
        GraphSession::start(plan, Arc::new(executor), GraphRunOptions::default()).unwrap();
    let result = session.run_to_completion().unwrap();

    assert_eq!(result.dropped_messages, 3);
    assert_eq!(result.stale_messages, 0);
    assert!(
        result.stalled_sends >= 1,
        "expected producer to stall at least once on the capacity-1 lossless edge"
    );
    assert_eq!(
        *drop_oldest_items.lock().unwrap(),
        vec!["event-3".to_owned()]
    );
    assert_eq!(
        *slow_items.lock().unwrap(),
        vec![
            "event-0".to_owned(),
            "event-1".to_owned(),
            "event-2".to_owned(),
            "event-3".to_owned(),
        ]
    );
}
