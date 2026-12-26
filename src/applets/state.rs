//! The `state.*` applets: flags, toggles, small values and debounce, over the
//! named-state library in `crate::named_state`.
//!
//! Each operation accepts optional `namespace` (default `"execute"`) and
//! `scope` (`"user"` default | `"system"`). On Unix, `"user"` resolves to
//! `$XDG_STATE_HOME/<namespace>` (or `$HOME/.local/state/<namespace>` when
//! `XDG_STATE_HOME` is unset or relative) and `"system"` resolves to
//! `/var/lib/<namespace>`. On Windows, `"user"` resolves to
//! `%LOCALAPPDATA%\<namespace>` and `"system"` resolves to
//! `%ProgramData%\<namespace>`. Callers running isolated tests may pass an
//! absolute `dir` override with `"user"` scope (combining `dir` with
//! `scope: "system"` is rejected).

use super::{
    failed, invalid, io_error, optional_bool, required_string, AppletError, ExecutionContext,
};
use crate::named_state::{self, StateError, StateScope};
use serde_json::{json, Map, Value};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) fn run(
    operation: &str,
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let scope = parse_scope(args, operation)?;
    let namespace = optional_str(args, "namespace")?;
    if let Some(ns) = namespace {
        named_state::validate_namespace(ns).map_err(|error| state_err(error, operation))?;
    }
    let dir_override = optional_str(args, "dir")?;
    let state_dir = if let Some(dir) = dir_override {
        if scope == StateScope::System {
            return Err(invalid("args.dir cannot be combined with scope \"system\""));
        }
        let path = Path::new(dir);
        if dir.is_empty() || !path.is_absolute() {
            return Err(invalid("args.dir must be a non-empty absolute path"));
        }
        match namespace {
            Some(ns) => path.join(ns),
            None => path.to_path_buf(),
        }
    } else {
        named_state::resolve_state_dir(None, scope, namespace)
            .map_err(|error| state_err(error, operation))?
    };
    context.checkpoint()?;
    dispatch(operation, args, &state_dir)
}

/// Runs one state operation against an explicit state directory. The dispatch
/// resolves that directory; tests pass a temporary one.
#[cfg(test)]
pub(super) fn apply(
    operation: &str,
    args: &Map<String, Value>,
    state_dir: &Path,
) -> Result<Value, AppletError> {
    let _scope = parse_scope(args, operation)?;
    let target: std::path::PathBuf = match optional_str(args, "namespace")? {
        Some(ns) => {
            named_state::validate_namespace(ns).map_err(|error| state_err(error, operation))?;
            state_dir.join(ns)
        }
        None => state_dir.to_path_buf(),
    };
    dispatch(operation, args, &target)
}

fn dispatch(
    operation: &str,
    args: &Map<String, Value>,
    state_dir: &Path,
) -> Result<Value, AppletError> {
    let io = |result: io::Result<Value>| result.map_err(|error| state_io_error(error, operation));
    let se =
        |result: Result<Value, StateError>| result.map_err(|error| state_err(error, operation));
    match operation {
        "state.flag_set" => {
            let name = required_string(args, "name")?;
            io(named_state::flag_set(state_dir, name).map(|()| json!({"set": true})))
        }
        "state.flag_clear" => {
            let name = required_string(args, "name")?;
            io(named_state::flag_clear(state_dir, name).map(|()| json!({"set": false})))
        }
        "state.flag_is_set" => {
            let name = required_string(args, "name")?;
            io(named_state::flag_is_set(state_dir, name).map(Value::Bool))
        }
        "state.flag_list" => {
            let pattern = optional_str(args, "pattern")?;
            let clear = optional_bool(args, "clear", false)?;
            if clear {
                let removed = named_state::clear_flags_matching(state_dir, pattern.unwrap_or("*"));
                se(removed.map(|flags| json!({"flags": flags, "cleared": true})))
            } else {
                let listed = named_state::list_flags(state_dir, pattern);
                se(listed.map(|flags| json!({"flags": flags, "cleared": false})))
            }
        }
        "state.toggle" => {
            let name = required_string(args, "name")?;
            io(named_state::flag_toggle(state_dir, name).map(Value::Bool))
        }
        "state.value_load" => {
            let name = required_string(args, "name")?;
            io(
                named_state::value_read(state_dir, name).map(|value| match value {
                    Some(text) => json!({"found": true, "value": text}),
                    None => json!({"found": false, "value": null}),
                }),
            )
        }
        "state.value_store" => {
            let name = required_string(args, "name")?;
            let text = required_string(args, "value")?;
            io(named_state::value_write(state_dir, name, text).map(|()| json!({"written": true})))
        }
        "state.delete" => {
            let name = required_string(args, "name")?;
            se(named_state::delete_value(state_dir, name)
                .map(|deleted| json!({"deleted": deleted})))
        }
        "state.debounce" => {
            let name = required_string(args, "name")?;
            let window_ms = args
                .get("window_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| invalid("args.window_ms must be a nonnegative integer"))?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| failed("io_error", "the system clock is before the Unix epoch"))?;
            io(
                named_state::debounce(state_dir, name, Duration::from_millis(window_ms), now)
                    .map(Value::Bool),
            )
        }
        other => Err(invalid(format!("unknown state operation {other}"))),
    }
}

fn optional_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{key} must be a string"))),
    }
}

fn parse_scope(args: &Map<String, Value>, operation: &str) -> Result<StateScope, AppletError> {
    match optional_str(args, "scope")? {
        None => Ok(StateScope::User),
        Some(raw) => StateScope::parse(raw).map_err(|error| state_err(error, operation)),
    }
}

fn state_io_error(error: io::Error, operation: &str) -> AppletError {
    if error.kind() == io::ErrorKind::InvalidInput {
        invalid(format!("{operation}: {error}"))
    } else {
        io_error(error, operation)
    }
}

fn state_err(error: StateError, operation: &str) -> AppletError {
    match error {
        StateError::InvalidInput(message) => invalid(format!("{operation}: {message}")),
        StateError::Unavailable(message) => failed("state_unavailable", message),
        StateError::PermissionDenied(message) => io_error(
            io::Error::new(io::ErrorKind::PermissionDenied, message),
            operation,
        ),
        StateError::Io(error) => state_io_error(error, operation),
    }
}
