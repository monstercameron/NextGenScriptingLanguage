//! The native command and pipeline execution path: stdio wiring, the spawned children,
//! output capture, and the classification of a finished group into a step result.

#[cfg(windows)]
use super::child_exited;
#[cfg(windows)]
use super::execute_group_with_sink;
#[cfg(windows)]
use super::observe;
#[cfg(windows)]
use super::windows_escalate_unreaped_for_abort;
// The Unix supervision path (pidfd and epoll, process groups, stdin prefill) uses many
// runtime-private helpers; it reads them from the parent module rather than listing each.
#[cfg(unix)]
use super::*;
use super::{
    execution_result, invocation_io, terminal, Children, CommandFailed, Input, RunOptions, Signals,
    FORCE_STDERR_CAPTURE, INHERIT_TERMINAL_STDOUT,
};
use crate::ast::{Invocation, TimeoutSignal, Value};
use crate::contracts::AppletBackend;
use crate::manifest::{Manifest, Registry};
use anyhow::Result;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// The preflight owner stays alive through command construction and spawn.
pub(super) struct PreparedLaunch<'a> {
    binary: std::borrow::Cow<'a, std::path::Path>,
    argv: std::borrow::Cow<'a, [String]>,
}

impl<'a> PreparedLaunch<'a> {
    pub(super) fn new(prepared: &'a (PathBuf, Vec<String>)) -> Self {
        Self {
            binary: std::borrow::Cow::Borrowed(&prepared.0),
            argv: std::borrow::Cow::Borrowed(&prepared.1),
        }
    }

    pub(super) fn command(
        &self,
        registry: &Registry,
        name: &str,
        cwd: &crate::working_dir::WorkingDirectory,
    ) -> Result<std::process::Command> {
        crate::capabilities::command_for(
            &self.binary,
            self.argv.iter().map(String::as_str),
            registry,
            name,
            cwd,
        )
    }
}

#[cfg(test)]
mod lane_v2_tests {
    use super::*;

    #[test]
    fn lane_v2_prepared_launch_borrows_preflight_storage() {
        let prepared = (
            PathBuf::from("fixture"),
            vec!["first".into(), "second".into()],
        );
        let launch = PreparedLaunch::new(&prepared);
        assert!(matches!(launch.binary, std::borrow::Cow::Borrowed(_)));
        assert!(matches!(launch.argv, std::borrow::Cow::Borrowed(_)));
        assert_eq!(launch.argv.as_ptr(), prepared.1.as_ptr());
    }

    #[test]
    #[ignore = "prepared storage allocation microbenchmark; run in isolation"]
    fn lane_v2_prepared_storage_benchmark() {
        for arguments in [0, 1, 16] {
            let prepared = (
                PathBuf::from("fixture"),
                vec!["argument".repeat(8); arguments],
            );
            let mut timings = [Vec::new(), Vec::new()];
            for batch in 0..7 {
                for mode in if batch % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    for _ in 0..100_000 {
                        std::hint::black_box(if mode == 0 {
                            PreparedLaunch {
                                binary: std::borrow::Cow::Owned(prepared.0.clone()),
                                argv: std::borrow::Cow::Owned(prepared.1.clone()),
                            }
                        } else {
                            PreparedLaunch::new(&prepared)
                        });
                    }
                    timings[mode].push(start.elapsed());
                }
            }
            for timing in &mut timings {
                timing.sort_unstable();
            }
            eprintln!(
                "prepared arguments={arguments}: cloned {:?}; borrowed {:?}; 100000 iterations",
                timings[0][3], timings[1][3]
            );
        }
    }

    fn setup(filtered: bool) -> (Registry, crate::working_dir::WorkingDirectory) {
        let cwd = crate::working_dir::WorkingDirectory::plain(std::env::current_dir().unwrap());
        let registry = Registry::from_sources(&[serde_json::json!({
            "name": "fixture", "binary": "fixture", "arguments": [],
            "contract": {"version": 1, "capabilities": ["process.exec"]}
        })
        .to_string()])
        .unwrap();
        if filtered {
            registry.set_host_state(Some(crate::capabilities::ExecutionMode::Trusted));
            registry.set_host_state(Some(
                crate::capabilities::CapabilityPolicy::from_json(
                    r#"{"version":1,"applets":{"fixture":{"capabilities":["process.exec"]}}}"#,
                )
                .unwrap(),
            ));
        }
        (registry, cwd)
    }

    #[test]
    fn lane_v2_prepared_command_preserves_argv_and_environment() {
        let prepared = (
            PathBuf::from("fixture"),
            vec!["first".into(), "".into(), "two words".into()],
        );
        for filtered in [false, true] {
            let (registry, cwd) = setup(filtered);
            let borrowed = PreparedLaunch::new(&prepared)
                .command(&registry, "fixture", &cwd)
                .unwrap();
            let legacy = PreparedLaunch {
                binary: std::borrow::Cow::Owned(prepared.0.clone()),
                argv: std::borrow::Cow::Owned(prepared.1.clone()),
            }
            .command(&registry, "fixture", &cwd)
            .unwrap();
            assert_eq!(borrowed.get_program(), legacy.get_program());
            assert_eq!(
                borrowed.get_args().collect::<Vec<_>>(),
                legacy.get_args().collect::<Vec<_>>()
            );
            assert_eq!(
                borrowed.get_envs().collect::<Vec<_>>(),
                legacy.get_envs().collect::<Vec<_>>()
            );
            assert_eq!(borrowed.get_current_dir(), legacy.get_current_dir());
            if !filtered {
                assert_eq!(borrowed.get_envs().count(), 0);
            }
        }
    }

    #[test]
    #[ignore = "repeated command setup benchmark; run in isolation"]
    fn lane_v2_command_setup_benchmark() {
        let prepared = (PathBuf::from("fixture"), vec!["argument".repeat(8); 16]);
        for filtered in [false, true] {
            let (registry, cwd) = setup(filtered);
            let mut timings = [Vec::new(), Vec::new()];
            for batch in 0..7 {
                for mode in if batch % 2 == 0 { [0, 1] } else { [1, 0] } {
                    let start = Instant::now();
                    for _ in 0..2000 {
                        let launch = if mode == 0 {
                            PreparedLaunch {
                                binary: std::borrow::Cow::Owned(prepared.0.clone()),
                                argv: std::borrow::Cow::Owned(prepared.1.clone()),
                            }
                        } else {
                            PreparedLaunch::new(&prepared)
                        };
                        std::hint::black_box(launch.command(&registry, "fixture", &cwd).unwrap());
                    }
                    timings[mode].push(start.elapsed());
                }
            }
            for timing in &mut timings {
                timing.sort_unstable();
            }
            eprintln!(
                "command setup filtered={filtered}: cloned {:?}; borrowed {:?}; 2000 iterations",
                timings[0][3], timings[1][3]
            );
        }
    }
}

#[cfg(all(test, unix))]
mod poll_timeout_tests {
    use super::poll_maximum_wait_ms;

    #[test]
    fn cancellation_arms_always_poll_with_a_bound() {
        // Cancellation must never depend on output, observer or reap state:
        // an unnotified cancellation or a missing cancel wake polls at 100 ms
        // in every combination so a stuck child cannot delay the abort.
        for eof in [false, true] {
            for observer_present in [false, true] {
                for unreaped_children in [false, true] {
                    assert_eq!(
                        poll_maximum_wait_ms(true, false, eof, observer_present, unreaped_children),
                        100,
                        "unnotified cancellation must stay bounded",
                    );
                    assert_eq!(
                        poll_maximum_wait_ms(false, true, eof, observer_present, unreaped_children),
                        100,
                        "missing cancel wake must stay bounded",
                    );
                }
            }
        }
    }

    #[test]
    fn idle_children_sleep_in_kernel_before_stdout_eof() {
        // The perf regression guard: a live child with stdout still open
        // parks in `poll(-1)` on every platform, including Darwin with a
        // live observer. A 60 s child therefore wakes ~0 times (kernel wake
        // on output/exit/cancel only), not ~600 times at a 100 ms cadence.
        // The stdout pipe itself still wakes the loop, so no bound is needed.
        for observer_present in [false, true] {
            for unreaped_children in [false, true] {
                assert_eq!(
                    poll_maximum_wait_ms(false, false, false, observer_present, unreaped_children),
                    -1,
                    "pre-EOF waits must sleep in the kernel",
                );
            }
        }
    }

    #[test]
    fn missing_observer_after_eof_stays_bounded_everywhere() {
        // The pre-existing fallback: without any child-exit observer the
        // loop has no exit wakeup after stdout EOF, so it polls at 100 ms.
        assert_eq!(poll_maximum_wait_ms(false, false, true, false, true), 100);
        assert_eq!(poll_maximum_wait_ms(false, false, true, false, false), 100);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_post_eof_missed_wake_is_bounded() {
        // The observed Darwin stall shape: stdout EOF reached while children
        // stay unreaped behind a live (possibly silent) kqueue observer. The
        // 100 ms bound turns the unbounded hang into a ≤100 ms stall; exit
        // authority stays with waitid/Child::wait.
        assert_eq!(poll_maximum_wait_ms(false, false, true, true, true), 100);
        // Reaped children need no bound even post-EOF: the loop breaks next
        // iteration without parking.
        assert_eq!(poll_maximum_wait_ms(false, false, true, true, false), -1);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn non_darwin_present_observer_after_eof_keeps_kernel_sleep() {
        // Linux (epoll/pidfd) has no reported lost-wake, so a live observer
        // after stdout EOF keeps sleeping in the kernel: no 100 ms tax on
        // long-lived children outside Darwin.
        assert_eq!(poll_maximum_wait_ms(false, false, true, true, true), -1);
        assert_eq!(poll_maximum_wait_ms(false, false, true, true, false), -1);
    }
}

#[cfg(all(test, unix))]
mod pipe_capacity_tests {
    use super::{
        configured_pipe_capacity_from, parse_pipe_capacity_bytes, tune_native_pipe_capacity,
        DEFAULT_PIPE_CAPACITY_BYTES,
    };
    use std::ffi::OsStr;
    use std::os::fd::AsRawFd;

    #[test]
    fn parse_pipe_capacity_handles_defaults_disable_and_invalid_values() {
        let default = Some(DEFAULT_PIPE_CAPACITY_BYTES);
        assert_eq!(parse_pipe_capacity_bytes(""), default);
        assert_eq!(parse_pipe_capacity_bytes("   "), default);
        assert_eq!(parse_pipe_capacity_bytes("0"), None);
        assert_eq!(parse_pipe_capacity_bytes("65536"), Some(65_536));
        assert_eq!(parse_pipe_capacity_bytes(" 262144 "), Some(262_144));
        assert_eq!(parse_pipe_capacity_bytes("-1"), None);
        assert_eq!(parse_pipe_capacity_bytes("abc"), None);
        assert_eq!(parse_pipe_capacity_bytes("999999999999999999999"), None);
        let overflow = (libc::c_int::MAX as u64 + 1).to_string();
        assert_eq!(parse_pipe_capacity_bytes(&overflow), None);
    }

    #[test]
    fn configured_pipe_capacity_from_env_value_handles_unset_and_override() {
        let default = Some(DEFAULT_PIPE_CAPACITY_BYTES);
        assert_eq!(configured_pipe_capacity_from(None), default);
        assert_eq!(
            configured_pipe_capacity_from(Some(OsStr::new("131072"))),
            Some(131_072)
        );
        assert_eq!(configured_pipe_capacity_from(Some(OsStr::new("0"))), None);
        assert_eq!(
            configured_pipe_capacity_from(Some(OsStr::new("invalid"))),
            None
        );
    }

    #[test]
    fn tune_native_pipe_capacity_rejects_invalid_fd_and_zero_or_overflow() {
        assert_eq!(
            tune_native_pipe_capacity(-1, DEFAULT_PIPE_CAPACITY_BYTES),
            None
        );
        let (reader, _writer) = std::io::pipe().expect("pipe");
        assert_eq!(tune_native_pipe_capacity(reader.as_raw_fd(), 0), None);
        assert_eq!(
            tune_native_pipe_capacity(reader.as_raw_fd(), usize::MAX),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tune_native_pipe_capacity_applies_and_falls_back_cleanly() {
        let (reader, _writer) = std::io::pipe().expect("pipe");
        let fd = reader.as_raw_fd();
        // SAFETY: F_GETPIPE_SZ takes no pointer and queries only this live pipe fd.
        let initial = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
        assert!(initial > 0, "expected positive default pipe size");

        if let Some(bytes) = tune_native_pipe_capacity(fd, DEFAULT_PIPE_CAPACITY_BYTES) {
            assert!(bytes >= DEFAULT_PIPE_CAPACITY_BYTES);
            // SAFETY: F_GETPIPE_SZ takes no pointer and queries only this live pipe fd.
            let observed = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
            assert_eq!(observed as usize, bytes);
        }

        // SAFETY: F_GETPIPE_SZ takes no pointer and queries only this live pipe fd.
        let before_invalid = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
        assert_eq!(
            tune_native_pipe_capacity(fd, libc::c_int::MAX as usize),
            None
        );
        // SAFETY: F_GETPIPE_SZ takes no pointer and queries only this live pipe fd.
        let after_invalid = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
        assert_eq!(after_invalid, before_invalid);
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_tune_native_pipe_capacity_is_a_safe_noop() {
        let (reader, _writer) = std::io::pipe().expect("pipe");
        assert_eq!(
            tune_native_pipe_capacity(reader.as_raw_fd(), DEFAULT_PIPE_CAPACITY_BYTES),
            None
        );
    }
}

#[derive(Clone)]
pub(super) struct GroupOutput {
    pub(super) bytes: Vec<u8>,
    pub(super) typed_json: Option<serde_json::Value>,
    pub(super) status: Option<i32>,
    pub(super) diagnostic: Vec<u8>,
    pub(super) stdout_captured: bool,
    pub(super) stages: Vec<execution_result::StageResult>,
}

pub(super) fn resolved_call_stdio(
    call: &Invocation,
    manifest: &Manifest,
    signals: &Signals,
) -> invocation_io::ResolvedStdio {
    let capture_inherited = observe::captures_inherited_stdio(signals);
    // Under Actions hardening every terminal-bound child stream is captured
    // and re-emitted through the sanitizing writers, including manifest
    // `inherit` dispositions and the interactive handoff. Raw fd inheritance
    // would let a forged `::` line reach the runner untouched. File targets
    // (redirects to files) stay raw; only the log is filtered.
    let hardening = crate::github_actions::enabled();
    if terminal::requested() && !capture_inherited && !hardening {
        // An interactive command keeps all three streams of the terminal.
        return invocation_io::ResolvedStdio::resolve(
            None,
            invocation_io::StdioDisposition::Inherit,
            invocation_io::StdioDisposition::Inherit,
        )
        .discard_stderr(call.discard_stderr);
    }
    let inherit = !capture_inherited
        && !hardening
        && INHERIT_TERMINAL_STDOUT.with(|flag| flag.get())
        && manifest.execution_backend() == AppletBackend::Command;
    let mut resolved = invocation_io::ResolvedStdio::resolve(
        manifest.stdio(),
        if capture_inherited {
            invocation_io::StdioDisposition::Capture
        } else if inherit {
            invocation_io::StdioDisposition::Inherit
        } else {
            invocation_io::StdioDisposition::Capture
        },
        if signals.capture_diagnostics || FORCE_STDERR_CAPTURE.with(|flag| flag.get()) {
            invocation_io::StdioDisposition::Capture
        } else {
            invocation_io::StdioDisposition::Inherit
        },
    )
    .discard_stderr(call.discard_stderr);
    if capture_inherited || hardening {
        if resolved.stdout == invocation_io::StdioDisposition::Inherit {
            resolved.stdout = invocation_io::StdioDisposition::Capture;
        }
        if resolved.stderr == invocation_io::StdioDisposition::Inherit {
            resolved.stderr = invocation_io::StdioDisposition::Capture;
        }
    }
    // A stream redirected straight to its target is attached at spawn, not captured.
    // Under hardening the stdout-to-stderr stream must not re-attach the raw
    // terminal descriptor: it is declined in `take_redirected_stdio` and
    // re-emitted through the sanitizing stderr writer (already gated at HEAD).
    // `stream_stderr` is only true for a stderr file target, whose file attach
    // in `take_redirected_stdio` happens regardless of this disposition and
    // stays raw by design (files never reach the terminal); gating it here is
    // defense-in-depth that keeps the resolved disposition converged with the
    // Windows path, which has no streamed re-inherit.
    let (stream_stdout, stream_stderr) = super::redirect::streamed_redirect();
    if stream_stdout && !hardening {
        resolved.stdout = invocation_io::StdioDisposition::Inherit;
    }
    if stream_stderr && !hardening {
        resolved.stderr = invocation_io::StdioDisposition::Inherit;
    }
    resolved
}

pub(super) fn captured_stage_stderr(
    call: &Invocation,
    manifest: &Manifest,
    signals: &Signals,
) -> bool {
    resolved_call_stdio(call, manifest, signals).captures_stderr()
}

pub(super) fn collect_native_stages(
    calls: &[(&Invocation, &Manifest, usize)],
    observed: &[Option<execution_result::StageResult>],
    children: &Children,
    signals: &Signals,
) -> Vec<execution_result::StageResult> {
    calls
        .iter()
        .enumerate()
        .map(|(index, (call, manifest, line))| {
            let mut stage = observed
                .get(index)
                .and_then(Clone::clone)
                .unwrap_or_else(|| {
                    if index < children.0.len() {
                        execution_result::StageResult::unknown(*line, manifest.name_for(call))
                    } else {
                        execution_result::StageResult::not_started(*line, manifest.name_for(call))
                    }
                });
            if captured_stage_stderr(call, manifest, signals) {
                stage.stderr = children.0.get(index).map(|child| child.diagnostic.clone());
            }
            stage
        })
        .collect()
}

fn native_execution_failure(
    kind: execution_result::ExecutionKind,
    message: impl Into<String>,
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &[Option<execution_result::StageResult>],
    signals: &Signals,
) -> execution_result::ExecutionFailure {
    let stages = collect_native_stages(calls, observed, children, signals);
    let mut result = execution_result::ExecutionResult::runtime_failure(
        kind,
        message,
        if children.0.is_empty() {
            execution_result::EffectCertainty::NotStarted
        } else {
            execution_result::EffectCertainty::Uncertain
        },
    );
    result.stderr = stages.iter().rev().find_map(|stage| stage.stderr.clone());
    result.stages = stages;
    execution_result::ExecutionFailure::new(result)
}

pub(super) fn native_output_limit_failure(
    message: impl Into<String>,
    scope: execution_result::OutputLimitScope,
    output: Vec<u8>,
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &[Option<execution_result::StageResult>],
    signals: &Signals,
) -> execution_result::ExecutionFailure {
    let mut result = native_execution_failure(
        execution_result::ExecutionKind::OutputLimit,
        message,
        calls,
        children,
        observed,
        signals,
    )
    .result;
    result.stdout = Some(output);
    result.output_limit_scope = Some(scope);
    execution_result::ExecutionFailure::new(result)
}

/// Effective per-group timeout policy resolved from the pipeline's calls and
/// `--command-timeout-ms` (issue #310).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct GroupTimeoutPolicy {
    pub(super) timeout_ms: Option<u64>,
    pub(super) kill_after_ms: Option<u64>,
    pub(super) signal: Option<TimeoutSignal>,
}

/// Resolve the winning timeout bound, initial signal, and kill-after grace for
/// a pipeline group. The smaller of `--command-timeout-ms` and the shortest
/// per-command `and timeout` wins for `timeout_ms`; `kill_after_ms` and
/// `signal` come from the shortest-timeout stage that declares one.
pub(super) fn group_timeout_policy(
    calls: &[(&Invocation, &Manifest, usize)],
    command_timeout: Option<std::time::Duration>,
) -> GroupTimeoutPolicy {
    let shortest_stage = calls
        .iter()
        .filter_map(|(call, _, _)| call.timeout_ms.map(|ms| (ms, *call)))
        .min_by_key(|(ms, _)| *ms);
    let per_command_ms = shortest_stage.map(|(ms, _)| ms);
    let command_ms =
        command_timeout.map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
    let timeout_ms = command_ms.into_iter().chain(per_command_ms).min();
    let kill_after_ms = shortest_stage
        .and_then(|(_, call)| call.kill_after_ms)
        .or_else(|| calls.iter().find_map(|(call, _, _)| call.kill_after_ms));
    let signal = shortest_stage
        .and_then(|(_, call)| call.timeout_signal)
        .or_else(|| calls.iter().find_map(|(call, _, _)| call.timeout_signal));
    GroupTimeoutPolicy {
        timeout_ms,
        kill_after_ms,
        signal,
    }
}

/// Escalate every unreaped group on timeout using the declared signal and
/// kill-after grace (issue #310). Returns the Unix signal actually sent
/// (`SIGKILL` if any live group required escalation after grace expired).
#[cfg(unix)]
fn escalate_unreaped_for_timeout(
    children: &Children,
    policy: GroupTimeoutPolicy,
    default_grace: std::time::Duration,
) -> Option<i32> {
    let first = policy
        .signal
        .map_or(libc::SIGTERM, TimeoutSignal::as_libc_signal);
    let grace = policy
        .kill_after_ms
        .map(std::time::Duration::from_millis)
        .unwrap_or(default_grace);
    let live: Vec<u32> = children
        .0
        .iter()
        .filter(|child| !child.reaped)
        .map(|child| child.child.id())
        .filter(|pid| !group_exited(*pid))
        .collect();
    if live.is_empty() {
        return None;
    }
    for pid in &live {
        signal_group(*pid, first);
    }
    if first == libc::SIGKILL {
        return Some(libc::SIGKILL);
    }
    let deadline = if grace.is_zero() {
        None
    } else {
        Instant::now().checked_add(grace)
    };
    let Some(deadline) = deadline else {
        let mut escalated = false;
        for pid in &live {
            if !group_exited(*pid) {
                signal_group(*pid, libc::SIGKILL);
                escalated = true;
            }
        }
        return Some(if escalated { libc::SIGKILL } else { first });
    };
    loop {
        if live.iter().all(|pid| group_exited(*pid)) {
            return Some(first);
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let mut escalated = false;
    for pid in &live {
        if !group_exited(*pid) {
            signal_group(*pid, libc::SIGKILL);
            escalated = true;
        }
    }
    Some(if escalated { libc::SIGKILL } else { first })
}

/// Escalate every unreaped Windows group on timeout (issue #310).
/// `TimeoutSignal::Kill` skips the polite `CTRL_BREAK_EVENT` and grace wait so
/// the `Children` drop immediately terminates the job objects. Other signals
/// map to `CTRL_BREAK_EVENT`, wait up to `kill_after_ms` (or `default_grace`),
/// and then let the `Children` drop terminate any remaining job objects.
#[cfg(windows)]
fn windows_escalate_unreaped_for_timeout(
    children: &Children,
    policy: GroupTimeoutPolicy,
    default_grace: std::time::Duration,
) -> Option<i32> {
    if policy.signal == Some(TimeoutSignal::Kill) {
        return None;
    }
    let grace = policy
        .kill_after_ms
        .map(std::time::Duration::from_millis)
        .unwrap_or(default_grace);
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
        return None;
    }
    let Some(deadline) = Instant::now().checked_add(grace) else {
        return None;
    };
    loop {
        if children
            .0
            .iter()
            .filter(|child| !child.reaped)
            .all(|child| child_exited(&child.child))
        {
            return None;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    None
}

#[allow(dead_code)]
pub(super) fn check_native_abort(
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &[Option<execution_result::StageResult>],
    signals: &Signals,
) -> Result<()> {
    check_native_abort_with_timeout(
        calls,
        children,
        observed,
        signals,
        GroupTimeoutPolicy::default(),
    )
}

pub(super) fn check_native_abort_with_timeout(
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &[Option<execution_result::StageResult>],
    signals: &Signals,
    timeout_policy: GroupTimeoutPolicy,
) -> Result<()> {
    if signals.is_cancelled() {
        #[cfg(unix)]
        escalate_unreaped_for_abort(children, signals);
        #[cfg(windows)]
        windows_escalate_unreaped_for_abort(children, signals);
        let message = if signals
            .job_cancelled
            .as_ref()
            .is_some_and(|cancelled| cancelled.load(Ordering::Acquire))
        {
            "background job cancelled by handle"
        } else {
            "workflow cancelled by signal"
        };
        return Err(native_execution_failure(
            execution_result::ExecutionKind::Cancelled,
            message,
            calls,
            children,
            observed,
            signals,
        )
        .into());
    }
    if signals
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        #[cfg(unix)]
        let sent_signal =
            escalate_unreaped_for_timeout(children, timeout_policy, signals.kill_grace);
        #[cfg(windows)]
        let sent_signal =
            windows_escalate_unreaped_for_timeout(children, timeout_policy, signals.kill_grace);
        let mut failure = native_execution_failure(
            execution_result::ExecutionKind::Timeout,
            "command pipeline timed out; external effects may be incomplete",
            calls,
            children,
            observed,
            signals,
        );
        failure.result.signal = sent_signal;
        let detail = execution_result::TimeoutDetail {
            timeout_ms: timeout_policy.timeout_ms,
            kill_after_ms: timeout_policy.kill_after_ms,
            timeout_signal: timeout_policy.signal,
        };
        if !detail.is_empty() {
            failure.timeout = Some(detail);
        }
        return Err(failure.into());
    }
    Ok(())
}

/// Longest wait for one native group iteration while a child is unreaped, so a terminal
/// stop is noticed promptly (issue #524). Stops produce no descriptor event.
#[cfg(unix)]
const TERMINAL_STOP_POLL_MS: libc::c_int = 50;

/// Build command-specific non-interactive flag advice for a stopped invocation (issue #524).
#[cfg(unix)]
fn prompt_command_hint(call: &Invocation, manifest: &Manifest) -> Option<&'static str> {
    let binary = if !manifest.binary.is_empty() && !manifest.binary.starts_with('@') {
        manifest.binary.as_str()
    } else {
        manifest.name_for(call)
    };
    let borrowed = manifest.build_arguments_borrowed(&call.parameters).ok();
    let argv_refs: Vec<&str> = match &borrowed {
        Some(args) => args.iter().map(std::borrow::Cow::as_ref).collect(),
        None => call
            .parameters
            .get("arguments")
            .and_then(|value| match value {
                Value::List(items) => Some(
                    items
                        .iter()
                        .map(|item| match item {
                            Value::String(text) => text.as_str(),
                            _ => "<arg>",
                        })
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default(),
    };
    execution_result::detect_interactive_prompt_command(binary, &argv_refs)
}

/// Fail the group when one of its unreaped commands stopped itself to read or write the
/// terminal (issue #524). Such a command runs in a background process group, so the kernel
/// stops it with SIGTTIN or SIGTTOU and it never exits. The stopped group is killed here
/// and reaped when `children` drops, so the failure never waits on it. Jobs and parallel
/// elements take the same path.
#[cfg(unix)]
pub(super) fn check_terminal_stops(
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &[Option<execution_result::StageResult>],
    signals: &Signals,
) -> Result<()> {
    let stopped = children.0.iter().enumerate().find_map(|(index, managed)| {
        if managed.reaped {
            return None;
        }
        terminal_stop_signal(managed.child.id()).map(|signal| (index, managed.child.id(), signal))
    });
    let Some((index, pid, signal)) = stopped else {
        return Ok(());
    };
    kill_group(pid);
    let (call, manifest, line) = calls[index];
    let (signal_name, action) = if signal == libc::SIGTTOU {
        ("SIGTTOU", "writes to or configures the terminal")
    } else {
        ("SIGTTIN", "reads the terminal")
    };
    let advice = prompt_command_hint(call, manifest).unwrap_or(
        "run it with `interactively` to give it the terminal, or pass non-interactive flags (such as `sudo -n` or `ssh -o BatchMode=yes`) or input without the terminal",
    );
    let mut stages = collect_native_stages(calls, observed, children, signals);
    let stage_stderr = stages.get(index).and_then(|stage| stage.stderr.clone());
    if let Some(stage) = stages.get_mut(index) {
        *stage = execution_result::StageResult::terminal_input_required(
            line,
            manifest.name_for(call),
            Some(signal),
            stage_stderr,
        );
    }
    let mut result = execution_result::ExecutionResult::runtime_failure(
        execution_result::ExecutionKind::TerminalInputRequired,
        format!(
            "line {line}: {} stopped by {signal_name} because it {action}; {advice}",
            manifest.name_for(call)
        ),
        execution_result::EffectCertainty::Uncertain,
    );
    result.signal = Some(signal);
    result.stderr = stages.iter().rev().find_map(|stage| stage.stderr.clone());
    result.stages = stages;
    Err(execution_result::ExecutionFailure::new(result).into())
}

/// Carry already-captured stdout on a timeout/cancel abort so a later
/// `stdout to stderr` error-path re-emit can restore it. Without this the
/// abort drops `output` and the failure loses `early-out` bytes. The wait
/// itself stays untouched: this only preserves bytes already read, and the
/// preexisting wait-path hang concern remains explicitly unproven.
/// No secret or runner-command handling here: the caller re-emits through the
/// sanitizing writer after registering sensitive bytes.
pub(super) fn attach_abort_stdout(mut error: anyhow::Error, output: &[u8]) -> anyhow::Error {
    if output.is_empty() {
        return error;
    }
    if let Some(failure) = error.downcast_mut::<execution_result::ExecutionFailure>() {
        if failure.result.stdout.is_none() {
            failure.result.stdout = Some(output.to_vec());
        }
    }
    error
}

/// Keep the kind and raw OS number of a launch's I/O error on the failure it
/// became, so the caught record can name the errno. The message is unchanged.
/// Errors that are not an execution failure pass through untouched.
pub(super) fn attach_launch_io_error(
    mut error: anyhow::Error,
    io: Option<&std::io::Error>,
) -> anyhow::Error {
    if let (Some(failure), Some(io)) = (
        error.downcast_mut::<execution_result::ExecutionFailure>(),
        io,
    ) {
        failure.io = Some(execution_result::IoErrorDetail::from_io(io));
    }
    error
}

pub(super) fn native_spawn_failure(
    message: String,
    index: usize,
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &mut [Option<execution_result::StageResult>],
    signals: &Signals,
) -> anyhow::Error {
    let (call, manifest, line) = calls[index];
    observed[index] = Some(execution_result::StageResult::spawn_failed(
        line,
        manifest.name_for(call),
    ));
    native_execution_failure(
        execution_result::ExecutionKind::SpawnError,
        message,
        calls,
        children,
        observed,
        signals,
    )
    .into()
}

/// A refused `@execute-model` reservation. The refused stage never spawned, so
/// its failure carries the typed diagnostic `model_budget_exhausted` through the
/// same execution-failure record a spawn failure uses, and `try` can catch it.
pub(super) fn model_budget_refusal(
    error: anyhow::Error,
    calls: &[(&Invocation, &Manifest, usize)],
    children: &Children,
    observed: &[Option<execution_result::StageResult>],
    signals: &Signals,
) -> anyhow::Error {
    native_execution_failure(
        execution_result::ExecutionKind::ResourceExhaust,
        error.to_string(),
        calls,
        children,
        observed,
        signals,
    )
    .into()
}

/// The terminal stdout of a group whose command just failed.
pub(super) struct FailedStdout<'a, R> {
    /// Whether the group captures its terminal stdout for the pipeline at all.
    pub(super) attach: bool,
    /// The still-open terminal pipe, read without blocking for what it already holds.
    pub(super) pipe: Option<&'a mut R>,
    pub(super) output: &'a mut Vec<u8>,
    pub(super) limit: usize,
    pub(super) signals: &'a Signals,
}

/// Attach a failed command's captured stdout to its `CommandFailed`, bounded by the
/// output limit: the bytes read so far plus whatever its pipe already holds. Other
/// errors pass through unchanged.
pub(super) fn attach_failed_stdout<R: std::io::Read>(
    mut error: anyhow::Error,
    stdout: FailedStdout<'_, R>,
) -> anyhow::Error {
    if !stdout.attach {
        return error;
    }
    let Some(failure) = error.downcast_mut::<CommandFailed>() else {
        return error;
    };
    if failure.stdout.is_some() {
        return error;
    }
    if let Some(pipe) = stdout.pipe {
        let mut chunk = [0u8; 32768];
        loop {
            // The Unix terminal pipe is nonblocking; Windows passes only a reader of
            // bytes the pipe reported as available.
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    let wanted = count.min(stdout.limit.saturating_sub(stdout.output.len()));
                    let kept = stdout.signals.reserve_job_output(wanted);
                    stdout.output.extend_from_slice(&chunk[..kept]);
                    if kept < count {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    failure.stdout = Some(std::mem::take(stdout.output));
    error
}

/// One native group to run: its calls and the input its first command reads, the first
/// command when it is already resolved, the bindings and working directory it runs in, and the
/// launch counter and signals it shares with the run.
pub(super) struct GroupRequest<'a> {
    pub(super) registry: &'a Registry,
    pub(super) calls: &'a [(&'a Invocation, &'a Manifest, usize)],
    pub(super) input: Input,
    pub(super) prepared_first_call: Option<(PathBuf, Vec<String>)>,
    pub(super) bindings: &'a BTreeMap<String, Value>,
    pub(super) cwd: &'a crate::working_dir::WorkingDirectory,
    pub(super) options: &'a RunOptions,
    pub(super) launched: &'a mut usize,
    pub(super) signals: &'a Signals,
}

pub(super) fn execute_group(request: GroupRequest<'_>) -> Result<GroupOutput> {
    let registry = request.registry;
    redact_command_failure(registry, execute_group_with_sink(request, None))
}

pub(super) fn redact_command_failure<T>(registry: &Registry, mut result: Result<T>) -> Result<T> {
    if let Err(error) = &mut result {
        if let Some(failure) = error.downcast_mut::<CommandFailed>() {
            failure.diagnostic =
                crate::security::secret_redactor(registry).redact_text(&failure.diagnostic);
        }
    }
    result
}

/// Maximum `poll` wait for one native group wait-loop iteration: 100 ms when
/// the loop cannot otherwise sleep safely, `-1` to sleep in the kernel.
///
/// Cancellation always wins (unnotified cancellation or no cancel wake
/// descriptor must poll periodically), as does a missing child-exit observer
/// after stdout EOF. A present-but-silent observer only shortens the wait on
/// Darwin after stdout EOF, where a missed `NOTE_EXIT` wake was observed to
/// stall the loop with unreaped children still present: Linux keeps its
/// epoll/pidfd wake (no reported lost-wake) and pre-EOF waits keep the stdout
/// pipe descriptor armed, so both stay at `-1` and slow children sleep in
/// the kernel. Exit authority stays with `waitid`/`Child::wait`; this only
/// bounds how long a missed wake can park the loop.
#[cfg(unix)]
fn poll_maximum_wait_ms(
    unnotified_cancellation: bool,
    cancel_wakes_empty: bool,
    eof: bool,
    observer_present: bool,
    unreaped_children: bool,
) -> libc::c_int {
    if unnotified_cancellation
        || cancel_wakes_empty
        || (eof && !observer_present)
        || (eof && cfg!(target_os = "macos") && unreaped_children)
    {
        100
    } else {
        -1
    }
}

/// Environment variable overriding the requested Linux pipe capacity (in bytes)
/// for native stage pipes. Setting `0` keeps the kernel default.
#[cfg(unix)]
pub(super) const PIPE_CAPACITY_ENV: &str = "EXECUTE_PIPE_CAPACITY_BYTES";

/// Default tuned capacity for native stage pipes on Linux (256 KiB).
/// Larger than the typical 64 KiB Linux default to reduce context switches on
/// streaming multi-stage pipelines without over-committing kernel pipe memory.
#[cfg(unix)]
pub(super) const DEFAULT_PIPE_CAPACITY_BYTES: usize = 256 * 1024;

#[cfg(unix)]
pub(super) fn parse_pipe_capacity_bytes(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_PIPE_CAPACITY_BYTES);
    }
    match trimmed.parse::<usize>() {
        Ok(0) => None,
        Ok(bytes) => libc::c_int::try_from(bytes).ok().map(|_| bytes),
        Err(_) => None,
    }
}

#[cfg(unix)]
fn configured_pipe_capacity_from(value: Option<&OsStr>) -> Option<usize> {
    match value {
        None => Some(DEFAULT_PIPE_CAPACITY_BYTES),
        Some(raw) => raw.to_str().and_then(parse_pipe_capacity_bytes),
    }
}

#[cfg(unix)]
pub(super) fn configured_pipe_capacity_bytes() -> Option<usize> {
    let value = std::env::var_os(PIPE_CAPACITY_ENV);
    configured_pipe_capacity_from(value.as_deref())
}

/// Best-effort tuning of a native pipe's kernel buffer capacity on Linux via
/// `F_SETPIPE_SZ`. Returns the applied capacity in bytes on success, or `None`
/// when unsupported (non-Linux) or when the kernel rejects the resize. Never
/// fails a pipeline launch: callers keep the kernel default on `None`.
#[cfg(unix)]
pub(super) fn tune_native_pipe_capacity(
    fd: std::os::fd::RawFd,
    requested_bytes: usize,
) -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let size = libc::c_int::try_from(requested_bytes).ok()?;
        if size <= 0 {
            return None;
        }
        // SAFETY: F_SETPIPE_SZ takes an int and touches no memory; bad fd or size returns -1.
        let applied = unsafe { libc::fcntl(fd, libc::F_SETPIPE_SZ, size) };
        if applied > 0 {
            Some(applied as usize)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, requested_bytes);
        None
    }
}

#[cfg(unix)]
pub(super) fn execute_group_with_sink(
    request: GroupRequest<'_>,
    sink: Option<&mut streaming::LineSink<'_>>,
) -> Result<GroupOutput> {
    let started = Instant::now();
    // The inner call returns only after its children are dropped (killed and
    // reaped), so the elapsed time is spawn to reap (issue #310).
    execute_group_from(request, sink, started)
        .map_err(|error| execution_result::attach_timeout_elapsed(error, started))
}

#[cfg(unix)]
fn execute_group_from(
    request: GroupRequest<'_>,
    mut sink: Option<&mut streaming::LineSink<'_>>,
    started: Instant,
) -> Result<GroupOutput> {
    let GroupRequest {
        registry,
        calls,
        input,
        prepared_first_call,
        bindings,
        cwd,
        options,
        launched,
        signals,
    } = request;
    validate_kill_grace(options.kill_grace)?;
    let timeout_policy = group_timeout_policy(calls, options.command_timeout);
    if let Some(kill_after_ms) = timeout_policy.kill_after_ms {
        validate_kill_grace(std::time::Duration::from_millis(kill_after_ms))?;
    }
    let mut writer = InputWriter::default();
    // Declared before `children` so reverse drop order kills and reaps every
    // child before clearing its durable checkpoint active-process record.
    let mut active_process_guards = Vec::with_capacity(calls.len());
    let mut children = Children(
        Vec::with_capacity(calls.len()),
        signals.job_diagnostic_truncation.clone(),
    );
    let mut observed_stages = vec![None; calls.len()];
    let mut input = Some(input);
    let mut prepared_first_call = prepared_first_call;
    let mut previous = None;
    let mut child_observer = ChildObserver::new();
    let mut observer_ready = false;
    let background_job = signals.job_launch_ack.is_some();
    let mut pending_spawn_events = Vec::new();
    let bounded_signals = Signals {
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
        fs_timeout: signals.fs_timeout,
        observer: signals.observer.clone(),
        kill_grace: options.kill_grace,
        #[cfg(test)]
        job_panic_before_ack: signals.job_panic_before_ack.clone(),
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
                .map(|duration| {
                    started
                        .checked_add(duration)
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
    let signals = &bounded_signals;
    if calls.is_empty() {
        bail!("cannot execute an empty native command group");
    }
    let sensitivities = signals.sensitivity_floor();
    for (_, manifest, _) in calls {
        crate::security::authorize_declared_filesystem_write(registry, manifest, &sensitivities)?;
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
            cwd.path(),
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
    let terminal_io = invocation_io::ResolvedStdio::resolve(
        calls.last().expect("nonempty group").1.stdio(),
        invocation_io::StdioDisposition::Capture,
        if signals.capture_diagnostics {
            invocation_io::StdioDisposition::Capture
        } else {
            invocation_io::StdioDisposition::Inherit
        },
    );
    if sink.is_some() && !terminal_io.captures_terminal_stdout() {
        bail!("streaming requires the final applet's stdout to be captured");
    }
    let (terminal_call, terminal_manifest, terminal_line) = calls.last().expect("nonempty group");
    if !terminal_io.captures_terminal_stdout()
        && (terminal_call.binding.is_some()
            || calls.iter().any(|(call, _, _)| call.cache)
            || (terminal_manifest.output_kind().is_some()
                && terminal_call.result_binding.is_none()))
    {
        bail!(
            "line {terminal_line}: discarded or inherited stdout cannot be bound, cached, or decoded as a typed output"
        );
    }
    // The run's model budget is held for the whole group only when a stage is an
    // `@execute-model` call; each such spawn leases one call from it.
    let model_budget = crate::capabilities::hold_model_budget(
        registry,
        calls
            .iter()
            .any(|(_, manifest, _)| manifest.binary == "@execute-model"),
    );
    let mut model_leases = Vec::new();
    let stage_idempotency_keys = super::resume::next_group_idempotency_keys(calls.len());
    let pipe_capacity_bytes = configured_pipe_capacity_bytes();
    // Assigned for each command before its first use, so it needs no initial value.
    let mut terminal_foreground: Option<TerminalForeground>;
    for (index, (call, manifest, line)) in calls.iter().enumerate() {
        check_native_abort_with_timeout(
            calls,
            &children,
            &observed_stages,
            signals,
            timeout_policy,
        )?;
        let binary;
        let mut command = if let Some(prepared) = &signals.prepared_job_commands {
            let prepared = prepared
                .get(index)
                .with_context(|| format!("line {line}: missing preflighted background command"))?;
            binary = Cow::Borrowed(prepared.0.as_path());
            PreparedLaunch::new(prepared).command(registry, &manifest.name, cwd)?
        } else {
            let (resolved_binary, argv) = match prepared_first_call.take() {
                Some((binary, argv)) => (binary, GroupArguments::Owned(argv)),
                None => {
                    let argv = arguments_for_group_call(call, manifest, bindings)?;
                    let binary =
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
                        })?;
                    (binary, argv)
                }
            };
            binary = Cow::Owned(resolved_binary);
            match &argv {
                GroupArguments::Owned(argv) => crate::capabilities::command_for(
                    &binary,
                    argv.iter().map(|argument| OsStr::new(argument.as_str())),
                    registry,
                    &manifest.name,
                    cwd,
                )?,
                GroupArguments::Borrowed(argv) => crate::capabilities::command_for(
                    &binary,
                    argv.iter().map(|argument| OsStr::new(argument.as_ref())),
                    registry,
                    &manifest.name,
                    cwd,
                )?,
            }
        };
        // A custom model endpoint is authorized like a remote origin before the
        // child spawns. An explicitly listed origin is conveyed to the helper
        // so it can preserve the destination; anything else stays fail-closed
        // in the helper's own guard.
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
        let has_idempotency_key = stage_idempotency_keys
            .as_ref()
            .and_then(|keys| keys.get(index))
            .filter(|key| super::resume::is_valid_idempotency_key(key))
            .map(|key| {
                command.env(super::resume::IDEMPOTENCY_KEY_ENV, key);
            })
            .is_some();
        let resolved_io = resolved_call_stdio(call, manifest, signals);
        let stdout_disposition = resolved_io.stdout_for_stage(index + 1 == calls.len());
        command
            .stdout(invocation_io::process_stdio(stdout_disposition))
            .stderr(invocation_io::process_stdio(resolved_io.stderr));
        if index + 1 == calls.len() {
            let (stdout, stderr) = super::redirect::take_redirected_stdio()?;
            if let Some(stdout) = stdout {
                command.stdout(stdout);
            }
            if let Some(stderr) = stderr {
                command.stderr(stderr);
            }
        }
        terminal_foreground = terminal::requested()
            .then(|| TerminalForeground::begin(&mut command))
            .flatten();
        let process_group_zero = terminal_foreground.is_none();
        if process_group_zero {
            command.process_group(0);
        }
        // Every caller of `execute_group_from` (direct runs, background jobs, and
        // `parallel for each` workers) waits synchronously on this thread until all
        // children in `children` are reaped (or killed and reaped on Drop), so this
        // thread always outlives the spawned stage. That makes `PR_SET_PDEATHSIG(SIGTERM)`
        // safe against thread-exit false kills while ensuring a SIGKILLed or aborted
        // interpreter does not leave stages orphaned (issue #523). Note that `pre_exec`
        // falls back from `posix_spawn` to `fork+exec` on Linux (#573) until a
        // reaper-helper or cgroup backend replaces it.
        #[cfg(unix)]
        super::bind_parent_death_signal_with(&mut command, libc::SIGTERM);
        let launch_backend = super::classify_command_launch(
            &command,
            super::LaunchFlags {
                process_group_zero,
                interactive_tty: terminal_foreground.is_some(),
                fchdir_fallback: super::command_uses_fchdir_fallback(&command),
                pinned_executable: false,
                resource_limits: false,
                parent_death_signal: cfg!(target_os = "linux"),
                fd_actions: true,
            },
        )
        .backend()
        .as_str();
        let mut bytes = None;
        let mut prefilled_input = None;
        let stdin = if index != 0 {
            Stdio::from(previous.take().expect("prior child stdout"))
        } else if terminal::requested() {
            // The command owns the terminal, so its input is the terminal.
            Stdio::inherit()
        } else {
            match input.take().expect("first input") {
                Input::File(file) => Stdio::from(file),
                Input::Stdin => Stdio::inherit(),
                Input::Bytes(data) if !data.is_empty() && data.len() <= libc::PIPE_BUF => {
                    let (reader, mut pipe_writer) =
                        std::io::pipe().context("creating applet stdin pipe")?;
                    pipe_writer
                        .write_all(&data)
                        .context("prefilling applet stdin pipe")?;
                    // Close before spawn so the child observes EOF after the
                    // buffered input without a background writer thread.
                    drop(pipe_writer);
                    Stdio::from(reader)
                }
                Input::Bytes(data)
                    if !data.is_empty() && data.len() <= SMALL_STDIN_PREFILL_LIMIT =>
                {
                    let (reader, remainder) = prefill_stdin_pipe(data)?;
                    prefilled_input = remainder;
                    Stdio::from(reader)
                }
                Input::Bytes(data) if !data.is_empty() => {
                    bytes = Some(data);
                    Stdio::piped()
                }
                _ => Stdio::null(),
            }
        };
        command.stdin(stdin);
        check_native_abort_with_timeout(
            calls,
            &children,
            &observed_stages,
            signals,
            timeout_policy,
        )?;
        let model_lease = crate::capabilities::begin_model_call(
            &model_budget,
            manifest.binary == "@execute-model",
            || command.get_args().map(OsStr::to_os_string).collect(),
        )
        .map_err(|error| {
            model_budget_refusal(error, calls, &children, &observed_stages, signals)
        })?;
        let (spawned, model_lease) = match model_lease {
            Some(lease) => lease.spawn(|| command.spawn()),
            None => (command.spawn(), None),
        };
        if let Some(lease) = model_lease {
            model_leases.push((index, lease));
        }
        let mut child = spawned.map_err(|error| {
            let failure = native_spawn_failure(
                format!("line {line}: spawning {}: {error}", binary.display()),
                index,
                calls,
                &children,
                &mut observed_stages,
                signals,
            );
            attach_launch_io_error(failure, Some(&error))
        })?;
        if let Some(foreground) = terminal_foreground.as_ref() {
            if let Err(error) = foreground.give(child.id()) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("handing the terminal to an interactive command");
            }
        }
        let active_process_guard = match checkpoint::record_active_process(child.id()) {
            Ok(guard) => guard,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error).context("recording checkpoint active process");
            }
        };
        active_process_guards.push(active_process_guard);
        let observer_failed = child_observer
            .as_ref()
            .and_then(|observer| observer.observe(child.id()).err())
            .is_some_and(|error| error.raw_os_error() != Some(libc::ESRCH));
        if observer_failed {
            child_observer = None;
        }
        signals.record_process_launch();
        *launched += 1;
        let child_stdin = bytes
            .as_ref()
            .map(|_| child.stdin.take().expect("piped child stdin"));
        if let (Some(target_bytes), Some(pipe)) = (pipe_capacity_bytes, child_stdin.as_ref()) {
            tune_native_pipe_capacity(pipe.as_raw_fd(), target_bytes);
        }
        previous = child.stdout.take();
        if let (Some(target_bytes), Some(pipe)) = (pipe_capacity_bytes, previous.as_ref()) {
            tune_native_pipe_capacity(pipe.as_raw_fd(), target_bytes);
        }
        let stderr = child.stderr.take();
        children.0.push(ManagedChild {
            child,
            reaped: false,
            stderr,
            diagnostic: Vec::new(),
            diagnostic_truncated: false,
        });
        signals.record_job_stage_launch(jobs::StageLaunch {
            line: *line,
            applet: manifest.name_for(call).to_owned(),
            pid: children.0.last().expect("just pushed child").child.id(),
        });
        if let Some((pipe_writer, data, offset)) = prefilled_input {
            writer.spawn(
                pipe_writer,
                data,
                offset,
                signals.cancelled.clone(),
                signals.deadline,
            );
        } else if let Some(data) = bytes {
            writer.spawn(
                child_stdin.expect("piped child stdin"),
                data,
                0,
                signals.cancelled.clone(),
                signals.deadline,
            );
        }
        if let Some(stderr) = &children.0.last().unwrap().stderr {
            // `stderr` borrows the pipe from `children`, and nothing is removed from `children`
            // before this call, so the descriptor is open.
            crate::platform::unix_ffi::set_nonblocking(stderr.as_raw_fd())
                .context("setting diagnostics nonblocking")?;
        }
        // Parameter values are deliberately omitted from traces (may be secrets).
        let pid = children.0.last().expect("just pushed child").child.id();
        if background_job {
            if options.trace {
                pending_spawn_events.push((
                    line,
                    manifest.name_for(call).to_owned(),
                    binary,
                    pid,
                    has_idempotency_key,
                    launch_backend,
                ));
            }
        } else {
            lazy_event(options.trace, signals, || {
                if has_idempotency_key {
                    serde_json::json!({"event":"spawn", "line":line,"applet":manifest.name_for(call),"binary":binary,"pid":pid,"idempotency_key_present":true,"launch_backend":launch_backend})
                } else {
                    serde_json::json!({"event":"spawn", "line":line,"applet":manifest.name_for(call),"binary":binary,"pid":pid,"launch_backend":launch_backend})
                }
            })?;
        }
    }
    signals.acknowledge_job_launch(calls, &children)?;
    for (line, applet, binary, pid, has_idempotency_key, launch_backend) in pending_spawn_events {
        lazy_event(options.trace, signals, || {
            if has_idempotency_key {
                serde_json::json!({"event":"spawn", "line":line,"applet":applet,"binary":binary,"pid":pid,"idempotency_key_present":true,"launch_backend":launch_backend})
            } else {
                serde_json::json!({"event":"spawn", "line":line,"applet":applet,"binary":binary,"pid":pid,"launch_backend":launch_backend})
            }
        })?;
    }
    let mut stdout = previous;
    // Only a captured terminal pipe is monitored. Intermediate bytes travel
    // directly between child descriptors; the interpreter never copies them.
    let (fd, mut eof) = if let Some(stdout) = stdout.as_ref() {
        let fd = stdout.as_raw_fd();
        // `fd` is the stdout pipe of the previous stage. It is held in `stdout` for the whole
        // loop, so it is open while the flags change.
        crate::platform::unix_ffi::set_nonblocking(fd)
            .context("setting terminal pipe nonblocking")?;
        (fd, false)
    } else {
        (-1, true)
    };
    let capture_diagnostics = children.0.iter().any(|child| child.stderr.is_some());
    let cancellation_fds = signals
        .cancel_wakes
        .iter()
        .map(|wake| wake.raw_fd())
        .collect::<Vec<_>>();
    let poll_descriptor_count = 2
        + cancellation_fds.len()
        + if capture_diagnostics {
            children.0.len()
        } else {
            0
        };
    let mut poll_descriptors = Vec::with_capacity(poll_descriptor_count);
    for _ in 0..poll_descriptor_count {
        poll_descriptors.push(libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        });
    }
    let mut output = Vec::new();
    let mut chunk = [0u8; 32768];
    // A failed command's captured stdout travels with its failure, so a caught
    // failure record shows what it printed, as `keep result` would.
    let attach_stdout = sink.is_none() && terminal_io.captures_terminal_stdout();
    loop {
        check_native_abort_with_timeout(
            calls,
            &children,
            &observed_stages,
            signals,
            timeout_policy,
        )
        .map_err(|error| attach_abort_stdout(error, &output))?;
        check_terminal_stops(calls, &children, &observed_stages, signals)
            .map_err(|error| attach_abort_stdout(error, &output))?;
        scan_child_statuses(
            &mut children,
            StatusScan {
                calls,
                trace: options.trace,
                signals,
                started,
            },
            &mut observed_stages,
            &mut child_observer,
            &mut observer_ready,
        )
        .map_err(|error| {
            attach_failed_stdout(
                error,
                FailedStdout {
                    attach: attach_stdout,
                    pipe: stdout.as_mut().filter(|_| !eof),
                    output: &mut output,
                    limit: options.max_output_bytes,
                    signals,
                },
            )
        })?;
        let mut reached_eof = false;
        if !eof {
            loop {
                let previous_length = output.len();
                let pipe = stdout.as_mut().expect("captured stdout pipe");
                let capture_length = chunk.len().min(
                    options
                        .max_output_bytes
                        .saturating_sub(previous_length)
                        .saturating_add(1),
                );
                // Stage the first/growth chunk rather than allocating speculatively
                // for WouldBlock or EOF. All reads into existing spare capacity go
                // straight to their final location, including the large-copy path.
                let direct_capture = sink.is_none()
                    && output.capacity().saturating_sub(previous_length) >= capture_length;
                let read = if direct_capture {
                    invocation_io::read_into_capture(pipe, &mut output, capture_length)
                } else {
                    pipe.read(&mut chunk)
                };
                match read {
                    Ok(0) => {
                        eof = true;
                        reached_eof = true;
                        if let Some(sink) = sink.as_deref_mut() {
                            sink.finish(signals)?;
                        }
                        break;
                    }
                    Ok(count) => {
                        if let Some(sink) = sink.as_deref_mut() {
                            if sink.push(&chunk[..count], signals)? {
                                // Account for failures that became observable while
                                // reading or emitting the final requested record.
                                scan_child_statuses(
                                    &mut children,
                                    StatusScan {
                                        calls,
                                        trace: options.trace,
                                        signals,
                                        started,
                                    },
                                    &mut observed_stages,
                                    &mut child_observer,
                                    &mut observer_ready,
                                )?;
                                // The script's output limit is deliberate successful
                                // termination. Children owns kill/reap on this return;
                                // killed upstream stages do not become native failures.
                                return Ok(GroupOutput {
                                    bytes: output,
                                    typed_json: None,
                                    status: None,
                                    diagnostic: children
                                        .0
                                        .last()
                                        .map_or_else(Vec::new, |child| child.diagnostic.clone()),
                                    stdout_captured: false,
                                    stages: collect_native_stages(
                                        calls,
                                        &observed_stages,
                                        &children,
                                        signals,
                                    ),
                                });
                            }
                        } else {
                            let remaining =
                                options.max_output_bytes.saturating_sub(previous_length);
                            let job_exceeded = count > remaining;
                            let requested = count.min(remaining);
                            let retained = signals.reserve_job_output(requested);
                            if direct_capture {
                                output.truncate(previous_length + retained);
                            } else {
                                output.extend_from_slice(&chunk[..retained]);
                            }
                            if retained < count {
                                let (message, scope) = if job_exceeded {
                                    (
                                        output_limit_message(false, options.max_output_bytes),
                                        execution_result::OutputLimitScope::Element,
                                    )
                                } else {
                                    (
                                        output_limit_message(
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
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error).context("reading terminal pipe"),
                }
                check_native_abort_with_timeout(
                    calls,
                    &children,
                    &observed_stages,
                    signals,
                    timeout_policy,
                )
                .map_err(|error| attach_abort_stdout(error, &output))?;
            }
        }
        if reached_eof && children.0.iter().any(|child| !child.reaped) {
            // stdout EOF can precede child exit. Recheck once before falling
            // back to the short no-descriptor poll for cancellation/deadline.
            check_native_abort_with_timeout(
                calls,
                &children,
                &observed_stages,
                signals,
                timeout_policy,
            )
            .map_err(|error| attach_abort_stdout(error, &output))?;
            scan_child_statuses(
                &mut children,
                StatusScan {
                    calls,
                    trace: options.trace,
                    signals,
                    started,
                },
                &mut observed_stages,
                &mut child_observer,
                &mut observer_ready,
            )
            .map_err(|error| {
                attach_failed_stdout(
                    error,
                    FailedStdout {
                        attach: attach_stdout,
                        pipe: None::<&mut std::process::ChildStdout>,
                        output: &mut output,
                        limit: options.max_output_bytes,
                        signals,
                    },
                )
            })?;
        }
        if eof && children.0.iter().all(|child| child.reaped) {
            break;
        }
        // Output, child-exit and cancellation descriptors wake this poll.
        // Use a timeout when no child-exit observer is available after stdout
        // EOF, and — Darwin only — while unreaped children remain behind a
        // live observer after stdout EOF. The observer is only a wakeup
        // optimization: every loop iteration still probes each child with
        // waitid, so bounding a missed NOTE_EXIT wake to 100 ms only shortens
        // the stall. No cause for a missed wake is established; this bounds
        // the symptom. The extra arm is Darwin-only (kqueue path, where the
        // stall was observed) and post-EOF only (before EOF the stdout pipe
        // itself still wakes the loop): Linux keeps sleeping in the kernel on
        // its epoll/pidfd wake, which has no reported lost-wake, and slow
        // native children everywhere else keep sleeping in the kernel too.
        // Near a command deadline `deadline_poll_timeout` takes the smaller
        // remaining time, so the rate can briefly exceed 10/s; each
        // concurrent group also runs its own loop, and the Windows wait path
        // has no such bound (Unix-only).
        let maximum_wait_ms = poll_maximum_wait_ms(
            signals.unnotified_cancellation,
            signals.cancel_wakes.is_empty(),
            eof,
            child_observer.is_some(),
            children.0.iter().any(|child| !child.reaped),
        );
        let timeout_ms = deadline_poll_timeout(signals.deadline, maximum_wait_ms);
        // A child stopped for the terminal wakes nothing, so bound the wait while one is unreaped.
        let timeout_ms = if children.0.iter().any(|child| !child.reaped)
            && !(0..=TERMINAL_STOP_POLL_MS).contains(&timeout_ms)
        {
            TERMINAL_STOP_POLL_MS
        } else {
            timeout_ms
        };
        let descriptors = &mut poll_descriptors;
        descriptors[0].fd = if eof { -1 } else { fd };
        descriptors[0].events = libc::POLLIN;
        descriptors[0].revents = 0;
        descriptors[1].fd = child_observer.as_ref().map_or(-1, ChildObserver::raw_fd);
        descriptors[1].events = libc::POLLIN;
        descriptors[1].revents = 0;
        for (descriptor, cancellation_fd) in descriptors[2..2 + cancellation_fds.len()]
            .iter_mut()
            .zip(&cancellation_fds)
        {
            descriptor.fd = *cancellation_fd;
            descriptor.events = libc::POLLIN;
            descriptor.revents = 0;
        }
        if capture_diagnostics {
            for (descriptor, child) in descriptors[2 + cancellation_fds.len()..]
                .iter_mut()
                .zip(&children.0)
            {
                descriptor.fd = child
                    .stderr
                    .as_ref()
                    .map_or(-1, |stderr| stderr.as_raw_fd());
                descriptor.events = libc::POLLIN;
                descriptor.revents = 0;
            }
        }
        let ready =
            // SAFETY: `descriptors` is a Vec of pollfd sized once before the loop to
            // 2 + cancellation descriptors (+ children when capturing stderr), and poll writes
            // only revents within it. Each fd is -1, which poll ignores, or a pipe/event held
            // open by `stdout`, `children`, `child_observer`, or `signals` for this iteration.
            unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout_ms) };
        let observer_notified = ready > 0 && descriptors[1].revents != 0;
        observer_ready |= observer_notified;
        if ready == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error).context("polling terminal pipe");
            }
        }
    }

    writer
        .join()
        .with_context(|| format!("line {}: feeding applet stdin", calls[0].2))?;
    let status = observed_stages
        .last()
        .and_then(Option::as_ref)
        .and_then(|stage| {
            stage.status.or_else(|| {
                (stage.signal == Some(libc::SIGPIPE)
                    && INHERIT_TERMINAL_STDOUT.with(|flag| flag.get()))
                .then_some(128 + libc::SIGPIPE)
            })
        });
    // Only a successful final stage's captured stdout can settle its model call.
    let model_stdout = (status == Some(0)).then_some(output.as_slice());
    crate::capabilities::settle_model_leases(model_leases, calls.len() - 1, model_stdout);
    Ok(GroupOutput {
        bytes: output,
        typed_json: None,
        status,
        diagnostic: children
            .0
            .last()
            .map_or_else(Vec::new, |child| child.diagnostic.clone()),
        stdout_captured: terminal_io.captures_terminal_stdout() && sink.is_none(),
        stages: collect_native_stages(calls, &observed_stages, &children, signals),
    })
}
