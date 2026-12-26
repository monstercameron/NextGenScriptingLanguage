use std::os::windows::io::AsHandle;

// Native child pipes can be observed directly. Only inherited stdin needs a
// cancellable reader worker; a quiet producer must never block a worker join.
enum WindowsListenerReader {
    Stdin(crate::platform::windows::Pump),
    Child(std::process::ChildStdout),
}
impl Read for WindowsListenerReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Stdin(reader) => reader.read(buffer),
            Self::Child(reader) => match crate::platform::windows::available(reader.as_handle())? {
                None => Ok(0),
                Some(0) => Err(std::io::ErrorKind::WouldBlock.into()),
                Some(count) => {
                    let length = buffer.len().min(count);
                    reader.read(&mut buffer[..length])
                }
            },
        }
    }
}

/// Blocks until the stdin pump delivers a chunk/EOF/error, an unreaped child
/// process handle signals, or one adaptive supervision slice (capped by
/// `deadline`) elapses. Replaces the former unconditional 2 ms sleep loop.
///
/// Synchronization invariants:
/// - `wait_handles` is reused across calls to avoid per-pass allocation.
/// - Stdin waits directly on `Pump::wait_readable`, waking immediately on input.
/// - Child listeners wait via `WaitForMultipleObjects` on unreaped process
///   handles (rotating a contiguous 64-handle window if wider than 64), waking
///   immediately on exit while keeping timeouts strictly below `INFINITE`.
fn wait_for_listener_event(
    reader: &mut WindowsListenerReader,
    children: &Children,
    wait_handles: &mut Vec<std::os::windows::io::RawHandle>,
    wait_offset: &mut usize,
    wait_schedule: &mut SupervisionWaitSchedule,
    deadline: Option<Instant>,
    eof: bool,
) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{WAIT_FAILED, WAIT_OBJECT_0},
        System::Threading::WaitForMultipleObjects,
    };

    let timeout = wait_schedule.next_wait_capped(deadline);
    if timeout.is_zero() {
        return false;
    }
    if !eof {
        if let WindowsListenerReader::Stdin(pump) = reader {
            pump.wait_readable(timeout);
            return false;
        }
    }
    wait_handles.clear();
    wait_handles.extend(
        children
            .0
            .iter()
            .filter(|child| !child.reaped)
            .map(|child| child.child.as_handle().as_raw_handle()),
    );
    if wait_handles.is_empty() {
        std::thread::sleep(timeout);
        return false;
    }
    let window = next_wait_window(wait_handles, wait_offset);
    let count = window.len() as u32;
    let millis = duration_to_wait_ms(timeout);
    // SAFETY: `window` holds `count` (1..=64) live process handles owned by
    // unreaped `Child` entries in `children`, which outlives this call.
    // `bWaitAll` is 0 (wake on any exit), `millis` is strictly below INFINITE,
    // and WaitForMultipleObjects only observes handle state without mutating it.
    let status = unsafe { WaitForMultipleObjects(count, window.as_ptr(), 0, millis) };
    if (WAIT_OBJECT_0..WAIT_OBJECT_0 + count).contains(&status) {
        wait_schedule.record_activity();
        return true;
    }
    if status == WAIT_FAILED {
        std::thread::sleep(timeout);
    }
    false
}

/// Reaps every exited listener child without blocking and records a nonzero exit as the
/// listener's failure. Called before each limit check so a producer that exits while a handler
/// runs is seen before the listener reports success.
fn reap_listener_children(
    children: &mut Children,
    source_manifest: Option<&Manifest>,
    failure_status: &mut Option<std::process::ExitStatus>,
) -> Result<()> {
    for managed in &mut children.0 {
        if !managed.reaped {
            if let Some(status) = managed.child.try_wait()? {
                managed.job.terminate();
                managed.reaped = true;
                if !source_manifest
                    .is_some_and(|manifest| listener_source_exited_successfully(manifest, status))
                {
                    // The child can exit after writing data that is still buffered in
                    // stdout. Drain and deliver that data before reporting its status.
                    *failure_status = Some(status);
                }
            }
        }
    }
    Ok(())
}

fn listen(
    source: &ListenSource,
    binding: &str,
    run: FiniteRun<'_>,
    limits: &ServiceLimits,
    emit: &mut impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
    result: &mut ServiceResult,
    mut journal: Option<&mut Journal>,
    supervision: &SupervisionOptions,
    health: &mut SupervisionHealth,
) -> Result<()> {
    let FiniteRun {
        program: body,
        registry,
        options,
        signals,
    } = run;
    let restartable_source = matches!(source, ListenSource::Applet(_));
    let mut attempts: u32 = 0;
    'supervise: loop {
        stopped(signals)?;
        if journal.as_deref().is_some_and(Journal::has_pending) {
            fire_supervised(
                FiniteRun {
                    program: body,
                    registry,
                    options,
                    signals,
                },
                None,
                emit,
                result,
                journal.as_deref_mut(),
                supervision,
                health,
            )?;
            if finish_listener_at_limit(limits, result, None)? {
                health.state = SupervisionState::Stopped;
                supervision.notify(health);
                return Ok(());
            }
        }
        while let Some(pending) = journal
            .as_deref()
            .and_then(Journal::peek_pending_listener_record)
        {
            stopped(signals)?;
            let count_before = journal
                .as_deref()
                .map_or(0, Journal::pending_listener_record_count);
            if let Some(journal) = journal.as_deref_mut() {
                journal.set_listener_stream_offset(pending.stream_offset);
            }
            fire_supervised(
                FiniteRun {
                    program: body,
                    registry,
                    options,
                    signals,
                },
                Some((binding, pending.bytes)),
                emit,
                result,
                journal.as_deref_mut(),
                supervision,
                health,
            )?;
            if let Some(journal) = journal.as_deref_mut() {
                if journal.pending_listener_record_count() == count_before {
                    journal.pop_pending_listener_record()?;
                }
            }
            if finish_listener_at_limit(limits, result, None)? {
                health.state = SupervisionState::Stopped;
                supervision.notify(health);
                return Ok(());
            }
        }
        let run_started = Instant::now();
        let mut children = Children::default();
        let mut source_manifest: Option<&Manifest> = None;
        let mut reader = match source {
            ListenSource::Stdin => {
                WindowsListenerReader::Stdin(crate::platform::windows::Pump::new(std::io::stdin()))
            }
            ListenSource::Applet(call) => {
                let manifest = registry.resolve_call(call)?;
                source_manifest = Some(manifest);
                crate::security::authorize_declared_filesystem_write(
                    registry,
                    manifest,
                    &signals.sensitivity_floor(),
                )?;
                let binary = binary_path_for_applet(manifest, call, &options.working_directory)?;
                let argv = arguments_for_call(call, manifest, &options.inputs)?;
                stopped(signals)?;
                let mut command = crate::capabilities::command_for(
                    &binary,
                    argv,
                    registry,
                    &manifest.name,
                    &crate::working_dir::WorkingDirectory::plain(options.working_directory.clone()),
                )?;
                command
                    .current_dir(&options.working_directory)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit());
                let (mut child, job) = crate::platform::windows::Job::spawn(&mut command)
                    .with_context(|| format!("starting listener {:?}", manifest.name))?;
                signals.record_process_launch();
                result.launched_processes += 1;
                let pid = child.id();
                let reader = child.stdout.take().expect("listener stdout");
                children.0.push(ManagedChild {
                    child,
                    job,
                    reaped: false,
                    stderr: None,
                    diagnostic: Vec::new(),
                    diagnostic_truncated: false,
                    downstream_state: Arc::new(AtomicU8::new(0)),
                });
                stopped(signals)?;
                trace_event(
                    options.trace,
                    signals,
                    || serde_json::json!({"event":"listener_spawn","applet":manifest.name_for(call),"pid":pid}),
                )?;
                WindowsListenerReader::Child(reader)
            }
        };
        // Every applet records its producer offset with each admitted record. Only a manifest
        // that declares `replayable_stream` restarts its stream from byte 0, so only that producer
        // has its committed prefix discarded. Live sources (stdin, event monitors, followers) emit
        // just new events after a restart, so they are never seeked and never refused.
        let mut skip = match (
            source_manifest.filter(|manifest| manifest.replayable_stream),
            journal.as_deref(),
        ) {
            (Some(_), Some(journal)) => journal
                .listener_event_cursor()
                .map_or(0, |cursor| cursor.durable_stream_offset()),
            _ => 0,
        };
        // Producer bytes read so far, including the discarded prefix.
        let mut stream_offset = 0u64;
        let mut record = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut eof = false;
        let mut failure_status = None;
        let mut read_error: Option<String> = None;
        let mut wait_handles: Vec<std::os::windows::io::RawHandle> = Vec::new();
        let mut wait_offset = 0usize;
        let mut wait_schedule = SupervisionWaitSchedule::supervision();
        loop {
            stopped(signals)?;
            reap_listener_children(&mut children, source_manifest, &mut failure_status)?;
            if !eof {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        eof = true;
                        wait_schedule.record_activity();
                        if skip > 0 {
                            bail!("listener producer ended before its committed stream offset");
                        }
                        if !record.is_empty() {
                            if let Some(journal) = journal.as_deref_mut() {
                                journal.set_listener_stream_offset(stream_offset);
                            }
                            fire_supervised(
                                FiniteRun {
                                    program: body,
                                    registry,
                                    options,
                                    signals,
                                },
                                Some((binding, std::mem::take(&mut record))),
                                emit,
                                result,
                                journal.as_deref_mut(),
                                supervision,
                                health,
                            )?;
                            reap_listener_children(
                                &mut children,
                                source_manifest,
                                &mut failure_status,
                            )?;
                            if finish_listener_at_limit(limits, result, failure_status)? {
                                health.state = SupervisionState::Stopped;
                                supervision.notify(health);
                                return Ok(());
                            }
                        }
                    }
                    Ok(count) => {
                        wait_schedule.record_activity();
                        let chunk_start = stream_offset;
                        stream_offset += count as u64;
                        let discarded = skip.min(count as u64) as usize;
                        skip -= discarded as u64;
                        let mut offset = discarded;
                        let mut batch = Vec::new();
                        while offset < count {
                            let (length, terminated) = next_record_segment(
                                &buffer[offset..count],
                                record.len(),
                                limits.max_record_bytes,
                            )?;
                            record.extend_from_slice(&buffer[offset..offset + length]);
                            offset += length;
                            if terminated {
                                batch.push(checkpoint::PendingListenerRecord {
                                    stream_offset: chunk_start + offset as u64,
                                    bytes: std::mem::take(&mut record),
                                });
                            }
                        }
                        let mut first_in_queue = false;
                        if batch.len() > 1 {
                            if let Some(journal) = journal.as_deref_mut() {
                                let batch_bytes = batch
                                    .iter()
                                    .fold(0usize, |acc, r| acc.saturating_add(r.bytes.len()));
                                if batch_bytes <= checkpoint::MAX_PENDING_LISTENER_BYTES {
                                    journal.enqueue_pending_listener_records(&batch)?;
                                    first_in_queue = true;
                                } else {
                                    journal.enqueue_pending_listener_records(&batch[1..])?;
                                }
                            }
                        }
                        for (index, pending) in batch.into_iter().enumerate() {
                            let in_queue = index > 0 || first_in_queue;
                            let count_before = journal
                                .as_deref()
                                .map_or(0, Journal::pending_listener_record_count);
                            if let Some(journal) = journal.as_deref_mut() {
                                journal.set_listener_stream_offset(pending.stream_offset);
                            }
                            fire_supervised(
                                FiniteRun {
                                    program: body,
                                    registry,
                                    options,
                                    signals,
                                },
                                Some((binding, pending.bytes)),
                                emit,
                                result,
                                journal.as_deref_mut(),
                                supervision,
                                health,
                            )?;
                            if let Some(journal) = journal.as_deref_mut() {
                                if in_queue
                                    && count_before > 0
                                    && journal.pending_listener_record_count() == count_before
                                {
                                    journal.pop_pending_listener_record()?;
                                }
                            }
                            reap_listener_children(
                                &mut children,
                                source_manifest,
                                &mut failure_status,
                            )?;
                            if finish_listener_at_limit(limits, result, failure_status)? {
                                if let Some(journal) = journal.as_deref_mut() {
                                    journal.clear_pending_listener_records()?;
                                }
                                health.state = SupervisionState::Stopped;
                                supervision.notify(health);
                                return Ok(());
                            }
                        }
                        continue;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        if supervision.restart_policy.is_some() && restartable_source {
                            read_error = Some(format!("reading listener: {error}"));
                            eof = true;
                        } else {
                            return Err(error).context("reading listener");
                        }
                    }
                }
            }
            if (eof && children.0.iter().all(|child| child.reaped)) || read_error.is_some() {
                drop(reader);
                drop(children);
                let (exit, reason) = if let Some(message) = read_error {
                    (SupervisedExit::Failure, message)
                } else if let Some(status) = failure_status {
                    (
                        SupervisedExit::Failure,
                        format!("listener failed ({status})"),
                    )
                } else {
                    (
                        SupervisedExit::CleanExit,
                        "listener exited cleanly".to_owned(),
                    )
                };
                match supervise_listener_exit(
                    restartable_source,
                    exit,
                    reason,
                    run_started,
                    &mut attempts,
                    signals,
                    options,
                    supervision,
                    health,
                )? {
                    ListenerStopAction::Stop => return Ok(()),
                    ListenerStopAction::Restart => continue 'supervise,
                }
            }
            wait_for_listener_event(
                &mut reader,
                &children,
                &mut wait_handles,
                &mut wait_offset,
                &mut wait_schedule,
                signals.deadline,
                eof,
            );
        }
    }
}

#[cfg(all(test, feature = "test-fixtures"))]
mod native_listener_tests {
    use super::*;

    struct FixtureListenerRun {
        result: Result<()>,
        output: Vec<Vec<u8>>,
        accounting: ServiceResult,
    }

    fn run_fixture_status_source(status: i32, outcomes: serde_json::Value) -> FixtureListenerRun {
        let directory = tempfile::tempdir().unwrap();
        let fixture = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("native-fixture.exe");
        assert!(fixture.is_file(), "native fixture binary is missing");
        let manifest = serde_json::json!({
            "name": "test.producer",
            "binary": fixture,
            "parameters": {},
            "arguments": [
                {"literal": "produce-exit"},
                {"literal": status.to_string()}
            ],
            "contract": {
                "version": 1,
                "output": {"type": "bytes", "encoding": "raw"},
                "outcomes": outcomes
            }
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let program = crate::parser::parse(
            "listen to test.producer\nwhenever a line arrives as event\n  then encode event as json\n",
        )
        .unwrap();
        let (_, body) = split_program(&program);
        let Trigger::Listen {
            source, binding, ..
        } = program.trigger.as_ref().unwrap()
        else {
            panic!("listener trigger")
        };
        let signals = Signals::with_cancellation(Arc::new(AtomicBool::new(false)), false).unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            command_timeout: Some(Duration::from_secs(1)),
            ..RunOptions::new(directory.path().to_path_buf())
        };
        let mut output = Vec::new();
        let mut result = ServiceResult::default();
        let listener_result = listen(
            source,
            binding,
            FiniteRun {
                program: &body,
                registry: &registry,
                options: &options,
                signals: &signals,
            },
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &mut |bytes, _, _| {
                output.push(bytes.to_vec());
                Ok(())
            },
            &mut result,
            None,
            &SupervisionOptions::default(),
            &mut SupervisionHealth::default(),
        );
        FixtureListenerRun {
            result: listener_result,
            output,
            accounting: result,
        }
    }

    #[test]
    fn a_quiet_native_listener_cancels_without_waiting_for_producer_eof() {
        let directory = tempfile::tempdir().unwrap();
        let fixture = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("native-fixture.exe");
        assert!(fixture.is_file(), "native fixture binary is missing");
        let binary = serde_json::to_string(fixture.to_str().unwrap()).unwrap();
        let program = crate::parser::parse(&format!(
            "listen to {binary} with arguments [\"sleep\", \"5000\"]\nwhenever a line arrives as event\n  run {binary} with arguments [\"copy\"]\n"
        )).unwrap();
        let (_, body) = split_program(&program);
        let Trigger::Listen {
            source, binding, ..
        } = program.trigger.as_ref().unwrap()
        else {
            panic!("listener trigger")
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancelled.clone();
        let cancellation = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            worker_cancel.store(true, Ordering::Relaxed);
        });
        let signals = Signals::with_cancellation(cancelled, false).unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            command_timeout: Some(Duration::from_secs(1)),
            ..RunOptions::new(directory.path().to_path_buf())
        };
        let started = Instant::now();
        let result = listen(
            source,
            binding,
            FiniteRun {
                program: &body,
                registry: &Registry::default(),
                options: &options,
                signals: &signals,
            },
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &mut |_, _, _| Ok(()),
            &mut ServiceResult::default(),
            None,
            &SupervisionOptions::default(),
            &mut SupervisionHealth::default(),
        );
        cancellation.join().unwrap();
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "quiet producer blocked cancellation"
        );
    }

    #[test]
    fn native_listener_uses_declared_success_statuses_and_rejects_other_outcomes() {
        let successful = run_fixture_status_source(
            7,
            serde_json::json!([{"status": 7, "name": "complete", "kind": "success"}]),
        );
        successful.result.unwrap();
        assert_eq!(successful.output.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&successful.output[0]).unwrap(),
            serde_json::json!("event\n")
        );
        assert_eq!(successful.accounting.launched_processes, 1);

        let explicit_failure = run_fixture_status_source(
            8,
            serde_json::json!([
                {"status": 7, "name": "complete", "kind": "success"},
                {"status": 8, "name": "failed", "kind": "failure"}
            ]),
        );
        assert!(format!("{:#}", explicit_failure.result.unwrap_err()).contains("listener failed"));
        assert_eq!(explicit_failure.output.len(), 1);
        assert_eq!(explicit_failure.accounting.launched_processes, 1);

        let unmapped = run_fixture_status_source(
            9,
            serde_json::json!([{"status": 7, "name": "complete", "kind": "success"}]),
        );
        assert!(format!("{:#}", unmapped.result.unwrap_err()).contains("listener failed"));
        assert_eq!(unmapped.output.len(), 1);
        assert_eq!(unmapped.accounting.launched_processes, 1);
    }
}
