// Included only on Windows; the parser, validation, cache, branches, JSON,
// same-file calls and checkpoint state machine remain shared with Unix.
use crate::platform::windows::{available, Job};
use std::os::windows::io::{AsHandle, AsRawHandle};
use windows_sys::Win32::{
    Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{WaitForMultipleObjects, WaitForSingleObject},
};

/// Longest the supervising loop blocks initially before it re-polls stdout,
/// stderr and cancellation. Anonymous pipes are not waitable on Windows, so
/// this bounds active pipe polling; a child exit wakes the loop immediately.
const SUPERVISION_SLICE: Duration = Duration::from_millis(10);
/// Upper bound for adaptive backoff when supervised children and pipes are idle.
/// Keeps idle re-poll wakeups at or below 20 Hz (down from 1,000 Hz in the
/// original 1 ms loop) while staying inside the 100 ms cancellation target.
const SUPERVISION_MAX_SLICE: Duration = Duration::from_millis(50);
/// `WaitForMultipleObjects` accepts at most `MAXIMUM_WAIT_OBJECTS` (64) handles
/// per call. When more children are live, supervision rotates a contiguous
/// 64-handle window instead of falling back to blind sleeping.
const MAX_SUPERVISION_WAIT_HANDLES: usize = 64;

/// Converts a finite duration to a Win32 wait timeout in milliseconds, clamping
/// below `INFINITE` (`u32::MAX`) so a wait can never block past its deadline.
fn duration_to_wait_ms(duration: Duration) -> u32 {
    duration.as_millis().min(u128::from(u32::MAX - 1)) as u32
}

/// Adaptive wait-slice schedule for supervision loops whose kernel objects do
/// not all expose waitable readiness (for example anonymous Windows pipes).
///
/// Activity (pipe bytes, stderr progress, or a signalled process handle) resets
/// the interval to `initial`; consecutive idle timeouts double it up to `max`.
/// Wait timeouts are always capped by the remaining caller `deadline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SupervisionWaitSchedule {
    initial: Duration,
    max: Duration,
    current: Duration,
}

impl SupervisionWaitSchedule {
    const fn new(initial: Duration, max: Duration) -> Self {
        let bounded_max = if max.as_nanos() < initial.as_nanos() {
            initial
        } else {
            max
        };
        Self {
            initial,
            max: bounded_max,
            current: initial,
        }
    }

    const fn supervision() -> Self {
        Self::new(SUPERVISION_SLICE, SUPERVISION_MAX_SLICE)
    }

    fn record_activity(&mut self) {
        self.current = self.initial;
    }

    fn next_wait_capped(&mut self, deadline: Option<Instant>) -> Duration {
        let slice = self.current;
        let next = self.current.saturating_mul(2);
        self.current = if next > self.max { self.max } else { next };
        match deadline {
            Some(end) => end.saturating_duration_since(Instant::now()).min(slice),
            None => slice,
        }
    }
}

/// Selects a contiguous window of at most `MAX_SUPERVISION_WAIT_HANDLES`
/// handles, advancing `offset` across calls so pipelines wider than 64 stages
/// still wake immediately on kernel process-handle exits without allocating.
fn next_wait_window<'a>(
    handles: &'a [std::os::windows::io::RawHandle],
    offset: &mut usize,
) -> &'a [std::os::windows::io::RawHandle] {
    let len = handles.len();
    if len <= MAX_SUPERVISION_WAIT_HANDLES {
        *offset = 0;
        return handles;
    }
    let start = (*offset % len).min(len - MAX_SUPERVISION_WAIT_HANDLES);
    *offset = (start + MAX_SUPERVISION_WAIT_HANDLES) % len;
    &handles[start..start + MAX_SUPERVISION_WAIT_HANDLES]
}

struct ManagedChild {
    child: Child,
    job: Job,
    reaped: bool,
    stderr: Option<std::process::ChildStderr>,
    diagnostic: Vec<u8>,
    diagnostic_truncated: bool,
    downstream_state: Arc<AtomicU8>,
}
#[derive(Default)]
struct Children(
    Vec<ManagedChild>,
    Option<Arc<Mutex<Vec<bool>>>>,
    Vec<std::thread::JoinHandle<()>>,
    Arc<Mutex<Option<String>>>,
);
const DOWNSTREAM_CLOSED: u8 = 1;
const DOWNSTREAM_CLOSED_WHILE_RUNNING: u8 = 2;
impl Children {
    fn check_bridge_error(&self) -> Result<()> {
        let error = self
            .3
            .lock()
            .map_err(|_| anyhow!("native pipeline bridge error lock poisoned"))?
            .take();
        if let Some(error) = error {
            bail!("native pipeline bridge failed: {error}");
        }
        Ok(())
    }

    fn finish_bridges(&mut self) -> Result<()> {
        for bridge in self.2.drain(..) {
            bridge
                .join()
                .map_err(|_| anyhow!("native pipeline bridge panicked"))?;
        }
        self.check_bridge_error()
    }
}
/// Non-reaping liveness probe for a Windows child: a signalled process handle
/// (zero-timeout wait) means the process has exited. Takes only `&Child` so
/// the abort path can poll for early exit while `Children`'s drop still owns
/// the final reaping wait.
fn child_exited(child: &Child) -> bool {
    // SAFETY: WaitForSingleObject only observes the process handle, and a
    // zero timeout never blocks. Any failure (WAIT_FAILED) reads as still
    // running, so teardown stays bounded by the grace wait rather than
    // skipping a wait the drop would still perform.
    let status = unsafe { WaitForSingleObject(child.as_handle().as_raw_handle(), 0) };
    status == WAIT_OBJECT_0
}

#[cfg(all(test, windows))]
mod child_exited_tests {
    use super::*;

    #[test]
    fn exited_and_running_processes_read_correctly() {
        // A reaped, exited child handle reads as exited.
        let mut exited = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawning an exiting probe");
        exited.wait().expect("reaping the exiting probe");
        assert!(child_exited(&exited));
        // A live sleeper reads as running, then as exited after the kill.
        let mut sleeper = std::process::Command::new("cmd")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawning a sleeping probe");
        assert!(!child_exited(&sleeper));
        sleeper.kill().expect("stopping the sleeping probe");
        sleeper.wait().expect("reaping the sleeping probe");
        assert!(child_exited(&sleeper));
    }
}

/// Bounded graceful shutdown for Windows groups (issue #525): best-effort
/// `CTRL_BREAK_EVENT` to every live process group up front, one grace wait
/// shared by all groups with early exit, then the job object ends stragglers.
/// Never blocks longer than `grace` plus a poll slice no matter how many
/// groups are still running, so cancellation and timeout paths stay bounded
/// with no leaks.
///
/// Takes the run's own `Signals` for the grace, keeping the Unix/Windows call
/// shape symmetric. The break itself is signal-agnostic on Windows, so the
/// run's cancel slot is intentionally not read here: no process-global signal
/// number can poison another run's abort.
fn windows_escalate_unreaped_for_abort(children: &Children, signals: &Signals) {
    let grace = signals.kill_grace;
    // Signal the whole owned set first so one slow ignorer cannot delay the
    // polite signal to the rest. The pid comes from a live `Child` whose
    // handle is still open, which keeps Windows from recycling it; a group
    // that already exited simply ignores the best-effort break.
    let live: Vec<u32> = children
        .0
        .iter()
        .filter(|child| !child.reaped && !child_exited(&child.child))
        .map(|child| child.child.id())
        .collect();
    for pid in &live {
        crate::platform::windows::Job::send_ctrl_break(*pid);
    }
    if live.is_empty() || grace.is_zero() {
        return;
    }
    // `check_native_abort` holds `&Children`, so reaping here would fight the
    // `Children` drop that owns the final wait. Wait on the unreaped child
    // process handles with `bWaitAll = 1` so a trapping child that flushes and
    // exits wakes shutdown immediately with zero idle polling; the drop then
    // reaps, and the job object ends any ignorer. Bounded by `grace`.
    // Checked addition: an unrepresentable grace is refused at run entry
    // (issue #752), but abort cleanup must never panic — skip the wait and
    // let the `Children` drop terminate the jobs at once.
    let Some(deadline) = std::time::Instant::now().checked_add(grace) else {
        return;
    };
    let handles: Vec<std::os::windows::io::RawHandle> = children
        .0
        .iter()
        .filter(|child| !child.reaped)
        .map(|child| child.child.as_handle().as_raw_handle())
        .collect();
    if handles.is_empty() {
        return;
    }
    for chunk in handles.chunks(MAX_SUPERVISION_WAIT_HANDLES) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        let count = chunk.len() as u32;
        let millis = duration_to_wait_ms(remaining);
        // SAFETY: every handle in `chunk` is a live process handle owned by a
        // `Child` in `children`, which outlives this call. `count` is at most
        // `MAX_SUPERVISION_WAIT_HANDLES` (64), `bWaitAll = 1` waits until every
        // process in the chunk exits or `millis` (< INFINITE) elapses, and the
        // call only observes handle state without modifying or closing handles.
        let status = unsafe { WaitForMultipleObjects(count, chunk.as_ptr(), 1, millis) };
        if status == WAIT_TIMEOUT {
            return;
        }
        if status == WAIT_FAILED {
            let mut backoff =
                SupervisionWaitSchedule::new(Duration::from_millis(5), Duration::from_millis(25));
            loop {
                if children
                    .0
                    .iter()
                    .filter(|child| !child.reaped)
                    .all(|child| child_exited(&child.child))
                {
                    return;
                }
                let wait = backoff.next_wait_capped(Some(deadline));
                if wait.is_zero() {
                    return;
                }
                std::thread::sleep(wait);
            }
        }
    }
}
impl Drop for Children {
    fn drop(&mut self) {
        if let Some(target) = &self.1 {
            if let Ok(mut target) = target.lock() {
                for (target, child) in target.iter_mut().zip(&self.0) {
                    *target = child.diagnostic_truncated;
                }
            }
        }
        for child in &self.0 {
            child.job.terminate();
        }
        // Never hang teardown: wait directly on each child's process handle so
        // exit wakes immediately, re-terminating with adaptive backoff up to
        // the teardown deadline.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        for child in &mut self.0 {
            if child.reaped {
                continue;
            }
            let mut backoff = SupervisionWaitSchedule::supervision();
            loop {
                match child.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        let wait = backoff.next_wait_capped(Some(deadline));
                        if wait.is_zero() {
                            break;
                        }
                        child.job.terminate();
                        let raw = child.child.as_handle().as_raw_handle();
                        let millis = duration_to_wait_ms(wait);
                        // SAFETY: `raw` is a live process handle owned by
                        // `child.child`, which outlives this call. `millis` is
                        // clamped below INFINITE, and WaitForSingleObject only
                        // observes the handle without closing or mutating it.
                        let status = unsafe { WaitForSingleObject(raw, millis) };
                        if status == WAIT_FAILED {
                            std::thread::sleep(wait);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        for bridge in self.2.drain(..) {
            let _ = bridge.join();
        }
    }
}
/// Drains up to one read budget of captured stderr. Returns `(busy, read_any)`:
/// `busy` is true when the whole budget was used (more bytes may be waiting),
/// and `read_any` is true when bytes or EOF were observed so adaptive backoff
/// resets.
fn drain_diagnostic(child: &mut ManagedChild, signals: &Signals) -> Result<(bool, bool)> {
    let mut reads = 0usize;
    let mut saw_eof = false;
    if let Some(reader) = child.stderr.as_mut() {
        let mut buffer = [0u8; 8192];
        // A continuously writable stderr must yield to stdout, status,
        // cancellation and deadline checks in the supervising loop.
        for _ in 0..16 {
            match available(reader.as_handle())? {
                None => {
                    child.stderr = None;
                    saw_eof = true;
                    break;
                }
                Some(0) => break,
                Some(count) => {
                    reads += 1;
                    let count = reader.read(&mut buffer[..count.min(8192)])?;
                    let limit = if FORCE_STDERR_CAPTURE.with(std::cell::Cell::get) {
                        FORCED_STDERR_CAPTURE_LIMIT
                    } else {
                        MAX_DIAGNOSTIC_BYTES_PER_STAGE
                    };
                    let remaining = limit.saturating_sub(child.diagnostic.len());
                    let keep = count.min(remaining);
                    if let Some((budget, limit)) = &signals.group_diagnostic_budget {
                        reserve_group_capture(budget, *limit, keep)?;
                    }
                    child.diagnostic.extend_from_slice(&buffer[..keep]);
                    child.diagnostic_truncated |= keep < count;
                    if count == 0 {
                        child.stderr = None;
                        saw_eof = true;
                        break;
                    }
                }
            }
        }
    }
    Ok((reads == 16, reads > 0 || saw_eof))
}
/// Blocks until an unreaped child's process handle is signalled or one
/// adaptive supervision slice (capped by the group deadline) passes.
/// Anonymous pipes are not waitable, so pipe readiness is picked up at each
/// slice while child exit wakes immediately. Returns `true` when a process
/// handle signalled.
///
/// Synchronization invariants:
/// - `wait_handles` is reused across calls to avoid per-pass heap allocation.
/// - Every handle is borrowed from an unreaped `Child` inside `children`, which
///   is kept alive for the duration of the wait call.
/// - When more than 64 children are unreaped, `next_wait_window` rotates a
///   contiguous 64-handle slice instead of falling back to blind sleeping.
/// - Timeouts are always clamped below `INFINITE` (`u32::MAX`).
fn wait_for_supervision_event(
    children: &Children,
    wait_handles: &mut Vec<std::os::windows::io::RawHandle>,
    wait_offset: &mut usize,
    wait_schedule: &mut SupervisionWaitSchedule,
    signals: &Signals,
) -> bool {
    let timeout = wait_schedule.next_wait_capped(signals.deadline);
    if timeout.is_zero() {
        return false;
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
    // SAFETY: `window` contains `count` (1..=64) live process handles owned by
    // unreaped `Child` values in `children`, which outlives this call. `bWaitAll`
    // is 0 (wake on any exit), `millis` is strictly less than INFINITE, and
    // WaitForMultipleObjects only observes the handles without modifying them.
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
/// Reads only what a pipe already holds, so draining a failed command's stdout never
/// waits for a writer that is still alive.
struct AvailableStdout<'a>(&'a mut std::process::ChildStdout);

impl Read for AvailableStdout<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let available = available(self.0.as_handle())
            .map_err(|error| std::io::Error::other(format!("{error:#}")))?;
        match available {
            None | Some(0) => Ok(0),
            Some(count) => {
                let length = buffer.len().min(count);
                self.0.read(&mut buffer[..length])
            }
        }
    }
}

fn windows_statuses(
    children: &mut Children,
    calls: &[(&Invocation, &Manifest, usize)],
    observed_stages: &mut [Option<execution_result::StageResult>],
    options: &RunOptions,
    signals: &Signals,
    last_status: &mut Option<i32>,
    started: Instant,
) -> Result<(bool, bool)> {
    children.check_bridge_error()?;
    let mut stderr_busy = false;
    let mut saw_activity = false;
    for (index, managed) in children.0.iter_mut().enumerate() {
        let (busy, read_any) = drain_diagnostic(managed, signals)?;
        stderr_busy |= busy;
        saw_activity |= read_any;
        if !managed.reaped {
            if let Some(status) = managed.child.try_wait()? {
                managed.reaped = true;
                saw_activity = true;
                managed.job.terminate();
                drain_exited_diagnostic(managed, signals)?;
                let code = status.code();
                if index + 1 == calls.len() {
                    *last_status = code.map(|code| {
                        if code == (13 << 8) && INHERIT_TERMINAL_STDOUT.with(|flag| flag.get()) {
                            141
                        } else {
                            code
                        }
                    });
                }
                let stderr = captured_stage_stderr(calls[index].0, calls[index].1, signals)
                    .then(|| managed.diagnostic.clone());
                let downstream_state = managed.downstream_state.load(Ordering::Acquire);
                let downstream_closed = downstream_state & DOWNSTREAM_CLOSED != 0;
                let downstream_closed_while_running =
                    downstream_state & DOWNSTREAM_CLOSED_WHILE_RUNNING != 0;
                let has_downstream = index + 1 < calls.len();
                let known_broken_pipe_status = code.is_some_and(|code| {
                    code == 1
                        || code == 120
                        || code == (13 << 8)
                        || code == 141
                        || code == 0xC000014Bu32 as i32
                });
                observed_stages[index] = Some(if let Some(code) = code {
                    execution_result::StageResult::exited(
                        calls[index].2,
                        calls[index].1.name_for(calls[index].0),
                        code,
                        calls[index].1.outcome_for(code),
                        stderr,
                    )
                    .with_broken_pipe(has_downstream && downstream_closed)
                } else {
                    execution_result::StageResult::signaled(
                        calls[index].2,
                        calls[index].1.name_for(calls[index].0),
                        execution_result::exit_signal(status),
                        stderr,
                    )
                });
                signals.record_job_stage_result(
                    index,
                    observed_stages[index]
                        .as_ref()
                        .expect("stage result was just set"),
                );
                lazy_event(
                    options.trace,
                    signals,
                    || serde_json::json!({"event":"exit","line":calls[index].2,"applet":calls[index].1.name_for(calls[index].0),"status":status.code(),"group_elapsed_us":started.elapsed().as_micros()}),
                )?;
                let implicit_success = code.is_some_and(|code| {
                    calls[index].1.outcome_for(code).kind == crate::contracts::OutcomeKind::Success
                });
                // A downstream close alone cannot explain an arbitrary exit
                // status: the producer may also have failed independently.
                // Only known conventions are suppressed for intermediate
                // stages, and only if the reader closed while the producer was
                // still running. Windows applications can choose arbitrary exit
                // codes, so 1 and Python's 120 remain ambiguous conventions;
                // an unrelated error using either code after a close cannot be
                // distinguished from a broken-pipe response.
                let broken_pipe = has_downstream
                    && known_broken_pipe_status
                    && (downstream_closed_while_running || code == Some(13 << 8));
                let inherited_reader_closed =
                    index + 1 == calls.len() && INHERIT_TERMINAL_STDOUT.with(|flag| flag.get());
                if broken_pipe || (code == Some(13 << 8) && inherited_reader_closed) {
                    continue;
                }
                if !(implicit_success || calls[index].0.status_binding.is_some() && code.is_some())
                {
                    drain_diagnostic(managed, signals)?;
                    return Err(CommandFailed {
                        line: calls[index].2,
                        operation: calls[index].1.name_for(calls[index].0).to_owned(),
                        status,
                        outcome: code.map(|code| calls[index].1.outcome_for(code)),
                        diagnostic: String::from_utf8_lossy(&managed.diagnostic)
                            .trim()
                            .to_owned(),
                        stderr: captured_stage_stderr(calls[index].0, calls[index].1, signals)
                            .then(|| managed.diagnostic.clone()),
                        stdout: None,
                        stages: collect_native_stages(calls, observed_stages, children, signals),
                    }
                    .into());
                }
            }
        }
    }
    Ok((stderr_busy, saw_activity))
}
fn execute_group_with_sink(
    request: GroupRequest<'_>,
    sink: Option<&mut streaming::LineSink<'_>>,
) -> Result<GroupOutput> {
    let started = Instant::now();
    // The inner call returns only after its children are dropped (killed and
    // reaped), so the elapsed time is spawn to reap (issue #310).
    execute_group_from(request, sink, started)
        .map_err(|error| execution_result::attach_timeout_elapsed(error, started))
}

fn execute_group_from(
    request: GroupRequest<'_>,
    mut sink: Option<&mut streaming::LineSink<'_>>,
    started: Instant,
) -> Result<GroupOutput> {
    let GroupRequest {
        registry,
        calls,
        input,
        mut prepared_first_call,
        bindings,
        cwd,
        options,
        launched,
        signals,
    } = request;
    validate_kill_grace(options.kill_grace)?;
    let timeout_policy = spawn::group_timeout_policy(calls, options.command_timeout);
    if let Some(kill_after_ms) = timeout_policy.kill_after_ms {
        validate_kill_grace(std::time::Duration::from_millis(kill_after_ms))?;
    }
    let launch_cwd = cwd;
    let cwd: &Path = cwd;
    let mut children = Children(
        Vec::with_capacity(calls.len()),
        signals.job_diagnostic_truncation.clone(),
        Vec::new(),
        Arc::new(Mutex::new(None)),
    );
    let mut observed_stages = vec![None; calls.len()];
    let mut input = Some(input);
    let mut previous = None;
    let mut writer = None;
    let background_job = signals.job_launch_ack.is_some();
    let mut pending_spawn_events = Vec::new();
    let bounded = Signals {
        cancelled: signals.cancelled.clone(),
        drain: Arc::clone(&signals.drain),
        cleanup_cancel: Arc::clone(&signals.cleanup_cancel),
        cancel_signal: Arc::clone(&signals.cancel_signal),
        drain_stop: None,
        registrations: Vec::new(),
        owns_signal_handlers: false,
        capture_diagnostics: signals.capture_diagnostics,
        graph_service_cancellation: signals.graph_service_cancellation,
        background_jobs_allowed: signals.background_jobs_allowed,
        program_modules: Arc::clone(&signals.program_modules),
        sensitivity_floor: Arc::clone(&signals.sensitivity_floor),
        process_launches: Arc::clone(&signals.process_launches),
        process_observer: Arc::clone(&signals.process_observer),
        worker_pool: signals.worker_pool.clone(),
        outer_cancelled: signals.outer_cancelled.clone(),
        cancel_wakes: signals.cancel_wakes.clone(),
        unnotified_cancellation: signals.unnotified_cancellation,
        job_cancelled: signals.job_cancelled.clone(),
        job_launch_ack: signals.job_launch_ack.clone(),
        job_output_budget: signals.job_output_budget.clone(),
        job_output_limit: signals.job_output_limit,
        group_diagnostic_budget: signals.group_diagnostic_budget.clone(),
        prepared_job_commands: signals.prepared_job_commands.clone(),
        job_diagnostic_truncation: signals.job_diagnostic_truncation.clone(),
        job_stage_results: signals.job_stage_results.clone(),
        job_run_context: Arc::clone(&signals.job_run_context),
        output_writers: Arc::clone(&signals.output_writers),
        observer: signals.observer.clone(),
        kill_grace: options.kill_grace,
        #[cfg(test)]
        job_panic_before_ack: signals.job_panic_before_ack.clone(),
        fs_timeout: signals.fs_timeout,
        deadline: {
            // A declared `and timeout` bounds this pipeline group; the
            // smaller of it and `--command-timeout-ms` wins (issue #310).
            let per_command = calls
                .iter()
                .filter_map(|(call, _, _)| call.timeout_ms)
                .min()
                .map(std::time::Duration::from_millis);
            let command_deadline = options
                .command_timeout
                .into_iter()
                .chain(per_command)
                .min()
                .map(|d| {
                    started
                        .checked_add(d)
                        .context("command timeout is too large")
                })
                .transpose()?;
            match (signals.deadline, command_deadline) {
                (Some(total), Some(command)) => Some(total.min(command)),
                (Some(deadline), None) | (None, Some(deadline)) => Some(deadline),
                (None, None) => None,
            }
        },
    };
    let signals = &bounded;
    let result = (|| -> Result<GroupOutput> {
        if calls.is_empty() {
            bail!("cannot execute an empty native command group");
        }
        let sensitivities = signals.sensitivity_floor();
        for (_, manifest, _) in calls {
            crate::security::authorize_declared_filesystem_write(
                registry,
                manifest,
                &sensitivities,
            )?;
        }
        // The `execute-model` child reads `fixture`/`env_file` with no registry
        // access, so authorize the resolved values here, against the effective
        // working directory, before any child spawns.
        for (call, manifest, _) in calls {
            crate::capabilities::authorize_model_file_params(
                registry,
                manifest,
                &call.parameters,
                bindings,
                cwd,
                false,
            )?;
        }
        for (index, (_, manifest, line)) in calls.iter().enumerate() {
            if index + 1 != calls.len()
                && manifest.stdio().is_some_and(|stdio| {
                    stdio
                        .stdout
                        .is_some_and(|mode| mode != invocation_io::StdioDisposition::Capture)
                })
            {
                bail!("line {line}: only the final pipeline applet can discard or inherit stdout");
            }
        }
        // Under Actions hardening terminal-bound streams are captured and
        // re-emitted through the sanitizing writers, mirroring the Unix
        // `resolved_call_stdio` force-capture: a manifest `inherit` disposition
        // must sanitize on Windows exactly as it does on Unix instead of being
        // refused here as uncapturable.
        let hardening = crate::github_actions::enabled();
        let mut terminal_io = invocation_io::ResolvedStdio::resolve(
            calls.last().expect("nonempty group").1.stdio(),
            invocation_io::StdioDisposition::Capture,
            if signals.capture_diagnostics || hardening {
                invocation_io::StdioDisposition::Capture
            } else {
                invocation_io::StdioDisposition::Inherit
            },
        );
        if hardening {
            if terminal_io.stdout == invocation_io::StdioDisposition::Inherit {
                terminal_io.stdout = invocation_io::StdioDisposition::Capture;
            }
            if terminal_io.stderr == invocation_io::StdioDisposition::Inherit {
                terminal_io.stderr = invocation_io::StdioDisposition::Capture;
            }
        }
        if sink.is_some() && !terminal_io.captures_terminal_stdout() {
            bail!("streaming requires the final applet's stdout to be captured");
        }
        let (terminal_call, terminal_manifest, terminal_line) =
            calls.last().expect("nonempty group");
        if !terminal_io.captures_terminal_stdout()
            && (terminal_call.binding.is_some()
                || calls.iter().any(|(call, _, _)| call.cache)
                || terminal_manifest.output_kind().is_some())
        {
            bail!(
                "line {terminal_line}: discarded or inherited stdout cannot be bound, cached, or decoded as a typed output"
            );
        }
        // The run's model budget is held for the whole group only when a stage is
        // an `@execute-model` call; each such spawn leases one call from it.
        let model_budget = crate::capabilities::hold_model_budget(
            registry,
            calls
                .iter()
                .any(|(_, manifest, _)| manifest.binary == "@execute-model"),
        );
        let mut model_leases = Vec::new();
        // Set when a terminal-stage child's stdout is captured for the lossy
        // console relay below instead of inherited from a console.
        let mut console_relay = false;
        for (index, (call, manifest, line)) in calls.iter().enumerate() {
            spawn::check_native_abort_with_timeout(
                calls,
                &children,
                &observed_stages,
                signals,
                timeout_policy,
            )?;
            let binary;
            let mut command = if let Some(prepared) = &signals.prepared_job_commands {
                let prepared = prepared.get(index).with_context(|| {
                    format!("line {line}: missing preflighted background command")
                })?;
                binary = Cow::Borrowed(prepared.0.as_path());
                spawn::PreparedLaunch::new(prepared).command(
                    registry,
                    &manifest.name,
                    launch_cwd,
                )?
            } else {
                let (resolved_binary, argv) = match prepared_first_call.take() {
                    Some((path, argv)) => (path, GroupArguments::Owned(argv)),
                    None => (
                        binary_path_for_launch(manifest, call, cwd, registry).map_err(|error| {
                            native_spawn_failure(
                                format!(
                                    "line {line}: resolving executable for {}: {error:#}",
                                    manifest.name_for(call)
                                ),
                                index,
                                calls,
                                &children,
                                &mut observed_stages,
                                signals,
                            )
                        })?,
                        arguments_for_group_call(call, manifest, bindings)?,
                    ),
                };
                binary = Cow::Owned(resolved_binary);
                match &argv {
                    GroupArguments::Owned(argv) => crate::capabilities::command_for(
                        &binary,
                        argv.iter().map(|argument| OsStr::new(argument.as_str())),
                        registry,
                        &manifest.name,
                        launch_cwd,
                    )?,
                    GroupArguments::Borrowed(argv) => crate::capabilities::command_for(
                        &binary,
                        argv.iter().map(|argument| OsStr::new(argument.as_ref())),
                        registry,
                        &manifest.name,
                        launch_cwd,
                    )?,
                }
            };
            // A custom model endpoint is authorized like a remote origin before
            // the child spawns; see the Unix loop in `spawn.rs`.
            if manifest.binary == "@execute-model" {
                if let Some(granted) = crate::capabilities::authorize_model_endpoint_params(
                    registry,
                    manifest,
                    &call.parameters,
                    bindings,
                    &sensitivities,
                )? {
                    command.env(crate::capabilities::MODEL_GRANTED_ORIGIN_ENV, granted);
                }
            }
            let resolved_io = resolved_call_stdio(call, manifest, signals);
            let mut stdout_disposition = resolved_io.stdout_for_stage(index + 1 == calls.len());
            // A child that inherits a console writes through its own runtime,
            // which can reject non-UTF-8 bytes before this process sees them
            // (the ConPTY failure for #532: Rust stdio panics on 0xFF). Capture
            // a terminal-stage child instead when our stdout is a console and
            // relay its bytes below through the lossy console writer, which
            // substitutes U+FFFD. Redirected stdout is not a console, so it
            // keeps direct inheritance and its exact bytes; an interactive
            // (terminal-requested) child still owns the console. A redirected
            // stream attached by take_redirected_stdio below overrides this
            // capture with its file handle, preserving exact bytes there too.
            if stdout_disposition == invocation_io::StdioDisposition::Inherit
                && !terminal::requested()
                && stdio::stdout_is_console()
            {
                stdout_disposition = invocation_io::StdioDisposition::Capture;
                console_relay = true;
            }
            command
                .current_dir(cwd)
                .stdout(invocation_io::process_stdio(stdout_disposition))
                .stderr(invocation_io::process_stdio(resolved_io.stderr));
            if index + 1 == calls.len() {
                let (stdout, stderr) = redirect::take_redirected_stdio()?;
                if let Some(stdout) = stdout {
                    command.stdout(stdout);
                }
                if let Some(stderr) = stderr {
                    command.stderr(stderr);
                }
            }
            let mut bytes = None;
            let stdin = if index > 0 {
                // Keep the pipeline's read/write boundary in the runtime. The
                // bridge observes a downstream close and then closes the
                // producer's stdout pipe, causing the native producer to see
                // the platform's real broken-pipe error.
                let mut producer_stdout = previous.take().expect("prior native stdout");
                let (pipe_reader, mut pipe_writer) = std::io::pipe()?;
                let downstream_state = Arc::clone(&children.0[index - 1].downstream_state);
                let bridge_error = Arc::clone(&children.3);
                let producer_handle = children.0[index - 1]
                    .child
                    .as_handle()
                    .try_clone_to_owned()?;
                children.2.push(std::thread::spawn(move || {
                    match std::io::copy(&mut producer_stdout, &mut pipe_writer) {
                        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
                            // Check the process handle before closing its stdout
                            // reader. The producer cannot observe our induced
                            // broken pipe and exit until after this check.
                            let producer = producer_handle.as_raw_handle();
                            // SAFETY: the duplicated process handle remains owned
                            // by this bridge for the duration of the wait call.
                            let wait = unsafe { WaitForSingleObject(producer, 0) };
                            let state = DOWNSTREAM_CLOSED
                                | if wait == WAIT_TIMEOUT {
                                    DOWNSTREAM_CLOSED_WHILE_RUNNING
                                } else {
                                    0
                                };
                            downstream_state.store(state, Ordering::Release);
                            drop(producer_stdout);
                        }
                        Err(error) => {
                            if let Ok(mut slot) = bridge_error.lock() {
                                *slot = Some(error.to_string());
                            }
                        }
                        Ok(_) => {}
                    }
                }));
                Stdio::from(pipe_reader)
            } else if terminal::requested() {
                // The command owns the console, so its input is the console.
                Stdio::inherit()
            } else {
                match input.take().expect("initial input") {
                    Input::File(file) => Stdio::from(file),
                    Input::Stdin => Stdio::inherit(),
                    Input::Bytes(data) if !data.is_empty() => {
                        bytes = Some(data);
                        Stdio::piped()
                    }
                    _ => Stdio::null(),
                }
            };
            command.stdin(stdin);
            let model_lease = crate::capabilities::begin_model_call(
                &model_budget,
                manifest.binary == "@execute-model",
                || command.get_args().map(OsStr::to_os_string).collect(),
            )
            .map_err(|error| {
                spawn::model_budget_refusal(error, calls, &children, &observed_stages, signals)
            })?;
            let (spawned, model_lease) = match model_lease {
                Some(lease) => lease.spawn(|| Job::spawn(&mut command)),
                None => (Job::spawn(&mut command), None),
            };
            if let Some(lease) = model_lease {
                model_leases.push((index, lease));
            }
            let (mut child, job) = spawned.map_err(|error| {
                let failure = native_spawn_failure(
                    format!("line {line}: spawning {}: {error:#}", binary.display()),
                    index,
                    calls,
                    &children,
                    &mut observed_stages,
                    signals,
                );
                spawn::attach_launch_io_error(failure, error.downcast_ref::<std::io::Error>())
            })?;
            let pid = child.id();
            signals.record_process_launch();
            if let Some(data) = bytes {
                let mut target = child.stdin.take().expect("native stdin");
                writer = Some(std::thread::spawn(move || -> std::io::Result<()> {
                    match target.write_all(&data) {
                        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                        other => other,
                    }
                }));
            }
            previous = child.stdout.take();
            let stderr = child.stderr.take();
            children.0.push(ManagedChild {
                child,
                job,
                reaped: false,
                stderr,
                diagnostic: Vec::new(),
                diagnostic_truncated: false,
                downstream_state: Arc::new(AtomicU8::new(0)),
            });
            signals.record_job_stage_launch(jobs::StageLaunch {
                line: *line,
                applet: manifest.name_for(call).to_owned(),
                pid,
            });
            *launched += 1;
            if background_job {
                if options.trace {
                    pending_spawn_events.push((
                        *line,
                        manifest.name_for(call).to_owned(),
                        binary,
                        pid,
                    ));
                }
            } else {
                lazy_event(
                    options.trace,
                    signals,
                    || serde_json::json!({"event":"spawn","line":line,"applet":manifest.name_for(call),"binary":binary,"pid":pid}),
                )?;
            }
        }
        signals.acknowledge_job_launch(calls, &children)?;
        for (line, applet, binary, pid) in pending_spawn_events {
            lazy_event(
                options.trace,
                signals,
                || serde_json::json!({"event":"spawn","line":line,"applet":applet,"binary":binary,"pid":pid}),
            )?;
        }
        let mut stdout = previous.take();
        // Trailing bytes of a UTF-8 character split across relay chunks.
        let mut relay_pending: Vec<u8> = Vec::new();
        let mut output = Vec::new();
        let mut chunk = [0u8; 32768];
        let mut eof = stdout.is_none();
        let mut status = None;
        let mut wait_handles: Vec<std::os::windows::io::RawHandle> =
            Vec::with_capacity(children.0.len().min(MAX_SUPERVISION_WAIT_HANDLES));
        let mut wait_offset = 0usize;
        let mut wait_schedule = SupervisionWaitSchedule::supervision();
        // A failed command's captured stdout travels with its failure, so a caught
        // failure record shows what it printed, as `keep result` would.
        let attach_stdout = sink.is_none() && terminal_io.captures_terminal_stdout();
        loop {
            spawn::check_native_abort_with_timeout(
                calls,
                &children,
                &observed_stages,
                signals,
                timeout_policy,
            )
            .map_err(|error| attach_abort_stdout(error, &output))?;
            let (stderr_busy, status_activity) = windows_statuses(
                &mut children,
                calls,
                &mut observed_stages,
                options,
                signals,
                &mut status,
                started,
            )
            .map_err(|error| {
                let mut pipe = stdout.as_mut().filter(|_| !eof).map(AvailableStdout);
                spawn::attach_failed_stdout(
                    error,
                    spawn::FailedStdout {
                        attach: attach_stdout,
                        pipe: pipe.as_mut(),
                        output: &mut output,
                        limit: options.max_output_bytes,
                        signals,
                    },
                )
            })?;
            if status_activity {
                wait_schedule.record_activity();
            }
            if !eof {
                match available(stdout.as_ref().expect("captured stdout pipe").as_handle())? {
                    None => {
                        eof = true;
                        wait_schedule.record_activity();
                    }
                    Some(0) => {}
                    Some(count) => {
                        wait_schedule.record_activity();
                        let length = chunk.len().min(count);
                        let count = stdout
                            .as_mut()
                            .expect("captured stdout pipe")
                            .read(&mut chunk[..length])?;
                        if count == 0 {
                            eof = true;
                        } else {
                            if let Some(sink) = sink.as_deref_mut() {
                                if sink.push(&chunk[..count], signals)? {
                                    windows_statuses(
                                        &mut children,
                                        calls,
                                        &mut observed_stages,
                                        options,
                                        signals,
                                        &mut status,
                                        started,
                                    )?;
                                    return Ok(GroupOutput {
                                        bytes: output,
                                        typed_json: None,
                                        status,
                                        diagnostic: children
                                            .0
                                            .last()
                                            .map_or_else(Vec::new, |child| {
                                                child.diagnostic.clone()
                                            }),
                                        stdout_captured: false,
                                        stages: collect_native_stages(
                                            calls,
                                            &observed_stages,
                                            &children,
                                            signals,
                                        ),
                                    });
                                }
                            } else if console_relay {
                                // Relay as bytes arrive instead of retaining
                                // them: displayed bytes are not captured
                                // output, so the capture limit does not apply
                                // and the returned bytes stay empty, exactly
                                // as when the child inherited the console. The
                                // console writer replaces invalid sequences
                                // with U+FFFD, so this cannot fail the run on
                                // non-UTF-8 output.
                                let ready =
                                    stdio::console_relay_ready(&mut relay_pending, &chunk[..count]);
                                if !ready.is_empty() {
                                    stdio::write_with_deadline(
                                        1,
                                        &ready,
                                        &signals.cancelled,
                                        signals.deadline,
                                    )
                                    .context("writing terminal")?;
                                }
                            } else {
                                let remaining =
                                    options.max_output_bytes.saturating_sub(output.len());
                                let job_exceeded = count > remaining;
                                let requested = count.min(remaining);
                                let retained = signals.reserve_job_output(requested);
                                output.extend_from_slice(&chunk[..retained]);
                                if retained < count {
                                    let (message, scope) = if job_exceeded {
                                        (
                                            crate::runtime::output_limit_message(
                                                false,
                                                options.max_output_bytes,
                                            ),
                                            execution_result::OutputLimitScope::Element,
                                        )
                                    } else {
                                        (
                                            crate::runtime::output_limit_message(
                                                true,
                                                signals
                                                    .job_output_limit
                                                    .unwrap_or(options.max_output_bytes),
                                            ),
                                            execution_result::OutputLimitScope::Shared,
                                        )
                                    };
                                    return Err(native_output_limit_failure(
                                        message,
                                        scope,
                                        output,
                                        calls,
                                        &children,
                                        &observed_stages,
                                        signals,
                                    )
                                    .into());
                                }
                            }
                            continue;
                        }
                    }
                }
            }
            if eof && children.0.iter().all(|c| c.reaped) {
                children.finish_bridges()?;
                if console_relay && !relay_pending.is_empty() {
                    // A final incomplete sequence is displayed as U+FFFD by
                    // the lossy console writer, matching a truncated write.
                    let ready = std::mem::take(&mut relay_pending);
                    stdio::write_with_deadline(1, &ready, &signals.cancelled, signals.deadline)
                        .context("writing terminal")?;
                }
                if let Some(sink) = sink.as_deref_mut() {
                    sink.finish(signals)?;
                }
                // Only a successful final stage's captured stdout can settle its model call.
                let model_stdout = (status == Some(0)).then_some(output.as_slice());
                crate::capabilities::settle_model_leases(
                    model_leases,
                    calls.len() - 1,
                    model_stdout,
                );
                return Ok(GroupOutput {
                    bytes: output,
                    typed_json: None,
                    status,
                    diagnostic: children
                        .0
                        .last()
                        .map_or_else(Vec::new, |child| child.diagnostic.clone()),
                    stdout_captured: terminal_io.captures_terminal_stdout() && sink.is_none(),
                    stages: collect_native_stages(calls, &observed_stages, &children, signals),
                });
            }
            // Block on the children's process handles for at most one slice:
            // a child exit wakes the loop at once, and stdout, stderr and
            // cancellation are re-polled each slice. A stderr drain that used
            // its whole read budget loops straight back, so a flooding child
            // drains at pipe speed while the loop still yields each pass.
            if !stderr_busy {
                wait_for_supervision_event(
                    &children,
                    &mut wait_handles,
                    &mut wait_offset,
                    &mut wait_schedule,
                    signals,
                );
            }
        }
    })();
    // Kill jobs before joining a potentially blocked stdin writer. All inherited
    // pipe readers belong to these jobs, so cancellation releases the writer.
    drop(children);
    if let Some(writer) = writer {
        let write_result = writer
            .join()
            .map_err(|_| anyhow!("input writer panicked"))?;
        if result.is_ok() {
            write_result.context("feeding native stdin")?;
        }
    }
    result
}

/// Native CLI delegation retains stdio and an owned job rather than orphaning
/// a model request if its Windows parent is cancelled.
pub fn model_cli(arguments: &[String]) -> Result<i32> {
    let signals = Signals::register_with_deadline(None)?;
    let mut command = std::process::Command::new(bundled_model_applet()?);
    crate::platform::add_arguments(&mut command, arguments);
    crate::capabilities::apply_host_child_environment(&mut command)?;
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let (mut child, job) = Job::spawn(&mut command)?;
    let result = (|| -> Result<i32> {
        let mut wait_schedule = SupervisionWaitSchedule::supervision();
        loop {
            if signals.cancelled.load(Ordering::Relaxed) {
                bail!("model request cancelled; its remote outcome may be uncertain");
            }
            if let Some(status) = child.try_wait()? {
                return Ok(status.code().unwrap_or(1));
            }
            let wait = wait_schedule.next_wait_capped(signals.deadline);
            if !wait.is_zero() {
                let raw = child.as_handle().as_raw_handle();
                let millis = duration_to_wait_ms(wait);
                // SAFETY: `raw` is a live process handle owned by `child`,
                // which outlives this call. `millis` is clamped below INFINITE,
                // and WaitForSingleObject only observes the handle without
                // closing or mutating it.
                let status = unsafe { WaitForSingleObject(raw, millis) };
                if status == WAIT_FAILED {
                    std::thread::sleep(wait);
                }
            }
        }
    })();
    job.terminate();
    let _ = child.wait();
    result
}

/// Exit status for a run ended by an interrupt (128 plus the signal number).
pub fn interrupt_exit_code() -> Option<i32> {
    crate::platform::cancel_exit_code()
}

/// Record the signal that interrupted a run, so `main` can exit with 128 plus it.
/// Intended for handlers that only perform atomic stores.
pub fn record_interrupt(signal: i32) {
    crate::platform::record_cancel_signal(signal);
}
