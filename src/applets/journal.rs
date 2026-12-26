//! Journald native protocol encoder, `log.emit`, and `log.query` applets (#357).
//!
//! Framing (systemd Journal Native Protocol):
//! - `NAME=value\n` when the value contains neither a newline nor a NUL.
//! - `NAME\n`, then the value length as 8 bytes little-endian, then the
//!   value, then `\n` for every other value. This form is binary-safe.
//!
//! `log.emit` redacts message, identifier, correlation fields, and caller field
//! values through [`crate::redact::redact_text`] before framing, then sends the
//! datagram over a Unix `SOCK_DGRAM` socket (default `/run/systemd/journal/socket`,
//! configurable via `socket_path`). When the socket is unavailable or sending
//! fails, it falls back to writing one redacted JSONL record to `fallback_path`
//! or stderr.
//!
//! `log.query` parses `journalctl -o json` output from either an in-memory `raw`
//! fixture or a live `journalctl` invocation into typed records.

use super::filesystem::resolve_path;
use super::{checkpoint_work, invalid, optional_bool, optional_u64, AppletError, ExecutionContext};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::Command;

/// Default systemd journal native datagram socket path.
pub(crate) const DEFAULT_JOURNAL_SOCKET: &str = "/run/systemd/journal/socket";

const DEFAULT_IDENTIFIER: &str = "execute";
const DEFAULT_PRIORITY: &str = "info";
const DEFAULT_QUERY_LIMIT: u64 = 100;
const MAX_QUERY_LIMIT: u64 = 10_000;
const MAX_FIELD_COUNT: usize = 64;
const MAX_FIELD_VALUE_BYTES: usize = 64 * 1024;
const MAX_IDENTIFIER_BYTES: usize = 256;

/// Field names Execute sets itself. User fields may not use them.
const RESERVED_FIELDS: [&str; 3] = ["MESSAGE", "PRIORITY", "SYSLOG_IDENTIFIER"];

const CORRELATION_RUN_ID: &str = "EXECUTE_RUN_ID";
const CORRELATION_STEP_ID: &str = "EXECUTE_STEP_ID";
const CORRELATION_PROGRAM_FINGERPRINT: &str = "EXECUTE_PROGRAM_FINGERPRINT";

/// Syslog priority levels accepted by `log.emit`, from `emerg` (0) to `debug` (7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Priority {
    Emerg,
    Alert,
    Crit,
    Err,
    Warning,
    Notice,
    Info,
    Debug,
}

impl Priority {
    /// Parses the lowercase level name used in `log.emit`.
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "emerg" => Self::Emerg,
            "alert" => Self::Alert,
            "crit" => Self::Crit,
            "err" => Self::Err,
            "warning" => Self::Warning,
            "notice" => Self::Notice,
            "info" => Self::Info,
            "debug" => Self::Debug,
            _ => return None,
        })
    }

    /// Converts a syslog numeric priority (0..=7) back into its [`Priority`].
    pub(crate) fn from_number(number: u8) -> Option<Self> {
        Some(match number {
            0 => Self::Emerg,
            1 => Self::Alert,
            2 => Self::Crit,
            3 => Self::Err,
            4 => Self::Warning,
            5 => Self::Notice,
            6 => Self::Info,
            7 => Self::Debug,
            _ => return None,
        })
    }

    /// Lowercase name corresponding to this priority level.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Emerg => "emerg",
            Self::Alert => "alert",
            Self::Crit => "crit",
            Self::Err => "err",
            Self::Warning => "warning",
            Self::Notice => "notice",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// The numeric value written to the `PRIORITY` field.
    pub(crate) fn number(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JournalError {
    /// The name is empty, or has a character outside `A-Z`, `0-9`, `_`,
    /// or starts with a digit or underscore.
    InvalidFieldName(String),
    /// The name is set by Execute and cannot come from a caller.
    ReservedFieldName(String),
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFieldName(name) => write!(
                f,
                "journal field name {name:?} must start with A-Z and use only A-Z, 0-9 and _"
            ),
            Self::ReservedFieldName(name) => {
                write!(
                    f,
                    "journal field name {name:?} is set by execute and cannot be passed"
                )
            }
        }
    }
}

/// Checks a field name: non-empty, first byte `A-Z`, the rest `A-Z`, `0-9` or `_`.
pub(crate) fn validate_field_name(name: &str) -> Result<(), JournalError> {
    let valid = match name.as_bytes().split_first() {
        Some((first, rest)) => {
            first.is_ascii_uppercase()
                && rest
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
        }
        None => false,
    };
    if valid {
        Ok(())
    } else {
        Err(JournalError::InvalidFieldName(name.to_owned()))
    }
}

/// Checks a query field name: like [`validate_field_name`], plus leading `_`
/// so callers may match systemd trusted fields such as `_SYSTEMD_UNIT`.
fn validate_query_field_name(name: &str) -> Result<(), AppletError> {
    let valid = match name.as_bytes().split_first() {
        Some((first, rest)) => {
            (first.is_ascii_uppercase() || *first == b'_')
                && rest
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
        }
        None => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(format!(
            "query field name {name:?} must start with A-Z or _ and use only A-Z, 0-9 and _"
        )))
    }
}

fn push_field(out: &mut Vec<u8>, name: &str, value: &[u8]) {
    out.extend_from_slice(name.as_bytes());
    if value.contains(&b'\n') || value.contains(&0) {
        out.push(b'\n');
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value);
        out.push(b'\n');
    } else {
        out.push(b'=');
        out.extend_from_slice(value);
        out.push(b'\n');
    }
}

/// Builds one journald datagram with `MESSAGE`, `PRIORITY` and
/// `SYSLOG_IDENTIFIER` first, then the caller's fields in order.
///
/// Caller field names are validated. A name containing a newline or `=`
/// is refused, so it cannot inject a second field. Values are binary-safe.
pub(crate) fn encode_datagram(
    message: &str,
    priority: Priority,
    identifier: &str,
    fields: &[(&str, &str)],
) -> Result<Vec<u8>, JournalError> {
    for (name, _) in fields {
        validate_field_name(name)?;
        if RESERVED_FIELDS.contains(name) {
            return Err(JournalError::ReservedFieldName((*name).to_owned()));
        }
    }
    let mut out = Vec::new();
    push_field(&mut out, "MESSAGE", message.as_bytes());
    push_field(
        &mut out,
        "PRIORITY",
        priority.number().to_string().as_bytes(),
    );
    push_field(&mut out, "SYSLOG_IDENTIFIER", identifier.as_bytes());
    for (name, value) in fields {
        push_field(&mut out, name, value.as_bytes());
    }
    Ok(out)
}

/// `log.emit`: redact, frame, and send one structured journald entry.
pub(super) fn emit(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let message = super::required_string(args, "message")?;
    if message.len() > MAX_FIELD_VALUE_BYTES {
        return Err(invalid(format!(
            "args.message exceeds the {MAX_FIELD_VALUE_BYTES}-byte limit"
        )));
    }

    let priority_name = optional_opt_string(args, "priority")?.unwrap_or(DEFAULT_PRIORITY);
    let priority = Priority::parse(priority_name).ok_or_else(|| {
        invalid(format!(
            "args.priority must be one of emerg, alert, crit, err, warning, notice, info, debug (got {priority_name:?})"
        ))
    })?;

    let identifier = optional_opt_string(args, "identifier")?.unwrap_or(DEFAULT_IDENTIFIER);
    if identifier.is_empty()
        || identifier.len() > MAX_IDENTIFIER_BYTES
        || identifier.contains(['\n', '\r', '\0'])
    {
        return Err(invalid(format!(
            "args.identifier must be 1..={MAX_IDENTIFIER_BYTES} bytes without newlines or NUL"
        )));
    }

    let dry_run = optional_bool(args, "dry_run", false)?;
    let redact_literals = optional_string_list(args, "redact_literals")?;
    let socket_arg = optional_opt_string(args, "socket_path")?;
    if let Some(path) = socket_arg {
        if path.is_empty() || path.contains('\0') {
            return Err(invalid(
                "args.socket_path must be nonempty and contain no NUL",
            ));
        }
    }
    let fallback_arg = optional_opt_string(args, "fallback_path")?;
    if let Some(path) = fallback_arg {
        if path.is_empty() || path.contains('\0') {
            return Err(invalid(
                "args.fallback_path must be nonempty and contain no NUL",
            ));
        }
    }

    let raw_fields = parse_string_record(args, "fields", validate_emit_field_name)?;
    if raw_fields.len() > MAX_FIELD_COUNT {
        return Err(invalid(format!(
            "args.fields exceeds the {MAX_FIELD_COUNT}-field limit"
        )));
    }
    for (name, value) in &raw_fields {
        if value.len() > MAX_FIELD_VALUE_BYTES {
            return Err(invalid(format!(
                "args.fields.{name} exceeds the {MAX_FIELD_VALUE_BYTES}-byte limit"
            )));
        }
    }

    let run_id = resolve_correlation(args, "run_id", CORRELATION_RUN_ID, &raw_fields, dry_run)?;
    let step_id = resolve_correlation(args, "step_id", CORRELATION_STEP_ID, &raw_fields, dry_run)?;
    let program_fingerprint = resolve_correlation(
        args,
        "program_fingerprint",
        CORRELATION_PROGRAM_FINGERPRINT,
        &raw_fields,
        dry_run,
    )?;

    let mut redacted_count = 0usize;
    let redacted_message = redact_value(message, &redact_literals, &mut redacted_count)?;
    let redacted_identifier = redact_value(identifier, &redact_literals, &mut redacted_count)?;

    let mut ordered_fields: Vec<(String, String)> = Vec::new();
    for (name, value) in [
        (CORRELATION_RUN_ID, run_id),
        (CORRELATION_STEP_ID, step_id),
        (CORRELATION_PROGRAM_FINGERPRINT, program_fingerprint),
    ] {
        if let Some(val) = value {
            let clean = redact_value(&val, &redact_literals, &mut redacted_count)?;
            ordered_fields.push((name.to_owned(), clean));
        }
    }
    for (index, (name, value)) in raw_fields.into_iter().enumerate() {
        checkpoint_work(context, index)?;
        let clean = redact_value(&value, &redact_literals, &mut redacted_count)?;
        ordered_fields.push((name, clean));
    }

    let field_refs: Vec<(&str, &str)> = ordered_fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let datagram = encode_datagram(
        &redacted_message,
        priority,
        &redacted_identifier,
        &field_refs,
    )
    .map_err(|err| invalid(err.to_string()))?;

    let mut emitted_fields = Map::new();
    emitted_fields.insert(
        "MESSAGE".to_owned(),
        Value::String(redacted_message.clone()),
    );
    emitted_fields.insert(
        "PRIORITY".to_owned(),
        Value::String(priority.number().to_string()),
    );
    emitted_fields.insert(
        "SYSLOG_IDENTIFIER".to_owned(),
        Value::String(redacted_identifier.clone()),
    );
    let mut fallback_fields = Map::new();
    for (name, value) in &ordered_fields {
        emitted_fields.insert(name.clone(), Value::String(value.clone()));
        fallback_fields.insert(name.clone(), Value::String(value.clone()));
    }

    let (sink, sent, fallback_reason) = if dry_run {
        ("dry_run", false, None)
    } else {
        let socket_path = match socket_arg {
            Some(path) => resolve_path(path, cwd),
            None => Path::new(DEFAULT_JOURNAL_SOCKET).to_path_buf(),
        };
        context.checkpoint()?;
        match send_datagram(&socket_path, &datagram) {
            Ok(()) => ("journald", true, None),
            Err(reason) => {
                let fallback_entry = json!({
                    "message": redacted_message,
                    "priority": priority.as_str(),
                    "priority_number": priority.number(),
                    "identifier": redacted_identifier,
                    "fields": fallback_fields,
                });
                let mut line = serde_json::to_vec(&fallback_entry)
                    .map_err(|err| super::failed("serialize_error", err.to_string()))?;
                line.push(b'\n');
                let target = if let Some(path) = fallback_arg {
                    let resolved = resolve_path(path, cwd);
                    write_fallback_file(&resolved, &line)?;
                    "file"
                } else {
                    let mut stderr = std::io::stderr().lock();
                    stderr
                        .write_all(&line)
                        .and_then(|()| stderr.flush())
                        .map_err(|err| {
                            super::io_error(err, "writing fallback log entry to stderr")
                        })?;
                    "stderr"
                };
                (target, true, Some(reason))
            }
        }
    };

    context.checkpoint()?;
    Ok(json!({
        "ok": true,
        "sink": sink,
        "sent": sent,
        "priority": priority.as_str(),
        "priority_number": priority.number(),
        "identifier": redacted_identifier,
        "bytes": datagram.len(),
        "redacted": redacted_count > 0,
        "redacted_count": redacted_count,
        "fields": emitted_fields,
        "fallback_reason": fallback_reason,
    }))
}

#[cfg(unix)]
fn send_datagram(socket_path: &Path, datagram: &[u8]) -> Result<(), String> {
    use std::os::unix::net::UnixDatagram;
    let socket =
        UnixDatagram::unbound().map_err(|err| format!("creating datagram socket: {err}"))?;
    socket
        .send_to(datagram, socket_path)
        .map_err(|err| format!("sending datagram to {}: {err}", socket_path.display()))?;
    Ok(())
}

#[cfg(not(unix))]
fn send_datagram(_socket_path: &Path, _datagram: &[u8]) -> Result<(), String> {
    Err("journald Unix datagram sockets are only supported on Unix".to_owned())
}

fn write_fallback_file(path: &Path, line: &[u8]) -> Result<(), AppletError> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|err| super::io_error(err, format!("opening fallback log {}", path.display())))?;
    file.write_all(line)
        .and_then(|()| file.flush())
        .map_err(|err| super::io_error(err, format!("writing fallback log {}", path.display())))?;
    Ok(())
}

fn validate_emit_field_name(name: &str) -> Result<(), AppletError> {
    validate_field_name(name).map_err(|err| invalid(err.to_string()))?;
    if RESERVED_FIELDS.contains(&name) {
        return Err(invalid(
            JournalError::ReservedFieldName(name.to_owned()).to_string(),
        ));
    }
    Ok(())
}

fn resolve_correlation(
    args: &Map<String, Value>,
    arg_name: &str,
    field_name: &str,
    caller_fields: &BTreeMap<String, String>,
    dry_run: bool,
) -> Result<Option<String>, AppletError> {
    if let Some(value) = optional_opt_string(args, arg_name)? {
        if value.len() > MAX_FIELD_VALUE_BYTES {
            return Err(invalid(format!(
                "args.{arg_name} exceeds the {MAX_FIELD_VALUE_BYTES}-byte limit"
            )));
        }
        if caller_fields.contains_key(field_name) {
            return Err(invalid(format!(
                "args.fields must not also set {field_name} when args.{arg_name} is provided"
            )));
        }
        return Ok(Some(value.to_owned()));
    }
    if dry_run || caller_fields.contains_key(field_name) {
        return Ok(None);
    }
    match std::env::var(field_name) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        _ => Ok(None),
    }
}

fn redact_value(
    value: &str,
    literals: &[&str],
    redacted_count: &mut usize,
) -> Result<String, AppletError> {
    let redaction = crate::redact::redact_text(value, literals)
        .map_err(|err| invalid(format!("args.redact_literals: {err}")))?;
    *redacted_count = redacted_count.saturating_add(redaction.counts.total());
    Ok(redaction.text)
}

/// `log.query`: parse structured entries from `journalctl -o json` or a `raw` fixture.
pub(super) fn query(
    args: &Map<String, Value>,
    _cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let identifier = optional_opt_string(args, "identifier")?;
    let unit = optional_opt_string(args, "unit")?;
    let priority_filter = match optional_opt_string(args, "priority")? {
        Some(name) => Some(Priority::parse(name).ok_or_else(|| {
            invalid(format!(
                "args.priority must be one of emerg, alert, crit, err, warning, notice, info, debug (got {name:?})"
            ))
        })?),
        None => None,
    };
    let since = optional_opt_string(args, "since")?;
    let until = optional_opt_string(args, "until")?;
    let field_filters = parse_string_record(args, "fields", validate_query_field_name)?;
    let limit = optional_u64(args, "limit", DEFAULT_QUERY_LIMIT)?;
    if limit > MAX_QUERY_LIMIT {
        return Err(invalid(format!(
            "args.limit must be between 0 and {MAX_QUERY_LIMIT}"
        )));
    }
    let limit = limit as usize;

    for (name, value) in [
        ("identifier", identifier),
        ("unit", unit),
        ("since", since),
        ("until", until),
    ] {
        if let Some(val) = value {
            if val.is_empty() || val.contains('\0') {
                return Err(invalid(format!(
                    "args.{name} must be nonempty and contain no NUL"
                )));
            }
            if val.starts_with('-') {
                return Err(invalid(format!("args.{name} must not start with '-'")));
            }
        }
    }

    let raw_output = match optional_opt_string(args, "raw")? {
        Some(fixture) => fixture.to_owned(),
        None => run_journalctl(
            identifier,
            unit,
            priority_filter,
            since,
            until,
            &field_filters,
            limit,
        )?,
    };

    let (entries, malformed, truncated) = parse_journal_json_lines(
        &raw_output,
        identifier,
        unit,
        priority_filter,
        &field_filters,
        limit,
        context,
    )?;

    Ok(json!({
        "entries": entries,
        "count": entries.len(),
        "malformed": malformed,
        "truncated": truncated,
    }))
}

fn run_journalctl(
    identifier: Option<&str>,
    unit: Option<&str>,
    priority: Option<Priority>,
    since: Option<&str>,
    until: Option<&str>,
    fields: &BTreeMap<String, String>,
    limit: usize,
) -> Result<String, AppletError> {
    let mut cmd = Command::new("journalctl");
    cmd.args(["-o", "json", "--no-pager"]);
    if let Some(ident) = identifier {
        cmd.args(["-t", ident]);
    }
    if let Some(u) = unit {
        cmd.args(["-u", u]);
    }
    if let Some(p) = priority {
        cmd.args(["-p", &p.number().to_string()]);
    }
    if let Some(s) = since {
        cmd.args(["--since", s]);
    }
    if let Some(u) = until {
        cmd.args(["--until", u]);
    }
    cmd.args(["-n", &limit.to_string()]);
    for (name, value) in fields {
        cmd.arg(format!("{name}={value}"));
    }
    let output = cmd.output().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            super::absence(
                "journalctl_unavailable",
                "journalctl is not available on PATH",
            )
        } else {
            super::io_error(err, "running journalctl")
        }
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("journalctl exited with status {}", output.status)
        } else {
            format!("journalctl exited with status {}: {detail}", output.status)
        };
        return Err(super::failed("journalctl_failed", msg));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_journal_json_lines(
    raw: &str,
    identifier_filter: Option<&str>,
    unit_filter: Option<&str>,
    priority_filter: Option<Priority>,
    field_filters: &BTreeMap<String, String>,
    limit: usize,
    context: &ExecutionContext<'_>,
) -> Result<(Vec<Value>, usize, bool), AppletError> {
    let mut entries = Vec::new();
    let mut malformed = 0usize;
    let mut truncated = false;

    for (line_index, line) in raw.lines().enumerate() {
        checkpoint_work(context, line_index)?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            malformed = malformed.saturating_add(1);
            continue;
        };

        let mut fields = Map::new();
        for (key, value) in &obj {
            if let Some(text) = decode_journal_field(value) {
                fields.insert(key.clone(), Value::String(text));
            }
        }

        let timestamp_us = obj.get("__REALTIME_TIMESTAMP").and_then(|v| match v {
            Value::String(s) => s.parse::<u64>().ok(),
            Value::Number(n) => n.as_u64(),
            _ => None,
        });
        let priority_number = obj
            .get("PRIORITY")
            .and_then(|v| match v {
                Value::String(s) => s.parse::<u8>().ok(),
                Value::Number(n) => n.as_u64().and_then(|n| u8::try_from(n).ok()),
                _ => None,
            })
            .filter(|n| *n <= 7);
        let priority_name = priority_number
            .and_then(Priority::from_number)
            .map(Priority::as_str);
        let identifier = obj.get("SYSLOG_IDENTIFIER").and_then(decode_journal_field);
        let unit = obj.get("_SYSTEMD_UNIT").and_then(decode_journal_field);
        let message = obj.get("MESSAGE").and_then(decode_journal_field);
        let run_id = obj.get(CORRELATION_RUN_ID).and_then(decode_journal_field);
        let step_id = obj.get(CORRELATION_STEP_ID).and_then(decode_journal_field);
        let program_fingerprint = obj
            .get(CORRELATION_PROGRAM_FINGERPRINT)
            .and_then(decode_journal_field);

        if let Some(expected) = identifier_filter {
            if identifier.as_deref() != Some(expected) {
                continue;
            }
        }
        if let Some(expected) = unit_filter {
            if unit.as_deref() != Some(expected) {
                continue;
            }
        }
        if let Some(max_priority) = priority_filter {
            match priority_number {
                Some(n) if n <= max_priority.number() => {}
                _ => continue,
            }
        }
        let mut fields_match = true;
        for (k, expected) in field_filters {
            if fields.get(k).and_then(Value::as_str) != Some(expected.as_str()) {
                fields_match = false;
                break;
            }
        }
        if !fields_match {
            continue;
        }

        if entries.len() >= limit {
            truncated = true;
            continue;
        }

        entries.push(json!({
            "timestamp_us": timestamp_us,
            "priority": priority_name,
            "priority_number": priority_number,
            "identifier": identifier,
            "unit": unit,
            "message": message,
            "run_id": run_id,
            "step_id": step_id,
            "program_fingerprint": program_fingerprint,
            "fields": fields,
        }));
    }

    Ok((entries, malformed, truncated))
}

fn decode_journal_field(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let mut bytes = Vec::with_capacity(items.len());
            for item in items {
                let n = item.as_u64()?;
                let byte = u8::try_from(n).ok()?;
                bytes.push(byte);
            }
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null | Value::Object(_) => None,
    }
}

fn optional_opt_string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn optional_string_list<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Vec<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .ok_or_else(|| invalid(format!("args.{name} must be a list of strings")))
            })
            .collect(),
        Some(_) => Err(invalid(format!("args.{name} must be a list of strings"))),
    }
}

fn parse_string_record(
    args: &Map<String, Value>,
    name: &str,
    validate_name: fn(&str) -> Result<(), AppletError>,
) -> Result<BTreeMap<String, String>, AppletError> {
    let mut out = BTreeMap::new();
    match args.get(name) {
        None | Some(Value::Null) => Ok(out),
        Some(Value::Object(map)) => {
            for (k, v) in map {
                validate_name(k)?;
                let text = v
                    .as_str()
                    .ok_or_else(|| invalid(format!("args.{name}.{k} must be a string")))?;
                out.insert(k.clone(), text.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(invalid(format!(
            "args.{name} must be a record mapping strings to strings"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_values_use_text_form() {
        let bytes = encode_datagram(
            "hi",
            Priority::Warning,
            "execute",
            &[("EXECUTE_STEP_ID", "7")],
        )
        .expect("valid datagram");
        assert_eq!(
            bytes,
            b"MESSAGE=hi\nPRIORITY=4\nSYSLOG_IDENTIFIER=execute\nEXECUTE_STEP_ID=7\n".to_vec()
        );
    }

    #[test]
    fn newline_value_uses_length_prefixed_form() {
        let bytes = encode_datagram("a\nb", Priority::Info, "x", &[]).expect("valid datagram");
        let mut expected = b"MESSAGE\n".to_vec();
        expected.extend_from_slice(&3u64.to_le_bytes());
        expected.extend_from_slice(b"a\nb\n");
        expected.extend_from_slice(b"PRIORITY=6\nSYSLOG_IDENTIFIER=x\n");
        assert_eq!(bytes, expected);
    }

    #[test]
    fn nul_value_is_binary_safe() {
        let mut out = Vec::new();
        push_field(&mut out, "F", b"a\0b");
        let mut expected = b"F\n".to_vec();
        expected.extend_from_slice(&3u64.to_le_bytes());
        expected.extend_from_slice(b"a\0b\n");
        assert_eq!(out, expected);
    }

    #[test]
    fn injected_field_name_is_refused() {
        let attack = "X\nPRIORITY=0";
        let err = encode_datagram("m", Priority::Info, "x", &[(attack, "v")])
            .expect_err("newline in name must be refused");
        assert!(matches!(err, JournalError::InvalidFieldName(_)));
        assert!(encode_datagram("m", Priority::Info, "x", &[("A=B", "v")]).is_err());
    }

    #[test]
    fn reserved_names_are_refused() {
        for name in ["MESSAGE", "PRIORITY", "SYSLOG_IDENTIFIER"] {
            let err = encode_datagram("m", Priority::Info, "x", &[(name, "v")])
                .expect_err("reserved name must be refused");
            assert!(matches!(err, JournalError::ReservedFieldName(_)));
        }
    }

    #[test]
    fn field_name_rules() {
        for ok in ["A", "EXECUTE_RUN_ID", "FOO_2", "Z9"] {
            assert!(validate_field_name(ok).is_ok(), "{ok} should be valid");
        }
        for bad in [
            "", "lower", "Mixed", "_TRUSTED", "9LIVES", "A B", "A-B", "A=B", "A\n", "\0",
        ] {
            assert!(
                validate_field_name(bad).is_err(),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn priority_names_and_numbers() {
        let names = [
            ("emerg", 0),
            ("alert", 1),
            ("crit", 2),
            ("err", 3),
            ("warning", 4),
            ("notice", 5),
            ("info", 6),
            ("debug", 7),
        ];
        for (name, number) in names {
            assert_eq!(Priority::parse(name).map(Priority::number), Some(number));
            assert_eq!(
                Priority::from_number(number).map(Priority::as_str),
                Some(name)
            );
        }
        assert_eq!(Priority::parse("warn"), None);
        assert_eq!(Priority::parse("ERR"), None);
        assert_eq!(Priority::from_number(8), None);
    }
}
