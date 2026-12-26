//! Reuse a parsed body for interval ticks, calendar ticks, or streamed line events.
use super::checkpoint::{CheckpointOptions, EmissionDeliveryState, Journal};
use super::resume;
use super::*;
use crate::schedule::{
    advance_cron_minute, compute_due_runs, next_cron_match_after, read_cron_progress,
    refuse_if_symlink, CronSchedule, MissedRunPolicy, ScheduleState,
};
use chrono::{Datelike, Local, TimeZone, Timelike};
use std::cell::RefCell;
use std::collections::{BTreeSet, VecDeque};
#[cfg(unix)]
use std::os::fd::RawFd;
use std::path::Path;
#[cfg(unix)]
use std::process::ChildStdout;
use std::time::Duration;

pub struct ServiceLimits {
    pub max_runs: Option<usize>,
    pub max_record_bytes: usize,
}

/// Runtime-owned inputs that bind an imported persistent program to its graph
/// execution without creating a second scheduler or registry scope.
#[cfg(feature = "graph")]
pub(crate) struct ProgramServiceContext {
    pub(crate) cancelled: Arc<AtomicBool>,
    pub(crate) cancel_wake: Arc<crate::tasks::CancellationWake>,
    pub(crate) deadline: Option<Instant>,
    pub(crate) module_session: Arc<crate::modules::ProgramModuleSession>,
    pub(crate) additional_sensitivity: crate::security::SensitivitySet,
    pub(crate) process_observer: ProcessObserver,
}

/// What to do when one or more scheduled ticks pass while a handler is busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissedTickPolicy {
    /// Drop overdue ticks and retain the original interval phase.
    Skip,
    /// Collapse any overdue ticks into at most one immediate handler run.
    Coalesce,
    /// Run a bounded number of overdue ticks, then discard the remainder.
    CatchUp { max_runs: usize },
}

/// How repeated local calendar minutes are treated during a clock change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarDedupPolicy {
    /// Treat each Unix epoch minute as a separate tick, including DST folds.
    AbsoluteMinute,
    /// Treat an identical local wall-clock minute as one tick, even in a DST fold.
    LocalMinute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduleOptions {
    pub missed_ticks: MissedTickPolicy,
    pub calendar_dedup: CalendarDedupPolicy,
}

impl Default for ScheduleOptions {
    fn default() -> Self {
        Self {
            missed_ticks: MissedTickPolicy::Skip,
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        }
    }
}

impl ScheduleOptions {
    fn validate(self) -> Result<()> {
        if let MissedTickPolicy::CatchUp { max_runs } = self.missed_ticks {
            if !(1..=MAX_CATCH_UP_RUNS).contains(&max_runs) {
                bail!("catch-up max_runs must be between 1 and {MAX_CATCH_UP_RUNS}");
            }
        }
        Ok(())
    }
}

const MAX_CATCH_UP_RUNS: usize = 64;
const CRON_CATCH_UP_LOOKBACK_MINUTES: i64 = 7 * 24 * 60;
const LOCAL_MINUTE_DEDUP_CAPACITY: usize = 2 * 24 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CalendarMinuteKey {
    Epoch(i64),
    Local(i32, u32, u32, u32, u32),
}

#[derive(Default)]
struct CalendarMinuteDedup {
    seen: BTreeSet<CalendarMinuteKey>,
    insertion_order: VecDeque<CalendarMinuteKey>,
}

impl CalendarMinuteDedup {
    fn accepts(
        &mut self,
        epoch_minute: i64,
        policy: CalendarDedupPolicy,
    ) -> Result<Option<chrono::DateTime<Local>>> {
        let Some(timestamp) = epoch_minute.checked_mul(60) else {
            bail!("calendar minute is out of range");
        };
        let Some(local) = Local.timestamp_opt(timestamp, 0).single() else {
            bail!("calendar minute is not representable in local time");
        };
        let key = match policy {
            CalendarDedupPolicy::AbsoluteMinute => CalendarMinuteKey::Epoch(epoch_minute),
            CalendarDedupPolicy::LocalMinute => CalendarMinuteKey::Local(
                local.year(),
                local.month(),
                local.day(),
                local.hour(),
                local.minute(),
            ),
        };
        if !self.seen.insert(key) {
            return Ok(None);
        }
        self.insertion_order.push_back(key);
        while self.insertion_order.len() > LOCAL_MINUTE_DEDUP_CAPACITY {
            if let Some(expired) = self.insertion_order.pop_front() {
                self.seen.remove(&expired);
            }
        }
        Ok(Some(local))
    }
}

/// Queue the cron ticks whose minutes lie in `last_minute + 1 ..= minute`.
/// `missed_ticks` decides which of the matching minutes survive; a tick is
/// `(epoch minute, local time)`.
fn queue_cron_ticks(
    schedule: &CronSchedule,
    dedup: &mut CalendarMinuteDedup,
    pending_ticks: &mut VecDeque<(i64, chrono::DateTime<Local>)>,
    last_minute: i64,
    minute: i64,
    missed_ticks: MissedTickPolicy,
    calendar_dedup: CalendarDedupPolicy,
) -> Result<()> {
    let first_minute = match missed_ticks {
        MissedTickPolicy::Skip => minute,
        MissedTickPolicy::Coalesce | MissedTickPolicy::CatchUp { .. } => {
            (minute - CRON_CATCH_UP_LOOKBACK_MINUTES + 1).max(last_minute + 1)
        }
    };
    let mut matched = Vec::new();
    for candidate_minute in first_minute..=minute {
        let candidate = match dedup.accepts(candidate_minute, calendar_dedup)? {
            Some(candidate) if schedule.matches(&candidate) => candidate,
            _ => continue,
        };
        matched.push((candidate_minute, candidate));
    }
    match missed_ticks {
        MissedTickPolicy::Skip => {
            if let Some(tick) = matched.into_iter().last() {
                pending_ticks.push_back(tick);
            }
        }
        MissedTickPolicy::Coalesce => {
            if let Some(tick) = matched.into_iter().last() {
                pending_ticks.clear();
                pending_ticks.push_back(tick);
            }
        }
        MissedTickPolicy::CatchUp { max_runs } => {
            let available = max_runs.saturating_sub(pending_ticks.len());
            for tick in matched.into_iter().take(available) {
                pending_ticks.push_back(tick);
            }
        }
    }
    Ok(())
}

fn missed_run_policy(policy: MissedTickPolicy) -> MissedRunPolicy {
    match policy {
        MissedTickPolicy::Skip => MissedRunPolicy::Skip,
        MissedTickPolicy::Coalesce => MissedRunPolicy::RunOnce,
        MissedTickPolicy::CatchUp { max_runs } => MissedRunPolicy::CatchUp { max_runs },
    }
}

/// Load durable schedule state for `spec`. Symlinks and non-regular targets
/// always return `Err`; missing, corrupt, or foreign-spec files return `Ok(None)`
/// so services preserve the `--schedule-state` contract of starting fresh.
fn load_durable_schedule_state(path: &Path, spec: &str) -> Result<Option<ScheduleState>> {
    refuse_if_symlink(path)?;
    match ScheduleState::load_optional(path) {
        Ok(Some(state)) if state.matches_spec(spec) => Ok(Some(state)),
        Ok(_) => Ok(None),
        Err(_) => {
            // Re-check symlink/non-regular refusal so load errors from corrupt
            // JSON fall back cleanly without ever ignoring a symlink target.
            refuse_if_symlink(path)?;
            Ok(None)
        }
    }
}

/// Save durable cron state atomically. When `fired_minute` is `Some`, advances
/// `last_fired_epoch_secs` and increments `total_runs`; otherwise updates only
/// `next_due_epoch_secs` (and lowers `last_fired_epoch_secs` on a backward clock
/// step so a restart does not stall on the old future timestamp).
fn save_cron_state(
    path: &Path,
    schedule: &CronSchedule,
    state: &mut ScheduleState,
    minute: i64,
    fired_minute: Option<i64>,
    saved_minute: &mut Option<i64>,
) -> Result<()> {
    if fired_minute.is_none() && *saved_minute == Some(minute) {
        return Ok(());
    }
    let next_due = next_cron_match_after(schedule, minute, None);
    if let Some(tick_minute) = fired_minute {
        state.record_run(tick_minute.saturating_mul(60), next_due);
    } else {
        let observed_secs = minute.saturating_mul(60);
        if state
            .last_fired_epoch_secs
            .is_some_and(|lf| observed_secs < lf)
        {
            state.last_fired_epoch_secs = Some(observed_secs);
        }
        state.next_due_epoch_secs = next_due;
    }
    state.save_atomic(path)?;
    *saved_minute = Some(minute);
    Ok(())
}

#[derive(Default, Debug)]
pub struct ServiceResult {
    pub runs: usize,
    pub cache_hits: usize,
    /// Successful child/helper process spawns during service setup and completed handlers.
    /// Descendants spawned internally by those processes are not included.
    pub launched_processes: usize,
}

pub(super) fn split_program(program: &Program) -> (Program, Program) {
    let line = match program.trigger.as_ref().expect("triggered program") {
        Trigger::Every { line, .. } | Trigger::Cron { line, .. } | Trigger::Listen { line, .. } => {
            *line
        }
    };
    let setup_length = program
        .steps
        .iter()
        .take_while(|step| step.line < line)
        .count();
    (
        Program {
            definitions: program.definitions.clone(),
            inputs: program.inputs.clone(),
            steps: program.steps[..setup_length].to_vec(),
            output: None,
            trigger: None,
        },
        Program {
            definitions: program.definitions.clone(),
            inputs: program.inputs.clone(),
            steps: program.steps[setup_length..].to_vec(),
            output: None,
            trigger: None,
        },
    )
}

/// Add synthetic awaits only for preflight, so service setup can start named
/// jobs that remain owned by the service until shutdown. Setup cannot await,
/// inspect, or cancel those service-lifetime handles itself.
pub(super) fn setup_for_validation(program: &Program) -> Program {
    let (mut setup, _) = split_program(program);
    let setup_jobs = setup
        .steps
        .iter()
        .filter_map(|step| match &step.kind {
            StepKind::SpawnJob { name, .. } => Some((step.line, name.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    setup
        .steps
        .extend(setup_jobs.into_iter().map(|(line, name)| crate::ast::Step {
            line,
            label: None,
            kind: StepKind::AwaitJob {
                name,
                status_binding: None,
                result_binding: None,
            },
        }));
    setup
}

fn stopped(signals: &Signals) -> Result<()> {
    if signals.cancelled.load(Ordering::Relaxed) {
        if signals.graph_service_cancellation {
            return Err(execution_result::ExecutionFailure::new(
                execution_result::ExecutionResult::runtime_failure(
                    execution_result::ExecutionKind::Cancelled,
                    "graph-owned program service cancelled",
                    execution_result::EffectCertainty::Uncertain,
                ),
            )
            .into());
        }
        bail!("program cancelled by signal");
    }
    check_deadline(signals.deadline)?;
    Ok(())
}

fn authorize_service_checkpoint(
    registry: &Registry,
    sensitivities: &crate::security::SensitivitySet,
) -> Result<()> {
    crate::security::authorize_persistence_set(
        registry,
        "workflow.checkpoint",
        crate::security::PersistenceKind::Checkpoint,
        sensitivities,
    )?;
    Ok(())
}

fn limit_reached(limits: &ServiceLimits, result: &ServiceResult) -> bool {
    limits.max_runs.is_some_and(|limit| result.runs >= limit)
}

fn listener_source_exited_successfully(
    manifest: &Manifest,
    status: std::process::ExitStatus,
) -> bool {
    status
        .code()
        .is_some_and(|code| manifest.outcome_for(code).kind == OutcomeKind::Success)
}

fn finish_listener(failure_status: Option<std::process::ExitStatus>) -> Result<()> {
    if let Some(status) = failure_status {
        bail!("listener failed ({status})");
    }
    Ok(())
}

fn finish_listener_at_limit(
    limits: &ServiceLimits,
    result: &ServiceResult,
    failure_status: Option<std::process::ExitStatus>,
) -> Result<bool> {
    if !limit_reached(limits, result) {
        return Ok(false);
    }
    finish_listener(failure_status)?;
    Ok(true)
}

fn trace_event(
    enabled: bool,
    signals: &Signals,
    value: impl FnOnce() -> serde_json::Value,
) -> Result<()> {
    if enabled {
        event(true, value(), signals)
    } else {
        Ok(())
    }
}

/// Find the next contiguous part of a listener record without scanning beyond
/// the configured record limit. The returned length includes a newline when
/// one is present.
fn next_record_segment(
    bytes: &[u8],
    record_len: usize,
    max_record_bytes: usize,
) -> Result<(usize, bool)> {
    if bytes.is_empty() {
        return Ok((0, false));
    }
    let remaining = max_record_bytes.saturating_sub(record_len);
    let probe_len = bytes.len().min(remaining.saturating_add(1));
    if let Some(newline) = bytes[..probe_len].iter().position(|byte| *byte == b'\n') {
        let length = newline + 1;
        if length > remaining {
            bail!("listener record exceeds {max_record_bytes} bytes");
        }
        return Ok((length, true));
    }
    if bytes.len() > remaining {
        bail!("listener record exceeds {max_record_bytes} bytes");
    }
    Ok((bytes.len(), false))
}

fn fire(
    run: FiniteRun<'_>,
    input: Option<(&str, Vec<u8>)>,
    emit: &mut impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
    result: &mut ServiceResult,
    mut journal: Option<&mut Journal>,
) -> Result<()> {
    let FiniteRun {
        program: body,
        registry,
        options,
        signals,
    } = run;
    stopped(signals)?;
    let started = Instant::now();
    let (input, binding) = match input {
        Some((name, bytes)) => {
            let text =
                String::from_utf8(bytes.clone()).context("listener records must be UTF-8 text")?;
            (
                Input::Bytes(bytes),
                Some((name.to_owned(), Value::String(text))),
            )
        }
        None => (Input::Empty, None),
    };
    let record_bytes = match &input {
        Input::Bytes(bytes) => bytes.len(),
        _ => 0,
    };
    // Recover any handler output durably staged in `pending_emission` before a
    // prior crash between handler completion and downstream delivery (#538).
    if let Some(journal) = journal.as_deref_mut() {
        if let Some(pending) = journal.pending_emission() {
            stopped(signals)?;
            resume::prepare(body, registry, journal)?;
            stopped(signals)?;
            let output = journal.pending_emission_bytes()?.unwrap_or_default();
            if pending.state == EmissionDeliveryState::PendingDelivery
                && !journal.emitted_matches(&output)
            {
                if let Err(error) = emit(&output, &signals.cancelled, signals.deadline) {
                    if authorize_service_checkpoint(registry, &signals.sensitivity_floor()).is_ok()
                    {
                        let _ = journal.fail(
                            &format!("{error:#}"),
                            signals.cancelled.load(Ordering::Relaxed),
                        );
                    }
                    return Err(error);
                }
                authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
                journal.mark_emission_delivered(&output)?;
            }
            authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
            journal.finish()?;
            stopped(signals)?;
            result.runs += 1;
            trace_event(
                options.trace,
                signals,
                || serde_json::json!({"event":"handler_end","run":result.runs,"elapsed_us":started.elapsed().as_micros(),"bytes":output.len()}),
            )?;
            return Ok(());
        }
    }
    let state_source = if let Some(journal) = journal.as_deref_mut() {
        if journal.has_pending() {
            stopped(signals)?;
            resume::prepare(body, registry, journal)?;
            stopped(signals)?;
            FiniteStateSource::Restore
        } else {
            let snapshot_output = match &input {
                Input::Bytes(bytes) => bytes.as_slice(),
                _ => &[],
            };
            let snapshot_bindings = binding.as_ref().map(|(name, value)| (name.as_str(), value));
            stopped(signals)?;
            authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
            stopped(signals)?;
            if binding.is_some() {
                journal.begin_listener_event_parts(
                    &options.working_directory,
                    snapshot_output,
                    snapshot_bindings,
                )?;
            } else {
                journal.begin_execution_parts(
                    &options.working_directory,
                    snapshot_output,
                    snapshot_bindings,
                )?;
            }
            stopped(signals)?;
            FiniteStateSource::Fresh
        }
    } else {
        FiniteStateSource::Fresh
    };
    if binding.is_some() {
        trace_event(
            options.trace,
            signals,
            || serde_json::json!({"event":"line_received","bytes":record_bytes}),
        )?;
    }
    trace_event(
        options.trace,
        signals,
        || serde_json::json!({"event":"handler_start","run":result.runs + 1}),
    )?;
    let lifecycle_active = active_lifecycle_installed();
    let finite = if let Some(journal) = journal.as_deref_mut() {
        if lifecycle_active {
            let state_snapshot = active_lifecycle_state_snapshot();
            let (finite, updated_bindings) = run_finite_with_lifecycle_state(
                body,
                registry,
                options,
                signals,
                input,
                binding,
                &state_snapshot,
                Some(journal),
                state_source,
            )?;
            if let Some(updated) = updated_bindings {
                commit_active_lifecycle_state(&updated)?;
            }
            finite
        } else {
            run_finite_inner_with_state_source(
                FiniteRun {
                    program: body,
                    registry,
                    options,
                    signals,
                },
                FiniteStart {
                    input,
                    bindings: binding.into_iter().collect(),
                    journal: Some(journal),
                    state_source,
                    state_out: None,
                    job_supervisor: None,
                    job_last_uses: None,
                },
            )?
        }
    } else if lifecycle_active {
        let state_snapshot = active_lifecycle_state_snapshot();
        let (finite, updated_bindings) = run_finite_with_lifecycle_state(
            body,
            registry,
            options,
            signals,
            input,
            binding,
            &state_snapshot,
            None,
            FiniteStateSource::Fresh,
        )?;
        if let Some(updated) = updated_bindings {
            commit_active_lifecycle_state(&updated)?;
        }
        finite
    } else {
        run_finite(body, registry, options, signals, input, binding)?
    };
    // Record the output durably in `pending_emission` before emitting so a
    // crash before delivery leaves the payload recoverable, and skip emitting
    // on restart when `emitted_sha256` already confirms delivery (#538).
    let already_emitted = journal.as_deref().is_some_and(|journal| {
        journal.emitted_matches(&finite.output)
            || (state_source == FiniteStateSource::Restore && journal.has_emitted_marker())
    });
    if !already_emitted {
        if let Some(journal) = journal.as_deref_mut() {
            authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
            journal.record_pending_emission(&finite.output)?;
        }
        if let Err(error) = emit(&finite.output, &signals.cancelled, signals.deadline) {
            if let Some(journal) = journal.as_deref_mut() {
                if authorize_service_checkpoint(registry, &signals.sensitivity_floor()).is_ok() {
                    let _ = journal.fail(
                        &format!("{error:#}"),
                        signals.cancelled.load(Ordering::Relaxed),
                    );
                }
            }
            return Err(error);
        }
        if let Some(journal) = journal.as_deref_mut() {
            authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
            journal.mark_emission_delivered(&finite.output)?;
        }
    }
    if let Some(journal) = journal {
        authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
        journal.finish()?;
        stopped(signals)?;
    }
    result.runs += 1;
    result.cache_hits += finite.cache_hits;
    result.launched_processes += finite.launched_processes;
    trace_event(
        options.trace,
        signals,
        || serde_json::json!({"event":"handler_end","run":result.runs,"elapsed_us":started.elapsed().as_micros(),"bytes":finite.output.len()}),
    )?;
    Ok(())
}
/// Fallback poll interval only when a service's cancellation flag cannot
/// signal a [`crate::tasks::CancellationWake`] descriptor (e.g. a raw external
/// `Arc<AtomicBool>`). Notified services block until the exact deadline or
/// cancellation without periodic polling (#556).
const UNNOTIFIED_CANCEL_POLL: Duration = Duration::from_millis(25);

fn wait_until(deadline: Instant, signals: &Signals) -> Result<()> {
    loop {
        stopped(signals)?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        let effective_deadline = signals
            .deadline
            .map_or(deadline, |run_deadline| deadline.min(run_deadline));
        let remaining = effective_deadline.saturating_duration_since(now);
        #[cfg(unix)]
        if !signals.cancel_wakes.is_empty() {
            let wait = if signals.unnotified_cancellation {
                remaining.min(UNNOTIFIED_CANCEL_POLL)
            } else {
                remaining
            };
            let millis = wait.as_millis();
            let timeout_ms = if millis == 0 && !wait.is_zero() {
                1
            } else {
                millis.min(i32::MAX as u128) as libc::c_int
            };
            let mut fds: Vec<libc::pollfd> = signals
                .cancel_wakes
                .iter()
                .map(|wake| libc::pollfd {
                    fd: wake.raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            let ready = {
                // SAFETY: `fds` is a live Vec of pollfd structs whose descriptors are owned by `signals.cancel_wakes` for this call; `poll` only writes `revents`.
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) }
            };
            if ready > 0 {
                stopped(signals)?;
                // A descriptor became readable without stopping this run (for
                // instance an enclosing scope deadline that differs from ours);
                // pause briefly instead of spinning on the persistently ready fd.
                std::thread::sleep(remaining.min(UNNOTIFIED_CANCEL_POLL));
            }
            continue;
        }
        std::thread::sleep(remaining.min(UNNOTIFIED_CANCEL_POLL));
    }
}

fn next_cron_minute_deadline(now: Instant) -> Instant {
    let wall = Local::now();
    let elapsed_nanos = u64::from(wall.second()) * 1_000_000_000 + u64::from(wall.nanosecond());
    let wait_nanos = (60_000_000_000u64).saturating_sub(elapsed_nanos);
    // Avoid busy-spinning if called at the exact minute boundary or during a leap second.
    let wait = if wait_nanos == 0 {
        Duration::from_millis(10)
    } else {
        Duration::from_nanos(wait_nanos)
    };
    now + wait
}
pub(crate) fn next_interval(due: Instant, now: Instant, interval: Duration) -> Result<Instant> {
    if interval.is_zero() {
        bail!("interval must be greater than zero");
    }
    if due > now {
        return Ok(due);
    }
    // Keep the original phase but skip missed ticks rather than overlap/catch up.
    let remaining =
        interval.as_nanos() - now.saturating_duration_since(due).as_nanos() % interval.as_nanos();
    let wait = Duration::new(
        (remaining / 1_000_000_000).try_into()?,
        (remaining % 1_000_000_000) as u32,
    );
    now.checked_add(wait)
        .ok_or_else(|| anyhow!("interval deadline is out of range"))
}

fn overdue_intervals(
    next_due: Instant,
    now: Instant,
    interval: Duration,
) -> Result<(Instant, usize)> {
    if next_due > now {
        return Ok((next_due, 0));
    }
    if interval.is_zero() {
        bail!("interval must be greater than zero");
    }
    let missed = now
        .duration_since(next_due)
        .as_nanos()
        .checked_div(interval.as_nanos())
        .and_then(|count| count.checked_add(1))
        .ok_or_else(|| anyhow!("missed interval count is out of range"))?;
    let missed = usize::try_from(missed).unwrap_or(usize::MAX);
    Ok((next_interval(next_due, now, interval)?, missed))
}

fn apply_missed_interval_policy(
    next_due: Instant,
    now: Instant,
    interval: Duration,
    pending_runs: usize,
    policy: MissedTickPolicy,
) -> Result<(Instant, usize)> {
    match policy {
        MissedTickPolicy::Skip => Ok((next_interval(next_due, now, interval)?, 0)),
        MissedTickPolicy::Coalesce => {
            let (next_due, missed) = overdue_intervals(next_due, now, interval)?;
            Ok((next_due, usize::from(missed > 0)))
        }
        MissedTickPolicy::CatchUp { max_runs } => {
            if !(1..=MAX_CATCH_UP_RUNS).contains(&max_runs) {
                bail!("catch-up max_runs must be between 1 and {MAX_CATCH_UP_RUNS}");
            }
            let (next_due, missed) = overdue_intervals(next_due, now, interval)?;
            Ok((next_due, pending_runs.saturating_add(missed).min(max_runs)))
        }
    }
}

/// How a supervised listener producer or graph node stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SupervisedExit {
    /// A non-zero or signal status, or a handler or node error.
    Failure,
    /// An exit whose outcome the manifest classifies as success.
    CleanExit,
}

/// Restart budget and backoff for one supervised listener producer or graph node.
/// Where these values come from (CLI flag or generated unit) is decided by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartPolicy {
    /// Restarts allowed for consecutive failing runs before the component is given up.
    pub max_restarts: u32,
    /// A run lasting at least this long counts as healthy and resets the budget and backoff.
    pub window: Duration,
    /// Delay before the first restart. It doubles for each consecutive restart.
    pub initial_backoff: Duration,
    /// Upper bound on the backoff delay.
    pub max_backoff: Duration,
    /// Whether a clean exit is restarted as well as a failure.
    pub restart_clean_exit: bool,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 20,
            window: Duration::from_secs(600),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            restart_clean_exit: false,
        }
    }
}

impl RestartPolicy {
    /// Reject policies that would make `restart_decision` meaningless.
    pub fn validate(&self) -> Result<()> {
        if self.window.is_zero() {
            bail!("restart window must be greater than zero");
        }
        if self.initial_backoff > self.max_backoff {
            bail!("restart initial backoff must not exceed the maximum backoff");
        }
        Ok(())
    }
}

/// The supervisor's answer for one stopped component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestartDecision {
    /// Start the component again after this delay.
    RestartAfter(Duration),
    /// The budget is spent or the exit is not restartable. Escalate to stopping the service.
    GiveUp,
}

/// Decide whether a stopped component is restarted, and after how long.
///
/// `attempts` is the number of restarts already made since the last healthy run.
/// `since_last_start` is how long the most recent run lived. A run that reached
/// `policy.window` is healthy, so the budget and backoff start over. Otherwise the
/// delay is `initial_backoff * 2^attempts`, capped at `max_backoff`. The function is
/// pure: the caller supplies the observations, so it never reads a clock.
pub(crate) fn restart_decision(
    policy: &RestartPolicy,
    exit: SupervisedExit,
    attempts: u32,
    since_last_start: Duration,
) -> RestartDecision {
    if exit == SupervisedExit::CleanExit && !policy.restart_clean_exit {
        return RestartDecision::GiveUp;
    }
    let attempts = if since_last_start >= policy.window {
        0
    } else {
        attempts
    };
    if attempts >= policy.max_restarts {
        return RestartDecision::GiveUp;
    }
    let multiplier = 1u32.checked_shl(attempts).unwrap_or(u32::MAX);
    let backoff = policy
        .initial_backoff
        .checked_mul(multiplier)
        .unwrap_or(policy.max_backoff);
    RestartDecision::RestartAfter(backoff.min(policy.max_backoff))
}

/// What a supervised service does when a single handler execution fails.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HandlerFailurePolicy {
    /// Stop the service on the first unhandled handler failure (default).
    #[default]
    Stop,
    /// Record the failure, mark the service degraded, and continue handling events.
    // Re-export from src/runtime.rs when CLI/manifest wiring lands (#555).
    #[cfg_attr(not(test), allow(dead_code))]
    Continue,
}

/// Health state of a supervised service or component.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SupervisionState {
    /// Running normally with no active restart backoff or recent handler failure.
    #[default]
    Running,
    /// Running, but at least one recent handler failed under `HandlerFailurePolicy::Continue`.
    Degraded,
    /// Waiting in cancellable backoff before restarting a failed producer.
    Restarting,
    /// Restart budget exhausted or fatal failure escalated to stopping the service.
    Escalated,
    /// Stopped cleanly or cancelled.
    Stopped,
}

impl SupervisionState {
    #[allow(dead_code)]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Degraded => "degraded",
            Self::Restarting => "restarting",
            Self::Escalated => "escalated",
            Self::Stopped => "stopped",
        }
    }
}

/// Snapshot of supervision health for a service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SupervisionHealth {
    pub state: SupervisionState,
    pub restarts: u32,
    pub handler_failures: u64,
    pub consecutive_handler_failures: u64,
    pub last_error: Option<String>,
    pub last_backoff: Option<Duration>,
}

/// Callback invoked whenever a supervised service's health state changes.
pub type SupervisionHealthObserver = Arc<dyn Fn(&SupervisionHealth) + Send + Sync>;

/// Supervision configuration for persistent services.
///
/// The default preserves existing behavior: no automatic listener restarts and
/// stopping on the first unhandled handler failure.
#[derive(Clone, Default)]
pub struct SupervisionOptions {
    pub restart_policy: Option<RestartPolicy>,
    pub handler_failure_policy: HandlerFailurePolicy,
    pub health_observer: Option<SupervisionHealthObserver>,
}

impl SupervisionOptions {
    fn notify(&self, health: &SupervisionHealth) {
        if let Some(observer) = &self.health_observer {
            observer(health);
        }
    }
}

fn is_service_cancellation_or_deadline(error: &anyhow::Error, signals: &Signals) -> bool {
    if signals.cancelled.load(Ordering::Relaxed)
        || signals
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return true;
    }
    error
        .downcast_ref::<execution_result::ExecutionFailure>()
        .is_some_and(|failure| failure.result.kind == execution_result::ExecutionKind::Cancelled)
}

fn wait_backoff(delay: Duration, signals: &Signals) -> Result<()> {
    if delay.is_zero() {
        return stopped(signals);
    }
    let deadline = Instant::now()
        .checked_add(delay)
        .ok_or_else(|| anyhow!("restart backoff deadline is out of range"))?;
    wait_until(deadline, signals)
}

fn fire_supervised(
    run: FiniteRun<'_>,
    input: Option<(&str, Vec<u8>)>,
    emit: &mut impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
    result: &mut ServiceResult,
    journal: Option<&mut Journal>,
    supervision: &SupervisionOptions,
    health: &mut SupervisionHealth,
) -> Result<()> {
    let options = run.options;
    let signals = run.signals;
    match fire(run, input, emit, result, journal) {
        Ok(()) => {
            if health.consecutive_handler_failures > 0 || health.state == SupervisionState::Degraded
            {
                health.consecutive_handler_failures = 0;
                health.state = SupervisionState::Running;
                supervision.notify(health);
            }
            Ok(())
        }
        Err(error) => {
            if is_service_cancellation_or_deadline(&error, signals) {
                health.state = SupervisionState::Stopped;
                supervision.notify(health);
                return Err(error);
            }
            let message = format!("{error:#}");
            match supervision.handler_failure_policy {
                HandlerFailurePolicy::Stop => {
                    health.state = SupervisionState::Escalated;
                    health.last_error = Some(message);
                    supervision.notify(health);
                    Err(error)
                }
                HandlerFailurePolicy::Continue => {
                    health.handler_failures = health.handler_failures.saturating_add(1);
                    health.consecutive_handler_failures =
                        health.consecutive_handler_failures.saturating_add(1);
                    health.state = SupervisionState::Degraded;
                    health.last_error = Some(message.clone());
                    supervision.notify(health);
                    trace_event(options.trace, signals, || {
                        serde_json::json!({
                            "event": "handler_error",
                            "policy": "continue",
                            "handler_failures": health.handler_failures,
                            "error": message,
                        })
                    })?;
                    Ok(())
                }
            }
        }
    }
}

enum ListenerStopAction {
    Stop,
    Restart,
}

fn supervise_listener_exit(
    restartable_source: bool,
    exit: SupervisedExit,
    reason: String,
    run_started: Instant,
    attempts: &mut u32,
    signals: &Signals,
    options: &RunOptions,
    supervision: &SupervisionOptions,
    health: &mut SupervisionHealth,
) -> Result<ListenerStopAction> {
    if !restartable_source {
        if exit == SupervisedExit::Failure {
            health.state = SupervisionState::Escalated;
            health.last_error = Some(reason.clone());
            supervision.notify(health);
            bail!("{reason}");
        }
        health.state = SupervisionState::Stopped;
        supervision.notify(health);
        return Ok(ListenerStopAction::Stop);
    }
    let Some(policy) = supervision.restart_policy else {
        if exit == SupervisedExit::Failure {
            health.state = SupervisionState::Escalated;
            health.last_error = Some(reason.clone());
            supervision.notify(health);
            bail!("{reason}");
        }
        health.state = SupervisionState::Stopped;
        supervision.notify(health);
        return Ok(ListenerStopAction::Stop);
    };
    let since_last_start = run_started.elapsed();
    match restart_decision(&policy, exit, *attempts, since_last_start) {
        RestartDecision::RestartAfter(delay) => {
            if since_last_start >= policy.window {
                *attempts = 0;
            }
            *attempts = attempts.saturating_add(1);
            health.restarts = health.restarts.saturating_add(1);
            health.state = SupervisionState::Restarting;
            health.last_error = Some(reason.clone());
            health.last_backoff = Some(delay);
            supervision.notify(health);
            trace_event(options.trace, signals, || {
                serde_json::json!({
                    "event": "listener_restart",
                    "attempt": *attempts,
                    "restarts": health.restarts,
                    "backoff_ms": delay.as_millis(),
                    "error": reason,
                })
            })?;
            if let Err(error) = wait_backoff(delay, signals) {
                health.state = SupervisionState::Stopped;
                supervision.notify(health);
                return Err(error);
            }
            health.state = if health.consecutive_handler_failures > 0 {
                SupervisionState::Degraded
            } else {
                SupervisionState::Running
            };
            supervision.notify(health);
            Ok(ListenerStopAction::Restart)
        }
        RestartDecision::GiveUp => {
            if exit == SupervisedExit::CleanExit && !policy.restart_clean_exit {
                health.state = SupervisionState::Stopped;
                supervision.notify(health);
                return Ok(ListenerStopAction::Stop);
            }
            let escalated = format!("{reason} after {} restart(s)", health.restarts);
            health.state = SupervisionState::Escalated;
            health.last_error = Some(escalated.clone());
            supervision.notify(health);
            trace_event(options.trace, signals, || {
                serde_json::json!({
                    "event": "listener_escalated",
                    "restarts": health.restarts,
                    "error": escalated,
                })
            })?;
            bail!("{escalated}");
        }
    }
}

/// Default maximum number of persistent keys retained across handler invocations.
// Re-export from src/runtime.rs when wiring #311 publicly.
#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_HANDLER_STATE_MAX_KEYS: usize = 256;

/// Default maximum compact JSON byte size for persistent handler state.
// Re-export from src/runtime.rs when wiring #311 publicly.
#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_HANDLER_STATE_MAX_BYTES: usize = 64 * 1024;

/// Default wall-clock budget for lifecycle `cleanup` execution on shutdown.
// Re-export from src/runtime.rs when wiring #311 publicly.
#[cfg_attr(not(test), allow(dead_code))]
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

struct CountingWriter {
    count: usize,
    limit: usize,
}

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.count.saturating_add(buf.len());
        if next > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                format!("handler state exceeds max_bytes ({})", self.limit),
            ));
        }
        self.count = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encoded_state_bytes(entries: &BTreeMap<String, Value>, max_bytes: usize) -> Result<usize> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut writer = CountingWriter {
        count: 0,
        limit: max_bytes,
    };
    serde_json::to_writer(&mut writer, entries).map_err(|error| {
        if error
            .io_error_kind()
            .is_some_and(|kind| kind == std::io::ErrorKind::WriteZero)
        {
            anyhow!("handler state exceeds max_bytes ({max_bytes})")
        } else {
            anyhow!("encoding handler state: {error}")
        }
    })?;
    Ok(writer.count)
}

/// Bounded persistent key-value state carried across handler invocations in a
/// long-running service.
///
/// Updates are transactional: any insertion or post-handler commit that would
/// exceed `max_keys` or `max_bytes` fails without modifying the committed map.
// Re-export from src/runtime.rs when wiring #311 publicly.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub struct HandlerState {
    entries: BTreeMap<String, Value>,
    max_keys: usize,
    max_bytes: usize,
    current_bytes: usize,
}

impl Default for HandlerState {
    fn default() -> Self {
        Self::new(
            DEFAULT_HANDLER_STATE_MAX_KEYS,
            DEFAULT_HANDLER_STATE_MAX_BYTES,
        )
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl HandlerState {
    /// Create an empty state map bounded by `max_keys` and `max_bytes`.
    pub fn new(max_keys: usize, max_bytes: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_keys,
            max_bytes,
            current_bytes: 0,
        }
    }

    /// Build a bounded state map from initial entries, validating `max_keys`
    /// and `max_bytes` up front.
    pub fn from_entries(
        entries: BTreeMap<String, Value>,
        max_keys: usize,
        max_bytes: usize,
    ) -> Result<Self> {
        if entries.len() > max_keys {
            bail!(
                "handler state has {} keys, exceeding max_keys ({max_keys})",
                entries.len()
            );
        }
        let current_bytes = encoded_state_bytes(&entries, max_bytes)?;
        Ok(Self {
            entries,
            max_keys,
            max_bytes,
            current_bytes,
        })
    }

    /// Look up a persisted binding by name.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.get(key)
    }

    /// Insert or replace a single entry transactionally, enforcing `max_keys`
    /// and `max_bytes` before committing the update.
    pub fn set(&mut self, key: String, value: Value) -> Result<()> {
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_keys {
            bail!("handler state exceeds max_keys ({})", self.max_keys);
        }
        let previous = self.entries.insert(key.clone(), value);
        match encoded_state_bytes(&self.entries, self.max_bytes) {
            Ok(bytes) => {
                self.current_bytes = bytes;
                Ok(())
            }
            Err(error) => {
                match previous {
                    Some(old) => {
                        self.entries.insert(key, old);
                    }
                    None => {
                        self.entries.remove(&key);
                    }
                }
                Err(error)
            }
        }
    }

    /// Remove a persisted binding if present and recompute the serialized byte count.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let removed = self.entries.remove(key)?;
        self.current_bytes = encoded_state_bytes(&self.entries, usize::MAX).unwrap_or(0);
        Some(removed)
    }

    /// Borrow all committed persistent state entries.
    pub fn entries(&self) -> &BTreeMap<String, Value> {
        &self.entries
    }

    /// Consume the state and return its entries map.
    pub fn into_entries(self) -> BTreeMap<String, Value> {
        self.entries
    }

    /// Number of persisted keys.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no keys are currently persisted.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Serialized compact JSON size of the current entries map (0 when empty).
    pub fn byte_len(&self) -> usize {
        self.current_bytes
    }

    /// Configured maximum number of persisted keys.
    pub fn max_keys(&self) -> usize {
        self.max_keys
    }

    /// Configured maximum serialized JSON byte size.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Transactionally commit post-execution bindings into this state map.
    /// Keys listed in `excluded` and internal `@`-prefixed keys are skipped so
    /// per-event listener payloads and unowned service inputs do not consume
    /// persistent state quota. Keys already owned by this state remain tracked
    /// even if a handler also declares them via `accept`.
    pub fn apply_bindings(
        &mut self,
        next: &BTreeMap<String, Value>,
        excluded: &BTreeSet<String>,
    ) -> Result<()> {
        self.apply_bindings_with_protected(next, excluded, &BTreeSet::new())
    }

    fn apply_bindings_with_protected(
        &mut self,
        next: &BTreeMap<String, Value>,
        excluded_if_untracked: &BTreeSet<String>,
        always_excluded: &BTreeSet<String>,
    ) -> Result<()> {
        let mut candidate = BTreeMap::new();
        for (key, value) in next {
            if key.starts_with('@') || always_excluded.contains(key) {
                continue;
            }
            if excluded_if_untracked.contains(key) && !self.entries.contains_key(key) {
                continue;
            }
            candidate.insert(key.clone(), value.clone());
        }
        if candidate.len() > self.max_keys {
            bail!(
                "handler state has {} keys, exceeding max_keys ({})",
                candidate.len(),
                self.max_keys
            );
        }
        let next_bytes = encoded_state_bytes(&candidate, self.max_bytes)?;
        self.entries = candidate;
        self.current_bytes = next_bytes;
        Ok(())
    }
}

/// Lifecycle hooks and bounded cross-event state configuration for a
/// long-running service handler.
// Re-export from src/runtime.rs when wiring #311 publicly.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone)]
pub struct HandlerLifecycleHooks {
    /// Optional finite program executed once before the trigger loop starts.
    pub setup: Option<Program>,
    /// Optional finite program executed once during shutdown (normal exit,
    /// EOF, handler error, or cancellation), bounded by `cleanup_timeout`.
    pub cleanup: Option<Program>,
    /// Initial persistent state bindings exposed to `setup`, every handler
    /// invocation, and `cleanup`.
    pub initial_state: BTreeMap<String, Value>,
    /// Maximum number of persistent state keys retained across invocations.
    pub max_state_keys: usize,
    /// Maximum compact JSON byte size for persistent handler state.
    pub max_state_bytes: usize,
    /// Wall-clock timeout bounding `cleanup` execution so shutdown cannot hang.
    pub cleanup_timeout: Duration,
}

impl Default for HandlerLifecycleHooks {
    fn default() -> Self {
        Self {
            setup: None,
            cleanup: None,
            initial_state: BTreeMap::new(),
            max_state_keys: DEFAULT_HANDLER_STATE_MAX_KEYS,
            max_state_bytes: DEFAULT_HANDLER_STATE_MAX_BYTES,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
        }
    }
}

impl HandlerLifecycleHooks {
    fn validate(&self) -> Result<HandlerState> {
        deadline_after(Some(self.cleanup_timeout), "cleanup timeout")?;
        HandlerState::from_entries(
            self.initial_state.clone(),
            self.max_state_keys,
            self.max_state_bytes,
        )
    }
}

struct ActiveLifecycleState {
    state: HandlerState,
    excluded_if_untracked: BTreeSet<String>,
    always_excluded: BTreeSet<String>,
}

thread_local! {
    static ACTIVE_LIFECYCLE: RefCell<Option<ActiveLifecycleState>> = const { RefCell::new(None) };
}

static ACTIVE_LIFECYCLE_COUNT: AtomicUsize = AtomicUsize::new(0);

struct LifecycleScopeGuard {
    previous: Option<ActiveLifecycleState>,
    finished: bool,
}

impl LifecycleScopeGuard {
    fn enter(
        state: HandlerState,
        excluded_if_untracked: BTreeSet<String>,
        always_excluded: BTreeSet<String>,
    ) -> Self {
        let previous = ACTIVE_LIFECYCLE.with(|slot| {
            slot.borrow_mut().replace(ActiveLifecycleState {
                state,
                excluded_if_untracked,
                always_excluded,
            })
        });
        ACTIVE_LIFECYCLE_COUNT.fetch_add(1, Ordering::Relaxed);
        Self {
            previous,
            finished: false,
        }
    }

    fn finish(mut self) -> HandlerState {
        self.finished = true;
        ACTIVE_LIFECYCLE_COUNT.fetch_sub(1, Ordering::Relaxed);
        let prev = self.previous.take();
        ACTIVE_LIFECYCLE
            .with(|slot| std::mem::replace(&mut *slot.borrow_mut(), prev))
            .map(|active| active.state)
            .unwrap_or_default()
    }
}

impl Drop for LifecycleScopeGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        ACTIVE_LIFECYCLE_COUNT.fetch_sub(1, Ordering::Relaxed);
        let prev = self.previous.take();
        ACTIVE_LIFECYCLE.with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

#[inline]
fn active_lifecycle_installed() -> bool {
    ACTIVE_LIFECYCLE_COUNT.load(Ordering::Relaxed) != 0
}

fn active_lifecycle_state_snapshot() -> BTreeMap<String, Value> {
    ACTIVE_LIFECYCLE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|active| active.state.entries().clone())
            .unwrap_or_default()
    })
}

fn commit_active_lifecycle_state(next: &BTreeMap<String, Value>) -> Result<()> {
    ACTIVE_LIFECYCLE.with(|slot| {
        let mut borrow = slot.borrow_mut();
        if let Some(active) = borrow.as_mut() {
            active.state.apply_bindings_with_protected(
                next,
                &active.excluded_if_untracked,
                &active.always_excluded,
            )?;
        }
        Ok(())
    })
}

fn lifecycle_excluded_keys(
    program: &Program,
    initial_state: &BTreeMap<String, Value>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut excluded_if_untracked = BTreeSet::new();
    for input in &program.inputs {
        if !initial_state.contains_key(&input.name) {
            excluded_if_untracked.insert(input.name.clone());
        }
    }
    let mut always_excluded = BTreeSet::new();
    if let Some(Trigger::Listen { binding, .. }) = program.trigger.as_ref() {
        always_excluded.insert(binding.clone());
    }
    (excluded_if_untracked, always_excluded)
}

fn hook_excluded_keys(
    hook: &Program,
    always_excluded: &BTreeSet<String>,
    initial_state: &BTreeMap<String, Value>,
) -> BTreeSet<String> {
    let mut excluded = always_excluded.clone();
    for input in &hook.inputs {
        if !initial_state.contains_key(&input.name) {
            excluded.insert(input.name.clone());
        }
    }
    excluded
}

fn preflight_lifecycle_hook(
    hook: &Program,
    role: &str,
    registry: &Registry,
    options: &RunOptions,
    cwd: &Path,
    signals: &Signals,
) -> Result<()> {
    if hook.trigger.is_some() {
        bail!("service lifecycle {role} hook must be a finite program without a trigger");
    }
    validate(hook, registry)
        .with_context(|| format!("validating service lifecycle {role} hook"))?;
    stopped(signals)?;
    crate::capabilities::preflight_with_cache_directory(
        hook,
        registry,
        cwd,
        options.cache_directory.as_deref(),
    )
    .with_context(|| format!("checking capabilities for service lifecycle {role} hook"))?;
    stopped(signals)?;
    super::preflight_executables(hook, registry, cwd)
        .with_context(|| format!("checking executables for service lifecycle {role} hook"))?;
    Ok(())
}

/// Execute a finite program (`setup`, a handler body, or `cleanup`) with
/// `state_bindings` merged beneath `event_binding`. Under `feature = "live"`,
/// returns post-execution bindings captured via `live::NodeState` (`state_out`).
#[allow(clippy::too_many_arguments)]
fn run_finite_with_lifecycle_state(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    signals: &Signals,
    input: Input,
    event_binding: Option<(String, Value)>,
    state_bindings: &BTreeMap<String, Value>,
    journal: Option<&mut Journal>,
    state_source: FiniteStateSource,
) -> Result<(RunResult, Option<BTreeMap<String, Value>>)> {
    handoff::validate(program, journal.is_some())?;
    let mut effective_inputs = options.inputs.clone();
    for decl in &program.inputs {
        if !effective_inputs.contains_key(&decl.name) {
            if let Some(value) = state_bindings.get(&decl.name) {
                effective_inputs.insert(decl.name.clone(), value.clone());
            }
        }
    }
    let effective_options = RunOptions {
        inputs: effective_inputs,
        ..options.clone()
    };
    let mut initial_bindings = state_bindings.clone();
    for (name, value) in &options.inputs {
        initial_bindings
            .entry(name.clone())
            .or_insert_with(|| value.clone());
    }
    if let Some((name, value)) = event_binding {
        initial_bindings.insert(name, value);
    }
    let _job_run = signals.begin_job_run(options.max_output_bytes)?;
    #[cfg(feature = "live")]
    {
        let mut next_state = live::NodeState {
            cwd: PathBuf::new(),
            bindings: BTreeMap::new(),
            data: Vec::new(),
        };
        let mut handler_jobs = jobs::Supervisor::new(signals, options.max_output_bytes)?;
        let finite = run_finite_inner_with_state_source(
            FiniteRun {
                program,
                registry,
                options: &effective_options,
                signals,
            },
            FiniteStart {
                input,
                bindings: initial_bindings,
                journal,
                state_source,
                state_out: Some(&mut next_state),
                job_supervisor: Some(&mut handler_jobs),
                job_last_uses: None,
            },
        )?;
        if finite.exit.is_none() {
            handler_jobs
                .finish_scope(0)
                .context("closing finite-program background job scope")?;
        }
        Ok((finite, Some(next_state.bindings)))
    }
    #[cfg(not(feature = "live"))]
    {
        let finite = run_finite_inner_with_state_source(
            FiniteRun {
                program,
                registry,
                options: &effective_options,
                signals,
            },
            FiniteStart {
                input,
                bindings: initial_bindings,
                journal,
                state_source,
                state_out: None,
                job_supervisor: None,
                job_last_uses: None,
            },
        )?;
        Ok((finite, None))
    }
}

fn run_lifecycle_cleanup(
    cleanup: Option<&Program>,
    registry: &Registry,
    options: &RunOptions,
    signals: &Signals,
    state: &HandlerState,
    cleanup_timeout: Duration,
) -> Result<(usize, usize)> {
    let Some(cleanup) = cleanup else {
        return Ok((0, 0));
    };
    let cleanup_deadline = Instant::now()
        .checked_add(cleanup_timeout)
        .context("cleanup timeout is too large")?;
    let cleanup_signals = signals.cleanup_scope(Some(cleanup_deadline));
    let started = Instant::now();
    trace_event(options.trace, &cleanup_signals, || {
        serde_json::json!({
            "event": "lifecycle_cleanup_start",
            "state_keys": state.len(),
            "state_bytes": state.byte_len(),
        })
    })?;
    let outcome = run_finite_with_lifecycle_state(
        cleanup,
        registry,
        options,
        &cleanup_signals,
        Input::Empty,
        None,
        state.entries(),
        None,
        FiniteStateSource::Fresh,
    );
    let _ = trace_event(options.trace, &cleanup_signals, || {
        serde_json::json!({
            "event": "lifecycle_cleanup_end",
            "elapsed_us": started.elapsed().as_micros(),
            "ok": outcome.is_ok(),
        })
    });
    let (finite, _) = outcome.context("service lifecycle cleanup failed")?;
    Ok((finite.launched_processes, finite.cache_hits))
}

/// Run a foreground service with one-time `setup`, bounded cross-event
/// [`HandlerState`], and guaranteed bounded `cleanup` on normal completion
/// (`max_runs`), listener EOF, handler failure, or cancellation/timeout.
///
/// Existing stateless `run_service*` entry points remain unchanged.
// Re-export from src/runtime.rs when wiring #311 publicly.
#[cfg_attr(not(test), allow(dead_code))]
pub fn run_service_with_lifecycle(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    schedule: &ScheduleOptions,
    hooks: &HandlerLifecycleHooks,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<(ServiceResult, HandlerState)> {
    #[cfg(target_os = "linux")]
    let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
    let signals = register_service_signals(options)?;
    run_service_with_lifecycle_signals(
        program, registry, options, limits, schedule, hooks, signals, emit,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_service_with_lifecycle_signals(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    schedule: &ScheduleOptions,
    hooks: &HandlerLifecycleHooks,
    signals: Signals,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<(ServiceResult, HandlerState)> {
    schedule.validate()?;
    let mut state = hooks.validate()?;
    let (excluded_if_untracked, always_excluded) =
        lifecycle_excluded_keys(program, &hooks.initial_state);
    let configured_cwd = fs::canonicalize(&options.working_directory)?;
    let hook_options = RunOptions {
        inputs: options.inputs.clone(),
        cache_directory: options
            .cache_directory
            .as_ref()
            .map(|path| configured_cwd.join(path)),
        trace: options.trace,
        max_output_bytes: options.max_output_bytes,
        max_loop_iterations: options.max_loop_iterations,
        loop_budget_scope: options.loop_budget_scope,
        command_timeout: options.command_timeout,
        fs_timeout: options.fs_timeout,
        total_timeout: options.total_timeout,
        kill_grace: options.kill_grace,
        ..RunOptions::new(configured_cwd.clone())
    };
    stopped(&signals)?;
    validate(program, registry)?;
    stopped(&signals)?;
    if let Some(setup) = hooks.setup.as_ref() {
        preflight_lifecycle_hook(
            setup,
            "setup",
            registry,
            &hook_options,
            &configured_cwd,
            &signals,
        )?;
    }
    if let Some(cleanup) = hooks.cleanup.as_ref() {
        preflight_lifecycle_hook(
            cleanup,
            "cleanup",
            registry,
            &hook_options,
            &configured_cwd,
            &signals,
        )?;
    }

    let mut setup_launched = 0usize;
    let mut setup_cache_hits = 0usize;
    if let Some(setup) = hooks.setup.as_ref() {
        let setup_excluded = hook_excluded_keys(setup, &always_excluded, &hooks.initial_state);
        let setup_outcome = run_finite_with_lifecycle_state(
            setup,
            registry,
            &hook_options,
            &signals,
            Input::Empty,
            None,
            state.entries(),
            None,
            FiniteStateSource::Fresh,
        )
        .and_then(|(finite, updated)| {
            if let Some(updated) = updated {
                state.apply_bindings_with_protected(&updated, &setup_excluded, &always_excluded)?;
            }
            Ok(finite)
        });
        match setup_outcome {
            Ok(finite) => {
                setup_launched = finite.launched_processes;
                setup_cache_hits = finite.cache_hits;
                trace_event(hook_options.trace, &signals, || {
                    serde_json::json!({
                        "event": "lifecycle_setup",
                        "state_keys": state.len(),
                        "state_bytes": state.byte_len(),
                    })
                })?;
            }
            Err(setup_err) => {
                if let Err(cleanup_err) = run_lifecycle_cleanup(
                    hooks.cleanup.as_ref(),
                    registry,
                    &hook_options,
                    &signals,
                    &state,
                    hooks.cleanup_timeout,
                ) {
                    return Err(setup_err.context(format!(
                        "service lifecycle cleanup also failed: {cleanup_err:#}"
                    )));
                }
                return Err(setup_err);
            }
        }
    }

    // Clone the cleanup signal handles before `signals` moves into `ServiceRequest`
    // so bounded cleanup can still observe second interrupts and outer cancels.
    let cleanup_signals_base = signals.cleanup_scope(None);
    let supervision = SupervisionOptions::default();
    let mut health = SupervisionHealth::default();
    let mut service_inputs = options.inputs.clone();
    for decl in &program.inputs {
        if !service_inputs.contains_key(&decl.name) {
            if let Some(value) = state.entries().get(&decl.name) {
                service_inputs.insert(decl.name.clone(), value.clone());
            }
        }
    }
    let service_options = RunOptions {
        inputs: service_inputs,
        ..options.clone()
    };
    let guard = LifecycleScopeGuard::enter(state, excluded_if_untracked, always_excluded);
    let service_result = run_service_with_signals(
        ServiceRequest {
            program,
            registry,
            options: &service_options,
            limits,
            checkpoint: None,
            schedule_options: *schedule,
            schedule_state: None,
            signals,
            additional_sensitivity: None,
            supervision: &supervision,
            health: &mut health,
        },
        emit,
    );
    let final_state = guard.finish();

    let cleanup_result = run_lifecycle_cleanup(
        hooks.cleanup.as_ref(),
        registry,
        &hook_options,
        &cleanup_signals_base,
        &final_state,
        hooks.cleanup_timeout,
    );

    match (service_result, cleanup_result) {
        (Ok(mut result), Ok((cleanup_launched, cleanup_cache_hits))) => {
            result.launched_processes += setup_launched + cleanup_launched;
            result.cache_hits += setup_cache_hits + cleanup_cache_hits;
            Ok((result, final_state))
        }
        (Ok(_), Err(cleanup_err)) => Err(cleanup_err),
        (Err(primary), Ok(_)) => Err(primary),
        (Err(primary), Err(cleanup_err)) => Err(primary.context(format!(
            "service lifecycle cleanup also failed: {cleanup_err:#}"
        ))),
    }
}

/// Run a foreground service with explicit listener-producer restart and
/// handler-failure supervision policy.
// Re-export from src/runtime.rs when CLI/manifest wiring lands (#555).
#[cfg_attr(not(test), allow(dead_code))]
pub fn run_service_supervised(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    schedule: &ScheduleOptions,
    supervision: &SupervisionOptions,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<(ServiceResult, SupervisionHealth)> {
    #[cfg(target_os = "linux")]
    let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
    schedule.validate()?;
    let signals = register_service_signals(options)?;
    let mut health = SupervisionHealth::default();
    let result = run_service_with_signals(
        ServiceRequest {
            program,
            registry,
            options,
            limits,
            checkpoint: None,
            schedule_options: *schedule,
            schedule_state: None,
            signals,
            additional_sensitivity: None,
            supervision,
            health: &mut health,
        },
        emit,
    )?;
    Ok((result, health))
}

/// Run a foreground service. No OS cron, launchd or systemd configuration is changed.
pub fn run_service(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    mut emit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<ServiceResult> {
    run_service_with_cancellation(program, registry, options, limits, |bytes, _| emit(bytes))
}

/// Run a service with a cooperative output sink. Blocking sinks must poll the
/// cancellation flag themselves; cancellation cannot interrupt arbitrary code.
pub fn run_service_with_cancellation(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    mut emit: impl FnMut(&[u8], &AtomicBool) -> Result<()>,
) -> Result<ServiceResult> {
    run_service_internal(
        program,
        registry,
        options,
        limits,
        None,
        ScheduleOptions::default(),
        |bytes, cancelled, _deadline| emit(bytes, cancelled),
    )
}

/// Run a service with explicit missed-tick and calendar deduplication policy.
/// The output sink receives the service's absolute deadline so blocking output
/// can use the same workflow budget as execution and scheduling.
pub fn run_service_with_schedule_options(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    schedule: &ScheduleOptions,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<ServiceResult> {
    run_service_internal(program, registry, options, limits, None, *schedule, emit)
}

/// Run a service with durable handler checkpoints in `checkpoint`.
pub fn run_service_checkpointed(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    checkpoint: &CheckpointOptions,
    mut emit: impl FnMut(&[u8], &AtomicBool) -> Result<()>,
) -> Result<ServiceResult> {
    run_service_internal(
        program,
        registry,
        options,
        limits,
        Some(checkpoint),
        ScheduleOptions::default(),
        |bytes, cancelled, _deadline| emit(bytes, cancelled),
    )
}

/// Run a checkpointed service with explicit scheduling policy.
pub fn run_service_checkpointed_with_schedule_options(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    checkpoint: &CheckpointOptions,
    schedule: &ScheduleOptions,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<ServiceResult> {
    run_service_internal(
        program,
        registry,
        options,
        limits,
        Some(checkpoint),
        *schedule,
        emit,
    )
}

/// Run a service whose cron progress is saved in `schedule_state` (a file the
/// caller names, such as `--schedule-state FILE`). After each saved minute, a
/// restart handles the minutes that passed while the service was stopped
/// according to `schedule.missed_ticks`. A missing, corrupt or foreign state
/// file starts the schedule as if nothing had fired.
pub fn run_service_with_schedule_state(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    schedule: &ScheduleOptions,
    schedule_state: &Path,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<ServiceResult> {
    #[cfg(target_os = "linux")]
    let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
    schedule.validate()?;
    let signals = register_service_signals(options)?;
    let supervision = SupervisionOptions::default();
    let mut health = SupervisionHealth::default();
    run_service_with_signals(
        ServiceRequest {
            program,
            registry,
            options,
            limits,
            checkpoint: None,
            schedule_options: *schedule,
            schedule_state: Some(schedule_state),
            signals,
            additional_sensitivity: None,
            supervision: &supervision,
            health: &mut health,
        },
        emit,
    )
}

fn register_service_signals(options: &RunOptions) -> Result<Signals> {
    let service_started = Instant::now();
    let workflow_deadline = options
        .total_timeout
        .map(|timeout| {
            service_started
                .checked_add(timeout)
                .context("total workflow timeout is too large")
        })
        .transpose()?;
    Signals::register_with_deadline(workflow_deadline)
}

fn run_service_internal(
    program: &Program,
    registry: &Registry,
    options: &RunOptions,
    limits: &ServiceLimits,
    checkpoint: Option<&CheckpointOptions>,
    schedule_options: ScheduleOptions,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<ServiceResult> {
    #[cfg(target_os = "linux")]
    let _sandbox_probe_run = crate::platform::sandbox::begin_probe_run();
    schedule_options.validate()?;
    let signals = register_service_signals(options)?;
    let supervision = SupervisionOptions::default();
    let mut health = SupervisionHealth::default();
    run_service_with_signals(
        ServiceRequest {
            program,
            registry,
            options,
            limits,
            checkpoint,
            schedule_options,
            schedule_state: None,
            signals,
            additional_sensitivity: None,
            supervision: &supervision,
            health: &mut health,
        },
        emit,
    )
}

/// Run one imported interface-2 `.program` service inside its owning graph.
/// The graph supplies cancellation, deadline, preloaded module sources and
/// input provenance; handler execution and scheduling still use the ordinary
/// service runtime and native process supervisor. The source trigger selects
/// either schedule ticks or one sequential handler per native listener line.
#[cfg(feature = "graph")]
pub(crate) fn run_program_module_service(
    loaded: &crate::modules::LoadedProgramSource,
    registry: &Registry,
    options: &RunOptions,
    context: ProgramServiceContext,
    emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<ServiceResult> {
    if !loaded.is_program_service() {
        bail!(
            "program module {:?} is a finite export, not a persistent service",
            loaded.reference.entry
        );
    }
    match loaded.program.trigger.as_ref() {
        Some(Trigger::Every { .. } | Trigger::Cron { .. }) => {}
        Some(Trigger::Listen { .. }) => {
            crate::modules::validate_program_module_listener_source(&loaded.program, registry)?;
        }
        None => bail!("program module service requires a schedule or applet-listener trigger"),
    }
    let deadline = context.deadline;
    let mut signals = Signals::with_cancellation_and_deadline(context.cancelled, false, deadline)?;
    signals.cancel_wakes.push(context.cancel_wake);
    signals.unnotified_cancellation = false;
    signals.graph_service_cancellation = true;
    let registry_pool = registry.host_state::<worker_backend::WorkerPool>();
    signals.worker_pool = Some(Arc::new(registry_pool.isolated_like()));
    let service_cancelled = Arc::clone(&signals.cancelled);
    signals.set_program_module_session(context.module_session)?;
    signals.set_process_observer(context.process_observer)?;
    let limits = ServiceLimits {
        max_runs: None,
        max_record_bytes: options.max_output_bytes.max(1),
    };
    let supervision = SupervisionOptions::default();
    let mut health = SupervisionHealth::default();
    let result = run_service_with_signals(
        ServiceRequest {
            program: &loaded.program,
            registry,
            options,
            limits: &limits,
            checkpoint: None,
            schedule_options: ScheduleOptions::default(),
            schedule_state: None,
            signals,
            additional_sensitivity: Some(context.additional_sensitivity),
            supervision: &supervision,
            health: &mut health,
        },
        emit,
    );
    let cancelled_shutdown = result.as_ref().is_err_and(|error| {
        service_cancelled.load(Ordering::Acquire)
            && deadline.is_none_or(|deadline| Instant::now() < deadline)
            && error
                .downcast_ref::<execution_result::ExecutionFailure>()
                .is_some_and(|failure| {
                    failure.result.kind == execution_result::ExecutionKind::Cancelled
                })
    });
    if cancelled_shutdown {
        return Ok(ServiceResult::default());
    }
    result
}

/// Everything a service run needs besides its event sink.
struct ServiceRequest<'a> {
    program: &'a Program,
    registry: &'a Registry,
    options: &'a RunOptions,
    limits: &'a ServiceLimits,
    checkpoint: Option<&'a CheckpointOptions>,
    schedule_options: ScheduleOptions,
    schedule_state: Option<&'a Path>,
    signals: Signals,
    additional_sensitivity: Option<crate::security::SensitivitySet>,
    supervision: &'a SupervisionOptions,
    health: &'a mut SupervisionHealth,
}

fn run_service_with_signals(
    request: ServiceRequest<'_>,
    mut emit: impl FnMut(&[u8], &AtomicBool, Option<Instant>) -> Result<()>,
) -> Result<ServiceResult> {
    let ServiceRequest {
        program,
        registry,
        options,
        limits,
        checkpoint,
        schedule_options,
        schedule_state,
        mut signals,
        additional_sensitivity,
        supervision,
        health,
    } = request;
    schedule_options.validate()?;
    if let Some(policy) = supervision.restart_policy {
        policy.validate()?;
    }
    if checkpoint.is_some() && supervision.handler_failure_policy == HandlerFailurePolicy::Continue
    {
        bail!(
            "handler failure policy continue cannot be combined with durable service checkpoints"
        );
    }
    health.state = SupervisionState::Running;
    supervision.notify(health);
    stopped(&signals)?;
    validate(program, registry)?;
    stopped(&signals)?;
    let capability_cwd = fs::canonicalize(&options.working_directory)?;
    stopped(&signals)?;
    crate::capabilities::preflight_with_cache_directory(
        program,
        registry,
        &capability_cwd,
        options.cache_directory.as_deref(),
    )?;
    stopped(&signals)?;
    let module_session =
        super::preload_program_modules(program, registry, &signals, &capability_cwd)?;
    // Every event handler gets a finite job supervisor of its own. All owned
    // jobs must be awaited or cancelled before the handler returns; failures
    // cancel and reap the handler's remaining jobs before the service continues
    // or exits.
    signals.background_jobs_allowed = true;
    let mut sensitivity_floor = super::workflow_sensitivity_floor(
        program,
        registry,
        &module_session,
        &capability_cwd,
        signals.worker_pool.as_deref(),
    )?;
    if let Some(additional_sensitivity) = additional_sensitivity {
        sensitivity_floor.extend(&additional_sensitivity);
    }
    signals.set_sensitivity_floor(sensitivity_floor);
    stopped(&signals)?;
    if checkpoint.is_some() {
        module_session.validate_checkpoint_identity()?;
        stopped(&signals)?;
        resume::validate_checkpoint_controls(program, registry)?;
        stopped(&signals)?;
    }
    let configured = configured_inputs(program, registry, options)?;
    stopped(&signals)?;
    let options = configured.as_ref();
    let trigger = program
        .trigger
        .as_ref()
        .ok_or_else(|| anyhow!("service requires a listener or schedule"))?;
    if limits.max_runs == Some(0) || limits.max_record_bytes == 0 {
        bail!("service limits must be positive");
    }
    let (setup, body) = split_program(program);
    let setup_validation = setup_for_validation(program);
    if body.steps.is_empty() {
        bail!("service body must contain a statement");
    }
    if checkpoint.is_some()
        && setup
            .steps
            .iter()
            .any(|step| matches!(step.kind, StepKind::SpawnJob { .. }))
    {
        bail!("service-owned background jobs cannot be checkpointed");
    }
    let configured_cwd = fs::canonicalize(&options.working_directory)?;
    stopped(&signals)?;
    super::preflight_inputs(&setup_validation, registry, &options.inputs)?;
    super::preflight_executables(&setup_validation, registry, &configured_cwd)?;
    let mut cwd = configured_cwd.clone();
    let mut setup_job_workdirs = Vec::new();
    for step in &setup.steps {
        match &step.kind {
            StepKind::UseFolder { path } => {
                let folder = path_value(path, &options.inputs, &cwd)?;
                stopped(&signals)?;
                crate::capabilities::authorize_host_path(
                    registry,
                    &folder,
                    crate::capabilities::HostAccess::Read,
                    &cwd,
                )?;
                stopped(&signals)?;
                cwd = fs::canonicalize(folder)?;
                stopped(&signals)?;
                if !cwd.is_dir() {
                    bail!("line {}: use folder requires a directory", step.line);
                }
            }
            StepKind::Invoke { call, .. }
                if registry.resolve_call(call)?.builtin == Some(Builtin::Cd) =>
            {
                let args = arguments_for_call(call, registry.resolve_call(call)?, &options.inputs)?;
                let destination = cwd.join(&args[0]);
                stopped(&signals)?;
                crate::capabilities::authorize_host_path(
                    registry,
                    &destination,
                    crate::capabilities::HostAccess::Read,
                    &cwd,
                )?;
                stopped(&signals)?;
                cwd = fs::canonicalize(destination)
                    .with_context(|| format!("line {}: cd to {:?}", step.line, args[0]))?;
                stopped(&signals)?;
                if !cwd.is_dir() {
                    bail!("line {}: cd requires a directory", step.line);
                }
            }
            StepKind::SpawnJob { .. } => {
                setup_job_workdirs.push(fs::canonicalize(&cwd)?);
            }
            _ => bail!("service setup requires a folder directive or the cd builtin"),
        }
    }
    let options = RunOptions {
        inputs: options.inputs.clone(),
        cache_directory: options
            .cache_directory
            .as_ref()
            .map(|path| configured_cwd.join(path)),
        trace: options.trace,
        max_output_bytes: options.max_output_bytes,
        max_loop_iterations: options.max_loop_iterations,
        loop_budget_scope: options.loop_budget_scope,
        command_timeout: options.command_timeout,
        total_timeout: options.total_timeout,
        ..RunOptions::new(cwd)
    };
    let mut journal = if let Some(checkpoint) = checkpoint {
        stopped(&signals)?;
        let fingerprint =
            resume::trigger_fingerprint(trigger, registry, &options.working_directory)?;
        stopped(&signals)?;
        let mut checkpoint = checkpoint.clone();
        if checkpoint.directory.is_relative() {
            checkpoint.directory = configured_cwd.join(&checkpoint.directory);
        }
        stopped(&signals)?;
        crate::capabilities::authorize_host_path(
            registry,
            &checkpoint.directory,
            crate::capabilities::HostAccess::Write,
            &configured_cwd,
        )?;
        stopped(&signals)?;
        authorize_service_checkpoint(registry, &signals.sensitivity_floor())?;
        let journal = Journal::open_with_input_key(
            &checkpoint,
            &options.working_directory,
            &format!("service:{fingerprint}"),
            options.max_output_bytes,
            &|key| input_signature(program, &options.inputs, key),
        )?;
        stopped(&signals)?;
        Some(journal)
    } else {
        None
    };
    let mut result = ServiceResult::default();
    let service_job_count = setup
        .steps
        .iter()
        .filter(|step| matches!(step.kind, StepKind::SpawnJob { .. }))
        .count();
    if service_job_count > jobs::MAX_ACTIVE_JOBS || service_job_count > jobs::MAX_JOB_HANDLES {
        bail!(
            "service setup declares {service_job_count} persistent jobs; the limit is {}",
            jobs::MAX_ACTIVE_JOBS.min(jobs::MAX_JOB_HANDLES)
        );
    }
    let has_service_jobs = service_job_count != 0;
    // Keep the lifetime job budget alive for the whole service. Handler runs
    // nest their own budget guards inside this one, so persistent workers and
    // handler jobs share the same concurrency and retained-output limits.
    let _service_job_run = has_service_jobs
        .then(|| signals.begin_job_run(options.max_output_bytes))
        .transpose()?;
    let mut service_jobs = if has_service_jobs {
        Some(jobs::Supervisor::new(&signals, options.max_output_bytes)?)
    } else {
        None
    };
    let service_job_entries = setup
        .steps
        .iter()
        .filter_map(|step| match &step.kind {
            StepKind::SpawnJob { name, stages } => Some((step, name, stages)),
            _ => None,
        })
        .zip(setup_job_workdirs.iter())
        .collect::<Vec<_>>();
    if let Some(supervisor) = service_jobs.as_mut() {
        // Preflight every job before starting any service-owned worker.
        for ((step, name, stages), workdir) in &service_job_entries {
            let job_cwd = crate::working_dir::WorkingDirectory::plain((*workdir).clone());
            supervisor
                .preflight_spawn(
                    0,
                    name,
                    stages,
                    jobs::JobEnv {
                        registry,
                        bindings: &options.inputs,
                        cwd: &job_cwd,
                        options: &options,
                        signals: &signals,
                        environment: None,
                    },
                )
                .with_context(|| {
                    format!(
                        "line {}: preflighting service-owned job {name:?}",
                        step.line
                    )
                })?;
        }
        for ((step, name, stages), workdir) in &service_job_entries {
            let job_cwd = crate::working_dir::WorkingDirectory::plain((*workdir).clone());
            let launched = supervisor
                .spawn(
                    0,
                    name,
                    stages,
                    jobs::JobEnv {
                        registry,
                        bindings: &options.inputs,
                        cwd: &job_cwd,
                        options: &options,
                        signals: &signals,
                        environment: None,
                    },
                )
                .with_context(|| {
                    format!(
                        "line {}: starting service-owned background job {name:?}",
                        step.line
                    )
                })?;
            signals.account_child_process_launches(launched);
            result.launched_processes += launched;
        }
    }

    // A checkpointed handler is independent of the event that originally
    // triggered it. Finish it before starting a new listener or waiting for a
    // future schedule tick.
    if journal.as_ref().is_some_and(Journal::has_pending) {
        fire_supervised(
            FiniteRun {
                program: &body,
                registry,
                options: &options,
                signals: &signals,
            },
            None,
            &mut emit,
            &mut result,
            journal.as_mut(),
            supervision,
            health,
        )?;
        if limit_reached(limits, &result) {
            health.state = SupervisionState::Stopped;
            supervision.notify(health);
            return Ok(result);
        }
    }
    match trigger {
        Trigger::Every { interval_ms, .. } => {
            let interval = Duration::from_millis(*interval_ms);
            if interval.is_zero() {
                bail!("interval must be greater than zero");
            }
            if let Some(path) = schedule_state {
                refuse_if_symlink(path)?;
            }
            let durable_interval_secs =
                (*interval_ms >= 1000 && *interval_ms % 1000 == 0).then_some(*interval_ms / 1000);
            let mut interval_state: Option<(
                String,
                ScheduleState,
                VecDeque<i64>,
                Option<i64>,
                u64,
            )> = if let (Some(path), Some(secs)) = (schedule_state, durable_interval_secs) {
                let spec = format!("every:{secs}s");
                let loaded = load_durable_schedule_state(path, &spec)?
                    .unwrap_or_else(|| ScheduleState::new(spec.as_str()));
                let now_secs = Local::now().timestamp();
                let due = compute_due_runs(
                    &spec,
                    &loaded,
                    now_secs,
                    missed_run_policy(schedule_options.missed_ticks),
                )?;
                let pending_due: VecDeque<i64> = due.runs_to_fire.into_iter().collect();
                let state_to_keep = if pending_due.is_empty() {
                    due.next_state.save_atomic(path)?;
                    due.next_state
                } else {
                    loaded
                };
                Some((
                    spec,
                    state_to_keep,
                    pending_due,
                    due.next_due_epoch_secs,
                    due.missed_count,
                ))
            } else {
                None
            };
            let mut next_due =
                if let Some((_, _, _, Some(next_due_secs), _)) = interval_state.as_ref() {
                    let wait_secs = next_due_secs
                        .saturating_sub(Local::now().timestamp())
                        .max(0) as u64;
                    Instant::now()
                        .checked_add(Duration::from_secs(wait_secs))
                        .ok_or_else(|| anyhow!("interval deadline is out of range"))?
                } else {
                    Instant::now()
                        .checked_add(interval)
                        .ok_or_else(|| anyhow!("interval deadline is out of range"))?
                };
            let mut pending_runs = interval_state
                .as_ref()
                .map_or(0usize, |(_, _, pending_due, _, _)| pending_due.len());
            loop {
                let mut scheduled_epoch_secs = None;
                let scheduled_due = if pending_runs == 0 {
                    wait_until(next_due, &signals)?;
                    let scheduled_due = next_due;
                    scheduled_epoch_secs = Some(Local::now().timestamp());
                    next_due = next_due
                        .checked_add(interval)
                        .ok_or_else(|| anyhow!("interval deadline is out of range"))?;
                    Some(scheduled_due)
                } else {
                    pending_runs -= 1;
                    if let Some((_, _, pending_due, _, _)) = interval_state.as_mut() {
                        scheduled_epoch_secs = pending_due.pop_front();
                    }
                    stopped(&signals)?;
                    None
                };
                let lateness = scheduled_due.map_or(0, |due| {
                    Instant::now().saturating_duration_since(due).as_micros()
                });
                trace_event(
                    options.trace,
                    &signals,
                    || serde_json::json!({"event":"interval_tick","lateness_us":lateness,"pending":pending_runs}),
                )?;
                fire_supervised(
                    FiniteRun {
                        program: &body,
                        registry,
                        options: &options,
                        signals: &signals,
                    },
                    None,
                    &mut emit,
                    &mut result,
                    journal.as_mut(),
                    supervision,
                    health,
                )?;
                if let (
                    Some(path),
                    Some(secs),
                    Some((_, state, pending_due, saved_next_due, pending_missed)),
                ) = (
                    schedule_state,
                    durable_interval_secs,
                    interval_state.as_mut(),
                ) {
                    let fired_secs =
                        scheduled_epoch_secs.unwrap_or_else(|| Local::now().timestamp());
                    let interval_i64 = i64::try_from(secs).unwrap_or(i64::MAX);
                    let next_due_secs = if pending_due.is_empty() {
                        let next = (*saved_next_due)
                            .filter(|&nd| nd > fired_secs)
                            .or_else(|| fired_secs.checked_add(interval_i64));
                        *saved_next_due = next;
                        state.missed_count = state.missed_count.saturating_add(*pending_missed);
                        *pending_missed = 0;
                        next
                    } else {
                        pending_due.front().copied().or(*saved_next_due)
                    };
                    state.record_run(fired_secs, next_due_secs);
                    state.save_atomic(path)?;
                }
                if limit_reached(limits, &result) {
                    health.state = SupervisionState::Stopped;
                    supervision.notify(health);
                    return Ok(result);
                }
                let now = Instant::now();
                (next_due, pending_runs) = apply_missed_interval_policy(
                    next_due,
                    now,
                    interval,
                    pending_runs,
                    schedule_options.missed_ticks,
                )?;
            }
        }
        Trigger::Cron { expression, .. } => {
            let schedule = CronSchedule::parse(expression)?;
            // Resume after the state saved for this expression. Symlinks are always
            // refused; a missing, corrupt or foreign state file starts at the next
            // calendar minute. Legacy v1 cron progress files are migrated on save.
            let loaded_state = if let Some(path) = schedule_state {
                match load_durable_schedule_state(path, expression)? {
                    Some(state) => Some(state),
                    None => read_cron_progress(path, expression).map(|minute| {
                        let mut migrated = ScheduleState::new(expression.as_str());
                        migrated.last_fired_epoch_secs = Some(minute.saturating_mul(60));
                        migrated.next_due_epoch_secs =
                            next_cron_match_after(&schedule, minute, None);
                        migrated
                    }),
                }
            } else {
                None
            };
            let loaded_minute = loaded_state.as_ref().and_then(|state| {
                match (state.last_fired_epoch_secs, state.next_due_epoch_secs) {
                    (Some(lf), Some(nd)) => {
                        Some(lf.div_euclid(60).max(nd.div_euclid(60).saturating_sub(1)))
                    }
                    (Some(lf), None) => Some(lf.div_euclid(60)),
                    (None, Some(nd)) => Some(nd.div_euclid(60).saturating_sub(1)),
                    (None, None) => None,
                }
            });
            let mut cron_state =
                loaded_state.unwrap_or_else(|| ScheduleState::new(expression.as_str()));
            let mut saved_minute = loaded_minute;
            let mut last_minute =
                loaded_minute.unwrap_or_else(|| Local::now().timestamp().div_euclid(60));
            let mut dedup = CalendarMinuteDedup::default();
            let mut pending_ticks = VecDeque::new();
            loop {
                stopped(&signals)?;
                let (minute, fresh) = advance_cron_minute(last_minute, Local::now().timestamp());
                if fresh {
                    queue_cron_ticks(
                        &schedule,
                        &mut dedup,
                        &mut pending_ticks,
                        last_minute,
                        minute,
                        schedule_options.missed_ticks,
                        schedule_options.calendar_dedup,
                    )?;
                }
                // Also lowers the mark when the clock was stepped back.
                last_minute = minute;
                if let Some(path) = schedule_state {
                    if pending_ticks.is_empty() {
                        // Every tick up to this minute has fired or been dropped by policy.
                        save_cron_state(
                            path,
                            &schedule,
                            &mut cron_state,
                            minute,
                            None,
                            &mut saved_minute,
                        )?;
                    }
                }
                if let Some((tick_minute, candidate)) = pending_ticks.pop_front() {
                    trace_event(
                        options.trace,
                        &signals,
                        || serde_json::json!({"event":"calendar_tick","local_time":candidate.to_rfc3339()}),
                    )?;
                    fire_supervised(
                        FiniteRun {
                            program: &body,
                            registry,
                            options: &options,
                            signals: &signals,
                        },
                        None,
                        &mut emit,
                        &mut result,
                        journal.as_mut(),
                        supervision,
                        health,
                    )?;
                    // Saved after the run completes and before returning at max_runs,
                    // so a stop mid-run re-runs it while a completed run never double-fires.
                    if let Some(path) = schedule_state {
                        save_cron_state(
                            path,
                            &schedule,
                            &mut cron_state,
                            tick_minute,
                            Some(tick_minute),
                            &mut saved_minute,
                        )?;
                    }
                    if limit_reached(limits, &result) {
                        health.state = SupervisionState::Stopped;
                        supervision.notify(health);
                        return Ok(result);
                    }
                    continue;
                }
                wait_until(next_cron_minute_deadline(Instant::now()), &signals)?;
            }
        }
        Trigger::Listen {
            source, binding, ..
        } => {
            listen(
                source,
                binding,
                FiniteRun {
                    program: &body,
                    registry,
                    options: &options,
                    signals: &signals,
                },
                limits,
                &mut emit,
                &mut result,
                journal.as_mut(),
                supervision,
                health,
            )?;
            Ok(result)
        }
    }
}

#[cfg(unix)]
include!("unix_listener.rs");
#[cfg(windows)]
include!("windows_listener.rs");

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn service_cancellation_reaps_setup_owned_jobs() {
        let directory = tempfile::tempdir().unwrap();
        let pid_path = directory.path().join("service-job.pid");
        let pid_literal = serde_json::to_string(&pid_path.to_string_lossy()).unwrap();
        let source = format!(
            "spawn as service_worker\n  run \"sh\" with arguments [\"-c\", \"echo $$ > \\\"$1\\\"; while :; do sleep 1; done\", \"job\", {pid_literal}]\nevery 1 millisecond\n  run \"true\"\n"
        );
        let program = crate::parser::parse(&source).unwrap();
        let registry = Registry::default();
        let options = RunOptions {
            max_output_bytes: 1024 * 1024,
            total_timeout: Some(Duration::from_secs(10)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let limits = ServiceLimits {
            max_runs: None,
            max_record_bytes: 1024 * 1024,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let service_cancelled = Arc::clone(&cancelled);
        let signals = Signals::with_cancellation_and_deadline(cancelled, false, None).unwrap();
        let signal_path = pid_path.clone();
        let cancel_service = Arc::clone(&service_cancelled);
        let signal_thread = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !signal_path.is_file() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel_service.store(true, Ordering::Release);
        });
        let supervision = SupervisionOptions::default();
        let mut health = SupervisionHealth::default();
        let result = run_service_with_signals(
            ServiceRequest {
                program: &program,
                registry: &registry,
                options: &options,
                limits: &limits,
                checkpoint: None,
                schedule_options: ScheduleOptions::default(),
                schedule_state: None,
                signals,
                additional_sensitivity: None,
                supervision: &supervision,
                health: &mut health,
            },
            |_, _, _| Ok(()),
        );
        signal_thread.join().unwrap();
        assert!(result.is_err());
        assert!(pid_path.is_file(), "handler job did not start");
        let pid: i32 = std::fs::read_to_string(&pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        // SAFETY: this only probes the PID recorded by the child job process.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(
            !alive,
            "handler child {pid} remained after service cancellation"
        );
    }

    #[test]
    fn record_segments_include_newlines_and_allow_chunk_continuation() {
        assert_eq!(next_record_segment(b"abc\ndef\n", 0, 8).unwrap(), (4, true));
        assert_eq!(next_record_segment(b"def\n", 0, 8).unwrap(), (4, true));
        assert_eq!(next_record_segment(b"ab", 0, 4).unwrap(), (2, false));
        assert_eq!(next_record_segment(b"c\n", 2, 4).unwrap(), (2, true));
        assert_eq!(next_record_segment(b"", 0, 4).unwrap(), (0, false));
    }

    #[test]
    fn record_limit_counts_newline_and_carries_partial_record_length() {
        assert_eq!(next_record_segment(b"abc\n", 0, 4).unwrap(), (4, true));
        assert!(next_record_segment(b"abcd\n", 0, 4).is_err());
        assert!(next_record_segment(b"bc", 3, 4).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn run_limit_preserves_an_already_observed_producer_failure() {
        use std::os::unix::process::ExitStatusExt;

        let limits = ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        };
        let result = ServiceResult {
            runs: 1,
            ..ServiceResult::default()
        };
        let failed_status = std::process::ExitStatus::from_raw(9 << 8);
        let error = finish_listener_at_limit(&limits, &result, Some(failed_status)).unwrap_err();
        assert!(error.to_string().contains("listener failed"));
        assert!(finish_listener_at_limit(&limits, &result, None).unwrap());

        let before_limit = ServiceResult::default();
        assert!(!finish_listener_at_limit(&limits, &before_limit, None).unwrap());
    }

    #[test]
    fn disabled_trace_does_not_construct_event_payload() {
        let signals =
            Signals::with_cancellation_and_deadline(Arc::new(AtomicBool::new(false)), false, None)
                .unwrap();
        let constructed = std::cell::Cell::new(false);
        trace_event(false, &signals, || {
            constructed.set(true);
            serde_json::json!({"event":"unused"})
        })
        .unwrap();
        assert!(!constructed.get());
    }

    #[test]
    fn skips_missed_intervals_without_drifting_phase() {
        let due = Instant::now();
        let interval = Duration::from_millis(10);
        let now = due + Duration::from_millis(35);
        assert_eq!(
            next_interval(due, now, interval).unwrap(),
            due + Duration::from_millis(40)
        );
        assert_eq!(
            next_interval(due, now + Duration::from_micros(125), interval).unwrap(),
            due + Duration::from_millis(40)
        );
    }

    #[test]
    fn interval_policies_skip_coalesce_and_cap_catch_up() {
        let origin = Instant::now();
        let interval = Duration::from_millis(10);
        let first_unconsumed = origin + interval;
        let now = origin + Duration::from_millis(35);

        let (next, pending) = apply_missed_interval_policy(
            first_unconsumed,
            now,
            interval,
            0,
            MissedTickPolicy::Skip,
        )
        .unwrap();
        assert_eq!(next, origin + Duration::from_millis(40));
        assert_eq!(pending, 0);

        let (next, pending) = apply_missed_interval_policy(
            first_unconsumed,
            now,
            interval,
            0,
            MissedTickPolicy::Coalesce,
        )
        .unwrap();
        assert_eq!(next, origin + Duration::from_millis(40));
        assert_eq!(pending, 1);

        let (next, pending) = apply_missed_interval_policy(
            first_unconsumed,
            now,
            interval,
            2,
            MissedTickPolicy::CatchUp { max_runs: 4 },
        )
        .unwrap();
        assert_eq!(next, origin + Duration::from_millis(40));
        assert_eq!(pending, 4);

        let (_, pending) = apply_missed_interval_policy(
            first_unconsumed,
            now,
            interval,
            0,
            MissedTickPolicy::CatchUp { max_runs: 2 },
        )
        .unwrap();
        assert_eq!(pending, 2);
    }

    /// Epoch minute of a local wall-clock time, so tests read like a calendar.
    fn local_minute(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid local time")
            .timestamp()
            .div_euclid(60)
    }

    /// Runs the restart path of the cron loop with an injected clock: the saved
    /// minute is what the previous process last accounted for, and `restart_minute`
    /// is the first wall-clock reading after the restart. Returns how many handler
    /// runs the restart queues.
    fn cron_runs_on_restart(
        expression: &str,
        saved_minute: i64,
        restart_minute: i64,
        missed_ticks: MissedTickPolicy,
    ) -> usize {
        let schedule = CronSchedule::parse(expression).unwrap();
        let mut dedup = CalendarMinuteDedup::default();
        let mut pending_ticks = VecDeque::new();
        // The clock reading is mid-minute, so the minute index is restart_minute.
        let (minute, fresh) = advance_cron_minute(saved_minute, restart_minute * 60 + 30);
        if fresh {
            queue_cron_ticks(
                &schedule,
                &mut dedup,
                &mut pending_ticks,
                saved_minute,
                minute,
                missed_ticks,
                CalendarDedupPolicy::AbsoluteMinute,
            )
            .unwrap();
        }
        pending_ticks.len()
    }

    #[test]
    fn daily_job_stopped_over_two_due_times_runs_once_under_catch_up_or_coalesce() {
        // Last fired at 03:00 on 14 January; restarted at 03:30 on 16 January, so the
        // 15th and 16th 03:00 ticks were both missed while stopped.
        let saved = local_minute(2024, 1, 14, 3, 0);
        let restart = local_minute(2024, 1, 16, 3, 30);
        assert_eq!(
            cron_runs_on_restart(
                "0 3 * * *",
                saved,
                restart,
                MissedTickPolicy::CatchUp { max_runs: 1 }
            ),
            1
        );
        assert_eq!(
            cron_runs_on_restart("0 3 * * *", saved, restart, MissedTickPolicy::Coalesce),
            1
        );
        assert_eq!(
            cron_runs_on_restart(
                "0 3 * * *",
                saved,
                restart,
                MissedTickPolicy::CatchUp { max_runs: 2 }
            ),
            2
        );
        // Skip keeps the original behaviour: only the current minute is considered.
        assert_eq!(
            cron_runs_on_restart("0 3 * * *", saved, restart, MissedTickPolicy::Skip),
            0
        );
    }

    #[test]
    fn restart_does_not_repeat_a_tick_already_fired_before_the_stop() {
        // The 03:00 run fired and was saved; a restart at 03:30 must not run it again.
        let saved = local_minute(2024, 1, 15, 3, 0);
        let restart = local_minute(2024, 1, 15, 3, 30);
        assert_eq!(
            cron_runs_on_restart(
                "0 3 * * *",
                saved,
                restart,
                MissedTickPolicy::CatchUp { max_runs: 1 }
            ),
            0
        );
    }

    #[test]
    fn restart_before_a_due_time_runs_that_tick_once() {
        // Stopped at 02:59 with nothing fired; restarted at 03:05, after the due time.
        let saved = local_minute(2024, 1, 15, 2, 59);
        let restart = local_minute(2024, 1, 15, 3, 5);
        assert_eq!(
            cron_runs_on_restart("0 3 * * *", saved, restart, MissedTickPolicy::Coalesce),
            1
        );
    }

    #[test]
    fn scheduler_options_are_bounded_and_default_to_skip() {
        assert_eq!(
            ScheduleOptions::default(),
            ScheduleOptions {
                missed_ticks: MissedTickPolicy::Skip,
                calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
            }
        );
        assert!(ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp { max_runs: 0 },
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        }
        .validate()
        .is_err());
        assert!(ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp {
                max_runs: MAX_CATCH_UP_RUNS + 1,
            },
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        }
        .validate()
        .is_err());
        assert!(ScheduleOptions {
            missed_ticks: MissedTickPolicy::CatchUp { max_runs: 1 },
            calendar_dedup: CalendarDedupPolicy::AbsoluteMinute,
        }
        .validate()
        .is_ok());
    }

    #[test]
    fn total_timeout_bounds_a_scheduled_wait() {
        let program =
            crate::parser::parse("every 60 seconds\n  then encode \"ready\" as json\n").unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_millis(25)),
            ..RunOptions::new(std::env::current_dir().unwrap())
        };
        let started = Instant::now();
        let result = run_service_with_schedule_options(
            &program,
            &Registry::default(),
            &options,
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &ScheduleOptions::default(),
            |_, _, _| Ok(()),
        );
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn calendar_dedup_tracks_epoch_or_wall_clock_keys_with_a_cap() {
        let mut dedup = CalendarMinuteDedup::default();
        let minute = Local::now().timestamp().div_euclid(60);
        assert!(dedup
            .accepts(minute, CalendarDedupPolicy::AbsoluteMinute)
            .unwrap()
            .is_some());
        assert!(dedup
            .accepts(minute, CalendarDedupPolicy::AbsoluteMinute)
            .unwrap()
            .is_none());

        let local_minute = minute + 1;
        assert!(dedup
            .accepts(local_minute, CalendarDedupPolicy::LocalMinute)
            .unwrap()
            .is_some());
        assert!(dedup
            .accepts(local_minute, CalendarDedupPolicy::LocalMinute)
            .unwrap()
            .is_none());
        assert!(LOCAL_MINUTE_DEDUP_CAPACITY <= CRON_CATCH_UP_LOOKBACK_MINUTES as usize);
    }

    fn supervision_policy() -> RestartPolicy {
        RestartPolicy {
            max_restarts: 4,
            window: Duration::from_secs(60),
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(5),
            restart_clean_exit: false,
        }
    }

    #[test]
    fn restart_backoff_doubles_caps_and_then_gives_up() {
        let policy = supervision_policy();
        let two_seconds = Duration::from_secs(2);
        let delays: Vec<_> = (0..4)
            .map(|attempts| {
                restart_decision(&policy, SupervisedExit::Failure, attempts, two_seconds)
            })
            .collect();
        assert_eq!(
            delays,
            vec![
                RestartDecision::RestartAfter(Duration::from_secs(1)),
                RestartDecision::RestartAfter(Duration::from_secs(2)),
                RestartDecision::RestartAfter(Duration::from_secs(4)),
                RestartDecision::RestartAfter(Duration::from_secs(5)),
            ]
        );
        assert_eq!(
            restart_decision(&policy, SupervisedExit::Failure, 4, two_seconds),
            RestartDecision::GiveUp
        );
    }

    #[test]
    fn restart_healthy_run_resets_budget_and_backoff() {
        let policy = supervision_policy();
        let healthy = Duration::from_secs(60);
        assert_eq!(
            restart_decision(&policy, SupervisedExit::Failure, 4, healthy),
            RestartDecision::RestartAfter(Duration::from_secs(1))
        );
        assert_eq!(
            restart_decision(&policy, SupervisedExit::Failure, 3, Duration::from_secs(59)),
            RestartDecision::RestartAfter(Duration::from_secs(5))
        );
    }

    #[test]
    fn restart_clean_exit_follows_policy_flag() {
        let mut policy = supervision_policy();
        let two_seconds = Duration::from_secs(2);
        assert_eq!(
            restart_decision(&policy, SupervisedExit::CleanExit, 0, two_seconds),
            RestartDecision::GiveUp
        );
        policy.restart_clean_exit = true;
        assert_eq!(
            restart_decision(&policy, SupervisedExit::CleanExit, 0, two_seconds),
            RestartDecision::RestartAfter(Duration::from_secs(1))
        );
    }

    #[test]
    fn restart_huge_attempt_counts_saturate_without_panicking() {
        let policy = RestartPolicy {
            max_restarts: u32::MAX,
            ..supervision_policy()
        };
        assert_eq!(
            restart_decision(
                &policy,
                SupervisedExit::Failure,
                u32::MAX - 1,
                Duration::ZERO
            ),
            RestartDecision::RestartAfter(Duration::from_secs(5))
        );
    }

    #[test]
    fn restart_policy_validation_rejects_unusable_bounds() {
        assert!(RestartPolicy::default().validate().is_ok());
        assert!(!RestartPolicy::default().restart_clean_exit);
        let zero_window = RestartPolicy {
            window: Duration::ZERO,
            ..supervision_policy()
        };
        assert!(zero_window.validate().is_err());
        let inverted = RestartPolicy {
            initial_backoff: Duration::from_secs(10),
            ..supervision_policy()
        };
        assert!(inverted.validate().is_err());
    }

    #[test]
    fn handler_failure_policy_continue_records_degraded_and_stop_escalates() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("seen.txt");
        let marker_lit = serde_json::to_string(&marker.to_string_lossy()).unwrap();
        // First run fails because the marker doesn't exist yet; create it after observing failure
        // so the second run succeeds and resets consecutive failures.
        let source = format!(
            "every 5 milliseconds\n  run \"sh\" with arguments [\"-c\", \"if [ -f \\\"$1\\\" ]; then echo ok; else echo fail > \\\"$1\\\"; exit 7; fi\", \"h\", {marker_lit}]\n"
        );
        let program = crate::parser::parse(&source).unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let limits = ServiceLimits {
            max_runs: Some(1),
            max_record_bytes: 1024,
        };
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&states);
        let continue_supervision = SupervisionOptions {
            restart_policy: None,
            handler_failure_policy: HandlerFailurePolicy::Continue,
            health_observer: Some(Arc::new(move |health| {
                observed.lock().unwrap().push(health.state);
            })),
        };
        let (result, health) = run_service_supervised(
            &program,
            &Registry::default(),
            &options,
            &limits,
            &ScheduleOptions::default(),
            &continue_supervision,
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert_eq!(result.runs, 1);
        assert_eq!(health.handler_failures, 1);
        assert_eq!(health.consecutive_handler_failures, 0);
        assert_eq!(health.state, SupervisionState::Stopped);
        assert!(health.last_error.is_some());
        let recorded = states.lock().unwrap().clone();
        assert!(recorded.contains(&SupervisionState::Degraded));

        // Under Stop (the default), the first handler failure stops immediately.
        std::fs::remove_file(&marker).unwrap();
        let stop_states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop_observed = Arc::clone(&stop_states);
        let stop_supervision = SupervisionOptions {
            restart_policy: None,
            handler_failure_policy: HandlerFailurePolicy::Stop,
            health_observer: Some(Arc::new(move |health| {
                stop_observed.lock().unwrap().push(health.state);
            })),
        };
        let err = run_service_supervised(
            &program,
            &Registry::default(),
            &options,
            &limits,
            &ScheduleOptions::default(),
            &stop_supervision,
            |_, _, _| Ok(()),
        );
        assert!(err.is_err());
        assert_eq!(
            stop_states.lock().unwrap().last().copied(),
            Some(SupervisionState::Escalated)
        );
    }

    #[cfg(unix)]
    #[test]
    fn listener_producer_restarts_with_backoff_and_recovers() {
        let directory = tempfile::tempdir().unwrap();
        let counter = directory.path().join("count.txt");
        let counter_lit = counter.to_string_lossy().to_string();
        let script = format!(
            "count=$(cat \"{counter_lit}\" 2>/dev/null || echo 0); count=$((count + 1)); echo \"$count\" > \"{counter_lit}\"; if [ \"$count\" -le 2 ]; then exit 3; fi; echo recovered"
        );
        let manifest = serde_json::json!({
            "name": "test.flaky_producer",
            "binary": "/bin/sh",
            "parameters": {},
            "arguments": [{"literal": "-c"}, {"literal": script}],
            "contract": {
                "version": 1,
                "output": {"type": "bytes", "encoding": "raw"}
            }
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let program = crate::parser::parse(
            "listen to test.flaky_producer\nwhenever a line arrives as event\n  then encode event as json\n",
        )
        .unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&states);
        let supervision = SupervisionOptions {
            restart_policy: Some(RestartPolicy {
                max_restarts: 3,
                window: Duration::from_secs(30),
                initial_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(20),
                restart_clean_exit: false,
            }),
            handler_failure_policy: HandlerFailurePolicy::Stop,
            health_observer: Some(Arc::new(move |health| {
                observed.lock().unwrap().push(health.clone());
            })),
        };
        let mut output = Vec::new();
        let (result, health) = run_service_supervised(
            &program,
            &registry,
            &options,
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &ScheduleOptions::default(),
            &supervision,
            |bytes, _, _| {
                output.push(bytes.to_vec());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.runs, 1);
        assert_eq!(health.restarts, 2);
        assert_eq!(health.state, SupervisionState::Stopped);
        assert_eq!(output.len(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output[0]).unwrap(),
            serde_json::json!("recovered\n")
        );
        let history = states.lock().unwrap();
        assert!(history
            .iter()
            .any(|h| h.state == SupervisionState::Restarting));
        assert!(history
            .iter()
            .any(|h| h.last_backoff == Some(Duration::from_millis(5))));
        assert!(history
            .iter()
            .any(|h| h.last_backoff == Some(Duration::from_millis(10))));
    }

    #[cfg(unix)]
    #[test]
    fn listener_producer_exhausting_budget_escalates_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = serde_json::json!({
            "name": "test.always_fail",
            "binary": "/bin/sh",
            "parameters": {},
            "arguments": [{"literal": "-c"}, {"literal": "exit 5"}],
            "contract": {
                "version": 1,
                "output": {"type": "bytes", "encoding": "raw"}
            }
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let program = crate::parser::parse(
            "listen to test.always_fail\nwhenever a line arrives as event\n  then encode event as json\n",
        )
        .unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let last_health = Arc::new(std::sync::Mutex::new(SupervisionHealth::default()));
        let observed = Arc::clone(&last_health);
        let supervision = SupervisionOptions {
            restart_policy: Some(RestartPolicy {
                max_restarts: 2,
                window: Duration::from_secs(30),
                initial_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(20),
                restart_clean_exit: false,
            }),
            handler_failure_policy: HandlerFailurePolicy::Stop,
            health_observer: Some(Arc::new(move |health| {
                *observed.lock().unwrap() = health.clone();
            })),
        };
        let error = match run_service_supervised(
            &program,
            &registry,
            &options,
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &ScheduleOptions::default(),
            &supervision,
            |_, _, _| Ok(()),
        ) {
            Ok(_) => panic!("expected escalation error"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(message.contains("listener failed"), "{message}");
        assert!(message.contains("2 restart(s)"), "{message}");
        let health = last_health.lock().unwrap().clone();
        assert_eq!(health.state, SupervisionState::Escalated);
        assert_eq!(health.restarts, 2);
    }

    #[cfg(unix)]
    #[test]
    fn listener_restart_backoff_cancels_promptly() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = serde_json::json!({
            "name": "test.cancel_backoff",
            "binary": "/bin/sh",
            "parameters": {},
            "arguments": [{"literal": "-c"}, {"literal": "exit 4"}],
            "contract": {
                "version": 1,
                "output": {"type": "bytes", "encoding": "raw"}
            }
        });
        let registry = Registry::from_sources(&[manifest.to_string()]).unwrap();
        let program = crate::parser::parse(
            "listen to test.cancel_backoff\nwhenever a line arrives as event\n  then encode event as json\n",
        )
        .unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(10)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancelled);
        let signals = Signals::with_cancellation_and_deadline(cancelled, false, None).unwrap();
        let supervision = SupervisionOptions {
            restart_policy: Some(RestartPolicy {
                max_restarts: 5,
                window: Duration::from_secs(60),
                initial_backoff: Duration::from_secs(5),
                max_backoff: Duration::from_secs(5),
                restart_clean_exit: false,
            }),
            handler_failure_policy: HandlerFailurePolicy::Stop,
            health_observer: None,
        };
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel_worker.store(true, Ordering::Release);
        });
        let mut health = SupervisionHealth::default();
        let started = Instant::now();
        let err = run_service_with_signals(
            ServiceRequest {
                program: &program,
                registry: &registry,
                options: &options,
                limits: &ServiceLimits {
                    max_runs: None,
                    max_record_bytes: 1024,
                },
                checkpoint: None,
                schedule_options: ScheduleOptions::default(),
                schedule_state: None,
                signals,
                additional_sensitivity: None,
                supervision: &supervision,
                health: &mut health,
            },
            |_, _, _| Ok(()),
        )
        .unwrap_err();
        cancel_thread.join().unwrap();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(health.state, SupervisionState::Stopped);
        assert_eq!(health.restarts, 1);
    }

    #[test]
    fn checkpoint_rejects_handler_failure_policy_continue() {
        let directory = tempfile::tempdir().unwrap();
        let program =
            crate::parser::parse("every 10 milliseconds\n  then encode \"x\" as json\n").unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            ..RunOptions::new(directory.path().to_owned())
        };
        let checkpoint = CheckpointOptions {
            directory: directory.path().join("cp"),
            program_path: directory.path().join("service.program"),
            resume: false,
            retry_uncertain: false,
        };
        let supervision = SupervisionOptions {
            restart_policy: None,
            handler_failure_policy: HandlerFailurePolicy::Continue,
            health_observer: None,
        };
        let signals =
            Signals::with_cancellation_and_deadline(Arc::new(AtomicBool::new(false)), false, None)
                .unwrap();
        let mut health = SupervisionHealth::default();
        let err = run_service_with_signals(
            ServiceRequest {
                program: &program,
                registry: &Registry::default(),
                options: &options,
                limits: &ServiceLimits {
                    max_runs: Some(1),
                    max_record_bytes: 1024,
                },
                checkpoint: Some(&checkpoint),
                schedule_options: ScheduleOptions::default(),
                schedule_state: None,
                signals,
                additional_sensitivity: None,
                supervision: &supervision,
                health: &mut health,
            },
            |_, _, _| Ok(()),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("cannot be combined with durable service checkpoints"),
            "{err:#}"
        );
    }

    #[test]
    fn lifecycle_cleanup_runs_on_external_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let log_path = directory.path().join("lifecycle.log");
        let log_lit = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
        let setup = crate::parser::parse(&format!(
            "use value \"setup\\n\"\nthen append to {log_lit}\n"
        ))
        .unwrap();
        let cleanup = crate::parser::parse(&format!(
            "use value \"cleanup\\n\"\nthen append to {log_lit}\n"
        ))
        .unwrap();
        let program =
            crate::parser::parse("every 60 seconds\n  then encode \"tick\" as json\n").unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(10)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancelled);
        let signals = Signals::with_cancellation_and_deadline(cancelled, false, None).unwrap();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_worker.store(true, Ordering::Release);
        });
        let hooks = HandlerLifecycleHooks {
            setup: Some(setup),
            cleanup: Some(cleanup),
            cleanup_timeout: Duration::from_secs(2),
            ..HandlerLifecycleHooks::default()
        };
        let err = run_service_with_lifecycle_signals(
            &program,
            &Registry::default(),
            &options,
            &ServiceLimits {
                max_runs: None,
                max_record_bytes: 1024,
            },
            &ScheduleOptions::default(),
            &hooks,
            signals,
            |_, _, _| Ok(()),
        )
        .unwrap_err();
        cancel_thread.join().unwrap();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(&log_path).unwrap(),
            "setup\ncleanup\n"
        );
    }

    #[cfg(feature = "live")]
    #[test]
    fn lifecycle_persists_state_across_ticks_and_into_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let cleanup_path = directory.path().join("final.txt");
        let cleanup_lit = serde_json::to_string(&cleanup_path.to_string_lossy()).unwrap();
        let setup = crate::parser::parse("use value \"booted\" as phase\n").unwrap();
        let cleanup = crate::parser::parse(&format!(
            "accept phase as text\naccept note as text\nuse value note\nthen save to {cleanup_lit}\n"
        ))
        .unwrap();
        let program = crate::parser::parse(
            "every 5 milliseconds\n  use value \"seen\" as note\n  then encode \"ok\" as json\n",
        )
        .unwrap();
        let options = RunOptions {
            max_output_bytes: 1024,
            total_timeout: Some(Duration::from_secs(5)),
            ..RunOptions::new(directory.path().to_owned())
        };
        let hooks = HandlerLifecycleHooks {
            setup: Some(setup),
            cleanup: Some(cleanup),
            cleanup_timeout: Duration::from_secs(2),
            ..HandlerLifecycleHooks::default()
        };
        let (result, state) = run_service_with_lifecycle(
            &program,
            &Registry::default(),
            &options,
            &ServiceLimits {
                max_runs: Some(2),
                max_record_bytes: 1024,
            },
            &ScheduleOptions::default(),
            &hooks,
            |_, _, _| Ok(()),
        )
        .unwrap();
        assert_eq!(result.runs, 2);
        assert_eq!(
            state.get("phase"),
            Some(&Value::String("booted".to_owned()))
        );
        assert_eq!(state.get("note"), Some(&Value::String("seen".to_owned())));
        assert_eq!(std::fs::read_to_string(&cleanup_path).unwrap(), "seen");
    }
}
