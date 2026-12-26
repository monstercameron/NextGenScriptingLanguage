//! Regression tests for issue #556: idle persistent graph wake-ups and fast
//! cancellation/delivery.

#![cfg(feature = "graph")]

use anyhow::Result;
use flow::ast::Value;
use flow::graph::{
    self, GraphPlan, GraphRunOptions, GraphSession, PortValue, RuntimeGraphExecutor,
};
use flow::manifest::Registry;
use flow::runtime::RunOptions;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const IDLE_TIMER_COUNT: usize = 64;

/// Serializes tests in this binary so `flow-task-*` and `graph-cancel*` threads
/// from another test cannot skew per-thread context-switch measurements.
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn timer_graph_plan(node_count: usize, interval: &str) -> Result<GraphPlan> {
    let registry = Registry::from_sources(&[] as &[&str])?;
    let mut source = format!("graph issue_556_timers_{node_count}\n");
    for index in 0..node_count {
        source.push_str(&format!("every {interval} as timer_{index:02}\n"));
    }
    source.push_str("end graph\n");
    graph::parse(&source, &registry)
}

fn start_timer_session(plan: GraphPlan, cancelled: Arc<AtomicBool>) -> Result<GraphSession> {
    let registry = Registry::from_sources(&[] as &[&str])?;
    let run_options = RunOptions::new(std::env::current_dir()?);
    let executor = Arc::new(RuntimeGraphExecutor::new(registry, run_options));
    let mut options = GraphRunOptions::default();
    options.max_nodes = options.max_nodes.max(plan.nodes().len());
    options.max_parallel = options.max_parallel.max(plan.nodes().len());
    options.cancelled = cancelled;
    GraphSession::start(plan, executor, options)
}

#[cfg(target_os = "linux")]
fn graph_thread_voluntary_switches() -> (usize, u64) {
    let mut matched = 0usize;
    let mut voluntary = 0u64;
    let entries = std::fs::read_dir("/proc/self/task").expect("read /proc/self/task");
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(comm) = std::fs::read_to_string(path.join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        if !(comm.starts_with("flow-task-") || comm.starts_with("graph-cancel")) {
            continue;
        }
        let Ok(status) = std::fs::read_to_string(path.join("status")) else {
            continue;
        };
        matched += 1;
        for line in status.lines() {
            if let Some(value) = line.strip_prefix("voluntary_ctxt_switches:") {
                voluntary += value.trim().parse::<u64>().unwrap_or(0);
                break;
            }
        }
    }
    (matched, voluntary)
}

#[cfg(unix)]
fn process_cpu_time_us() -> u64 {
    // SAFETY: `libc::rusage` is plain C data; all-zero is valid and `getrusage` overwrites it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `RUSAGE_SELF` is valid and `&mut usage` is a live writable buffer not retained after return.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(rc, 0, "getrusage(RUSAGE_SELF) failed");
    let to_us = |tv: libc::timeval| (tv.tv_sec as u64) * 1_000_000 + (tv.tv_usec as u64);
    to_us(usage.ru_utime) + to_us(usage.ru_stime)
}

#[test]
fn idle_64_node_timer_graph_has_low_wakeups_and_cancels_fast() -> Result<()> {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let plan = timer_graph_plan(IDLE_TIMER_COUNT, "60 seconds")?;
    let mut session = start_timer_session(plan, Arc::new(AtomicBool::new(false)))?;

    // Let all 64 worker threads start and park on their `ScopeSignal`.
    thread::sleep(Duration::from_millis(100));

    #[cfg(target_os = "linux")]
    let (threads_before, switches_before) = graph_thread_voluntary_switches();
    #[cfg(unix)]
    let cpu_before = process_cpu_time_us();

    thread::sleep(Duration::from_secs(1));

    #[cfg(unix)]
    let cpu_after = process_cpu_time_us();
    #[cfg(target_os = "linux")]
    let (threads_after, switches_after) = graph_thread_voluntary_switches();

    #[cfg(target_os = "linux")]
    {
        assert!(
            threads_before >= IDLE_TIMER_COUNT && threads_after >= IDLE_TIMER_COUNT,
            "expected at least {IDLE_TIMER_COUNT} graph worker threads (before={threads_before}, after={threads_after})"
        );
        let delta_switches = switches_after.saturating_sub(switches_before);
        assert!(
            delta_switches < 50,
            "idle 64-node timer graph woke {delta_switches} times in 1s (expected < 50)"
        );
    }

    #[cfg(unix)]
    {
        let cpu_delta_us = cpu_after.saturating_sub(cpu_before);
        assert!(
            cpu_delta_us < 100_000,
            "idle 64-node timer graph consumed {cpu_delta_us} us CPU in 1s (expected < 100000 us)"
        );
    }

    let cancel_started = Instant::now();
    session.cancel_and_join()?;
    let cancel_elapsed = cancel_started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "cancel_and_join took {cancel_elapsed:?} (expected < 500ms)"
    );
    Ok(())
}

#[test]
fn external_cancel_stops_idle_64_node_timer_graph_promptly() -> Result<()> {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let plan = timer_graph_plan(IDLE_TIMER_COUNT, "60 seconds")?;
    let external_cancelled = Arc::new(AtomicBool::new(false));
    let mut session = start_timer_session(plan, Arc::clone(&external_cancelled))?;

    thread::sleep(Duration::from_millis(100));

    let cancel_started = Instant::now();
    external_cancelled.store(true, Ordering::Release);
    let recv_result = session.recv_output();
    assert!(
        recv_result.is_err(),
        "externally cancelled timer graph must report cancellation, got {recv_result:?}"
    );
    let _ = session.cancel_and_join();
    let cancel_elapsed = cancel_started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_millis(500),
        "external cancellation took {cancel_elapsed:?} (expected < 500ms)"
    );
    Ok(())
}

#[test]
fn short_interval_timers_deliver_ticks_promptly() -> Result<()> {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let plan = timer_graph_plan(1, "25 milliseconds")?;
    let mut session = start_timer_session(plan, Arc::new(AtomicBool::new(false)))?;

    let started = Instant::now();
    let mut ticks = Vec::new();
    for expected in 1_i64..=3 {
        let tick_started = Instant::now();
        let envelope = session
            .recv_output()?
            .expect("short timer must stay live while emitting ticks");
        let tick_elapsed = tick_started.elapsed();
        assert!(
            tick_elapsed < Duration::from_millis(200),
            "timer tick {expected} arrived after {tick_elapsed:?} (expected < 200ms)"
        );
        match envelope.payload {
            PortValue::Value(Value::Integer(n)) => ticks.push(n),
            other => panic!("expected integer timer tick, got {other:?}"),
        }
    }
    assert_eq!(ticks, vec![1, 2, 3]);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "three 25ms ticks took {:?} (expected < 500ms)",
        started.elapsed()
    );

    let cancel_started = Instant::now();
    session.cancel_and_join()?;
    assert!(
        cancel_started.elapsed() < Duration::from_millis(500),
        "stopping short timer session took {:?}",
        cancel_started.elapsed()
    );
    Ok(())
}
