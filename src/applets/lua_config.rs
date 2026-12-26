//! `lua.encode`, `lua.decode`, `lua.literal`, `lua.call_file`, and `lua.read_simple`:
//! applet wrappers over the pure Lua literal engine in `crate::lua_config`.
//!
//! `lua.encode`, `lua.decode`, and `lua.literal` are pure text transforms.
//! `lua.call_file` renders one validated call and writes it atomically under a
//! sibling advisory lock (refusing symlinks and skipping identical writes).
//! `lua.read_simple` reads a restricted Lua config file (or inline `text`) without
//! evaluating Lua.

use super::filesystem::{
    atomic_replace_locked, default_lock_path, hash, resolve_path, with_path_lock,
};
use super::{invalid, io_error, required_string, AppletError, ExecutionContext};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::time::Duration;

const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Writes `value` as one Lua literal in the strict subset (double-quoted strings).
pub(super) fn encode(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let value = args
        .get("value")
        .ok_or_else(|| invalid("args.value is required"))?;
    let text = crate::lua_config::encode(value)
        .map_err(|error| invalid(format!("lua.encode: {error}")))?;
    context.checkpoint()?;
    Ok(Value::String(text))
}

/// Reads one Lua literal in the strict subset back into a JSON value. Anything outside
/// the subset is refused with its line and column.
pub(super) fn decode(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let text = required_string(args, "text")?;
    let value =
        crate::lua_config::decode(text).map_err(|error| invalid(format!("lua.decode: {error}")))?;
    context.checkpoint()?;
    Ok(value)
}

/// Writes `value` as one Lua literal, using Lua long-bracket strings when needed for
/// quotes, backslashes, or newlines.
pub(super) fn literal(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let value = args
        .get("value")
        .ok_or_else(|| invalid("args.value is required"))?;
    let text = crate::lua_config::encode_literal(value)
        .map_err(|error| invalid(format!("lua.literal: {error}")))?;
    context.checkpoint()?;
    Ok(Value::String(text))
}

/// Renders a single validated call `function({ ... })` and writes it atomically to
/// `path`, reusing `fs.write_atomic` locking and compare-and-swap semantics. Symlinks
/// are rejected, and an unchanged file is left untouched (`changed: false`).
pub(super) fn call_file(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let raw_path = required_string(args, "path")?;
    if raw_path.is_empty() {
        return Err(invalid("args.path must not be empty"));
    }
    let function = required_string(args, "function")?;
    let call_args = args
        .get("args")
        .ok_or_else(|| invalid("args.args is required"))?;
    if !call_args.is_object() {
        return Err(invalid("args.args must be a record (object)"));
    }
    let content = crate::lua_config::render_call_file(function, call_args)
        .map_err(|error| invalid(format!("lua.call_file: {error}")))?;
    if content.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "lua.call_file: rendered content exceeds the {MAX_FILE_BYTES}-byte limit"
        )));
    }
    let path = resolve_path(raw_path, cwd);
    let lock = default_lock_path(&path)?;
    let changed = with_path_lock(&lock, LOCK_TIMEOUT, context, || {
        let existing = read_regular_bytes(&path, true, context)?;
        if existing.as_deref() == Some(content.as_bytes()) {
            return Ok(false);
        }
        let expected_hash = existing
            .as_deref()
            .map_or_else(|| "missing".to_owned(), hash);
        atomic_replace_locked(
            &path,
            content.as_bytes(),
            &expected_hash,
            "reject",
            "preserve",
            None,
            context,
        )?;
        Ok(true)
    })?;
    context.checkpoint()?;
    Ok(json!({
        "changed": changed,
        "path": raw_path,
    }))
}

/// Reads a restricted Lua config file (via `path`) or inline `text` without executing
/// Lua. Accepts either top-level `local k = literal` / `k = literal` assignments or a
/// single `function.path({ ... })` table call (returning `{"function": ..., "args": ...}`).
pub(super) fn read_simple(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let explicit_path = optional_nullable_string(args, "path")?;
    let explicit_text = optional_nullable_string(args, "text")?;
    let source = match (explicit_path, explicit_text) {
        (Some(_), Some(_)) => {
            return Err(invalid("pass only one of args.path or args.text"));
        }
        (None, None) => {
            return Err(invalid("args.path or args.text is required"));
        }
        (Some(raw_path), None) => {
            if raw_path.is_empty() {
                return Err(invalid("args.path must not be empty"));
            }
            let path = resolve_path(raw_path, cwd);
            let bytes = read_regular_bytes(&path, false, context)?.ok_or_else(|| {
                super::absence(
                    "not_found",
                    format!("file does not exist: {}", path.display()),
                )
            })?;
            String::from_utf8(bytes)
                .map_err(|error| invalid(format!("lua.read_simple: file is not UTF-8: {error}")))?
        }
        (None, Some(text)) => text.to_owned(),
    };
    let value = match crate::lua_config::read_simple_assignments(&source) {
        Ok(bindings) => bindings,
        Err(assign_err) => match crate::lua_config::decode_call(&source) {
            Ok(call) => json!({
                "function": call.function,
                "args": call.args,
            }),
            Err(call_err) => {
                return Err(invalid(format!(
                    "lua.read_simple: expected simple assignments ({assign_err}) or one table call ({call_err})"
                )));
            }
        },
    };
    context.checkpoint()?;
    Ok(value)
}

fn optional_nullable_string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn read_regular_bytes(
    path: &Path,
    no_follow_final: bool,
    context: &ExecutionContext<'_>,
) -> Result<Option<Vec<u8>>, AppletError> {
    context.checkpoint()?;
    let meta_res = if no_follow_final {
        fs::symlink_metadata(path)
    } else {
        fs::metadata(path)
    };
    match meta_res {
        Ok(metadata) if no_follow_final && metadata.file_type().is_symlink() => {
            return Err(invalid(format!(
                "refusing to write through symlink {}",
                path.display()
            )));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(invalid(format!(
                "path is not a regular file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error, format!("checking {}", path.display()))),
    }
    let mut file = super::open_regular_input(path, path, no_follow_final, context)?;
    let mut bytes = Vec::new();
    let limit = (MAX_FILE_BYTES + 1) as u64;
    file.by_ref()
        .take(limit)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(error, format!("reading {}", path.display())))?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(invalid(format!(
            "file exceeds the {MAX_FILE_BYTES}-byte limit: {}",
            path.display()
        )));
    }
    Ok(Some(bytes))
}
