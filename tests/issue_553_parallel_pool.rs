use anyhow::Result;
use flow::tasks::TaskScope;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

const ITEM_COUNT: usize = 500;
const POOL_LIMIT: usize = 8;

fn build_concat_program(count: usize, limit: usize) -> String {
    let items = (0..count)
        .map(|index| format!("\"item-{index:03}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "accept payload as text\nparallel for each word in [{items}] at most {limit} as results\n  run text.concat with parts [word, \"!\"] and separator \"\"\nthen encode results as json\n"
    )
}

fn assert_ordered_concat_results(output: &[u8], expected_count: usize) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(output)?;
    assert_eq!(value["mode"], "for_each");
    assert_eq!(value["succeeded"], expected_count);
    assert_eq!(value["failed"], 0);
    assert_eq!(value["cancelled"], 0);
    assert_eq!(value["not_started"], 0);
    let items = value["items"].as_array().expect("for_each items array");
    assert_eq!(items.len(), expected_count);
    for (index, element) in items.iter().enumerate() {
        let expected_item = format!("item-{index:03}");
        let expected_value = format!("{expected_item}!");
        assert_eq!(element["index"], index);
        assert_eq!(element["item"], expected_item.as_str());
        assert_eq!(element["state"], "success");
        assert_eq!(element["value"], expected_value.as_str());
    }
    Ok(())
}

/// Issue #553: 500-item `parallel for each` with large shared run inputs must
/// preserve exact input ordering across all items without launching processes.
#[test]
fn parallel_for_each_500_items_preserves_exact_order_with_shared_inputs() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = build_concat_program(ITEM_COUNT, POOL_LIMIT);
    let program = flow::parser::parse(&source)?;
    let registry = flow::manifest::Registry::load(&root.join("manifests"))?;
    flow::runtime::validate(&program, &registry)?;
    let options = flow::runtime::RunOptions {
        inputs: BTreeMap::from([(
            "payload".to_owned(),
            flow::ast::Value::String("x".repeat(65_536)),
        )]),
        max_output_bytes: 2 * 1024 * 1024,
        command_timeout: Some(Duration::from_secs(8)),
        ..flow::runtime::RunOptions::new(directory.path().to_path_buf())
    };
    let result = flow::runtime::run(&program, &registry, &options)?;
    assert_eq!(result.launched_processes, 0);
    assert_ordered_concat_results(&result.output, ITEM_COUNT)
}

/// Issue #553: 500 tasks submitted through `TaskScope` with limit 8 must
/// enforce the concurrency ceiling, reject excess concurrent spawns, preserve
/// exact result ordering, and reuse at most 8 worker threads.
#[test]
fn task_scope_500_tasks_bounds_concurrency_and_reuses_worker_threads() -> Result<()> {
    let mut scope = TaskScope::new(POOL_LIMIT, None)?;
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let seen_threads: Arc<Mutex<std::collections::HashSet<ThreadId>>> =
        Arc::new(Mutex::new(std::collections::HashSet::new()));
    let barrier = Arc::new(Barrier::new(POOL_LIMIT + 1));

    let mut all_handles = Vec::with_capacity(ITEM_COUNT);
    let mut window = Vec::with_capacity(POOL_LIMIT);

    // Fill the pool completely and confirm an extra spawn fails immediately.
    for index in 0..POOL_LIMIT {
        let in_flight = Arc::clone(&in_flight);
        let peak_in_flight = Arc::clone(&peak_in_flight);
        let seen_threads = Arc::clone(&seen_threads);
        let barrier = Arc::clone(&barrier);
        window.push(scope.spawn(move |_| -> Result<usize> {
            let current = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            peak_in_flight.fetch_max(current, Ordering::AcqRel);
            seen_threads
                .lock()
                .expect("thread set lock")
                .insert(thread::current().id());
            barrier.wait();
            in_flight.fetch_sub(1, Ordering::AcqRel);
            Ok(index)
        })?);
    }
    barrier.wait();
    let active_while_full = scope.active_count();
    let overflow = scope.spawn(|_| Ok::<_, anyhow::Error>(usize::MAX));
    assert!(
        overflow.is_err(),
        "spawn beyond pool limit ({POOL_LIMIT}) must fail immediately"
    );
    assert_eq!(active_while_full, POOL_LIMIT);
    for handle in window.drain(..) {
        all_handles.push(scope.join(handle)?);
    }

    // Submit the remaining items in bounded waves and collect in exact order.
    for index in POOL_LIMIT..ITEM_COUNT {
        let in_flight = Arc::clone(&in_flight);
        let peak_in_flight = Arc::clone(&peak_in_flight);
        let seen_threads = Arc::clone(&seen_threads);
        window.push(scope.spawn(move |_| -> Result<usize> {
            let current = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            peak_in_flight.fetch_max(current, Ordering::AcqRel);
            seen_threads
                .lock()
                .expect("thread set lock")
                .insert(thread::current().id());
            in_flight.fetch_sub(1, Ordering::AcqRel);
            Ok(index)
        })?);
        if window.len() == POOL_LIMIT {
            all_handles.push(scope.join(window.remove(0))?);
        }
    }
    for handle in window.drain(..) {
        all_handles.push(scope.join(handle)?);
    }

    assert_eq!(scope.active_count(), 0);
    assert_eq!(all_handles, (0..ITEM_COUNT).collect::<Vec<_>>());
    let peak = peak_in_flight.load(Ordering::Acquire);
    assert!(
        (1..=POOL_LIMIT).contains(&peak),
        "peak concurrency {peak} exceeded pool limit {POOL_LIMIT}"
    );
    let thread_count = seen_threads.lock().expect("thread set lock").len();
    assert!(
        (1..=POOL_LIMIT).contains(&thread_count),
        "500 tasks spawned {thread_count} distinct worker threads; expected at most {POOL_LIMIT}"
    );
    Ok(())
}

/// Issue #553: explicit scope cancellation must wake and stop all pooled
/// workers promptly without waiting for an unrelated timeout.
#[test]
fn task_scope_cancellation_propagates_promptly_across_pooled_workers() -> Result<()> {
    let mut scope = TaskScope::new(POOL_LIMIT, None)?;
    let started = Arc::new(Barrier::new(POOL_LIMIT + 1));
    let mut handles = Vec::with_capacity(POOL_LIMIT);

    for _ in 0..POOL_LIMIT {
        let started = Arc::clone(&started);
        handles.push(scope.spawn(move |token| -> Result<bool> {
            started.wait();
            while !token.is_cancelled() {
                thread::yield_now();
            }
            Ok(token.is_cancelled())
        })?);
    }

    started.wait();
    let cancel_started = Instant::now();
    scope.cancel();
    scope.cancel_and_join()?;
    let elapsed = cancel_started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "cancellation did not finish promptly ({elapsed:?})"
    );
    for handle in handles {
        assert!(scope.join(handle)?);
    }
    assert_eq!(scope.active_count(), 0);
    Ok(())
}

/// Issue #553: a short `total_timeout` on a `parallel for each` with large run
/// inputs must cancel sleeping native elements promptly without cloning the
/// run inputs per element on the deadline snapshot path.
#[cfg(unix)]
#[test]
fn parallel_for_each_deadline_with_large_inputs_stops_promptly() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let items = (0..POOL_LIMIT)
        .map(|_| "\"5\"")
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "accept payload as text\nparallel for each secs in [{items}] at most {POOL_LIMIT} as results\n  run \"sleep\" with arguments [secs]\n"
    );
    let program = flow::parser::parse(&source)?;
    let registry = flow::manifest::Registry::load(&root.join("manifests"))?;
    flow::runtime::validate(&program, &registry)?;
    let options = flow::runtime::RunOptions {
        inputs: BTreeMap::from([(
            "payload".to_owned(),
            flow::ast::Value::String("x".repeat(65_536)),
        )]),
        max_output_bytes: 2 * 1024 * 1024,
        command_timeout: Some(Duration::from_secs(8)),
        total_timeout: Some(Duration::from_millis(400)),
        ..flow::runtime::RunOptions::new(directory.path().to_path_buf())
    };
    let started = Instant::now();
    let result = flow::runtime::run(&program, &registry, &options);
    let elapsed = started.elapsed();
    assert!(
        result.is_err(),
        "400 ms total timeout must abort 5 s sleeping parallel elements"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "deadline cancellation took too long ({elapsed:?})"
    );
    Ok(())
}

/// Issue #553: combining a non-canonical (symlinked) working directory, large
/// run inputs, and an outer deadline must keep exact ordering across 500 items
/// while preserving per-element workdir resolution and avoiding input clones.
#[cfg(unix)]
#[test]
fn parallel_for_each_non_canonical_workdir_with_deadline_preserves_order() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let link = directory.path().join("linked-workdir");
    std::os::unix::fs::symlink(directory.path(), &link)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = build_concat_program(ITEM_COUNT, POOL_LIMIT);
    let program = flow::parser::parse(&source)?;
    let registry = flow::manifest::Registry::load(&root.join("manifests"))?;
    flow::runtime::validate(&program, &registry)?;
    let options = flow::runtime::RunOptions {
        inputs: BTreeMap::from([(
            "payload".to_owned(),
            flow::ast::Value::String("x".repeat(65_536)),
        )]),
        max_output_bytes: 2 * 1024 * 1024,
        command_timeout: Some(Duration::from_secs(8)),
        total_timeout: Some(Duration::from_secs(15)),
        ..flow::runtime::RunOptions::new(link)
    };
    let result = flow::runtime::run(&program, &registry, &options)?;
    assert_eq!(result.launched_processes, 0);
    assert_ordered_concat_results(&result.output, ITEM_COUNT)
}

/// Issue #553: executing a 500-item `parallel for each` with `at most 8` in an
/// isolated child process on Linux must avoid per-item OS thread storms.
#[cfg(target_os = "linux")]
#[test]
fn parallel_for_each_500_items_linux_thread_count_stays_bounded() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let items = (0..ITEM_COUNT)
        .map(|index| format!("\"item-{index:03}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "parallel for each word in [{items}] at most {POOL_LIMIT} as results\n  run text.concat with parts [word, \"!\"] and separator \"\"\nthen encode results as json\n"
    );
    let program_path = directory.path().join("issue-553-pool.program");
    std::fs::write(&program_path, source)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_execute"))
        .arg("run")
        .arg(&program_path)
        .arg("--manifest-dir")
        .arg(root.join("manifests"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stdout_pipe, &mut buf)?;
        Ok(buf)
    });
    let stderr_reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut stderr_pipe, &mut buf)?;
        Ok(buf)
    });
    let task_dir = format!("/proc/{}/task", child.id());
    let mut peak_threads = 0usize;
    while child.try_wait()?.is_none() {
        if let Ok(entries) = std::fs::read_dir(&task_dir) {
            peak_threads = peak_threads.max(entries.count());
        }
        thread::sleep(Duration::from_millis(1));
    }
    let status = child.wait()?;
    let stdout = stdout_reader.join().expect("stdout reader")?;
    let stderr = stderr_reader.join().expect("stderr reader")?;
    assert!(
        status.success(),
        "execute CLI failed: {}",
        String::from_utf8_lossy(&stderr)
    );
    assert!(
        peak_threads <= 16,
        "500-item parallel for each at limit {POOL_LIMIT} peaked at {peak_threads} OS threads"
    );
    assert_ordered_concat_results(&stdout, ITEM_COUNT)
}
