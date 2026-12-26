//! Typed applets for Omarchy's shell IPC protocol (#412).
//!
//! Speaks the `omarchy-shell` Unix domain socket protocol directly over
//! [`crate::socket_request::unix_request`] without spawning `socat`, `md5sum`,
//! or `base64`:
//! - Request fields are joined by ASCII unit separator (`\x1f`) and terminated
//!   by ASCII record separator (`\x1e`).
//! - Replies end at `\x1e` and start with `OK\x1f<output>` (or bare `OK`) when
//!   executed, or exact `SKIP` when the shell did not run the call.
//! - Only `not_connected` (and `dry_run`, which sends nothing) sets
//!   `may_retry_safely` to `true`.
//! - `omarchy.shell.pick_image` owns a private scoped temporary directory
//!   cleaned up unconditionally via an RAII drop guard, polls for `done` within
//!   the caller's deadline while honoring cooperative cancellation, and
//!   returns `{ selected, cancelled, outcome }`.

use super::filesystem::resolve_path;
use super::{
    checkpoint_work, failed, invalid, optional_bool, optional_u64, required_string, AppletError,
    ExecutionContext,
};
use crate::socket_request::{self, Framing, Outcome, TransportError};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use serde_json::{json, Map, Value};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const UNIT_SEP: char = '\x1f';
const RECORD_SEP: char = '\x1e';
const RECORD_SEP_BYTES: &[u8] = b"\x1e";

const DEFAULT_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_PICK_TIMEOUT_MS: u64 = 60_000;
const MAX_TIMEOUT_MS: u64 = 300_000;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_SELECTION_BYTES: usize = 64 * 1024;
const MAX_DIR_ENTRIES: usize = 50_000;

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "bmp", "webp", "mp4", "m4v", "mov", "webm", "mkv", "avi",
];

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// RAII guard for the private temporary directory used by `omarchy.shell.pick_image`.
struct ScopedTempDir {
    path: PathBuf,
}

impl ScopedTempDir {
    fn create(prefix: &str) -> Result<Self, AppletError> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);

        for _ in 0..64 {
            let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}-{pid}-{nanos}-{seq}"));
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(failed(
                        "io_error",
                        format!("creating scoped temp dir {}: {err}", candidate.display()),
                    ));
                }
            }
        }
        Err(failed(
            "io_error",
            "failed to allocate a unique scoped temp directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ScopedTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// `omarchy.shell.summon`: send `shell summon <plugin> <json-payload>`.
pub(super) fn summon(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let plugin = required_string(args, "plugin")?;
    validate_field(plugin, "args.plugin", true)?;

    let payload_json = match args.get("payload") {
        None => "{}".to_owned(),
        Some(value) => serde_json::to_string(value)
            .map_err(|err| invalid(format!("args.payload could not be serialized: {err}")))?,
    };
    validate_field(&payload_json, "args.payload", false)?;

    let fields = ["shell", "summon", plugin, payload_json.as_str()];
    execute_ipc_call(args, cwd, context, &fields, DEFAULT_TIMEOUT_MS)
}

/// `omarchy.shell.call`: send `<target> <function> [args...]`.
pub(super) fn call(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let target = required_string(args, "target")?;
    validate_field(target, "args.target", true)?;

    let function = required_string(args, "function")?;
    validate_field(function, "args.function", true)?;

    let extra_args = optional_string_list(args, "args", context)?;
    for (idx, item) in extra_args.iter().enumerate() {
        validate_field(item, &format!("args.args[{idx}]"), false)?;
    }

    let mut fields: Vec<&str> = Vec::with_capacity(2 + extra_args.len());
    fields.push(target);
    fields.push(function);
    for item in &extra_args {
        fields.push(item.as_str());
    }

    execute_ipc_call(args, cwd, context, &fields, DEFAULT_TIMEOUT_MS)
}

/// `omarchy.shell.pick_image`: open Omarchy's image-selector overlay using a
/// private scoped temp directory, wait with deadline and cooperative
/// cancellation for the `done` marker, and return `{ selected, cancelled, outcome }`.
pub(super) fn pick_image(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Value, AppletError> {
    context.checkpoint()?;

    let timeout_ms = parse_timeout_ms(args, DEFAULT_PICK_TIMEOUT_MS)?;
    let max_reply_bytes = parse_max_reply_bytes(args)?;
    let check_owner = optional_bool(args, "check_owner", true)?;
    let dry_run = optional_bool(args, "dry_run", false)?;
    let selected_initial = optional_str_field(args, "selected")?.unwrap_or("");
    validate_field(selected_initial, "args.selected", false)?;
    let show_labels = optional_bool(args, "show_labels", false)?;
    let filterable = optional_bool(args, "filterable", false)?;
    let print_name = optional_bool(args, "print_name", false)?;

    let rows = load_picker_rows(args, cwd, context)?;
    for (idx, row) in rows.iter().enumerate() {
        if row.contains('\0') {
            return Err(invalid(format!("args.rows[{idx}] must not contain NUL")));
        }
        checkpoint_work(context, idx)?;
    }

    if dry_run {
        return Ok(pick_result(Value::Null, false, "dry_run"));
    }

    if rows.is_empty() {
        return Ok(pick_result(Value::Null, false, "empty"));
    }

    let socket_path = resolve_socket_path(args, cwd)?;
    let rows_joined = rows.join("\n");
    if rows_joined.len() > super::shared::MAX_BYTES {
        return Err(invalid(format!(
            "encoded rows exceed the bounded {}-byte limit",
            super::shared::MAX_BYTES
        )));
    }
    let rows_b64 = BASE64.encode(rows_joined.as_bytes());
    let show_labels_text = if show_labels { "true" } else { "false" };
    let filterable_text = if filterable { "true" } else { "false" };

    // Always clean up temp files on every exit path (selection, cancel, timeout,
    // cooperative cancellation, socket failure, or panic).
    let temp_dir = ScopedTempDir::create("omarchy-pick-image")?;
    let selection_file = temp_dir.path().join("selection");
    let done_file = temp_dir.path().join("done");
    create_empty_private_file(&selection_file)?;

    let selection_text = selection_file.to_str().ok_or_else(|| {
        failed(
            "invalid_path",
            "scoped selection file path is not valid UTF-8",
        )
    })?;
    let done_text = done_file
        .to_str()
        .ok_or_else(|| failed("invalid_path", "scoped done file path is not valid UTF-8"))?;

    let fields = [
        "image-selector",
        "open",
        "",
        rows_b64.as_str(),
        selected_initial,
        selection_text,
        done_text,
        show_labels_text,
        filterable_text,
    ];
    let encoded = encode_request(&fields)?;
    let framing = Framing::delimiter(RECORD_SEP_BYTES, max_reply_bytes)
        .map_err(|err| invalid(err.to_string()))?;

    let start = Instant::now();
    let total_timeout = Duration::from_millis(timeout_ms);
    context.checkpoint()?;

    let outcome = socket_request::unix_request(
        &socket_path,
        encoded.as_bytes(),
        &framing,
        timeout_ms,
        check_owner,
        false,
    )
    .map_err(transport_error)?;
    context.checkpoint()?;

    let parsed = parse_shell_outcome(outcome);
    if parsed.outcome != "ok" {
        let mapped = match parsed.outcome {
            "skip" | "invalid_reply" => "rejected",
            other => other,
        };
        return Ok(pick_result(Value::Null, false, mapped));
    }
    if parsed.reply.as_deref() != Some("ok") {
        return Ok(pick_result(Value::Null, false, "rejected"));
    }

    loop {
        context.checkpoint()?;
        match fs::symlink_metadata(&done_file) {
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(failed(
                    "io_error",
                    format!("checking done marker {}: {err}", done_file.display()),
                ));
            }
        }
        let elapsed = start.elapsed();
        if elapsed >= total_timeout {
            return Ok(pick_result(Value::Null, false, "timeout"));
        }
        let remaining = total_timeout.saturating_sub(elapsed);
        thread::sleep(remaining.min(POLL_INTERVAL));
    }

    context.checkpoint()?;
    let selection = read_selection_file(&selection_file)?;
    if selection.is_empty() {
        return Ok(pick_result(Value::Null, true, "cancelled"));
    }
    let output = if print_name {
        Path::new(&selection)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or(selection)
    } else {
        selection
    };
    Ok(pick_result(Value::String(output), false, "selected"))
}

fn execute_ipc_call(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
    fields: &[&str],
    default_timeout_ms: u64,
) -> Result<Value, AppletError> {
    let timeout_ms = parse_timeout_ms(args, default_timeout_ms)?;
    let max_reply_bytes = parse_max_reply_bytes(args)?;
    let check_owner = optional_bool(args, "check_owner", true)?;
    let dry_run = optional_bool(args, "dry_run", false)?;

    let encoded = encode_request(fields)?;
    if dry_run {
        return Ok(json!({
            "ok": true,
            "outcome": "dry_run",
            "reply": Value::Null,
            "may_retry_safely": true,
            "truncated": false,
            "dry_run": true,
            "encoded": encoded,
        }));
    }

    let socket_path = resolve_socket_path(args, cwd)?;
    let framing = Framing::delimiter(RECORD_SEP_BYTES, max_reply_bytes)
        .map_err(|err| invalid(err.to_string()))?;

    context.checkpoint()?;
    let outcome = socket_request::unix_request(
        &socket_path,
        encoded.as_bytes(),
        &framing,
        timeout_ms,
        check_owner,
        false,
    )
    .map_err(transport_error)?;
    context.checkpoint()?;

    let parsed = parse_shell_outcome(outcome);
    Ok(json!({
        "ok": parsed.ok,
        "outcome": parsed.outcome,
        "reply": parsed.reply.map(Value::String).unwrap_or(Value::Null),
        "may_retry_safely": parsed.may_retry_safely,
        "truncated": parsed.truncated,
        "dry_run": false,
        "encoded": Value::Null,
    }))
}

struct ParsedReply {
    ok: bool,
    outcome: &'static str,
    reply: Option<String>,
    may_retry_safely: bool,
    truncated: bool,
}

fn parse_shell_outcome(outcome: Outcome) -> ParsedReply {
    let may_retry_safely = outcome.may_retry_safely();
    let truncated = matches!(
        outcome,
        Outcome::ReplyTruncated { .. } | Outcome::ReplyTooLarge { .. }
    );
    match outcome {
        Outcome::ReplyComplete { reply } => {
            if reply == b"SKIP" {
                ParsedReply {
                    ok: false,
                    outcome: "skip",
                    reply: None,
                    may_retry_safely: false,
                    truncated: false,
                }
            } else if reply == b"OK" {
                ParsedReply {
                    ok: true,
                    outcome: "ok",
                    reply: Some(String::new()),
                    may_retry_safely: false,
                    truncated: false,
                }
            } else if let Some(rest) = reply.strip_prefix(b"OK\x1f") {
                let mut text = String::from_utf8_lossy(rest).into_owned();
                // Match `omarchy-shell`: strip trailing LF characters.
                while text.ends_with('\n') {
                    text.pop();
                }
                ParsedReply {
                    ok: true,
                    outcome: "ok",
                    reply: Some(text),
                    may_retry_safely: false,
                    truncated: false,
                }
            } else {
                ParsedReply {
                    ok: false,
                    outcome: "invalid_reply",
                    reply: Some(String::from_utf8_lossy(&reply).into_owned()),
                    may_retry_safely: false,
                    truncated: false,
                }
            }
        }
        Outcome::NotConnected => ParsedReply {
            ok: false,
            outcome: "not_connected",
            reply: None,
            may_retry_safely,
            truncated,
        },
        Outcome::SentNoReply => ParsedReply {
            ok: false,
            outcome: "sent_no_reply",
            reply: None,
            may_retry_safely,
            truncated,
        },
        Outcome::ReplyTruncated { partial } => ParsedReply {
            ok: false,
            outcome: "reply_truncated",
            reply: Some(String::from_utf8_lossy(&partial).into_owned()),
            may_retry_safely,
            truncated,
        },
        Outcome::TimeoutAfterSend => ParsedReply {
            ok: false,
            outcome: "timeout_after_send",
            reply: None,
            may_retry_safely,
            truncated,
        },
        Outcome::ReplyTooLarge { .. } => ParsedReply {
            ok: false,
            outcome: "reply_too_large",
            reply: None,
            may_retry_safely,
            truncated,
        },
        Outcome::TrailingBytes { reply, .. } => ParsedReply {
            ok: false,
            outcome: "reply_trailing_bytes",
            reply: Some(String::from_utf8_lossy(&reply).into_owned()),
            may_retry_safely,
            truncated,
        },
    }
}

fn pick_result(selected: Value, cancelled: bool, outcome: &str) -> Value {
    json!({
        "selected": selected,
        "cancelled": cancelled,
        "outcome": outcome,
    })
}

fn encode_request(fields: &[&str]) -> Result<String, AppletError> {
    let mut total_bytes = fields.len();
    for field in fields {
        if field.contains(UNIT_SEP) || field.contains(RECORD_SEP) || field.contains('\0') {
            return Err(invalid(
                "omarchy shell request fields must not contain NUL, unit separator (0x1f), or record separator (0x1e)",
            ));
        }
        total_bytes = total_bytes.saturating_add(field.len());
    }
    if total_bytes > super::shared::MAX_BYTES {
        return Err(invalid(format!(
            "request exceeds the bounded {}-byte limit",
            super::shared::MAX_BYTES
        )));
    }
    let mut out = String::with_capacity(total_bytes);
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(UNIT_SEP);
        }
        out.push_str(field);
    }
    out.push(RECORD_SEP);
    Ok(out)
}

fn validate_field(value: &str, label: &str, require_non_empty: bool) -> Result<(), AppletError> {
    if require_non_empty && value.is_empty() {
        return Err(invalid(format!("{label} must not be empty")));
    }
    if value.contains('\0') || value.contains(UNIT_SEP) || value.contains(RECORD_SEP) {
        return Err(invalid(format!(
            "{label} must not contain NUL, unit separator (0x1f), or record separator (0x1e)"
        )));
    }
    Ok(())
}

fn parse_timeout_ms(args: &Map<String, Value>, default_ms: u64) -> Result<u64, AppletError> {
    let timeout_ms = optional_u64(args, "timeout_ms", default_ms)?;
    if timeout_ms == 0 || timeout_ms > MAX_TIMEOUT_MS {
        return Err(invalid(format!(
            "args.timeout_ms must be between 1 and {MAX_TIMEOUT_MS}"
        )));
    }
    Ok(timeout_ms)
}

fn parse_max_reply_bytes(args: &Map<String, Value>) -> Result<usize, AppletError> {
    let max_reply_u64 = optional_u64(
        args,
        "max_reply_bytes",
        socket_request::DEFAULT_MAX_REPLY_BYTES as u64,
    )?;
    usize::try_from(max_reply_u64)
        .ok()
        .filter(|&n| n <= socket_request::DEFAULT_MAX_REPLY_BYTES)
        .ok_or_else(|| {
            invalid(format!(
                "args.max_reply_bytes must be between 0 and {}",
                socket_request::DEFAULT_MAX_REPLY_BYTES
            ))
        })
}

fn optional_str_field<'a>(
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, AppletError> {
    match args.get(name) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| invalid(format!("args.{name} must be a string"))),
    }
}

fn optional_string_list(
    args: &Map<String, Value>,
    name: &str,
    context: &ExecutionContext<'_>,
) -> Result<Vec<String>, AppletError> {
    let Some(value) = args.get(name) else {
        return Ok(Vec::new());
    };
    let items = value
        .as_array()
        .ok_or_else(|| invalid(format!("args.{name} must be a list of strings")))?;
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| invalid(format!("args.{name}[{idx}] must be a string")))?;
        out.push(s.to_owned());
        checkpoint_work(context, idx)?;
    }
    Ok(out)
}

fn load_picker_rows(
    args: &Map<String, Value>,
    cwd: &Path,
    context: &ExecutionContext<'_>,
) -> Result<Vec<String>, AppletError> {
    let has_rows = args.contains_key("rows");
    let has_dirs = args.contains_key("dirs");
    if !has_rows && !has_dirs {
        return Err(invalid("provide args.rows or args.dirs"));
    }
    if has_rows {
        return optional_string_list(args, "rows", context);
    }

    let dirs = optional_string_list(args, "dirs", context)?;
    let mut rows = Vec::new();
    let mut work = 0usize;
    for dir_text in dirs {
        if dir_text.is_empty() || dir_text.contains('\0') {
            return Err(invalid("args.dirs entries must be nonempty without NUL"));
        }
        let dir_path = resolve_path(&dir_text, cwd);
        let read_dir = match fs::read_dir(&dir_path) {
            Ok(iter) => iter,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(failed(
                    "io_error",
                    format!("reading directory {}: {err}", dir_path.display()),
                ));
            }
        };
        let mut dir_images = Vec::new();
        for entry in read_dir {
            checkpoint_work(context, work)?;
            work += 1;
            if work > MAX_DIR_ENTRIES {
                return Err(invalid(format!(
                    "image directory scan exceeded {MAX_DIR_ENTRIES} entries"
                )));
            }
            let entry = entry.map_err(|err| {
                failed(
                    "io_error",
                    format!("reading entry in {}: {err}", dir_path.display()),
                )
            })?;
            let path = entry.path();
            if !is_supported_image(&path) {
                continue;
            }
            if fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
                let text = path.to_string_lossy().into_owned();
                dir_images.push(text);
            }
        }
        dir_images.sort();
        for image in dir_images {
            rows.push(format!("{image}\t{image}"));
        }
    }
    Ok(rows)
}

fn is_supported_image(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    IMAGE_EXTENSIONS.contains(&lower.as_str())
}

fn create_empty_private_file(path: &Path) -> Result<(), AppletError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map(|_| ())
        .map_err(|err| failed("io_error", format!("creating {}: {err}", path.display())))
}

fn read_selection_file(path: &Path) -> Result<String, AppletError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => {
            return Err(failed(
                "io_error",
                format!("inspecting selection file {}: {err}", path.display()),
            ));
        }
    };
    if !meta.file_type().is_file() {
        return Err(failed(
            "invalid_selection_file",
            format!("selection path {} is not a regular file", path.display()),
        ));
    }
    let file = fs::File::open(path).map_err(|err| {
        failed(
            "io_error",
            format!("opening selection file {}: {err}", path.display()),
        )
    })?;
    let mut buf = Vec::new();
    file.take((MAX_SELECTION_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| {
            failed(
                "io_error",
                format!("reading selection file {}: {err}", path.display()),
            )
        })?;
    if buf.len() > MAX_SELECTION_BYTES {
        return Err(failed(
            "invalid_selection_file",
            format!(
                "selection file {} exceeds {MAX_SELECTION_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut text = String::from_utf8(buf).map_err(|err| {
        failed(
            "invalid_selection_file",
            format!(
                "selection file {} is not valid UTF-8: {err}",
                path.display()
            ),
        )
    })?;
    while text.ends_with(['\n', '\r']) {
        text.pop();
    }
    Ok(text)
}

/// Resolve the Omarchy shell socket path deterministically:
/// 1. Explicit `socket_path` override (relative paths resolved from `cwd`).
/// 2. `<runtime_dir>/omarchy-shell-<first-16-hex-of-md5(OMARCHY_PATH + "/shell\n" + WAYLAND_DISPLAY)>.sock`.
fn resolve_socket_path(args: &Map<String, Value>, cwd: &Path) -> Result<PathBuf, AppletError> {
    if let Some(explicit) = optional_str_field(args, "socket_path")? {
        if explicit.is_empty() || explicit.contains('\0') {
            return Err(invalid("args.socket_path must be nonempty without NUL"));
        }
        return Ok(resolve_path(explicit, cwd));
    }

    let runtime_dir = match optional_str_field(args, "runtime_dir")? {
        Some(value) if !value.is_empty() => value.to_owned(),
        Some(_) => return Err(invalid("args.runtime_dir must not be empty")),
        None => match std::env::var("XDG_RUNTIME_DIR") {
            Ok(value) if !value.is_empty() => value,
            _ => default_runtime_dir()?,
        },
    };
    if runtime_dir.contains('\0') {
        return Err(invalid("runtime_dir must not contain NUL"));
    }

    let omarchy_path = match optional_str_field(args, "omarchy_path")? {
        Some(value) if !value.is_empty() => value.to_owned(),
        Some(_) => return Err(invalid("args.omarchy_path must not be empty")),
        None => std::env::var("OMARCHY_PATH")
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                super::absence(
                    "missing_env",
                    "OMARCHY_PATH is not set and args.socket_path was not provided",
                )
            })?,
    };
    if omarchy_path.contains('\0') {
        return Err(invalid("omarchy_path must not contain NUL"));
    }

    let wayland_display = match optional_str_field(args, "wayland_display")? {
        Some(value) if !value.is_empty() => value.to_owned(),
        Some(_) => return Err(invalid("args.wayland_display must not be empty")),
        None => std::env::var("WAYLAND_DISPLAY")
            .ok()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                super::absence(
                    "missing_env",
                    "WAYLAND_DISPLAY is not set and args.socket_path was not provided",
                )
            })?,
    };
    if wayland_display.contains('\0') {
        return Err(invalid("wayland_display must not contain NUL"));
    }

    let socket_id = omarchy_shell_socket_id(&omarchy_path, &wayland_display);
    Ok(PathBuf::from(runtime_dir).join(format!("omarchy-shell-{socket_id}.sock")))
}

#[cfg(unix)]
fn default_runtime_dir() -> Result<String, AppletError> {
    let uid = crate::platform::unix_ffi::effective_uid();
    Ok(format!("/run/user/{uid}"))
}

#[cfg(not(unix))]
fn default_runtime_dir() -> Result<String, AppletError> {
    Err(super::absence(
        "missing_env",
        "XDG_RUNTIME_DIR is not set and args.socket_path was not provided",
    ))
}

fn transport_error(err: TransportError) -> AppletError {
    match err {
        TransportError::UnsupportedPlatform => failed("unsupported_platform", err.to_string()),
        TransportError::InvalidPath(_) => invalid(err.to_string()),
        TransportError::UntrustedPath(_) => failed("untrusted_socket", err.to_string()),
        TransportError::SocketSetup(_) => failed("socket_error", err.to_string()),
    }
}

/// First 16 lowercase hex digits of `MD5("{omarchy_path}/shell\n{wayland_display}")`,
/// matching `printf '%s\n%s' "$OMARCHY_PATH/shell" "${WAYLAND_DISPLAY:-}" | md5sum`.
fn omarchy_shell_socket_id(omarchy_path: &str, wayland_display: &str) -> String {
    let input = format!("{omarchy_path}/shell\n{wayland_display}");
    let hex = md5_hex(input.as_bytes());
    hex[..16].to_owned()
}

/// Pure-Rust RFC 1321 MD5 digest formatted as 32 lowercase hex digits.
/// Used strictly to match Omarchy shell's non-cryptographic socket name derivation
/// without spawning `md5sum`.
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let start = i * 4;
            *word = u32::from_le_bytes([
                chunk[start],
                chunk[start + 1],
                chunk[start + 2],
                chunk[start + 3],
            ]);
        }

        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;

        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn omarchy_socket_id_matches_expected_length() {
        let id = omarchy_shell_socket_id("/usr/share/omarchy", "wayland-1");
        assert_eq!(id.len(), 16);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}
