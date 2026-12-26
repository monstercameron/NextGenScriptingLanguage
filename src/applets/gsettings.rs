//! GNOME desktop integration applets (issue #413):
//! `gsettings.get`, `gsettings.set`, `gsettings.reset`, `gsettings.list`,
//! `dconf.dump`, `dconf.load`, and `gnome.extensions`.
//!
//! All seven applets strictly validate schema IDs, key names, dconf paths,
//! GVariant values, and GNOME Shell extension UUIDs before touching any
//! subprocess. Every operation supports `dry_run: true`, and read operations
//! support `raw` fixture input so workflows and tests never mutate a host desktop.

use super::shared::check_bytes;
use super::{failed, invalid, optional_bool, AppletError, ExecutionContext};
use crate::gsettings_value::{
    parse_dconf_dump, parse_gsettings_list, parse_gvariant_text, serialize_dconf_dump,
    validate_dconf_path, validate_extension_uuid, validate_key_name, validate_schema_id,
    GVariantError,
};
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn gvariant_error(operation: &str, err: GVariantError) -> AppletError {
    invalid(format!("{operation}: {err}"))
}

fn required_str<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str, AppletError> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("args.{name} must be a string")))
}

fn optional_present_str<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn run_command(
    program: &str,
    argv: &[&str],
    stdin_bytes: Option<&[u8]>,
    context: &ExecutionContext<'_>,
) -> Result<Output, AppletError> {
    context.checkpoint()?;
    let mut cmd = Command::new(program);
    cmd.args(argv).stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            AppletError::absence("not_found", format!("{program} not found: {err}"))
        } else {
            failed("io_error", format!("spawning {program}: {err}"))
        }
    })?;
    if let Some(bytes) = stdin_bytes {
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(bytes)
                .map_err(|err| failed("io_error", format!("writing to {program} stdin: {err}")))?;
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|err| failed("io_error", format!("waiting for {program}: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("no such schema")
            || lower.contains("no such key")
            || lower.contains("does not exist")
            || lower.contains("not found")
        {
            return Err(AppletError::absence(
                "not_found",
                if stderr.is_empty() {
                    format!("{program} reported missing resource")
                } else {
                    stderr
                },
            ));
        }
        return Err(failed(
            "command_failed",
            if stderr.is_empty() {
                format!("{program} exited with status {}", output.status)
            } else {
                stderr
            },
        ));
    }
    Ok(output)
}

fn argv_json(program: &str, args: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 1);
    out.push(program.to_string());
    for arg in args {
        out.push((*arg).to_string());
    }
    out
}

pub(super) fn get(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let schema = required_str(args, "schema")?;
    let key = required_str(args, "key")?;
    validate_schema_id(schema).map_err(|e| gvariant_error("gsettings.get", e))?;
    validate_key_name(key).map_err(|e| gvariant_error("gsettings.get", e))?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw_arg = optional_present_str(args, "raw")?;
    if dry_run && raw_arg.is_some() {
        return Err(invalid("args.raw cannot be combined with args.dry_run"));
    }
    let cmd_args = ["get", schema, key];
    let argv = argv_json("gsettings", &cmd_args);
    if dry_run {
        return Ok(json!({
            "schema": schema,
            "key": key,
            "raw": Value::Null,
            "value": Value::Null,
            "argv": argv,
            "dry_run": true,
        }));
    }
    let raw_text = match raw_arg {
        Some(text) => {
            check_bytes(text.len())?;
            text.trim().to_string()
        }
        None => {
            let output = run_command("gsettings", &cmd_args, None, context)?;
            String::from_utf8(output.stdout)
                .map_err(|e| {
                    failed(
                        "invalid_output",
                        format!("gsettings stdout is not UTF-8: {e}"),
                    )
                })?
                .trim()
                .to_string()
        }
    };
    let value = parse_gvariant_text(&raw_text).map_err(|e| gvariant_error("gsettings.get", e))?;
    Ok(json!({
        "schema": schema,
        "key": key,
        "raw": raw_text,
        "value": value,
        "argv": argv,
        "dry_run": false,
    }))
}

pub(super) fn set(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let schema = required_str(args, "schema")?;
    let key = required_str(args, "key")?;
    let raw_value = required_str(args, "value")?;
    check_bytes(raw_value.len())?;
    validate_schema_id(schema).map_err(|e| gvariant_error("gsettings.set", e))?;
    validate_key_name(key).map_err(|e| gvariant_error("gsettings.set", e))?;
    let value = parse_gvariant_text(raw_value).map_err(|e| gvariant_error("gsettings.set", e))?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let cmd_args = ["set", schema, key, raw_value];
    let argv = argv_json("gsettings", &cmd_args);
    if !dry_run {
        let _ = run_command("gsettings", &cmd_args, None, context)?;
    }
    Ok(json!({
        "schema": schema,
        "key": key,
        "value": value,
        "raw_value": raw_value,
        "argv": argv,
        "applied": !dry_run,
        "dry_run": dry_run,
    }))
}

pub(super) fn reset(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let schema = required_str(args, "schema")?;
    let key = required_str(args, "key")?;
    validate_schema_id(schema).map_err(|e| gvariant_error("gsettings.reset", e))?;
    validate_key_name(key).map_err(|e| gvariant_error("gsettings.reset", e))?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let cmd_args = ["reset", schema, key];
    let argv = argv_json("gsettings", &cmd_args);
    if !dry_run {
        let _ = run_command("gsettings", &cmd_args, None, context)?;
    }
    Ok(json!({
        "schema": schema,
        "key": key,
        "argv": argv,
        "applied": !dry_run,
        "dry_run": dry_run,
    }))
}

pub(super) fn list(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let schema = required_str(args, "schema")?;
    validate_schema_id(schema).map_err(|e| gvariant_error("gsettings.list", e))?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw_arg = optional_present_str(args, "raw")?;
    if dry_run && raw_arg.is_some() {
        return Err(invalid("args.raw cannot be combined with args.dry_run"));
    }
    let cmd_args = ["list-recursively", schema];
    let argv = argv_json("gsettings", &cmd_args);
    if dry_run {
        return Ok(json!({
            "schema": schema,
            "entries": [],
            "count": 0,
            "argv": argv,
            "dry_run": true,
        }));
    }
    let raw_text = match raw_arg {
        Some(text) => {
            check_bytes(text.len())?;
            text.to_string()
        }
        None => {
            let output = run_command("gsettings", &cmd_args, None, context)?;
            String::from_utf8(output.stdout).map_err(|e| {
                failed(
                    "invalid_output",
                    format!("gsettings stdout is not UTF-8: {e}"),
                )
            })?
        }
    };
    let entries =
        parse_gsettings_list(schema, &raw_text).map_err(|e| gvariant_error("gsettings.list", e))?;
    let count = entries.len();
    Ok(json!({
        "schema": schema,
        "entries": entries,
        "count": count,
        "argv": argv,
        "dry_run": false,
    }))
}

pub(super) fn dconf_dump(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = required_str(args, "path")?;
    validate_dconf_path(path).map_err(|e| gvariant_error("dconf.dump", e))?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw_arg = optional_present_str(args, "raw")?;
    if dry_run && raw_arg.is_some() {
        return Err(invalid("args.raw cannot be combined with args.dry_run"));
    }
    let cmd_args = ["dump", path];
    let argv = argv_json("dconf", &cmd_args);
    if dry_run {
        return Ok(json!({
            "path": path,
            "sections": {},
            "raw": Value::Null,
            "argv": argv,
            "dry_run": true,
        }));
    }
    let raw_text = match raw_arg {
        Some(text) => {
            check_bytes(text.len())?;
            text.to_string()
        }
        None => {
            let output = run_command("dconf", &cmd_args, None, context)?;
            String::from_utf8(output.stdout)
                .map_err(|e| failed("invalid_output", format!("dconf stdout is not UTF-8: {e}")))?
        }
    };
    let dump = parse_dconf_dump(&raw_text).map_err(|e| gvariant_error("dconf.dump", e))?;
    let sections = dump
        .to_json_values()
        .map_err(|e| gvariant_error("dconf.dump", e))?;
    Ok(json!({
        "path": path,
        "sections": sections,
        "raw": raw_text,
        "argv": argv,
        "dry_run": false,
    }))
}

pub(super) fn dconf_load(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let path = required_str(args, "path")?;
    let data = required_str(args, "data")?;
    check_bytes(data.len())?;
    validate_dconf_path(path).map_err(|e| gvariant_error("dconf.load", e))?;
    let dump = parse_dconf_dump(data).map_err(|e| gvariant_error("dconf.load", e))?;
    let canonical = serialize_dconf_dump(&dump).map_err(|e| gvariant_error("dconf.load", e))?;
    let section_count = dump.sections.len();
    let key_count = dump.key_count();
    let dry_run = optional_bool(args, "dry_run", false)?;
    let cmd_args = ["load", path];
    let argv = argv_json("dconf", &cmd_args);
    if !dry_run {
        let _ = run_command("dconf", &cmd_args, Some(canonical.as_bytes()), context)?;
    }
    Ok(json!({
        "path": path,
        "section_count": section_count,
        "key_count": key_count,
        "canonical": canonical,
        "argv": argv,
        "applied": !dry_run,
        "dry_run": dry_run,
    }))
}

pub(super) fn extensions(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let action = required_str(args, "action")?;
    if !matches!(action, "list" | "enable" | "disable") {
        return Err(invalid(
            "args.action must be \"list\", \"enable\", or \"disable\"",
        ));
    }
    let uuid = optional_present_str(args, "uuid")?;
    let raw_arg = optional_present_str(args, "raw")?;
    let dry_run = optional_bool(args, "dry_run", false)?;

    match action {
        "list" => {
            if uuid.is_some() {
                return Err(invalid("args.uuid is not accepted for action \"list\""));
            }
            if dry_run && raw_arg.is_some() {
                return Err(invalid("args.raw cannot be combined with args.dry_run"));
            }
            let cmd_args = ["list"];
            let argv = argv_json("gnome-extensions", &cmd_args);
            if dry_run {
                return Ok(json!({
                    "action": action,
                    "uuid": Value::Null,
                    "extensions": [],
                    "argv": argv,
                    "applied": false,
                    "dry_run": true,
                }));
            }
            let raw_text = match raw_arg {
                Some(text) => {
                    check_bytes(text.len())?;
                    text.to_string()
                }
                None => {
                    let output = run_command("gnome-extensions", &cmd_args, None, context)?;
                    String::from_utf8(output.stdout).map_err(|e| {
                        failed(
                            "invalid_output",
                            format!("gnome-extensions stdout is not UTF-8: {e}"),
                        )
                    })?
                }
            };
            let mut list = Vec::new();
            for line in raw_text.lines() {
                let candidate = line.trim();
                if candidate.is_empty() {
                    continue;
                }
                validate_extension_uuid(candidate)
                    .map_err(|e| gvariant_error("gnome.extensions", e))?;
                list.push(candidate.to_string());
            }
            Ok(json!({
                "action": action,
                "uuid": Value::Null,
                "extensions": list,
                "argv": argv,
                "applied": false,
                "dry_run": false,
            }))
        }
        "enable" | "disable" => {
            if raw_arg.is_some() {
                return Err(invalid("args.raw is only accepted for action \"list\""));
            }
            let Some(uuid) = uuid else {
                return Err(invalid(format!(
                    "args.uuid is required for action \"{action}\""
                )));
            };
            validate_extension_uuid(uuid).map_err(|e| gvariant_error("gnome.extensions", e))?;
            let cmd_args = [action, uuid];
            let argv = argv_json("gnome-extensions", &cmd_args);
            if !dry_run {
                let _ = run_command("gnome-extensions", &cmd_args, None, context)?;
            }
            Ok(json!({
                "action": action,
                "uuid": uuid,
                "extensions": [],
                "argv": argv,
                "applied": !dry_run,
                "dry_run": dry_run,
            }))
        }
        _ => unreachable!(),
    }
}
