enum Reader {
    Stdin(std::io::Stdin),
    Applet(ChildStdout),
}
impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Stdin(stdin) => stdin.read(buffer),
            Self::Applet(stdout) => stdout.read(buffer),
        }
    }
}
impl AsRawFd for Reader {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Stdin(stdin) => stdin.as_raw_fd(),
            Self::Applet(stdout) => stdout.as_raw_fd(),
        }
    }
}
struct Nonblocking {
    fd: RawFd,
    original: libc::c_int,
}
impl Nonblocking {
    fn set(fd: RawFd) -> Result<Self> {
        // `set` gets the descriptor of the `reader` that `listen` owns. That reader is declared
        // before the guard, so the fd stays open for the guard's whole life.
        let original = crate::platform::unix_ffi::set_nonblocking(fd)
            .context("setting listener nonblocking")?;
        Ok(Self { fd, original })
    }
}
impl Drop for Nonblocking {
    fn drop(&mut self) {
        // self.fd is the descriptor given to `set`. Its owner, `reader`, is declared before this
        // guard and so is dropped after it, leaving the fd open. The restored flags are the ones
        // that set read before adding O_NONBLOCK.
        let _ = crate::platform::unix_ffi::set_status_flags(self.fd, self.original);
    }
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
            if let Some(status) = reap_exited(&mut managed.child)? {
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
            ListenSource::Stdin => Reader::Stdin(std::io::stdin()),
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
                super::bind_parent_death_signal(&mut command);
                let mut child = command
                    .current_dir(&options.working_directory)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .process_group(0)
                    .spawn()
                    .with_context(|| format!("starting listener {:?}", manifest.name))?;
                signals.record_process_launch();
                result.launched_processes += 1;
                let pid = child.id();
                let reader = Reader::Applet(child.stdout.take().expect("listener stdout"));
                children.0.push(ManagedChild {
                    child,
                    reaped: false,
                    stderr: None,
                    diagnostic: Vec::new(),
                    diagnostic_truncated: false,
                });
                stopped(signals)?;
                trace_event(
                    options.trace,
                    signals,
                    || serde_json::json!({"event":"listener_spawn","applet":manifest.name_for(call),"pid":pid}),
                )?;
                reader
            }
        };
        let fd = reader.as_raw_fd();
        // Only the applet pipe is private to this process, so only it may be nonblocking. The
        // inherited stdin shares its status flags with the parent shell and any sibling holding the
        // same description, so it stays blocking and is read only after poll reports it readable.
        let nonblocking = match reader {
            Reader::Applet(_) => Some(Nonblocking::set(fd)?),
            Reader::Stdin(_) => None,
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
        loop {
            stopped(signals)?;
            reap_listener_children(&mut children, source_manifest, &mut failure_status)?;
            let readable = match reader {
                Reader::Applet(_) => true,
                Reader::Stdin(_) => {
                    match crate::platform::unix_ffi::poll_one(fd, libc::POLLIN, 0) {
                        Ok((ready, _)) => ready != 0,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => false,
                        Err(error) => return Err(error).context("polling listener"),
                    }
                }
            };
            if !eof && readable {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        eof = true;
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
                drop(nonblocking);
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
            let mut descriptor = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `descriptor` is one live pollfd with nfds 0 or 1, and `fd` belongs to `reader`, which lives throughout this loop.
            let ready = unsafe { libc::poll(&mut descriptor, if eof { 0 } else { 1 }, 20) };
            if ready == -1 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error).context("polling listener");
                }
            }
        }
    }
}

#[cfg(all(test, feature = "test-fixtures"))]
mod native_listener_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::time::Duration;

    struct FixtureListenerRun {
        result: Result<()>,
        output: Vec<Vec<u8>>,
    }

    fn run_fixture_status_source(status: i32, outcomes: serde_json::Value) -> FixtureListenerRun {
        let directory = tempfile::tempdir().unwrap();
        let exported = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("native-fixture{}", std::env::consts::EXE_SUFFIX));
        assert!(exported.is_file(), "native fixture binary is missing");
        // Stage a single-link copy: the exported binary shares links with
        // cargo's deps dir, which the trusted-executable gate rejects.
        let fixture = directory
            .path()
            .join(format!("native-fixture{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(&exported, &fixture).unwrap();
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
        let result = listen(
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
            &mut ServiceResult::default(),
            None,
            &SupervisionOptions::default(),
            &mut SupervisionHealth::default(),
        );
        FixtureListenerRun { result, output }
    }

    #[test]
    fn native_listener_drains_records_before_classifying_producer_exit() {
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

        let explicit_failure = run_fixture_status_source(
            8,
            serde_json::json!([
                {"status": 7, "name": "complete", "kind": "success"},
                {"status": 8, "name": "failed", "kind": "failure"}
            ]),
        );
        assert!(format!("{:#}", explicit_failure.result.unwrap_err()).contains("listener failed"));
        assert_eq!(explicit_failure.output.len(), 1);

        let unmapped = run_fixture_status_source(
            9,
            serde_json::json!([{"status": 7, "name": "complete", "kind": "success"}]),
        );
        assert!(format!("{:#}", unmapped.result.unwrap_err()).contains("listener failed"));
        assert_eq!(unmapped.output.len(), 1);
    }
}
