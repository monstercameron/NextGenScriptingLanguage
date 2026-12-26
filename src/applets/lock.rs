//! The `lock.*` applets: non-blocking try, bounded waiting acquire, probe, and
//! explicit release over the process-local `NamedLockRegistry` in
//! `crate::agent::instance`.
//!
//! Locks live as `<name>.lock` under `named_lock_directory()` by default (or an
//! explicit absolute `dir` for tests). Held locks are released by
//! `lock.release` or automatically when the process exits.

use super::{
    failed, invalid, optional_string, optional_u64, required_string, AppletError, ExecutionContext,
};
use crate::agent::instance::{self, LockMode, NamedLockAcquireError};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum wait accepted by `lock.acquire` (24 hours, matching `wait.until`).
const MAX_WAIT_MS: u64 = 86_400_000;

fn dir_argument(args: &Map<String, Value>) -> Result<PathBuf, AppletError> {
    match args.get("dir") {
        None => Ok(instance::named_lock_directory()),
        Some(Value::String(dir)) if Path::new(dir).is_absolute() => Ok(PathBuf::from(dir)),
        Some(_) => Err(invalid("args.dir must be an absolute path")),
    }
}

fn mode_argument(args: &Map<String, Value>) -> Result<LockMode, AppletError> {
    match optional_string(args, "mode", "exclusive")? {
        "exclusive" => Ok(LockMode::Exclusive),
        "shared" => Ok(LockMode::Shared),
        _ => Err(invalid("args.mode must be \"exclusive\" or \"shared\"")),
    }
}

fn validated_name<'a>(
    args: &'a Map<String, Value>,
    operation: &str,
) -> Result<&'a str, AppletError> {
    let name = required_string(args, "name")?;
    instance::validate_lock_name(name).map_err(|error| invalid(format!("{operation}: {error}")))?;
    Ok(name)
}

fn lock_error(operation: &str, error: anyhow::Error) -> AppletError {
    failed("lock_error", format!("{operation}: {error:#}"))
}

pub(super) fn try_lock(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let name = validated_name(args, "lock.try")?;
    let mode = mode_argument(args)?;
    let dir = dir_argument(args)?;
    context.checkpoint()?;
    let attempt = instance::global_named_locks()
        .hold_try(&dir, name, mode)
        .map_err(|error| lock_error("lock.try", error))?;
    context.checkpoint()?;
    Ok(attempt.to_json())
}

pub(super) fn acquire(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let name = validated_name(args, "lock.acquire")?;
    let mode = mode_argument(args)?;
    let dir = dir_argument(args)?;
    let timeout_ms = optional_u64(args, "timeout_ms", 0)?;
    if timeout_ms > MAX_WAIT_MS {
        return Err(invalid("args.timeout_ms must be at most 86400000"));
    }
    let attempt = instance::global_named_locks()
        .hold_acquire_with_checkpoint(&dir, name, mode, Duration::from_millis(timeout_ms), || {
            context.checkpoint()
        })
        .map_err(|error| match error {
            NamedLockAcquireError::Checkpoint(applet_error) => applet_error,
            NamedLockAcquireError::Lock(error) => lock_error("lock.acquire", error),
        })?;
    context.checkpoint()?;
    Ok(attempt.to_json())
}

pub(super) fn held(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let name = validated_name(args, "lock.held")?;
    let dir = dir_argument(args)?;
    context.checkpoint()?;
    let is_held = instance::global_named_locks()
        .is_held(&dir, name)
        .map_err(|error| lock_error("lock.held", error))?;
    Ok(Value::Bool(is_held))
}

pub(super) fn release(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let name = validated_name(args, "lock.release")?;
    let dir = dir_argument(args)?;
    context.checkpoint()?;
    let released = instance::global_named_locks()
        .release_held(&dir, name)
        .map_err(|error| lock_error("lock.release", error))?;
    Ok(released.to_json())
}
