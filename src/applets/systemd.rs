//! Typed systemd unit inspection, reconciliation, and control applets (#326).
//!
//! Provides eight in-process applets:
//! - `systemd.unit_state`
//! - `systemd.ensure`
//! - `systemd.reload`
//! - `systemd.try_restart`
//! - `systemd.reset_failed`
//! - `systemd.daemon_reload`
//! - `systemd.list_failed`
//! - `systemd.list_timers`
//!
//! Every applet validates unit names and scopes (`user` | `system`), constructs
//! exact `systemctl` argument vectors with `--` before positional unit names,
//! marks `system` scope as `privileged: true`, and supports `dry_run` and `raw`
//! fixture inputs so plans, parsers, and reconciliation idempotency work
//! deterministically without requiring a live systemd manager.

use super::{
    absence, checkpoint_work, failed, invalid, optional_bool, optional_string, required_string,
    AppletError, ExecutionContext,
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::process::{Command, Stdio};

const MAX_UNIT_NAME_BYTES: usize = 255;

const SHOW_PROPERTIES: &str =
    "Id,LoadState,ActiveState,SubState,UnitFileState,Result,MainPID,ExecMainStatus,ActiveEnterTimestamp,NeedDaemonReload";

/// Execution scope for `systemctl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    User,
    System,
}

impl Scope {
    fn parse(raw: &str) -> Result<Self, AppletError> {
        match raw {
            "user" => Ok(Self::User),
            "system" => Ok(Self::System),
            _ => Err(invalid("args.scope must be \"user\" or \"system\"")),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::System => "system",
        }
    }

    fn is_privileged(self) -> bool {
        matches!(self, Self::System)
    }

    fn base_argv(self) -> Vec<String> {
        match self {
            Self::User => vec!["systemctl".to_string(), "--user".to_string()],
            Self::System => vec!["systemctl".to_string()],
        }
    }
}

/// Validated systemd unit name.
///
/// Rejects empty strings, names longer than 255 bytes, option-like leading `-`,
/// leading `.` or `@`, trailing `.`, path traversal (`..`), slashes, backslashes,
/// whitespace, control characters, shell metacharacters, and multiple `@` signs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnitName(String);

impl UnitName {
    pub(crate) fn parse(raw: &str) -> Result<Self, AppletError> {
        if raw.is_empty() {
            return Err(invalid("args.unit must not be empty"));
        }
        if raw.len() > MAX_UNIT_NAME_BYTES {
            return Err(invalid(format!(
                "args.unit exceeds maximum length of {MAX_UNIT_NAME_BYTES} bytes"
            )));
        }
        if raw.starts_with('-') {
            return Err(invalid("args.unit must not start with '-'"));
        }
        if raw.starts_with('.') {
            return Err(invalid("args.unit must not start with '.'"));
        }
        if raw.starts_with('@') {
            return Err(invalid("args.unit must not start with '@'"));
        }
        if raw.ends_with('.') {
            return Err(invalid("args.unit must not end with '.'"));
        }
        if raw.contains("..") {
            return Err(invalid("args.unit must not contain '..'"));
        }

        let mut at_count = 0usize;
        for byte in raw.bytes() {
            let ok =
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'@');
            if !ok {
                return Err(invalid(format!(
                    "args.unit contains disallowed character {:?}; only ASCII letters, digits, '-', '_', '.', ':', and '@' are permitted",
                    byte as char
                )));
            }
            if byte == b'@' {
                at_count += 1;
                if at_count > 1 {
                    return Err(invalid("args.unit must contain at most one '@'"));
                }
            }
        }

        if let Some((_, rest)) = raw.split_once('@') {
            if rest.is_empty() {
                return Err(invalid("args.unit must not end with '@'"));
            }
        }

        Ok(Self(raw.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Desired enablement state for `systemd.ensure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesiredEnabled {
    Enabled,
    Disabled,
    Masked,
    Unchanged,
}

impl DesiredEnabled {
    fn parse(raw: &str) -> Result<Self, AppletError> {
        match raw {
            "enabled" => Ok(Self::Enabled),
            "disabled" => Ok(Self::Disabled),
            "masked" => Ok(Self::Masked),
            "unchanged" => Ok(Self::Unchanged),
            _ => Err(invalid(
                "args.enabled must be \"enabled\", \"disabled\", \"masked\", or \"unchanged\"",
            )),
        }
    }
}

/// Desired runtime activation state for `systemd.ensure`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesiredActive {
    Active,
    Inactive,
    Unchanged,
}

impl DesiredActive {
    fn parse(raw: &str) -> Result<Self, AppletError> {
        match raw {
            "active" => Ok(Self::Active),
            "inactive" => Ok(Self::Inactive),
            "unchanged" => Ok(Self::Unchanged),
            _ => Err(invalid(
                "args.active must be \"active\", \"inactive\", or \"unchanged\"",
            )),
        }
    }
}

/// Decoded typed snapshot of a single unit from `systemctl show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct UnitState {
    outcome: String,
    unit: String,
    load: String,
    active: String,
    sub: String,
    enabled: Option<String>,
    result: Option<String>,
    main_pid: Option<u64>,
    exec_main_status: Option<i64>,
    since: Option<String>,
    need_daemon_reload: bool,
}

/// A single entry decoded from `systemctl list-units --failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FailedUnit {
    unit: String,
    load: String,
    active: String,
    sub: String,
    description: String,
}

/// A single entry decoded from `systemctl list-timers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct TimerEntry {
    unit: String,
    activates: Option<String>,
    next: Option<String>,
    left: Option<String>,
    last: Option<String>,
    passed: Option<String>,
}

fn optional_present_string<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(invalid(format!("args.{name} must be a string"))),
    }
}

fn parse_scope(args: &Map<String, Value>) -> Result<Scope, AppletError> {
    Scope::parse(optional_string(args, "scope", "user")?)
}

fn parse_unit(args: &Map<String, Value>) -> Result<UnitName, AppletError> {
    UnitName::parse(required_string(args, "unit")?)
}

fn parse_optional_unit(args: &Map<String, Value>) -> Result<Option<UnitName>, AppletError> {
    match optional_present_string(args, "unit")? {
        None => Ok(None),
        Some(raw) => Ok(Some(UnitName::parse(raw)?)),
    }
}

/// Build `systemctl [--user] show -p ... -- <unit>`.
fn build_show_argv(scope: Scope, unit: &UnitName) -> Vec<String> {
    let mut argv = scope.base_argv();
    argv.push("show".to_string());
    argv.push("-p".to_string());
    argv.push(SHOW_PROPERTIES.to_string());
    argv.push("--".to_string());
    argv.push(unit.as_str().to_string());
    argv
}

/// Build `systemctl [--user] <verb> [-- <unit>]`.
fn build_unit_argv(scope: Scope, verb: &str, unit: Option<&UnitName>) -> Vec<String> {
    let mut argv = scope.base_argv();
    argv.push(verb.to_string());
    if let Some(unit) = unit {
        argv.push("--".to_string());
        argv.push(unit.as_str().to_string());
    }
    argv
}

/// Build `systemctl [--user] list-units --failed --plain --no-legend --no-pager`.
fn build_list_failed_argv(scope: Scope) -> Vec<String> {
    let mut argv = scope.base_argv();
    argv.extend([
        "list-units".to_string(),
        "--failed".to_string(),
        "--plain".to_string(),
        "--no-legend".to_string(),
        "--no-pager".to_string(),
    ]);
    argv
}

/// Build `systemctl [--user] list-timers [--all] --no-legend --no-pager`.
fn build_list_timers_argv(scope: Scope, all: bool) -> Vec<String> {
    let mut argv = scope.base_argv();
    argv.push("list-timers".to_string());
    if all {
        argv.push("--all".to_string());
    }
    argv.push("--no-legend".to_string());
    argv.push("--no-pager".to_string());
    argv
}

fn non_empty_opt(raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() || value == "n/a" || value == "-" {
        None
    } else {
        Some(value.to_string())
    }
}

fn is_masked_state(load: &str, enabled: Option<&str>) -> bool {
    matches!(load, "masked" | "masked-runtime")
        || matches!(enabled, Some("masked" | "masked-runtime"))
}

fn is_enabled_state(enabled: Option<&str>) -> bool {
    matches!(enabled, Some("enabled" | "enabled-runtime"))
}

fn is_active_state(active: &str) -> bool {
    matches!(active, "active" | "reloading" | "activating")
}

fn classify_outcome(load: &str, active: &str, enabled: Option<&str>) -> &'static str {
    if load == "not-found" {
        "not_found"
    } else if is_masked_state(load, enabled) {
        "masked"
    } else if active == "failed" {
        "failed"
    } else if is_active_state(active) {
        "active"
    } else {
        "inactive"
    }
}

/// Parse `systemctl show -p ...` key=value output into a typed [`UnitState`].
fn parse_show_output(raw: &str, requested_unit: &str) -> UnitState {
    let mut props: BTreeMap<&str, &str> = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            props.insert(key.trim(), value.trim());
        }
    }

    let unit = props
        .get("Id")
        .copied()
        .filter(|value| !value.is_empty())
        .unwrap_or(requested_unit)
        .to_string();
    let load = props
        .get("LoadState")
        .copied()
        .filter(|value| !value.is_empty())
        .unwrap_or("not-found")
        .to_string();
    let active = props
        .get("ActiveState")
        .copied()
        .filter(|value| !value.is_empty())
        .unwrap_or("inactive")
        .to_string();
    let sub = props.get("SubState").copied().unwrap_or("").to_string();
    let enabled = non_empty_opt(props.get("UnitFileState").copied());
    let result = non_empty_opt(props.get("Result").copied());
    let main_pid = props
        .get("MainPID")
        .copied()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|pid| *pid > 0);
    let exec_main_status = props
        .get("ExecMainStatus")
        .copied()
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<i64>().ok());
    let since = non_empty_opt(props.get("ActiveEnterTimestamp").copied());
    let need_daemon_reload = props
        .get("NeedDaemonReload")
        .copied()
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "yes" | "true" | "1"));

    let outcome = classify_outcome(&load, &active, enabled.as_deref()).to_string();

    UnitState {
        outcome,
        unit,
        load,
        active,
        sub,
        enabled,
        result,
        main_pid,
        exec_main_status,
        since,
        need_daemon_reload,
    }
}

/// Parse `systemctl list-units --failed` stdout (with or without legend/header/bullets).
fn parse_list_failed(
    raw: &str,
    context: &ExecutionContext<'_>,
) -> Result<Vec<FailedUnit>, AppletError> {
    let mut units = Vec::new();
    for (index, line) in raw.lines().enumerate() {
        checkpoint_work(context, index)?;
        let trimmed = line.trim_end_matches('\r').trim();
        if trimmed.is_empty() {
            continue;
        }
        // Skip legend/footer lines emitted when --no-legend is omitted.
        if trimmed.starts_with("UNIT ")
            || trimmed.contains(" loaded units listed.")
            || trimmed.contains(" loaded unit listed.")
            || trimmed.starts_with("To show all installed unit files")
            || trimmed
                .split_once('=')
                .is_some_and(|(lhs, _)| matches!(lhs.trim(), "LOAD" | "ACTIVE" | "SUB"))
        {
            continue;
        }
        // Strip leading status bullet (e.g. '●' or '*').
        let cleaned = trimmed.trim_start_matches(['●', '*', '×']).trim_start();
        let mut parts = cleaned.split_whitespace();
        let (Some(unit), Some(load), Some(active), Some(sub)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let description = parts.collect::<Vec<_>>().join(" ");
        units.push(FailedUnit {
            unit: unit.to_string(),
            load: load.to_string(),
            active: active.to_string(),
            sub: sub.to_string(),
            description,
        });
    }
    Ok(units)
}

#[derive(Debug, Clone, Copy)]
struct TimerColumns {
    next: usize,
    left: usize,
    last: usize,
    passed: usize,
    unit: usize,
    activates: usize,
}

fn detect_timer_header(line: &str) -> Option<TimerColumns> {
    let char_col = |needle: &str| line.find(needle).map(|byte| line[..byte].chars().count());
    let next = char_col("NEXT")?;
    let left = char_col("LEFT")?;
    let last = char_col("LAST")?;
    let passed = char_col("PASSED")?;
    let unit = char_col("UNIT")?;
    let activates = char_col("ACTIVATES")?;
    if next < left && left < last && last < passed && passed < unit && unit < activates {
        Some(TimerColumns {
            next,
            left,
            last,
            passed,
            unit,
            activates,
        })
    } else {
        None
    }
}

fn slice_char_cols(line: &str, start_col: usize, end_col: Option<usize>) -> &str {
    let mut chars = line.char_indices();
    let start_byte = match chars.nth(start_col) {
        Some((idx, _)) => idx,
        None => return "",
    };
    let end_byte = match end_col {
        Some(end) => {
            if end <= start_col {
                start_byte
            } else {
                line.char_indices()
                    .nth(end)
                    .map_or(line.len(), |(idx, _)| idx)
            }
        }
        None => line.len(),
    };
    line[start_byte..end_byte].trim()
}

fn is_timer_footer(trimmed: &str) -> bool {
    trimmed.ends_with(" timers listed.")
        || trimmed.ends_with(" timer listed.")
        || trimmed.starts_with("Pass --all to see")
}

fn parse_timer_row_by_columns(line: &str, cols: TimerColumns) -> Option<TimerEntry> {
    let unit = slice_char_cols(line, cols.unit, Some(cols.activates));
    if unit.is_empty() {
        return None;
    }
    Some(TimerEntry {
        unit: unit.to_string(),
        activates: non_empty_opt(Some(slice_char_cols(line, cols.activates, None))),
        next: non_empty_opt(Some(slice_char_cols(line, cols.next, Some(cols.left)))),
        left: non_empty_opt(Some(slice_char_cols(line, cols.left, Some(cols.last)))),
        last: non_empty_opt(Some(slice_char_cols(line, cols.last, Some(cols.passed)))),
        passed: non_empty_opt(Some(slice_char_cols(line, cols.passed, Some(cols.unit)))),
    })
}

/// Consume one timestamp/duration/placeholder chunk from `tokens[idx..]` for
/// legend-free `systemctl list-timers` rows.
fn take_timer_field<'a>(tokens: &[&'a str], idx: &mut usize, kind: &str) -> Option<String> {
    if *idx >= tokens.len() {
        return None;
    }
    let first = tokens[*idx];
    if first == "-" || first == "n/a" {
        *idx += 1;
        return None;
    }
    match kind {
        "timestamp" => {
            let start = *idx;
            // Weekday YYYY-MM-DD HH:MM:SS TZ (4 tokens) or YYYY-MM-DD HH:MM:SS TZ (3 tokens).
            if *idx + 3 < tokens.len()
                && tokens[*idx + 1].len() == 10
                && tokens[*idx + 1].as_bytes().get(4) == Some(&b'-')
            {
                *idx += 4;
            } else if *idx + 2 < tokens.len()
                && tokens[*idx].len() == 10
                && tokens[*idx].as_bytes().get(4) == Some(&b'-')
            {
                *idx += 3;
            } else {
                *idx += 1;
            }
            non_empty_opt(Some(&tokens[start..*idx].join(" ")))
        }
        "left" | "passed" => {
            let marker = if kind == "left" { "left" } else { "ago" };
            let start = *idx;
            while *idx < tokens.len() {
                let tok = tokens[*idx];
                *idx += 1;
                if tok == marker {
                    break;
                }
            }
            non_empty_opt(Some(&tokens[start..*idx].join(" ")))
        }
        _ => None,
    }
}

fn parse_timer_row_by_tokens(trimmed: &str) -> Option<TimerEntry> {
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    // Extract trailing UNIT and ACTIVATES (if at least 2 tokens exist).
    let last_tok = *tokens.last()?;
    let second_last = tokens[tokens.len() - 2];
    let (prefix, unit, activates) = if second_last.ends_with(".timer") {
        (
            &tokens[..tokens.len() - 2],
            second_last.to_string(),
            non_empty_opt(Some(last_tok)),
        )
    } else if last_tok.ends_with(".timer") {
        (&tokens[..tokens.len() - 1], last_tok.to_string(), None)
    } else {
        (
            &tokens[..tokens.len() - 2],
            second_last.to_string(),
            non_empty_opt(Some(last_tok)),
        )
    };

    let mut idx = 0usize;
    let next = take_timer_field(prefix, &mut idx, "timestamp");
    let left = take_timer_field(prefix, &mut idx, "left");
    let last = take_timer_field(prefix, &mut idx, "timestamp");
    let passed = take_timer_field(prefix, &mut idx, "passed");

    Some(TimerEntry {
        unit,
        activates,
        next,
        left,
        last,
        passed,
    })
}

/// Parse `systemctl list-timers` stdout (supports both header-aligned tables
/// and `--no-legend` output).
fn parse_list_timers(
    raw: &str,
    context: &ExecutionContext<'_>,
) -> Result<Vec<TimerEntry>, AppletError> {
    let mut timers = Vec::new();
    let mut header_cols: Option<TimerColumns> = None;

    for (index, line) in raw.lines().enumerate() {
        checkpoint_work(context, index)?;
        let line = line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || is_timer_footer(trimmed) {
            continue;
        }
        if let Some(cols) = detect_timer_header(line) {
            header_cols = Some(cols);
            continue;
        }
        let parsed = match header_cols {
            Some(cols) => parse_timer_row_by_columns(line, cols)
                .or_else(|| parse_timer_row_by_tokens(trimmed)),
            None => parse_timer_row_by_tokens(trimmed),
        };
        if let Some(entry) = parsed {
            timers.push(entry);
        }
    }

    Ok(timers)
}

/// Run a constructed `systemctl` argv vector and return captured stdout/stderr.
fn run_systemctl(argv: &[String]) -> Result<(i32, String, String), AppletError> {
    let Some((program, args)) = argv.split_first() else {
        return Err(invalid("empty systemctl command"));
    };
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                absence("not_found", format!("{program} binary not found"))
            } else {
                failed(
                    "systemctl_failed",
                    format!("failed to run {}: {error}", argv.join(" ")),
                )
            }
        })?;
    let status = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((status, stdout, stderr))
}

fn systemctl_failure_message(argv: &[String], status: i32, stdout: &str, stderr: &str) -> String {
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else if !stdout.trim().is_empty() {
        stdout.trim()
    } else {
        "no output"
    };
    format!("{} exited with status {status}: {detail}", argv.join(" "))
}

/// Compute ordered reconciliation actions, commands, and projected `after`
/// state for `systemd.ensure`.
fn plan_ensure(
    scope: Scope,
    unit: &UnitName,
    before: &UnitState,
    desired_enabled: DesiredEnabled,
    desired_active: DesiredActive,
) -> (Vec<String>, Vec<Vec<String>>, UnitState) {
    let mut actions = Vec::new();
    let mut commands = Vec::new();
    let mut after = before.clone();

    if before.need_daemon_reload {
        actions.push("daemon_reload".to_string());
        commands.push(build_unit_argv(scope, "daemon-reload", None));
        after.need_daemon_reload = false;
    }

    let currently_active = is_active_state(&before.active);
    let currently_masked = is_masked_state(&before.load, before.enabled.as_deref());
    let currently_enabled = is_enabled_state(before.enabled.as_deref());

    // Stop before masking or disabling if deactivation is requested.
    if desired_active == DesiredActive::Inactive && currently_active {
        actions.push("stop".to_string());
        commands.push(build_unit_argv(scope, "stop", Some(unit)));
        after.active = "inactive".to_string();
        after.sub = "dead".to_string();
    }

    match desired_enabled {
        DesiredEnabled::Enabled => {
            if currently_masked {
                actions.push("unmask".to_string());
                commands.push(build_unit_argv(scope, "unmask", Some(unit)));
                after.load = "loaded".to_string();
            }
            if currently_masked || !currently_enabled {
                actions.push("enable".to_string());
                commands.push(build_unit_argv(scope, "enable", Some(unit)));
                after.enabled = Some("enabled".to_string());
            }
        }
        DesiredEnabled::Disabled => {
            if currently_masked {
                actions.push("unmask".to_string());
                commands.push(build_unit_argv(scope, "unmask", Some(unit)));
                after.load = "loaded".to_string();
                after.enabled = Some("disabled".to_string());
            } else if currently_enabled {
                actions.push("disable".to_string());
                commands.push(build_unit_argv(scope, "disable", Some(unit)));
                after.enabled = Some("disabled".to_string());
            }
        }
        DesiredEnabled::Masked => {
            if !currently_masked {
                actions.push("mask".to_string());
                commands.push(build_unit_argv(scope, "mask", Some(unit)));
                after.load = "masked".to_string();
                after.enabled = Some("masked".to_string());
            }
        }
        DesiredEnabled::Unchanged => {}
    }

    // Start after unmask/enable if activation is requested.
    if desired_active == DesiredActive::Active && !currently_active {
        actions.push("start".to_string());
        commands.push(build_unit_argv(scope, "start", Some(unit)));
        after.active = "active".to_string();
        after.sub = "running".to_string();
    }

    if !actions.is_empty() {
        after.outcome =
            classify_outcome(&after.load, &after.active, after.enabled.as_deref()).to_string();
    }

    (actions, commands, after)
}

/// `systemd.unit_state`: inspect a unit via `systemctl show` or parse a `raw` fixture.
pub(super) fn unit_state(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let unit = parse_unit(args)?;
    let scope = parse_scope(args)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw = optional_present_string(args, "raw")?;
    let argv = build_show_argv(scope, &unit);

    if let Some(fixture) = raw {
        let state = parse_show_output(fixture, unit.as_str());
        return Ok(json!({
            "outcome": state.outcome,
            "unit": state.unit,
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": dry_run,
            "load": state.load,
            "active": state.active,
            "sub": state.sub,
            "enabled": state.enabled,
            "result": state.result,
            "main_pid": state.main_pid,
            "exec_main_status": state.exec_main_status,
            "since": state.since,
            "need_daemon_reload": state.need_daemon_reload,
            "argv": argv,
        }));
    }

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "unit": unit.as_str(),
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": true,
            "load": Value::Null,
            "active": Value::Null,
            "sub": Value::Null,
            "enabled": Value::Null,
            "result": Value::Null,
            "main_pid": Value::Null,
            "exec_main_status": Value::Null,
            "since": Value::Null,
            "need_daemon_reload": false,
            "argv": argv,
        }));
    }

    let (status, stdout, stderr) = run_systemctl(&argv)?;
    context.checkpoint()?;
    if status != 0 && !stdout.contains("LoadState=") {
        return Err(failed(
            "systemctl_failed",
            systemctl_failure_message(&argv, status, &stdout, &stderr),
        ));
    }

    let state = parse_show_output(&stdout, unit.as_str());
    Ok(json!({
        "outcome": state.outcome,
        "unit": state.unit,
        "scope": scope.as_str(),
        "privileged": scope.is_privileged(),
        "dry_run": false,
        "load": state.load,
        "active": state.active,
        "sub": state.sub,
        "enabled": state.enabled,
        "result": state.result,
        "main_pid": state.main_pid,
        "exec_main_status": state.exec_main_status,
        "since": state.since,
        "need_daemon_reload": state.need_daemon_reload,
        "argv": argv,
    }))
}

/// `systemd.ensure`: idempotently reconcile a unit's enablement and active state.
pub(super) fn ensure(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let unit = parse_unit(args)?;
    let scope = parse_scope(args)?;
    let desired_enabled = DesiredEnabled::parse(optional_string(args, "enabled", "unchanged")?)?;
    let desired_active = DesiredActive::parse(optional_string(args, "active", "unchanged")?)?;
    let raw = optional_present_string(args, "raw")?;
    let dry_run = match args.get("dry_run") {
        None => raw.is_some(),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| invalid("args.dry_run must be a boolean"))?,
    };
    if raw.is_some() && !dry_run {
        return Err(invalid("args.raw cannot be combined with dry_run: false"));
    }

    let show_argv = build_show_argv(scope, &unit);

    if let Some(fixture) = raw {
        let before = parse_show_output(fixture, unit.as_str());
        let (actions, commands, after) =
            plan_ensure(scope, &unit, &before, desired_enabled, desired_active);
        let changed = !actions.is_empty();
        let outcome = if changed { "planned" } else { "unchanged" };
        return Ok(json!({
            "outcome": outcome,
            "unit": unit.as_str(),
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": true,
            "changed": changed,
            "daemon_reloaded": false,
            "actions": actions,
            "commands": commands,
            "before": before,
            "after": after,
        }));
    }

    if dry_run {
        let mut actions = Vec::new();
        let mut commands = Vec::new();
        match desired_active {
            DesiredActive::Inactive => {
                actions.push("stop".to_string());
                commands.push(build_unit_argv(scope, "stop", Some(&unit)));
            }
            DesiredActive::Active | DesiredActive::Unchanged => {}
        }
        match desired_enabled {
            DesiredEnabled::Enabled => {
                actions.push("enable".to_string());
                commands.push(build_unit_argv(scope, "enable", Some(&unit)));
            }
            DesiredEnabled::Disabled => {
                actions.push("disable".to_string());
                commands.push(build_unit_argv(scope, "disable", Some(&unit)));
            }
            DesiredEnabled::Masked => {
                actions.push("mask".to_string());
                commands.push(build_unit_argv(scope, "mask", Some(&unit)));
            }
            DesiredEnabled::Unchanged => {}
        }
        if desired_active == DesiredActive::Active {
            actions.push("start".to_string());
            commands.push(build_unit_argv(scope, "start", Some(&unit)));
        }
        return Ok(json!({
            "outcome": "planned",
            "unit": unit.as_str(),
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": true,
            "changed": !actions.is_empty(),
            "daemon_reloaded": false,
            "actions": actions,
            "commands": commands,
            "before": Value::Null,
            "after": Value::Null,
        }));
    }

    let (status, stdout, stderr) = run_systemctl(&show_argv)?;
    context.checkpoint()?;
    if status != 0 && !stdout.contains("LoadState=") {
        return Err(failed(
            "systemctl_failed",
            systemctl_failure_message(&show_argv, status, &stdout, &stderr),
        ));
    }
    let before = parse_show_output(&stdout, unit.as_str());
    let (actions, commands, _) =
        plan_ensure(scope, &unit, &before, desired_enabled, desired_active);

    if actions.is_empty() {
        return Ok(json!({
            "outcome": "unchanged",
            "unit": unit.as_str(),
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": false,
            "changed": false,
            "daemon_reloaded": false,
            "actions": actions,
            "commands": commands,
            "before": before,
            "after": before,
        }));
    }

    let mut daemon_reloaded = false;
    for (idx, cmd) in commands.iter().enumerate() {
        checkpoint_work(context, idx)?;
        let (cmd_status, cmd_out, cmd_err) = run_systemctl(cmd)?;
        if cmd_status != 0 {
            return Err(failed(
                "systemctl_failed",
                systemctl_failure_message(cmd, cmd_status, &cmd_out, &cmd_err),
            ));
        }
        if actions.get(idx).map(String::as_str) == Some("daemon_reload") {
            daemon_reloaded = true;
        }
    }

    let (after_status, after_out, after_err) = run_systemctl(&show_argv)?;
    context.checkpoint()?;
    if after_status != 0 && !after_out.contains("LoadState=") {
        return Err(failed(
            "systemctl_failed",
            systemctl_failure_message(&show_argv, after_status, &after_out, &after_err),
        ));
    }
    let after = parse_show_output(&after_out, unit.as_str());

    Ok(json!({
        "outcome": "ok",
        "unit": unit.as_str(),
        "scope": scope.as_str(),
        "privileged": scope.is_privileged(),
        "dry_run": false,
        "changed": true,
        "daemon_reloaded": daemon_reloaded,
        "actions": actions,
        "commands": commands,
        "before": before,
        "after": after,
    }))
}

fn run_simple_action(
    args: &Map<String, Value>,
    action: &'static str,
    verb: &'static str,
    unit: Option<UnitName>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let scope = parse_scope(args)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let argv = build_unit_argv(scope, verb, unit.as_ref());
    let unit_value = unit
        .as_ref()
        .map(|u| Value::String(u.as_str().to_string()))
        .unwrap_or(Value::Null);

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "action": action,
            "unit": unit_value,
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": true,
            "changed": true,
            "argv": argv,
        }));
    }

    let (status, stdout, stderr) = run_systemctl(&argv)?;
    context.checkpoint()?;
    if status != 0 {
        return Err(failed(
            "systemctl_failed",
            systemctl_failure_message(&argv, status, &stdout, &stderr),
        ));
    }

    Ok(json!({
        "outcome": "ok",
        "action": action,
        "unit": unit_value,
        "scope": scope.as_str(),
        "privileged": scope.is_privileged(),
        "dry_run": false,
        "changed": true,
        "argv": argv,
    }))
}

/// `systemd.reload`: reload configuration for a single systemd unit.
pub(super) fn reload(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let unit = parse_unit(args)?;
    run_simple_action(args, "reload", "reload", Some(unit), context)
}

/// `systemd.try_restart`: restart a unit only if it is currently running.
pub(super) fn try_restart(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let unit = parse_unit(args)?;
    run_simple_action(args, "try_restart", "try-restart", Some(unit), context)
}

/// `systemd.reset_failed`: clear failed state for one unit or all units in scope.
pub(super) fn reset_failed(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    let unit = parse_optional_unit(args)?;
    run_simple_action(args, "reset_failed", "reset-failed", unit, context)
}

/// `systemd.daemon_reload`: reload the systemd manager configuration.
pub(super) fn daemon_reload(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    run_simple_action(args, "daemon_reload", "daemon-reload", None, context)
}

/// `systemd.list_failed`: list failed units via `systemctl list-units --failed` or a `raw` fixture.
pub(super) fn list_failed(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let scope = parse_scope(args)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw = optional_present_string(args, "raw")?;
    let argv = build_list_failed_argv(scope);

    if let Some(fixture) = raw {
        let units = parse_list_failed(fixture, context)?;
        return Ok(json!({
            "outcome": "ok",
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": dry_run,
            "count": units.len(),
            "units": units,
            "argv": argv,
        }));
    }

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "dry_run": true,
            "count": 0,
            "units": [],
            "argv": argv,
        }));
    }

    let (status, stdout, stderr) = run_systemctl(&argv)?;
    context.checkpoint()?;
    if status != 0 {
        return Err(failed(
            "systemctl_failed",
            systemctl_failure_message(&argv, status, &stdout, &stderr),
        ));
    }
    let units = parse_list_failed(&stdout, context)?;
    Ok(json!({
        "outcome": "ok",
        "scope": scope.as_str(),
        "privileged": scope.is_privileged(),
        "dry_run": false,
        "count": units.len(),
        "units": units,
        "argv": argv,
    }))
}

/// `systemd.list_timers`: list systemd timers via `systemctl list-timers` or a `raw` fixture.
pub(super) fn list_timers(
    args: &Map<String, Value>,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;
    let scope = parse_scope(args)?;
    let all = optional_bool(args, "all", false)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let raw = optional_present_string(args, "raw")?;
    let argv = build_list_timers_argv(scope, all);

    if let Some(fixture) = raw {
        let timers = parse_list_timers(fixture, context)?;
        return Ok(json!({
            "outcome": "ok",
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "all": all,
            "dry_run": dry_run,
            "count": timers.len(),
            "timers": timers,
            "argv": argv,
        }));
    }

    if dry_run {
        return Ok(json!({
            "outcome": "planned",
            "scope": scope.as_str(),
            "privileged": scope.is_privileged(),
            "all": all,
            "dry_run": true,
            "count": 0,
            "timers": [],
            "argv": argv,
        }));
    }

    let (status, stdout, stderr) = run_systemctl(&argv)?;
    context.checkpoint()?;
    if status != 0 {
        return Err(failed(
            "systemctl_failed",
            systemctl_failure_message(&argv, status, &stdout, &stderr),
        ));
    }
    let timers = parse_list_timers(&stdout, context)?;
    Ok(json!({
        "outcome": "ok",
        "scope": scope.as_str(),
        "privileged": scope.is_privileged(),
        "all": all,
        "dry_run": false,
        "count": timers.len(),
        "timers": timers,
        "argv": argv,
    }))
}
