//! `system.restart_required`: the applet wrapper over `crate::restart_required::assess_with_options`.
//!
//! Reads marker files, kernel module trees, package-manager kernel databases, and `/proc` links
//! below `root`, plus named-state `flags/restart-<service>-required` entries under `state_dir`.
//! Supplied `needrestart_output` is parsed without spawning anything; `needrestart -b` is spawned
//! only when `check_needrestart` is explicitly `true` and `root` is `/`.

use super::sys_facts::root_argument;
use super::{failed, invalid, AppletError, ExecutionContext};
use crate::restart_required::{assess_with_options, AssessOptions};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

fn optional_absolute_path(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<PathBuf>, AppletError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if Path::new(value).is_absolute() => {
            Ok(Some(PathBuf::from(value)))
        }
        Some(_) => Err(invalid(format!("args.{key} must be an absolute path"))),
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

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, AppletError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid(format!("args.{key} must be a boolean"))),
    }
}

/// Mirrors `state::state_dir()` so default service flags match `state.flag_set`.
#[cfg(windows)]
fn default_state_dir() -> Result<PathBuf, AppletError> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            failed(
                "state_unavailable",
                "LOCALAPPDATA is not set, so the state directory has no location",
            )
        })?;
    Ok(PathBuf::from(base).join("execute"))
}

#[cfg(not(windows))]
fn default_state_dir() -> Result<PathBuf, AppletError> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(path) if Path::new(&path).is_absolute() => PathBuf::from(path),
        _ => {
            let home = std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    failed(
                        "state_unavailable",
                        "HOME is not set, so the state directory has no location",
                    )
                })?;
            PathBuf::from(home).join(".local").join("state")
        }
    };
    Ok(base.join("execute"))
}

pub(super) fn assess(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let root = root_argument(args)?;
    let explicit_state_dir = optional_absolute_path(args, "state_dir")?;
    let include_state_flags = optional_bool(args, "include_state_flags")?;
    let state_dir = if let Some(dir) = explicit_state_dir {
        Some(dir)
    } else {
        match include_state_flags {
            Some(true) => Some(default_state_dir()?),
            Some(false) => None,
            // Default to the live named-state directory only when assessing the live root `/`,
            // so custom fixture roots stay isolated from host flags.
            None if root == Path::new("/") => default_state_dir().ok(),
            None => None,
        }
    };
    let running_kernel = optional_string(args, "running_kernel")?;
    let needrestart_output = optional_string(args, "needrestart_output")?;
    let check_needrestart = optional_bool(args, "check_needrestart")?.unwrap_or(false);

    let options = AssessOptions {
        state_dir: state_dir.as_deref(),
        running_kernel,
        needrestart_output,
        check_needrestart,
    };
    let assessment = assess_with_options(&root, &options);
    context.checkpoint()?;
    serde_json::to_value(assessment).map_err(|error| {
        failed(
            "io_error",
            format!("encoding system.restart_required: {error}"),
        )
    })
}
