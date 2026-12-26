//! Process inspection, signalling, and exit-wait applets (#346).
//!
//! Wraps `crate::process_table` so `.program` workflows can find processes by
//! exact name, uid, and literal cmdline substring, pin a process identity
//! (`pid` + `start_time`), send signals safely, and wait for exit via `pidfd`.

use super::{
    checkpoint_work, failed, invalid, optional_bool, optional_u64, AppletError, AppletErrorKind,
    ExecutionContext,
};
use crate::process_table::{
    self, ProcessError, SignalKind, SignalOutcome, SignalPinStatus, WaitExitOutcome,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_PROC_ROOT: &str = "/proc";
const MAX_WAIT_TIMEOUT_MS: u64 = 86_400_000;

fn proc_root_argument(args: &Map<String, Value>) -> Result<PathBuf, AppletError> {
    match args.get("root") {
        None | Some(Value::Null) => Ok(PathBuf::from(DEFAULT_PROC_ROOT)),
        Some(Value::String(root)) if Path::new(root).is_absolute() => Ok(PathBuf::from(root)),
        Some(_) => Err(invalid("args.root must be an absolute path")),
    }
}

fn optional_string<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{key} must be a string"))),
    }
}

fn optional_u32(args: &Map<String, Value>, key: &str) -> Result<Option<u32>, AppletError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let raw = value
                .as_u64()
                .ok_or_else(|| invalid(format!("args.{key} must be a nonnegative integer")))?;
            u32::try_from(raw)
                .map(Some)
                .map_err(|_| invalid(format!("args.{key} must fit in a 32-bit unsigned integer")))
        }
    }
}

fn required_u32(args: &Map<String, Value>, key: &str) -> Result<u32, AppletError> {
    optional_u32(args, key)?.ok_or_else(|| invalid(format!("args.{key} is required")))
}

fn optional_start_time(args: &Map<String, Value>) -> Result<Option<u64>, AppletError> {
    match args.get("start_time") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid("args.start_time must be a nonnegative integer")),
    }
}

#[cfg(unix)]
fn default_uid_for_root(root: &Path) -> Option<u32> {
    if root == Path::new(DEFAULT_PROC_ROOT) {
        // SAFETY: getuid always succeeds and has no preconditions.
        Some(unsafe { libc::getuid() })
    } else {
        None
    }
}

#[cfg(not(unix))]
fn default_uid_for_root(_root: &Path) -> Option<u32> {
    None
}

fn map_process_error(err: ProcessError) -> AppletError {
    match err {
        ProcessError::ProtectedPid { .. } => failed("protected_pid", err.to_string()),
        ProcessError::IdentityMismatch { .. } => failed("identity_mismatch", err.to_string()),
        ProcessError::InvalidSignal { .. } | ProcessError::InvalidInput { .. } => {
            invalid(err.to_string())
        }
        ProcessError::Unsupported { message } => failed("unsupported", message),
        ProcessError::Timeout { message } => AppletError::timeout(message),
        ProcessError::Cancelled { message } => AppletError {
            code: "cancelled",
            kind: AppletErrorKind::Cancelled,
            message,
        },
        ProcessError::Io { message } => failed("io_error", message),
    }
}

fn entry_to_json(entry: &process_table::ProcessEntry, cmdline: Vec<String>) -> Value {
    json!({
        "pid": entry.pid,
        "ppid": entry.ppid,
        "uid": entry.uid,
        "comm": entry.comm,
        "start_time": entry.start_time,
        "exe": entry.exe.as_deref().map(|p| p.to_string_lossy().into_owned()),
        "cmdline": cmdline,
    })
}

/// `proc.find`: find processes by exact name/comm, optional uid, and optional
/// literal cmdline substring under `root` (defaults to `/proc`).
pub(super) fn proc_find(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = proc_root_argument(args)?;
    let name = optional_string(args, "name")?;
    let cmdline_contains = optional_string(args, "cmdline_contains")?;
    let uid_filter = match optional_u32(args, "uid")? {
        Some(uid) => Some(uid),
        None => default_uid_for_root(&root),
    };

    if matches!(name, Some("")) {
        return Ok(Value::Array(Vec::new()));
    }

    let mut entries = match (name, uid_filter) {
        (Some(exact_name), Some(uid)) => process_table::find(&root, exact_name, uid),
        (Some(exact_name), None) => {
            let long_name = exact_name.len() > process_table::COMM_MAX_BYTES;
            process_table::list(&root)
                .into_iter()
                .filter(|entry| {
                    if long_name {
                        let cmdline = process_table::read_cmdline(&root, entry.pid);
                        cmdline
                            .first()
                            .and_then(|argv0| argv0.rsplit('/').next())
                            .is_some_and(|base| base == exact_name)
                    } else {
                        entry.comm == exact_name
                    }
                })
                .collect()
        }
        (None, Some(uid)) => process_table::list(&root)
            .into_iter()
            .filter(|entry| entry.uid == uid)
            .collect(),
        (None, None) => process_table::list(&root),
    };

    entries.sort_unstable_by_key(|entry| entry.pid);

    let mut out = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        checkpoint_work(context, idx)?;
        let cmdline = process_table::read_cmdline(&root, entry.pid);
        if let Some(needle) = cmdline_contains {
            if !needle.is_empty() && !cmdline.iter().any(|arg| arg.contains(needle)) {
                continue;
            }
        }
        out.push(entry_to_json(entry, cmdline));
    }

    context.checkpoint()?;
    Ok(Value::Array(out))
}

/// `proc.identity`: read `/proc/<pid>` snapshot (`pid`, `ppid`, `start_time`,
/// `uid`, `comm`, `exe`, `cmdline`) under `root` (defaults to `/proc`).
pub(super) fn proc_identity(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = proc_root_argument(args)?;
    let pid = required_u32(args, "pid")?;
    if pid == 0 {
        return Err(invalid("args.pid must be a positive integer"));
    }
    let snapshot = process_table::identity(&root, pid).map_err(map_process_error)?;
    context.checkpoint()?;
    match snapshot {
        Some(info) => Ok(json!({
            "found": true,
            "pid": info.pid,
            "ppid": info.ppid,
            "start_time": info.start_time,
            "uid": info.uid,
            "comm": info.comm,
            "exe": info.exe.as_deref().map(|p| p.to_string_lossy().into_owned()),
            "cmdline": info.cmdline,
        })),
        None => Ok(json!({
            "found": false,
            "pid": pid,
            "ppid": null,
            "start_time": null,
            "uid": null,
            "comm": null,
            "exe": null,
            "cmdline": [],
        })),
    }
}

/// `proc.signal`: send a signal to `pid`, optionally pinned by `start_time`.
/// Refuses PID 0 and PID 1. Supports `dry_run: true` for safe deterministic checks.
pub(super) fn proc_signal(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let pid = required_u32(args, "pid")?;
    let signal_name = super::required_string(args, "signal")?;
    let signal = SignalKind::from_name(signal_name).map_err(map_process_error)?;
    let start_time = optional_start_time(args)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let root = proc_root_argument(args)?;

    if pid == 0 || pid == 1 {
        return Err(map_process_error(ProcessError::ProtectedPid { pid }));
    }
    if i32::try_from(pid).is_err() {
        return Err(invalid(format!("pid {pid} exceeds platform maximum")));
    }

    if dry_run {
        match process_table::verify_signal_pin(&root, pid, start_time).map_err(map_process_error)? {
            SignalPinStatus::Missing => {
                return Ok(json!({
                    "status": "already_exited",
                    "pid": pid,
                    "signal": signal.as_name(),
                    "dry_run": true,
                    "would_signal": false,
                }));
            }
            SignalPinStatus::Verified => {
                return Ok(json!({
                    "status": "dry_run",
                    "pid": pid,
                    "signal": signal.as_name(),
                    "dry_run": true,
                    "would_signal": true,
                }));
            }
        }
    }

    if root != Path::new(DEFAULT_PROC_ROOT) {
        return Err(invalid(
            "args.root may only override /proc when dry_run is true",
        ));
    }

    let outcome = process_table::send_signal_with_root(&root, pid, start_time, signal)
        .map_err(map_process_error)?;
    let status = match outcome {
        SignalOutcome::Signalled => "signalled",
        SignalOutcome::AlreadyExited => "already_exited",
        SignalOutcome::PermissionDenied => "permission_denied",
    };

    context.checkpoint()?;
    Ok(json!({
        "status": status,
        "pid": pid,
        "signal": signal.as_name(),
        "dry_run": false,
        "would_signal": false,
    }))
}

/// `proc.wait_exit`: wait for `pid` to exit (optionally pinned by `start_time`)
/// using `pidfd_open` + `poll` on Linux or bounded `/proc` + `kill(pid, 0)` fallback.
pub(super) fn proc_wait_exit(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let pid = required_u32(args, "pid")?;
    if pid == 0 {
        return Err(invalid("args.pid must be a positive integer"));
    }
    if i32::try_from(pid).is_err() {
        return Err(invalid(format!("pid {pid} exceeds platform maximum")));
    }
    let timeout_ms = match args.get("timeout_ms") {
        Some(_) => optional_u64(args, "timeout_ms", 0)?,
        None => return Err(invalid("args.timeout_ms is required")),
    };
    if timeout_ms > MAX_WAIT_TIMEOUT_MS {
        return Err(invalid("args.timeout_ms must be at most 86400000"));
    }
    let start_time = optional_start_time(args)?;
    let root = proc_root_argument(args)?;

    let outcome = process_table::wait_exit_with_root(
        &root,
        pid,
        start_time,
        Duration::from_millis(timeout_ms),
        || {
            context.checkpoint().map_err(|err| match err.kind {
                AppletErrorKind::Timeout => ProcessError::Timeout {
                    message: err.message,
                },
                _ => ProcessError::Cancelled {
                    message: err.message,
                },
            })
        },
    )
    .map_err(map_process_error)?;

    match outcome {
        WaitExitOutcome::Exited { elapsed_ms } => Ok(json!({
            "status": "exited",
            "exited": true,
            "pid": pid,
            "elapsed_ms": elapsed_ms,
            "expected_start_time": null,
            "actual_start_time": null,
        })),
        WaitExitOutcome::TimedOut { elapsed_ms } => Ok(json!({
            "status": "timed_out",
            "exited": false,
            "pid": pid,
            "elapsed_ms": elapsed_ms,
            "expected_start_time": null,
            "actual_start_time": null,
        })),
        WaitExitOutcome::IdentityMismatch {
            expected_start_time,
            actual_start_time,
        } => Ok(json!({
            "status": "identity_mismatch",
            "exited": false,
            "pid": pid,
            "elapsed_ms": 0,
            "expected_start_time": expected_start_time,
            "actual_start_time": actual_start_time,
        })),
    }
}
